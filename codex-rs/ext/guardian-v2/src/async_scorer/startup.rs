//! Resolves the classifier's own model budget and transport configuration.
//! Parent-model context overrides do not change the classifier allowance.

use std::sync::Arc;

use codex_core::GuardianAsyncRoute;
use codex_core::GuardianInferenceContext;
use codex_core::SharedModelsManager;
use codex_core::config::Config;
use codex_core::cyber_access_program::ApiKeyCyberAccessPrograms;
use codex_extension_api::ThreadOriginator;
use codex_extension_api::ThreadStartInput;
use codex_features::Feature;
use codex_login::AgentIdentityAuthPolicy;
use codex_login::AuthManager;
use codex_model_provider::ProviderAuthContext;

use super::decisions::DecisionsCredential;
use super::decisions::DecisionsError;
use super::decisions::DecisionsSampler;
use super::decisions::URL;
use super::sampler::LunaSamplerConfig;
use super::sampler::MODEL;

// Decisions setup failures are telemetry only; they never affect the baseline sampler.
pub(super) fn decisions_sampler(
    input: &ThreadStartInput<'_, Config>,
    auth_manager: &Arc<AuthManager>,
) -> Option<DecisionsSampler> {
    use codex_agent_identity::ChatGptEnvironment;
    let auth_context = input.thread_store.get::<ProviderAuthContext>();
    let result = decisions_api_key(
        &input.config.model_provider_id,
        input.config.model_provider.base_url.as_deref(),
        auth_context.as_deref(),
        auth_manager,
    )
    .and_then(|key| {
        let url = if matches!(
            ChatGptEnvironment::from_chatgpt_base_url(&input.config.chatgpt_base_url),
            Ok(ChatGptEnvironment::Staging)
        ) {
            "https://api.openai.org/v1/decisions"
        } else {
            URL
        };
        DecisionsSampler::new(
            input.config.http_client_factory(),
            key,
            url.to_owned(),
            auth_context.as_deref(),
        )
    });
    match result {
        Ok(sampler) => Some(sampler),
        Err(error) => {
            if let Some(metrics) = input.extension_metrics.as_deref() {
                metrics.counter(
                    "codex.guardian_v2.decisions_comparison.setup_failure",
                    /*inc*/ 1,
                    &[("reason", super::metrics::decisions_failure_reason(error))],
                );
            }
            None
        }
    }
}

pub(super) fn decisions_api_key(
    provider_id: &str,
    base_url: Option<&str>,
    context: Option<&ProviderAuthContext>,
    fallback: &Arc<AuthManager>,
) -> Result<DecisionsCredential, DecisionsError> {
    match std::env::var("CODEX_GUARDIAN_DECISIONS_API_KEY") {
        Ok(key) => Ok(DecisionsCredential::ApiKey(key)),
        Err(std::env::VarError::NotPresent) if provider_id == "openai" && base_url.is_none() => {
            let manager = context.map_or(fallback, |context| &context.credentials);
            if let Some(auth) = manager.auth_cached()
                && let Some(key) = auth.api_key()
            {
                if !valid_implicit_decisions_key(key) {
                    return Err(DecisionsError::Credentials);
                }
                // The sampler's evidence belongs to the source selected at thread startup.
                let state = manager
                    .auth_change_state_for(&auth)
                    .ok_or(DecisionsError::Credentials)?;
                return Ok(DecisionsCredential::ManagedLogin {
                    manager: Arc::clone(manager),
                    source_generation: state.source_generation,
                });
            }
            codex_login::read_openai_api_key_from_env()
                .filter(|key| valid_implicit_decisions_key(key))
                .map(DecisionsCredential::ApiKey)
                .ok_or(DecisionsError::Credentials)
        }
        Err(std::env::VarError::NotPresent | std::env::VarError::NotUnicode(_)) => {
            Err(DecisionsError::Credentials)
        }
    }
}

// Decisions uses a commercial endpoint. Reject padded keys without rewriting credentials.
pub(super) fn valid_implicit_decisions_key(key: &str) -> bool {
    !key.is_empty() && key.trim() == key && !codex_login::auth::is_fedramp_api_key(key)
}

#[derive(Clone)]
pub(super) struct ClassifierStartup {
    pub(super) session_source: codex_protocol::protocol::SessionSource,
    pub(super) metrics: Option<Arc<dyn codex_extension_api::ExtensionMetrics>>,
}

#[derive(Default)]
struct ClassifierRebindLock(tokio::sync::Mutex<()>);

