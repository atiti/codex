//! Binds each classifier generation to the admitted actor route and reviewer account.

use std::sync::Arc;

use codex_extension_api::ExtensionData;
use codex_extension_api::GuardianProviderBinding;
use codex_extension_api::GuardianV2Enabled;
use codex_features::Feature;
use codex_login::AuthOwner;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::StaticGuardianCredential;
use codex_model_provider::is_credential_free_loopback_route;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_model_provider::request_auth_owner;
use codex_protocol::openai_models::ModelInfo;

use super::GuardianInferenceContext;
use super::GuardianReviewContext;
use crate::client::GuardianBridgeEndpoint;
use crate::client::GuardianBridgeReviewBinding;
use crate::config::Config;
use crate::session::session::Session;
use crate::session::step_context::StepContext;

/// A classifier generation can score only the actor and reviewer it was bound to.
pub struct GuardianAsyncRoute {
    actor_provider_id: String,
    actor_provider: SharedModelProvider,
    actor_owner: Option<AuthOwner>,
    actor_static: Option<StaticGuardianCredential>,
    actor_model: Option<(String, Option<String>)>,
    bridge: Option<GuardianAsyncBridge>,
    reviewer_owner: Option<AuthOwner>,
    reviewer_static: Option<StaticGuardianCredential>,
    reviewer_provider_id: String,
    reviewer_provider: SharedModelProvider,
    reviewer_model: Option<String>,
    reviewer_http_client_factory: codex_http_client::HttpClientFactory,
    binding: GuardianProviderBinding,
}

/// Verifies an issuing bridge response and prepares only its permitted endpoint.
#[derive(Clone)]
pub struct GuardianAsyncBridge {
    receipt: GuardianBridgeReviewBinding,
    actor: SharedModelProvider,
    actor_factory: codex_http_client::HttpClientFactory,
    reviews_on_bridge: bool,
}

impl GuardianAsyncBridge {
    pub fn reviews_on_bridge(&self) -> bool {
        self.reviews_on_bridge
    }

    pub fn classifier_client(
        &self,
        provider: &dyn codex_model_provider::ModelProvider,
        factory: &codex_http_client::HttpClientFactory,
    ) -> Option<(
        codex_api::ResponsesClient<codex_http_client::ReqwestTransport>,
        http::HeaderMap,
    )> {
        if !self.reviews_on_bridge {
            return None;
        }
        let client = self.receipt.classifier_client(provider.info(), factory)?;
        Some((client, self.receipt.classifier_headers()))
    }

    pub async fn verify(&self) -> bool {
        self.receipt
            .verify_classifier(self.actor.as_ref(), &self.actor_factory)
            .await
    }
}

impl GuardianAsyncRoute {
    pub(crate) fn install(config: &Config, actor: &SharedModelProvider, store: &ExtensionData) {
        // Extension state can be inherited. Preserve only this thread's binding.
        store.remove::<Self>();
        store.remove::<GuardianProviderBinding>();
        store.remove::<GuardianV2Enabled>();
        let parent_model = store.get::<ModelInfo>();
        Self::reconcile(
            config,
            &config.model_provider_id,
            actor,
            parent_model.as_deref(),
            store,
        );
    }

    /// Publish a new generation only for a currently admitted route. Callers
    /// serialize admission with model/provider updates on the owning turn.
    pub(crate) fn reconcile(
        config: &Config,
        provider_id: &str,
        actor: &SharedModelProvider,
        parent_model: Option<&ModelInfo>,
        store: &ExtensionData,
    ) {
        Self::reconcile_with_receipt(config, provider_id, actor, parent_model, None, store);
    }

    fn reconcile_with_receipt(
        config: &Config,
        provider_id: &str,
        actor: &SharedModelProvider,
        parent_model: Option<&ModelInfo>,
        actor_receipt: Option<(&GuardianBridgeEndpoint, GuardianBridgeReviewBinding)>,
        store: &ExtensionData,
    ) {
        let next = Self::for_admitted_route(
            config,
            provider_id,
            actor,
            parent_model,
            actor_receipt,
            store,
        );
        let installed = store.get::<Self>();
        if let (Some(installed), Some(next)) = (installed.as_deref(), next.as_ref())
            && installed.binding.is_current()
            && installed.matches_actor(
                provider_id,
                actor,
                next.actor_owner.as_ref(),
                next.actor_static.as_ref(),
                parent_model,
            )
            && installed.bridge.as_ref().map(|bridge| &bridge.receipt)
                == next.bridge.as_ref().map(|bridge| &bridge.receipt)
            && installed.reviewer_owner == next.reviewer_owner
            && installed.reviewer_static == next.reviewer_static
            && installed.reviewer_provider_id == next.reviewer_provider_id
            && installed.reviewer_provider.info() == next.reviewer_provider.info()
            && installed.reviewer_model == next.reviewer_model
        {
            return;
        }
        if let Some(installed) = installed {
            installed.binding.retire();
        }
        store.remove::<Self>();
        store.remove::<GuardianProviderBinding>();
        store.remove::<GuardianV2Enabled>();
        if let Some(next) = next {
            store.insert(next.binding.clone());
            store.insert(next);
        }
    }

