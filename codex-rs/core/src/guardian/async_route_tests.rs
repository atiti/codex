use std::sync::Arc;

use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::ProviderAuthContext;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;

use super::*;
use crate::config::GuardianInferenceProvider;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;

#[tokio::test]
async fn bridge_actors_cannot_inherit_the_managed_reviewers_async_binding() {
    let (session, turn, _events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("test-parent"),
        Vec::new(),
        |_| {},
    )
    .await;
    let mut config = turn.config.as_ref().clone();
    config.features.enable(Feature::GuardianV2).unwrap();
    let reviewer_auth = ProviderAuthContext {
        credentials: AuthManager::from_auth_for_testing(CodexAuth::from_api_key("test-reviewer")),
        runtime_auth: None,
    };
    let reviewer_info = ModelProviderInfo::create_openai_provider(/*base_url*/ None);
    let reviewer = GuardianInferenceProvider {
        id: "reviewer".to_owned(),
        info: reviewer_info.clone(),
    };
    config.guardian_model_provider = Some(Arc::new(reviewer.clone()));
    let store = &session.services.thread_extension_data;
    store.insert(GuardianInferenceContext::resolve(
        &config,
        &reviewer,
        reviewer_auth.clone(),
        reviewer_auth.model_provider(reviewer_info),
        Arc::clone(&session.services.models_manager),
    ));

    let anonymous_info = ModelProviderInfo {
        base_url: Some("http://127.0.0.1:12345/v1".to_owned()),
        ..Default::default()
    };
    config.model_provider_id = "static-actor".to_owned();
    let static_actor = create_model_provider(anonymous_info.clone(), /*auth_manager*/ None);
    GuardianAsyncRoute::install(&config, &static_actor, store);
    assert!(
        GuardianAsyncRoute::issuing_binding(
            store,
            "static-actor",
            &static_actor,
            /*owner*/ None,
            /*static_credential*/ None,
            /*parent_model*/ None,
        )
        .is_some()
    );

    // Both old configured bridges and explicitly marked destinations can rotate
    // the actor's account without any change to the native provider or its ID.
    for (provider_id, actor_info) in [
        ("agentroute-claude", anonymous_info.clone()),
        ("agentroute-claude-fable", anonymous_info.clone()),
        (
            "custom-bridge",
            ModelProviderInfo {
                http_headers: Some(
                    [("X-AgentRoute-Guardian-Bridge".to_owned(), "1".into())].into(),
                ),
                ..anonymous_info
            },
        ),
    ] {
        config.model_provider_id = provider_id.to_owned();
        let actor = create_model_provider(actor_info, /*auth_manager*/ None);
        GuardianAsyncRoute::install(&config, &actor, store);
        assert!(
            store.get::<GuardianProviderBinding>().is_none(),
            "{provider_id}"
        );
        assert!(
            GuardianAsyncRoute::issuing_binding(
                store,
                provider_id,
                &actor,
                /*owner*/ None,
                /*static_credential*/ None,
                /*parent_model*/ None
            )
            .is_none()
        );
    }
}

#[tokio::test]
async fn only_a_local_provider_can_score_without_a_credential() {
    let (session, turn, _events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("unrelated-login"),
        Vec::new(),
        |_| {},
    )
    .await;
    let mut config = turn.config.as_ref().clone();
    config.features.enable(Feature::GuardianV2).unwrap();
    config.model_provider_id = "local".to_owned();
    let store = &session.services.thread_extension_data;
    let mut parent = turn.model_info().as_ref().clone();
    parent.slug = "local-model".to_owned();

    for (base_url, header, routed) in [
        ("http://127.0.0.1:12345/v1", None, true),
        ("https://models.example.invalid/v1", None, false),
        // An unrecognized header could carry a key that nothing here can track.
        ("http://127.0.0.1:12345/v1", Some("x-team-key"), false),
    ] {
        let info = ModelProviderInfo {
            base_url: Some(base_url.to_owned()),
            http_headers: header.map(|name| [(name.to_owned(), "secret".into())].into()),
            ..Default::default()
        };
        let actor = create_model_provider(info, /*auth_manager*/ None);
        GuardianAsyncRoute::reconcile(&config, "local", &actor, Some(&parent), store);
        let route = store.get::<GuardianAsyncRoute>();
        assert_eq!(route.is_some(), routed, "{base_url} {header:?}");
        if let Some(route) = route {
            assert_eq!(route.reviewer_model(), Some("local-model"));
            assert!(route.reviewer_owner().is_none());
        }
    }
}

#[tokio::test]
async fn openai_classifier_ignores_the_catalog_approval_reviewer() {
    let (session, turn, _events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("login"),
        Vec::new(),
        |_| {},
    )
    .await;
    let mut config = turn.config.as_ref().clone();
    config.features.enable(Feature::GuardianV2).unwrap();
    let store = &session.services.thread_extension_data;
    let mut parent = turn.model_info().as_ref().clone();
    parent.auto_review_model_override = Some("approval-reviewer".to_owned());

    let local = create_model_provider(
        ModelProviderInfo {
            base_url: Some("http://127.0.0.1:12345/v1".to_owned()),
            ..Default::default()
        },
        /*auth_manager*/ None,
    );
    for (provider_id, actor, classifier) in [
        ("openai", turn.model_provider(), None),
        ("local", local, Some("approval-reviewer")),
    ] {
        GuardianAsyncRoute::reconcile(&config, provider_id, &actor, Some(&parent), store);
        let route = store.get::<GuardianAsyncRoute>().expect("verified route");
        assert_eq!(route.reviewer_model(), classifier, "{provider_id}");
    }
}

#[tokio::test]
async fn a_model_policy_can_enable_scoring_without_the_legacy_feature() {
    use codex_protocol::openai_models::GuardianModelPolicy;
    use codex_protocol::openai_models::GuardianReviewMode;

    let (session, turn, _events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("login"),
        Vec::new(),
        |_| {},
    )
    .await;
    let mut config = turn.config.as_ref().clone();
    config.features.disable(Feature::GuardianV2).unwrap();
    let store = &session.services.thread_extension_data;
    let mut parent = turn.model_info().as_ref().clone();
    for (mode, routed) in [
        (None, false),
        (Some(GuardianReviewMode::Adaptive), true),
        (Some(GuardianReviewMode::Synchronous), false),
        (Some(GuardianReviewMode::Disabled), false),
    ] {
        parent.guardian = mode.map(|mode| GuardianModelPolicy {
            computer_use: Some(mode),
            ..Default::default()
        });
        let actor = turn.model_provider();
        GuardianAsyncRoute::reconcile(&config, "openai", &actor, Some(&parent), store);
        assert_eq!(
            store.get::<GuardianAsyncRoute>().is_some(),
            routed,
            "{mode:?}"
        );
    }
}
