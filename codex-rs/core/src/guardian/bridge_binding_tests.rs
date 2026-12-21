use std::sync::Arc;

use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::ThreadId;

use super::GuardianReviewContext;
use super::ParentResponse;
use crate::client::GuardianBridgeEndpoint;
use crate::client::GuardianBridgeReviewBinding;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;

#[tokio::test]
async fn delayed_tool_review_keeps_the_issuing_response() {
    let (_session, turn) = make_session_and_context().await;
    let mut provider =
        ModelProviderInfo::create_openai_provider(Some("http://127.0.0.1:8089/v1".to_owned()));
    provider.requires_openai_auth = false;
    provider.supports_websockets = false;
    provider.http_headers = Some([("x-agentroute-guardian-bridge".into(), "1".into())].into());
    provider.env_http_headers = None;
    let endpoint = GuardianBridgeEndpoint::from_provider(&provider).unwrap();
    turn.set_model_provider(
        "marked-review-provider".to_owned(),
        create_model_provider(provider.clone(), /*auth_manager*/ None),
    );
    let turn = Arc::new(turn);
    let mut step = StepContext::for_test(turn.clone());
    let first = "resp_0123456789abcdef01234567";
    let step_snapshot = Arc::make_mut(&mut step);
    step_snapshot.issuing_response = Some(Arc::new(ParentResponse {
        id: first.to_owned(),
        routing_affinity: None,
    }));
    step_snapshot.issuing_bridge_endpoint = Some(endpoint.clone());
    turn.extension_data.insert(ParentResponse {
        id: "resp_123456789abcdef012345678".to_owned(),
        routing_affinity: None,
    });
    let thread = ThreadId::new();
    let context = GuardianReviewContext::from(&step);
    assert_eq!(
        context
            .bridge_review_binding(thread, "marked-review-provider", &provider)
            .unwrap(),
        Some(GuardianBridgeReviewBinding::new(endpoint.clone(), thread, first).unwrap()),
    );
    // Synthetic or turn-wide requests have no captured issuing response.
    assert!(
        GuardianReviewContext::from(turn)
            .bridge_review_binding(thread, "marked-review-provider", &provider)
            .is_err()
    );
    provider.base_url = Some("http://127.0.0.1:8090/v1".to_owned());
    assert!(
        context
            .bridge_review_binding(thread, "another-marked-provider", &provider)
            .is_err()
    );

    let (_session, other_turn) = make_session_and_context().await;
    let unrelated = GuardianReviewContext::from(Arc::new(other_turn));
    assert!(
        unrelated
            .bridge_review_binding(thread, "marked-review-provider", &provider)
            .is_err()
    );
    provider.http_headers = None;
    assert!(
        unrelated
            .bridge_review_binding(thread, "agentroute-claude", &provider)
            .is_err()
    );
    assert_eq!(
        context
            .bridge_review_binding(thread, "unrelated-reviewer", &provider)
            .unwrap(),
        None
    );
    assert_eq!(
        context.actor_bridge_binding(thread).unwrap(),
        Some(GuardianBridgeReviewBinding::new(endpoint, thread, first).unwrap()),
    );
    assert!(
        GuardianReviewContext::from(&step.turn)
            .actor_bridge_binding(thread)
            .is_err(),
        "an external reviewer also requires an exact issuing receipt"
    );
}