    fn for_admitted_route(
        config: &Config,
        provider_id: &str,
        actor: &SharedModelProvider,
        parent_model: Option<&ModelInfo>,
        actor_receipt: Option<(&GuardianBridgeEndpoint, GuardianBridgeReviewBinding)>,
        store: &ExtensionData,
    ) -> Option<Self> {
        if !scoring_can_be_enabled(config, parent_model)
            || (GuardianBridgeEndpoint::is_expected(provider_id, actor.info())
                && actor_receipt.is_none())
        {
            return None;
        }
        let reviewer = GuardianInferenceContext::for_config(config, store).ok()?;
        let actor_owner = verified_owner(actor);
        let actor_static = StaticGuardianCredential::capture(actor.as_ref());
        let (
            reviewer_provider_id,
            reviewer_provider,
            reviewer_owner,
            reviewer_static,
            reviewer_model,
        ) = if let Some(reviewer) = reviewer.as_ref() {
            (
                reviewer.provider_id.clone(),
                reviewer.provider.clone(),
                verified_owner(&reviewer.provider),
                StaticGuardianCredential::capture(reviewer.provider.as_ref()),
                // Hosted selection fixes the destination. Guardian V2's
                // classifier is distinct from its synchronous approval model.
                None,
            )
        } else {
            let info = actor.info();
            // The catalog override names the synchronous approval reviewer. OpenAI has a separate
            // classifier; other providers may only serve the reviewer they were configured with.
            let explicit = parent_model
                .filter(|_| {
                    !info.is_openai() || GuardianBridgeEndpoint::is_expected(provider_id, info)
                })
                .and_then(|model| model.auto_review_model_override.as_deref())
                .or(info.approval_review_model.as_deref());
            let reviewer_model = match explicit {
                Some(model) if !model.trim().is_empty() => Some(model.trim().to_owned()),
                Some(_) => return None,
                // Preserve the established OpenAI classifier on its default route.
                None if info.is_openai() => None,
                None => Some(parent_model?.slug.clone()),
            };
            (
                provider_id.to_owned(),
                actor.clone(),
                actor_owner.clone(),
                actor_static.clone(),
                reviewer_model,
            )
        };
        let reviews_on_bridge =
            GuardianBridgeEndpoint::is_expected(&reviewer_provider_id, reviewer_provider.info());
        if reviews_on_bridge
            && !actor_receipt.as_ref().is_some_and(|(endpoint, _)| {
                GuardianBridgeEndpoint::from_provider(reviewer_provider.info()).as_ref()
                    == Some(*endpoint)
            })
        {
            return None;
        }
        let bridge = actor_receipt.map(|(_, receipt)| GuardianAsyncBridge {
            receipt,
            actor: actor.clone(),
            actor_factory: config.http_client_factory_for_provider(actor.info()),
            reviews_on_bridge,
        });
        // A local route with no credential has no account to prove, as in synchronous review.
        if (!reviews_on_bridge
            && reviewer_owner.is_none()
            && reviewer_static.is_none()
            && !is_credential_free_loopback_route(reviewer_provider.as_ref()))
            || reviewer_model.as_ref().is_some_and(String::is_empty)
        {
            return None;
        }
        let info = actor.info();
        // A host reviewer may score a static actor route without borrowing the
        // actor's ambient credentials. Mutable external sources lack owner proof.
        if actor_owner.is_none()
            && actor_static.is_none()
            && (info.requires_openai_auth
                || info.experimental_bearer_token.is_some()
                || info.auth.is_some()
                || info.env_key.is_some()
                || info
                    .env_http_headers
                    .as_ref()
                    .is_some_and(|headers| !headers.is_empty())
                || info.gateway_oauth.is_some()
                || info.aws.is_some()
                || info.is_gcp()
                || actor.runtime_auth().is_some())
        {
            return None;
        }
        let binding = GuardianProviderBinding::new({
            let actor_owner = actor_owner.clone();
            let reviewer_owner = reviewer_owner.clone();
            let actor_static = actor_static.clone();
            let reviewer_static = reviewer_static.clone();
            let actor = actor.clone();
            let reviewer = reviewer_provider.clone();
            move || {
                actor_owner.as_ref().is_none_or(AuthOwner::is_current)
                    && reviewer_owner.as_ref().is_none_or(AuthOwner::is_current)
                    && actor_static
                        .as_ref()
                        .is_none_or(|key| key.is_current(actor.as_ref()))
                    && reviewer_static
                        .as_ref()
                        .is_none_or(|key| key.is_current(reviewer.as_ref()))
            }
        });
        Some(Self {
            actor_provider_id: provider_id.to_owned(),
            actor_provider: actor.clone(),
            actor_owner,
            actor_static,
            actor_model: parent_model
                .map(|model| (model.slug.clone(), model.auto_review_model_override.clone())),
            bridge,
            reviewer_owner,
            reviewer_static,
            reviewer_provider_id,
            reviewer_http_client_factory: config
                .http_client_factory_for_provider(reviewer_provider.info()),
            reviewer_provider,
            reviewer_model,
            binding,
        })
    }

