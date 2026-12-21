//! Binds the thread-start classifier to the admitted actor route and reviewer account.

use codex_extension_api::ExtensionData;
use codex_extension_api::GuardianProviderBinding;
use codex_extension_api::GuardianV2Enabled;
use codex_features::Feature;
use codex_login::AuthOwner;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_model_provider::request_auth_owner;

use super::GuardianInferenceContext;
use super::GuardianReviewContext;
use crate::client::GuardianBridgeEndpoint;
use crate::config::Config;
use crate::session::session::Session;

/// The startup classifier may score only the observed actor and reviewer accounts.
/// Later route changes leave approvals to the synchronous reviewer.
pub struct GuardianAsyncRoute {
    actor_provider_id: String,
    actor_provider: SharedModelProvider,
    actor_owner: Option<AuthOwner>,
    reviewer_owner: AuthOwner,
    binding: GuardianProviderBinding,
}

impl GuardianAsyncRoute {
    pub(crate) fn install(config: &Config, actor: &SharedModelProvider, store: &ExtensionData) {
        // Extension state can be inherited. Preserve only this thread's binding.
        store.remove::<Self>();
        store.remove::<GuardianProviderBinding>();
        store.remove::<GuardianV2Enabled>();
        if !config.features.enabled(Feature::GuardianV2) {
            return;
        }
        // The bridge selects credentials per response. A managed reviewer cannot
        // attest the actor's current bridge account for the asynchronous cache.
        if GuardianBridgeEndpoint::is_expected(&config.model_provider_id, actor.info()) {
            return;
        }
        let Ok(reviewer) = GuardianInferenceContext::for_config(config, store) else {
            return;
        };
        let actor_owner = verified_owner(actor);
        let Some(reviewer_owner) = reviewer.as_ref().map_or_else(
            || actor_owner.clone(),
            |reviewer| verified_owner(&reviewer.provider),
        ) else {
            return;
        };
        let info = actor.info();
        // A host reviewer may score a static actor route without borrowing the
        // actor's ambient credentials. Mutable external sources lack owner proof.
        if actor_owner.is_none()
            && (info.requires_openai_auth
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
            return;
        }
        let binding = GuardianProviderBinding::new({
            let actor_owner = actor_owner.clone();
            let reviewer_owner = reviewer_owner.clone();
            move || {
                actor_owner.as_ref().is_none_or(AuthOwner::is_current)
                    && reviewer_owner.is_current()
            }
        });
        store.insert(binding.clone());
        store.insert(Self {
            actor_provider_id: config.model_provider_id.clone(),
            actor_provider: actor.clone(),
            actor_owner,
            reviewer_owner,
            binding,
        });
    }

    /// Pin sampler transport to the verified reviewer account captured at thread start.
    pub fn reviewer_owner(&self) -> &AuthOwner {
        &self.reviewer_owner
    }

    fn matches_actor(
        &self,
        provider_id: &str,
        provider: &SharedModelProvider,
        owner: Option<&AuthOwner>,
    ) -> bool {
        self.actor_provider_id == provider_id
            && self.actor_provider.info() == provider.info()
            && self
                .actor_owner
                .as_ref()
                .is_none_or(|actor_owner| Some(actor_owner) == owner)
    }

    pub(crate) fn retire_if_changed(
        store: &ExtensionData,
        provider_id: &str,
        provider: &SharedModelProvider,
        owner: Option<&AuthOwner>,
    ) {
        if let Some(route) = store.get::<Self>()
            && (!route.matches_actor(provider_id, provider, owner) || !route.binding.is_current())
        {
            route.binding.retire();
            store.remove::<GuardianV2Enabled>();
        }
    }

    pub(crate) fn issuing_binding(
        store: &ExtensionData,
        provider_id: &str,
        provider: &SharedModelProvider,
        owner: Option<&AuthOwner>,
    ) -> Option<GuardianProviderBinding> {
        let route = store.get::<Self>()?;
        (route.matches_actor(provider_id, provider, owner) && route.binding.is_current())
            .then(|| route.binding.clone())
    }
}

impl GuardianReviewContext {
    pub(crate) fn guardian_provider_binding(
        &self,
        session: &Session,
    ) -> Option<GuardianProviderBinding> {
        GuardianAsyncRoute::issuing_binding(
            &session.services.thread_extension_data,
            self.model_provider_id(),
            self.model_provider(),
            self.model_provider_owner.as_ref(),
        )
    }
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
