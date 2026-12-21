use super::*;
use core_test_support::responses;
use pretty_assertions::assert_eq;

const ISSUING_RESPONSE: &str = "resp_0123456789abcdef01234567";
const PARENT_RESPONSE_HEADER: &str = "x-agentroute-guardian-parent-response";
const PARENT_THREAD_HEADER: &str = "x-agentroute-guardian-parent-thread";

#[derive(Clone, Copy)]
enum BridgeReply {
    Complete,
    StaleReceipt,
    Redirect,
    Legacy,
    FailedStream,
    DifferentDestination,
}

#[test_case::test_case(BridgeReply::Complete; "binds_and_revalidates_exact_receipt")]
#[test_case::test_case(BridgeReply::StaleReceipt; "rejects_explicitly_stale_receipt")]
#[test_case::test_case(BridgeReply::Redirect; "rejects_redirect_before_forwarding_headers")]
#[test_case::test_case(BridgeReply::Legacy; "old_bridge_cannot_review")]
#[test_case::test_case(BridgeReply::FailedStream; "recognizes_precise_sse_binding_failure")]
#[test_case::test_case(BridgeReply::DifferentDestination; "rejects_binding_when_destination_changes")]
#[tokio::test]
async fn guardian_review_sends_private_headers_only_to_the_bound_bridge(
    reply: BridgeReply,
) -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let bridge = responses::start_mock_server().await;
    let other_server = responses::start_mock_server().await;
    let parent_thread = ThreadId::new();
    let mut provider = bridge_provider(&bridge.uri());
    let endpoint = super::super::GuardianBridgeEndpoint::from_provider(&provider).unwrap();
    if matches!(reply, BridgeReply::DifferentDestination) {
        provider.base_url = Some(format!("{}/v1", other_server.uri()));
    }
    let binding =
        super::super::GuardianBridgeReviewBinding::new(endpoint, parent_thread, ISSUING_RESPONSE)?;
    let client = bound_bridge_client(provider, binding);
    assert!(!client.responses_websocket_enabled());
    let metadata = test_responses_metadata_for_client(
        &client,
        Some("review-turn"),
        format!("{}:0", client.state.thread_id),
        Some(parent_thread),
        TestCodexResponsesRequestKind::Turn,
    );
    let response = match reply {
        BridgeReply::Complete | BridgeReply::StaleReceipt => {
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created("review"),
                responses::ev_completed("review"),
            ]))
        }
        BridgeReply::Redirect => wiremock::ResponseTemplate::new(307)
            .insert_header("Location", format!("{}/steered", other_server.uri())),
        BridgeReply::FailedStream => responses::sse_response(responses::sse(vec![
            responses::ev_response_created("review"),
            json!({"type": "response.failed", "response": {"id": "review", "error": {
                "code": "guardian_binding_unavailable", "message": "profile relogged"
            }}}),
        ])),
        BridgeReply::Legacy | BridgeReply::DifferentDestination => {
            wiremock::ResponseTemplate::new(404)
        }
    };
    wiremock::Mock::given(wiremock::matchers::path("/v1/guardian/review"))
        .respond_with(response)
        .mount(&bridge)
        .await;
    let mut session = client.new_session();
    let result = session
        .stream(
            &Arc::new(Prompt::default()),
            &test_model_info(),
            &test_session_telemetry(),
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &metadata,
            &InferenceTraceContext::disabled(),
        )
        .await;
    match reply {
        BridgeReply::Complete | BridgeReply::StaleReceipt => {
            let mut stream = result?;
            while let Some(event) = stream.next().await {
                if matches!(event?, ResponseEvent::Completed { .. }) {
                    break;
                }
            }
            let verify =
                wiremock::Mock::given(wiremock::matchers::path("/v1/guardian/review/verify"))
                    .respond_with(wiremock::ResponseTemplate::new(204))
                    .up_to_n_times(1)
                    .mount_as_scoped(&bridge)
                    .await;
            let deadline =
                codex_guardian_reviewer::ReviewDeadline::from_timeout(Some(Duration::from_secs(5)));
            assert!(
                client
                    .verify_bridge_review_binding(deadline, /*cancellation*/ None)
                    .await
                    .is_ok()
            );
            drop(verify);
            if matches!(reply, BridgeReply::StaleReceipt) {
                wiremock::Mock::given(wiremock::matchers::path("/v1/guardian/review/verify"))
                    .respond_with(wiremock::ResponseTemplate::new(400).set_body_json(json!({
                        "error": {"code": "guardian_binding_unavailable"}
                    })))
                    .mount(&bridge)
                    .await;
            }
            let verification = client
                .verify_bridge_review_binding(deadline, /*cancellation*/ None)
                .await;
            if matches!(reply, BridgeReply::StaleReceipt) {
                assert!(matches!(
                    verification,
                    Err(codex_guardian_reviewer::GuardianReviewSessionOutcome::StaleAuthorization)
                ));
            } else {
                assert!(matches!(verification, Err(codex_guardian_reviewer::GuardianReviewSessionOutcome::ReviewerUnavailable { .. })));
            }
        }
        BridgeReply::FailedStream => {
            let mut stream = result?;
            let mut failed = false;
            while let Some(event) = stream.next().await {
                if event.is_err() {
                    failed = true;
                    break;
                }
            }
            assert!(failed);
            assert!(client.bridge_review_unavailable());
        }
        BridgeReply::Redirect | BridgeReply::Legacy | BridgeReply::DifferentDestination => {
            assert!(result.is_err());
            assert!(client.bridge_review_unavailable());
        }
    }
    assert!(other_server.received_requests().await.unwrap().is_empty());
    let requests = bridge.received_requests().await.unwrap();
    if matches!(reply, BridgeReply::DifferentDestination) {
        assert!(requests.is_empty());
        return Ok(());
    }
    assert!(!requests.is_empty());
    for request in requests {
        assert_eq!(request.headers[PARENT_RESPONSE_HEADER], ISSUING_RESPONSE);
        assert_eq!(
            request.headers[PARENT_THREAD_HEADER].to_str()?,
            parent_thread.to_string()
        );
        if request.url.path() == "/v1/guardian/review/verify" {
            assert!(request.body.is_empty());
            assert_eq!(request.headers["x-openai-subagent"], "guardian");
        } else {
            assert_eq!(request.url.path(), "/v1/guardian/review");
            let body = String::from_utf8_lossy(&request.body);
            assert!(!body.contains(ISSUING_RESPONSE));
            assert!(!body.contains(&parent_thread.to_string()));
        }
    }
    Ok(())
}