    pub fn binding(&self) -> &GuardianProviderBinding {
        &self.binding
    }

    pub fn bridge(&self) -> Option<&GuardianAsyncBridge> {
        self.bridge.as_ref()
    }

    pub fn reviewer_owner(&self) -> Option<&AuthOwner> {
        self.reviewer_owner.as_ref()
    }

    pub fn reviewer_static_credential(&self) -> Option<&StaticGuardianCredential> {
        self.reviewer_static.as_ref()
    }

    pub fn reviewer_provider_id(&self) -> &str {
        &self.reviewer_provider_id
    }

    pub fn reviewer_provider(&self) -> &SharedModelProvider {
        &self.reviewer_provider
    }

    pub fn reviewer_http_client_factory(&self) -> &codex_http_client::HttpClientFactory {
        &self.reviewer_http_client_factory
    }

    pub fn reviewer_model(&self) -> Option<&str> {
        self.reviewer_model.as_deref()
    }

    fn matches_actor(
        &self,
        provider_id: &str,
        provider: &SharedModelProvider,
        owner: Option<&AuthOwner>,
        static_credential: Option<&StaticGuardianCredential>,
        parent_model: Option<&ModelInfo>,
    ) -> bool {
        self.actor_provider_id == provider_id
            && self.actor_provider.info() == provider.info()
            && self
                .actor_owner
                .as_ref()
                .is_none_or(|actor_owner| Some(actor_owner) == owner)
            && self.actor_static.as_ref() == static_credential
            && self
                .actor_model
                .as_ref()
                .map(|(slug, reviewer)| (slug.as_str(), reviewer.as_deref()))
                == parent_model.map(|model| {
                    (
                        model.slug.as_str(),
                        model.auto_review_model_override.as_deref(),
                    )
                })
    }

    pub(crate) fn issuing_binding(
        store: &ExtensionData,
        provider_id: &str,
        provider: &SharedModelProvider,
        owner: Option<&AuthOwner>,
        static_credential: Option<&StaticGuardianCredential>,
        parent_model: Option<&ModelInfo>,
    ) -> Option<GuardianProviderBinding> {
        Self::binding_for_issuer(
            store,
            provider_id,
            provider,
            owner,
            static_credential,
            parent_model,
            None,
        )
    }

    fn binding_for_issuer(
        store: &ExtensionData,
        provider_id: &str,
        provider: &SharedModelProvider,
        owner: Option<&AuthOwner>,
        static_credential: Option<&StaticGuardianCredential>,
        parent_model: Option<&ModelInfo>,
        receipt: Option<&GuardianBridgeReviewBinding>,
    ) -> Option<GuardianProviderBinding> {
        let route = store.get::<Self>()?;
        (route.bridge.as_ref().map(|bridge| &bridge.receipt) == receipt
            && route.matches_actor(
                provider_id,
                provider,
                owner,
                static_credential,
                parent_model,
            )
            && route.binding.is_current())
        .then(|| route.binding.clone())
    }
}