pub(super) async fn rebind_classifier(
    session_store: &codex_extension_api::ExtensionData,
    thread_store: &codex_extension_api::ExtensionData,
    turn_store: &codex_extension_api::ExtensionData,
    binding: &codex_extension_api::GuardianProviderBinding,
) -> Option<Arc<super::conversation::ConversationBackend>> {
    use super::conversation::ConversationBackend;
    use super::sampler::LunaSampler;
    let store = thread_store;
    let lock = store.get_or_init(ClassifierRebindLock::default);
    let _guard = lock.0.lock().await;
    if let Some(cache) = ConversationBackend::for_turn(store, turn_store)
        && cache.accepts_binding(Some(binding))
    {
        return Some(cache);
    }
    let route = store.get::<GuardianAsyncRoute>()?;
    let current = || {
        store
            .get::<GuardianAsyncRoute>()
            .is_some_and(|route| route.binding().is_compatible(binding))
    };
    if !current() {
        return None;
    }
    let startup = store.get::<ClassifierStartup>()?;
    let config = turn_store.get::<Config>()?;
    let settings = ThreadStartInput {
        config: config.as_ref(),
        session_source: &startup.session_source,
        persistent_thread_state_available: false,
        environments: &[],
        mcp_resource_client: None,
        extension_metrics: startup.metrics.clone(),
        session_store,
        thread_store: store,
    };
    let sampler_config = sampler_config(&settings, Some(&route)).await.ok()?;
    if !current() {
        return None;
    }
    let sampler = Arc::new(LunaSampler::with_expected_owner(
        sampler_config,
        route.reviewer_owner().cloned(),
    ));
    // A shadow configured for the old login cannot analyze the new route's
    // evidence. Only the primary, generation-bound transport is rebuilt here.
    store.remove::<DecisionsSampler>();
    store.insert_arc(Arc::clone(&sampler));
    ConversationBackend::install(
        store,
        ConversationBackend::new(
            sampler,
            config.guardian_policy_revision,
            startup.metrics.clone(),
            Some(Arc::new(binding.clone())),
        )
        .continuing(store),
    );
    ConversationBackend::for_turn(store, turn_store)
        .filter(|cache| cache.accepts_binding(Some(binding)))
}

pub(super) async fn sampler_config(
    input: &ThreadStartInput<'_, Config>,
    route: Option<&GuardianAsyncRoute>,
) -> anyhow::Result<LunaSamplerConfig> {
    let inherit_parent_cyber_access_program =
        codex_core::RequiredCyberAccessPrograms::for_thread(input.thread_store).is_none();
    let inference = GuardianInferenceContext::for_config(input.config, input.thread_store)?;
    let (provider_id, provider, http_client_factory, service_tier, guardian_catalog) =
        if let Some(route) = route {
            let provider = route.reviewer_provider();
            (
                route.reviewer_provider_id().to_owned(),
                Arc::clone(provider),
                route.reviewer_http_client_factory().clone(),
                inference
                    .as_ref()
                    .and_then(|inference| inference.service_tier.clone()),
                inference
                    .as_ref()
                    .map(|inference| Arc::clone(&inference.models_manager)),
            )
        } else if let Some(inference) = inference {
            (
                inference.provider_id.clone(),
                Arc::clone(&inference.provider),
                inference.http_client_factory.clone(),
                inference.service_tier.clone(),
                Some(Arc::clone(&inference.models_manager)),
            )
        } else {
            #[expect(clippy::expect_used, reason = "Required thread startup invariant")]
            let auth = input
                .thread_store
                .get::<ProviderAuthContext>()
                .expect("Core installs provider auth before starting Guardian");
            (
                input.config.model_provider_id.clone(),
                auth.model_provider(input.config.model_provider.clone()),
                input.config.http_client_factory(),
                input.config.service_tier.clone(),
                None,
            )
        };
    let classifier_model = route
        .and_then(GuardianAsyncRoute::reviewer_model)
        .unwrap_or(MODEL);
    let luna_model = if guardian_catalog.is_none()
        && let Some(catalog) = input.thread_store.get::<SharedModelsManager>()
    {
        let mut model_config = input.config.to_models_manager_config();
        model_config.model_context_window = None;
        Some(
            catalog
                .get_model_info(classifier_model, &model_config)
                .await,
        )
    } else {
        None
    };
    let max_input_tokens =
        luna_model
            .as_ref()
            .map_or(codex_guardian_context::DEFAULT_MAX_INPUT_TOKENS, |model| {
                codex_guardian_context::effective_input_token_limit(
                    model, /*configured_window*/ None,
                )
            });
    let max_input_tokens = provider
        .info()
        .capabilities
        .as_ref()
        .and_then(|caps| caps.context_windows.get(classifier_model))
        .and_then(|window| usize::try_from(*window).ok())
        .map_or(max_input_tokens, |window| window.min(max_input_tokens));
    Ok(LunaSamplerConfig {
        classifier_model: classifier_model.to_owned(),
        bridge: route.and_then(GuardianAsyncRoute::bridge).cloned(),
        static_credential: route
            .and_then(GuardianAsyncRoute::reviewer_static_credential)
            .cloned(),
        quote_guardian_replies: input.config.guardian_quotes_subagent_replies(&provider_id),
        api_key_cyber_access_programs: ApiKeyCyberAccessPrograms::for_provider(
            provider.info(),
            &provider_id,
            &input.config.features,
        ),
        inherit_parent_cyber_access_program,
        workspace_routing: input
            .thread_store
            .get_or_init(|| input.config.workspace_routing_context())
            .as_ref()
            .clone(),
        provider,
        http_client_factory,
        agent_identity_policy: if input.config.features.enabled(Feature::UseAgentIdentity) {
            AgentIdentityAuthPolicy::ChatGptAuth
        } else {
            AgentIdentityAuthPolicy::JwtOnly
        },
        session_source: input.session_source.clone(),
        session_id: input.session_store.level_id().to_string(),
        thread_id: input.thread_store.level_id().to_string(),
        originator: input
            .thread_store
            .get::<ThreadOriginator>()
            .map(|originator| originator.0.clone()),
        service_tier,
        guardian_catalog,
        max_input_tokens,
        metrics: input.extension_metrics.clone(),
    })
}