fn bridge_provider(origin: &str) -> ModelProviderInfo {
    let mut provider = ModelProviderInfo::create_openai_provider(Some(format!("{origin}/v1")));
    provider.requires_openai_auth = false;
    provider.supports_websockets = false;
    provider.http_headers = Some([("x-agentroute-guardian-bridge".into(), "1".into())].into());
    provider.env_http_headers = None;
    provider
}

fn bound_bridge_client(
    provider: ModelProviderInfo,
    binding: impl std::any::Any + Send + Sync,
) -> ModelClient {
    let store = codex_extension_api::ExtensionData::new("guardian-bridge-test");
    store.insert(binding);
    let mut client = test_model_client(SessionSource::Cli);
    Arc::get_mut(&mut client.state).unwrap().provider =
        create_model_provider(provider, /*auth_manager*/ None);
    let (events, _receiver) = async_channel::unbounded();
    client.with_session_context(
        crate::PromptCacheKey::default(),
        /*session_id_override*/ None,
        events,
        &store,
        crate::cyber_access_program::ApiKeyCyberAccessPrograms::UnsupportedProvider,
        /*required_cyber_access_programs*/ None,
    )
}

#[test_case::test_case(false; "unverified actor evidence never reaches the managed reviewer")]
#[test_case::test_case(true; "verified actor evidence reaches the managed reviewer without bridge headers")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_guardian_dispatch_waits_for_the_issuing_bridge_receipt(
    accepted: bool,
) -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let bridge = responses::start_mock_server().await;
    let reviewer = responses::start_mock_server().await;
    let actor = bridge_provider(&bridge.uri());
    let thread = ThreadId::new();
    let receipt = super::super::GuardianBridgeReviewBinding::new(
        super::super::GuardianBridgeEndpoint::from_provider(&actor).unwrap(),
        thread,
        ISSUING_RESPONSE,
    )?;
    let client = bound_bridge_client(
        create_oss_provider_with_base_url(&format!("{}/v1", reviewer.uri()), WireApi::Responses),
        crate::client::ExternalGuardianActorBridge::new(
            receipt,
            create_model_provider(actor, /*auth_manager*/ None),
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        ),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let notify = entered.clone();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(held);
    let held_verification =
        wiremock::Mock::given(wiremock::matchers::path("/v1/guardian/review/verify"))
            .respond_with(move |_: &wiremock::Request| {
                notify.notify_one();
                held.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                wiremock::ResponseTemplate::new(if accepted { 204 } else { 400 })
            })
            .expect(1)
            .mount_as_scoped(&bridge)
            .await;
    let manager = responses::mount_sse_once(
        &reviewer,
        responses::sse(vec![
            responses::ev_response_created("review"),
            responses::ev_completed("review"),
        ]),
    )
    .await;
    let metadata = test_responses_metadata_for_client(
        &client,
        Some("review-turn"),
        format!("{}:0", client.state.thread_id),
        Some(thread),
        TestCodexResponsesRequestKind::Turn,
    );
    let prompt = Arc::new(Prompt {
        input: vec![serde_json::from_value(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "PRIVATE_ACTOR_EVIDENCE"}]
        }))?],
        ..Prompt::default()
    });
    let model = test_model_info();
    let telemetry = test_session_telemetry();
    let trace = InferenceTraceContext::disabled();
    let mut session = client.new_session();
    let dispatch = session.stream(
        &prompt,
        &model,
        &telemetry,
        /*effort*/ None,
        codex_protocol::config_types::ReasoningSummary::None,
        /*service_tier*/ None,
        &metadata,
        &trace,
    );
    tokio::pin!(dispatch);
    tokio::select! {
        _ = &mut dispatch => panic!("the managed reviewer dispatch bypassed the receipt gate"),
        arrival = tokio::time::timeout(Duration::from_secs(5), entered.notified()) => { arrival?; }
    }
    assert!(reviewer.received_requests().await.unwrap().is_empty());
    release.send(())?;
    let result = dispatch.await;
    if accepted {
        let mut stream = result?;
        while let Some(event) = stream.next().await {
            if matches!(event?, ResponseEvent::Completed { .. }) {
                break;
            }
        }
        let request = manager.single_request();
        assert_eq!(
            request.message_input_texts("user"),
            ["PRIVATE_ACTOR_EVIDENCE"]
        );
        let requests = reviewer.received_requests().await.unwrap();
        let [request] = requests.as_slice() else {
            panic!("expected exactly one review dispatch")
        };
        assert!(!request.headers.contains_key(PARENT_RESPONSE_HEADER));
        assert!(!request.headers.contains_key(PARENT_THREAD_HEADER));
    } else {
        assert!(result.is_err());
        assert!(client.bridge_review_unavailable());
        assert!(reviewer.received_requests().await.unwrap().is_empty());
    }
    let requests = bridge.received_requests().await.unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected exactly one verification request")
    };
    assert_eq!(request.headers[PARENT_RESPONSE_HEADER], ISSUING_RESPONSE);
    assert_eq!(
        request.headers[PARENT_THREAD_HEADER].to_str()?,
        thread.to_string()
    );
    assert!(request.body.is_empty());
    drop(held_verification);
    if accepted {
        wiremock::Mock::given(wiremock::matchers::path("/v1/guardian/review/verify"))
            .respond_with(wiremock::ResponseTemplate::new(400))
            .expect(1)
            .mount(&bridge)
            .await;
        let deadline =
            codex_guardian_reviewer::ReviewDeadline::from_timeout(Some(Duration::from_secs(5)));
        assert!(matches!(
            client
                .verify_bridge_review_binding(deadline, /*cancellation*/ None)
                .await,
            Err(codex_guardian_reviewer::GuardianReviewSessionOutcome::ReviewerUnavailable { .. })
        ));
        bridge.verify().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_bridge_verification_rejects_changed_parent_evidence() -> anyhow::Result<()> {
    use codex_guardian_reviewer::GuardianReviewSessionOutcome;
    use codex_guardian_reviewer::ReviewDeadline;
    use tokio::sync::Notify;

    core_test_support::skip_if_no_network!(Ok(()));
    let (parent, turn, _events) = crate::session::tests::make_session_and_context_with_rx().await;
    crate::session::tests::attach_review_evidence_listener_for_test(&parent).await;
    let bridge = responses::start_mock_server().await;
    let provider = bridge_provider(&bridge.uri());
    let endpoint = super::super::GuardianBridgeEndpoint::from_provider(&provider).unwrap();
    let binding = super::super::GuardianBridgeReviewBinding::new(
        endpoint,
        parent.thread_id,
        ISSUING_RESPONSE,
    )?;
    let client = bound_bridge_client(provider, binding);
    let entered = Arc::new(Notify::new());
    let notify = entered.clone();
    let (release, held) = std::sync::mpsc::channel();
    let held = Mutex::new(held);
    wiremock::Mock::given(wiremock::matchers::path("/v1/guardian/review/verify"))
        .respond_with(move |_: &wiremock::Request| {
            notify.notify_one();
            held.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            wiremock::ResponseTemplate::new(204)
        })
        .expect(1)
        .mount(&bridge)
        .await;
    let fence = crate::guardian::ReviewEvidenceFence::capture(
        &parent, /*needs_root*/ false, /*bridge_bound*/ true,
    )
    .await
    .expect("capture local evidence fence");
    let deadline = ReviewDeadline::from_timeout(Some(Duration::from_secs(10)));
    let verification = fence.verify(&client, deadline, /*cancellation*/ None);
    tokio::pin!(verification);
    tokio::select! {
        result = &mut verification => panic!("verification must wait for the bridge: {result:?}"),
        arrival = tokio::time::timeout(Duration::from_secs(5), entered.notified()) => { arrival?; }
    }
    let new_evidence: ResponseItem = serde_json::from_value(json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "Require a fresh approval for the operation."}]
    }))?;
    parent
        .record_conversation_items(&turn, turn.model_info(), &[new_evidence])
        .await;
    assert!(
        !fence.is_current(),
        "the parent evidence changed while verification was held"
    );
    release.send(())?;
    assert!(matches!(
        verification.await,
        Err(GuardianReviewSessionOutcome::StaleAuthorization)
    ));
    bridge.verify().await;
    Ok(())
}