impl Session {
    /// A created response supplies the actual HTTP bridge destination before
    /// any tool receives the response's authority. Detached tools cannot publish
    /// a receipt or replace the active classifier.
    pub(crate) async fn admit_guardian_bridge_response(
        &self,
        step: &StepContext,
        endpoint: &GuardianBridgeEndpoint,
        response_id: &str,
    ) {
        if !scoring_can_be_enabled(&step.turn.config, Some(&step.settings.model_info)) {
            return;
        }
        let active = self.active_turn.lock().await;
        let Some(task) = active
            .as_ref()
            .filter(|turn| turn.admitted)
            .and_then(|turn| turn.task.as_ref())
        else {
            return;
        };
        let turn = &task.turn_context;
        let (provider_id, provider) = turn.model_provider_route();
        let model_info = turn.capture_current_model_info();
        if turn.sub_id != step.turn.sub_id
            || provider_id != step.model_provider_id
            || provider.info() != step.model_provider.info()
            || model_info.slug != step.settings.model_info.slug
            || model_info.auto_review_model_override
                != step.settings.model_info.auto_review_model_override
            || GuardianBridgeEndpoint::from_provider(provider.info()).as_ref() != Some(endpoint)
        {
            return;
        }
        let Ok(receipt) =
            GuardianBridgeReviewBinding::new(endpoint.clone(), self.thread_id, response_id)
        else {
            return;
        };
        GuardianAsyncRoute::reconcile_with_receipt(
            &turn.config,
            &provider_id,
            &provider,
            Some(model_info.as_ref()),
            Some((endpoint, receipt)),
            &self.services.thread_extension_data,
        );
    }

    pub(crate) fn guardian_binding_for_step(
        &self,
        step: &Arc<StepContext>,
    ) -> Option<GuardianProviderBinding> {
        let store = &self.services.thread_extension_data;
        let endpoint = step.issuing_bridge_endpoint.as_ref();
        if let (Some(endpoint), Some(issuing)) = (endpoint, step.issuing_response.as_ref()) {
            let receipt =
                GuardianBridgeReviewBinding::new(endpoint.clone(), self.thread_id, &issuing.id)
                    .ok()?;
            GuardianAsyncRoute::binding_for_issuer(
                store,
                &step.model_provider_id,
                &step.model_provider,
                step.model_provider_owner.as_ref(),
                step.static_guardian_credential.as_ref(),
                Some(&step.settings.model_info),
                Some(&receipt),
            )
        } else {
            GuardianAsyncRoute::issuing_binding(
                store,
                &step.model_provider_id,
                &step.model_provider,
                step.model_provider_owner.as_ref(),
                step.static_guardian_credential.as_ref(),
                Some(&step.settings.model_info),
            )
        }
    }
}

impl GuardianReviewContext {
    pub(crate) fn guardian_provider_binding(
        &self,
        session: &Session,
    ) -> Option<GuardianProviderBinding> {
        let receipt = self.issuing_bridge_endpoint.as_ref().and_then(|endpoint| {
            let issuing = self.parent_response.as_ref()?;
            GuardianBridgeReviewBinding::new(endpoint.clone(), session.thread_id, &issuing.id).ok()
        });
        GuardianAsyncRoute::binding_for_issuer(
            &session.services.thread_extension_data,
            self.model_provider_id(),
            self.model_provider(),
            self.model_provider_owner.as_ref(),
            self.static_guardian_credential(),
            Some(&self.model_info),
            receipt.as_ref(),
        )
    }
}

/// A model's own policy enables scoring without the legacy feature. The extension still applies
/// managed requirements; this only decides whether a verified route is worth binding.
fn scoring_can_be_enabled(config: &Config, parent_model: Option<&ModelInfo>) -> bool {
    config.features.enabled(Feature::GuardianV2)
        || config.guardian_model_provider.is_some()
        || parent_model
            .and_then(|model| model.guardian.as_ref())
            .is_some_and(codex_protocol::openai_models::GuardianModelPolicy::scoring_enabled)
}

pub(super) fn verified_owner(provider: &SharedModelProvider) -> Option<AuthOwner> {
    if !tracks_managed_owner(provider) {
        return None;
    }
    request_auth_owner(provider.as_ref())
}

pub(super) fn tracks_managed_owner(provider: &SharedModelProvider) -> bool {
    let info = provider.info();
    // The ambient manager is not evidence for a gateway, custom bearer, or external provider.
    provider_uses_first_party_auth_path(info) && info.gateway_oauth.is_none()
}

#[cfg(test)]
#[path = "async_route_tests.rs"]
mod tests;
