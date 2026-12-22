#![cfg(test)]
//! Only fresh GV2 reviews start a shadow, and tool execution never waits for its verdict.

use super::super::mcp_tool::wait_for_mcp_tool_call_completed;
use super::*;
use app_test_support::create_final_assistant_message_sse_response as assistant_response;
use codex_app_server_protocol::GuardianApprovalReviewStatus;
use codex_app_server_protocol::ItemGuardianApprovalReviewCompletedNotification;
use codex_app_server_protocol::ThreadHistoryMode;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use test_case::test_case;

#[test_case("node_repl", "js", "auto", None, None, 0; "immediate approval")]
#[test_case(TEST_SERVER_NAME, TEST_TOOL_NAME, "prompt", None, None, 2; "ordinary sync reviews")]
#[test_case(TEST_SERVER_NAME, TEST_TOOL_NAME, "prompt", Some(true), None, 2; "sensitive elicitation requires fresh review")]
#[test_case(TEST_SERVER_NAME, TEST_TOOL_NAME, "prompt", Some(true), Some(true), 2; "enforced budget leaves fresh reviews to GV2")]
#[test_case(TEST_SERVER_NAME, TEST_TOOL_NAME, "prompt", Some(true), Some(false), 2; "unenforced budget leaves fresh reviews to GV2")]
#[tokio::test]
async fn only_fresh_reviews_start_a_nonblocking_shadow(
    name: &'static str,
    tool: &'static str,
    approval_mode: &str,
    sensitive_action: Option<bool>,
    enforce_budget: Option<bool>,
    expected_reviews: usize,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let expect_shadow = sensitive_action == Some(true) && enforce_budget.is_none();
    let (stop_holds, stop_gates): (Vec<_>, Vec<_>) =
        (0..4).map(|_| tokio::sync::oneshot::channel()).unzip();
    let (release, gate) = tokio::sync::oneshot::channel();
    let (release_fork, fork_gate) = tokio::sync::oneshot::channel();
    let (hold, second_gate) = tokio::sync::oneshot::channel();
    let denial = assistant_response(r#"{"outcome":"deny","rationale":"shadow only"}"#)?;
    let replies = stop_gates
        .into_iter()
        .chain([gate, fork_gate, second_gate])
        .map(|gate| {
            vec![StreamingSseChunk {
                gate: Some(gate),
                body: denial.clone(),
            }]
        });
    let (stream, _completions) = start_streaming_sse_server(replies.collect()).await;
    let redirect = format!("{}/v1/responses", stream.uri());
    const STOP_INTAKE: &str = "Trigger a routing failure.";
    const STOP_AFTER_APPROVAL: &str = "stop-after-approval";
    let next_call = Arc::new(Mutex::new(None::<&str>));
    let pending_call = Arc::clone(&next_call);
    let live_reviews = AtomicUsize::new(0);
    let requests = responses::mount_response_handler(&server, move |request| {
        let body = request.body_json();
        let properties = &body["text"]["format"]["schema"]["properties"];
        let text = if properties.get("routes").is_some() {
            let input = super::v3_sync::routing_input(&body);
            if input["sources"].to_string().contains(STOP_INTAKE) {
                return wiremock::ResponseTemplate::new(/*s*/ 400);
            } else {
                super::v3_sync::channel_reply(&input, "task", Some("User task"))
            }
        } else if properties.get("outcome").is_some() {
            // Allow the first MCP preflight, then hold its sensitive elicitation and shadow.
            if body["tools"].to_string().contains("guardian_board")
                || (expect_shadow && live_reviews.fetch_add(/*val*/ 1, Ordering::Relaxed) == 1)
            {
                return wiremock::ResponseTemplate::new(/*s*/ 307)
                    .insert_header("location", redirect.as_str());
            }
            r#"{"outcome":"allow","rationale":"live approval"}"#.to_string()
        } else if let Some(id) = pending_call.lock().unwrap().take() {
            return responses::sse_response(responses::sse(vec![
                responses::ev_response_created(id),
                responses::ev_function_call_with_namespace(
                    id,
                    &format!("mcp__{name}"),
                    tool,
                    &json!({"message": id}).to_string(),
                ),
                responses::ev_completed(id),
            ]));
        } else if request
            .inputs_of_type("function_call_output")
            .last()
            .is_some_and(|item| item["call_id"] == STOP_AFTER_APPROVAL)
        {
            // Keep the parent turn active after the approved tool returns.
            return wiremock::ResponseTemplate::new(/*s*/ 307)
                .insert_header("location", redirect.as_str());
        } else {
            "Done.".to_string()
        };
        responses::sse_response(assistant_response(&text).expect("mock response"))
    })
    .await;
    let (mcp_url, mcp) =
        start_mcp_server_with_tools(&["js", TEST_TOOL_NAME], sensitive_action).await?;
    let home = TempDir::new()?;
    let mut config = MockResponsesConfig::new(&server.uri());
    if let Some(enforce_limit) = enforce_budget {
        config = config.with_extra_config(&format!(
            "[features.rollout_budget]\nenabled = true\nenforce_limit = {enforce_limit}\nlimit_budget = 100000.0\nreminder_at_remaining_tokens = []"
        ));
    }
    config
        .with_provider_config("supports_websockets = false")
        .with_approval_policy("on-request")
        .with_root_config("approvals_reviewer = \"auto_review\"")
        .with_extra_config(&format!(
            "[mcp_servers.{name}]\nurl = \"{mcp_url}/mcp\"\ndefault_tools_approval_mode = \"{approval_mode}\""
        ))
        .enable_feature(Feature::GuardianApproval)
        .enable_feature(Feature::GuardianV2)
        .enable_feature(Feature::GuardianRecordedItems)
        .disable_feature(Feature::GuardianDenialReconsideration)
        .disable_feature(Feature::EnableRequestCompression)
        .write(home.path())?;
    let config = load_default_config_for_test(&home).await;
    let mut model = codex_core::test_support::construct_model_info_offline(MODEL, &config);
    model.node_repl_auto_review_required = true;
    write_models_cache_with_models(home.path(), vec![model]).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_json_logging("warn,codex_guardian_v3::host=debug,codex_core::guardian=debug")
        .build_initialized_with_timeout(TIMEOUT)
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            history_mode: Some(ThreadHistoryMode::Paginated),
            config: Some([("features.guardianv3.shadow_enabled".into(), json!(true))].into()),
            ..Default::default()
        })
        .await?
        .thread;

    // Ensure the action exercises an enrolled reviewer even when startup is slow.
    app.wait_for_json_log_event("guardian_v3.shadow_intake_started", TIMEOUT)
        .await?;
    let turn = |text: &str| TurnStartParams {
        thread_id: thread.id.clone(),
        input: vec![UserInput::Text {
            text: text.into(),
            text_elements: vec![],
        }],
        ..Default::default()
    };
    if expect_shadow {
        for (call, count, status) in [
            ("interrupt", 2, GuardianApprovalReviewStatus::Aborted),
            (
                STOP_AFTER_APPROVAL,
                4,
                GuardianApprovalReviewStatus::Approved,
            ),
        ] {
            *next_call.lock().unwrap() = Some(call);
            let id = app.send_turn_start_request(turn(USER_CONTEXT)).await?;
            let started: TurnStartResponse = timeout(TIMEOUT, app.read_response(id)).await??;
            // Hold the shadow alongside GV2 on the first turn and the parent on the second.
            timeout(TIMEOUT, stream.wait_for_request_count(count)).await?;
            app.interrupt_turn_and_wait_for_aborted(thread.id.clone(), started.turn.id, TIMEOUT)
                .await?;
            let method = "item/autoApprovalReview/completed";
            let preflight: ItemGuardianApprovalReviewCompletedNotification =
                timeout(TIMEOUT, app.read_notification(method)).await??;
            assert_eq!(
                preflight.review.status,
                GuardianApprovalReviewStatus::Approved
            );
            let review: ItemGuardianApprovalReviewCompletedNotification =
                timeout(TIMEOUT, app.read_notification(method)).await??;
            assert_eq!(review.review.status, status);
            app.wait_for_matching_json_log_event(
                "interrupted shadow cancelled",
                |event| {
                    event["fields"]["message"] == "Guardian shadow review cancelled"
                        && event["fields"]["review_id"] == review.review_id.as_str()
                },
                TIMEOUT,
            )
            .await?;
            app.clear_message_buffer();
        }
        drop(stop_holds);
    }
    let prior_requests = requests.requests().len();
    // The next review can start a shadow, and normal completion leaves it running.
    let check = async |app: &mut TestAppServer, id: &'static str, prompt: &str| {
        *next_call.lock().unwrap() = Some(id);
        let completed = timeout(
            TIMEOUT,
            app.start_turn_and_wait_for_completion(turn(prompt)),
        )
        .await??;
        assert_eq!(completed.turn.status, TurnStatus::Completed);
        let call = wait_for_mcp_tool_call_completed(app, id).await?;
        assert!(matches!(
            call.item.payload,
            ThreadItemPayload::McpToolCall {
                status: McpToolCallStatus::Completed,
                ..
            }
        ));
        // Include late completions from earlier turns so a shadow denial cannot go unnoticed.
        let mut review_ids = Vec::new();
        for method in app.pending_notification_methods() {
            if method == "item/autoApprovalReview/completed" {
                let review: ItemGuardianApprovalReviewCompletedNotification =
                    app.read_notification(&method).await?;
                assert_eq!(review.thread_id, thread.id);
                assert_eq!(review.review.status, GuardianApprovalReviewStatus::Approved);
                review_ids.push(review.review_id);
            }
        }
        assert_eq!(review_ids.len(), expected_reviews);
        anyhow::Ok(review_ids)
    };
    let first_approvals = check(&mut app, "check", USER_CONTEXT).await?;
    assert_eq!(
        app.pending_notification_methods()
            .iter()
            .filter(|method| *method == "item/autoApprovalReview/started")
            .count(),
        expected_reviews
    );
    if !expect_shadow {
        app.shutdown_gracefully().await?;
        assert!(stream.requests().await.is_empty());
        stream.shutdown().await;
        mcp.abort();
        return Ok(());
    }
    timeout(TIMEOUT, stream.wait_for_request_count(/*count*/ 5)).await?;
    let calls = requests.requests();
    let verdicts = calls[prior_requests..]
        .iter()
        .filter(|r| {
            r.body_json()["text"]["format"]["schema"]["properties"]
                .get("outcome")
                .is_some()
        })
        .count();
    assert_eq!(verdicts, expected_reviews + 1);

    let latest_shadow = || {
        requests
            .requests()
            .into_iter()
            .rev()
            .map(|request| request.body_json())
            .find(|body| body["tools"].to_string().contains("guardian_board"))
            .expect("shadow reviewer request")
    };
    let shadow = latest_shadow();
    let metadata = &shadow["client_metadata"];
    let turn_metadata: Value = serde_json::from_str(
        metadata["x-codex-turn-metadata"]
            .as_str()
            .expect("turn metadata"),
    )?;
    assert!(turn_metadata.get("guardian_recorded_items").is_none());
    let shadow_id = metadata["thread_id"].as_str().expect("shadow thread ID");
    // Both the live action and its temporary shadow can finish before the held verdict.
    let overlapping = check(&mut app, "overlap", "Check while the reviewer is busy.").await?;
    timeout(TIMEOUT, stream.wait_for_request_count(/*count*/ 6)).await?;
    let fork = latest_shadow();
    let fork_id = fork["client_metadata"]["thread_id"]
        .as_str()
        .expect("fork ID");
    assert_ne!(fork_id, shadow_id);
    // Finish the fork while the original shadow is still held open.
    for (gate, approvals) in [(release_fork, overlapping), (release, first_approvals)] {
        gate.send(()).expect("shadow is still running");
        let verdict = app
            .wait_for_matching_json_log_event(
                "completed shadow verdict",
                |event| {
                    event["fields"]["message"] == "Guardian shadow verdict"
                        && approvals
                            .iter()
                            .any(|id| event["fields"]["review_id"] == id.as_str())
                },
                TIMEOUT,
            )
            .await?;
        assert_eq!(verdict["fields"]["outcome"], "Deny");
    }

    // Fail intake only after the next shadow has started.
    let in_flight = check(&mut app, "in-flight", "Check before intake stops.").await?;
    timeout(TIMEOUT, stream.wait_for_request_count(/*count*/ 7)).await?;
    assert_eq!(latest_shadow()["client_metadata"]["thread_id"], shadow_id);
    app.start_turn_and_wait_for_completion(turn(STOP_INTAKE))
        .await?;
    app.wait_for_stderr_line("Guardian housekeeping stopped", TIMEOUT)
        .await?;
    // Cancellation must finish while the response is still held open.
    app.wait_for_matching_json_log_event(
        "in-flight shadow cancelled",
        |event| {
            event["fields"]["message"] == "Guardian shadow review cancelled"
                && in_flight
                    .iter()
                    .any(|id| event["fields"]["review_id"] == id.as_str())
        },
        TIMEOUT,
    )
    .await?;
    drop(hold);
    check(&mut app, "next", "Check again.").await?;
    app.shutdown_gracefully().await?;
    assert_eq!(stream.requests().await.len(), 7);
    assert!(
        codex_core::find_thread_path_by_id_str(home.path(), shadow_id, /*state_db_ctx*/ None)
            .await?
            .is_none()
    );
    stream.shutdown().await;
    mcp.abort();
    Ok(())
}

#[test_case(false; "current receipt")]
#[test_case(true; "retired receipt")]
#[tokio::test]
async fn shadow_rechecks_the_bridge_receipt_after_the_live_verdict(
    retire_receipt: bool,
) -> Result<()> {
    use axum::http::HeaderMap;
    use axum::http::StatusCode;
    use std::sync::atomic::AtomicBool;

    skip_if_no_network!(Ok(()));
    const RESPONSE_ID: &str = "resp_0123456789abcdef01234567";
    const CALL_ID: &str = "shadow-receipt-call";
    #[derive(Default)]
    struct Bridge {
        start_call: AtomicBool,
        shadow_entered: Notify,
        release_shadow: Notify,
        live_finished: AtomicBool,
        shadow_verifications: AtomicUsize,
    }

    let bridge = Arc::new(Bridge::default());
    let router = Router::new()
        .route(
            "/v1/responses",
            post(
                |State(bridge): State<Arc<Bridge>>, Json(body): Json<Value>| async move {
                    let properties = &body["text"]["format"]["schema"]["properties"];
                    let events = if properties.get("routes").is_some() {
                        let input = super::v3_sync::routing_input(&body);
                        let reply =
                            super::v3_sync::channel_reply(&input, "task", Some("User task"));
                        assistant_response(&reply).unwrap()
                    } else if bridge.start_call.swap(false, Ordering::SeqCst) {
                        responses::sse(vec![
                            responses::ev_response_created(RESPONSE_ID),
                            responses::ev_function_call_with_namespace(
                                CALL_ID,
                                &format!("mcp__{TEST_SERVER_NAME}"),
                                TEST_TOOL_NAME,
                                r#"{"message":"review this"}"#,
                            ),
                            responses::ev_completed(RESPONSE_ID),
                        ])
                    } else {
                        assistant_response("Done.").unwrap()
                    };
                    ([(header::CONTENT_TYPE, "text/event-stream")], events)
                },
            ),
        )
        .route(
            "/v1/guardian/review",
            post(
                |State(bridge): State<Arc<Bridge>>, Json(body): Json<Value>| async move {
                    let verdict = if body["tools"].to_string().contains("guardian_board") {
                        bridge.shadow_entered.notify_one();
                        bridge.release_shadow.notified().await;
                        r#"{"outcome":"deny","rationale":"shadow only"}"#
                    } else {
                        r#"{"outcome":"allow","rationale":"live approval"}"#
                    };
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        assistant_response(verdict).unwrap(),
                    )
                },
            ),
        )
        .route(
            "/v1/guardian/review/verify",
            post(
                move |State(bridge): State<Arc<Bridge>>, headers: HeaderMap| async move {
                    if headers
                        .get("x-agentroute-guardian-parent-response")
                        .and_then(|value| value.to_str().ok())
                        != Some(RESPONSE_ID)
                    {
                        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
                    }
                    // Live verification must finish before the test lets the shadow return a verdict.
                    if bridge.live_finished.load(Ordering::SeqCst) {
                        bridge.shadow_verifications.fetch_add(1, Ordering::SeqCst);
                        if retire_receipt {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"error":{"code":"guardian_binding_unavailable"}})),
                            )
                                .into_response();
                        }
                    }
                    StatusCode::NO_CONTENT.into_response()
                },
            ),
        )
        .with_state(Arc::clone(&bridge));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let (mcp_url, mcp) = start_mcp_server(Some(true)).await?;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&url)
        .with_provider_config("supports_websockets = false\nhttp_headers = { \"x-agentroute-guardian-bridge\" = \"1\" }")
        .with_approval_policy("on-request")
        .with_root_config("approvals_reviewer = \"auto_review\"")
        .with_extra_config(&format!("[mcp_servers.{TEST_SERVER_NAME}]\nurl = \"{mcp_url}/mcp\"\ndefault_tools_approval_mode = \"prompt\""))
        .enable_feature(Feature::GuardianApproval)
        .enable_feature(Feature::GuardianV2)
        .enable_feature(Feature::GuardianRecordedItems)
        .disable_feature(Feature::GuardianDenialReconsideration)
        .disable_feature(Feature::EnableRequestCompression)
        .write(home.path())?;
    let config = load_default_config_for_test(&home).await;
    let mut model = codex_core::test_support::construct_model_info_offline(MODEL, &config);
    model.node_repl_auto_review_required = true;
    write_models_cache_with_models(home.path(), vec![model]).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_json_logging("warn,codex_guardian_v3::host=debug,codex_core::guardian=debug")
        .build_initialized_with_timeout(TIMEOUT)
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            history_mode: Some(ThreadHistoryMode::Paginated),
            config: Some([("features.guardianv3.shadow_enabled".into(), json!(true))].into()),
            ..Default::default()
        })
        .await?
        .thread;
    app.wait_for_json_log_event("guardian_v3.shadow_intake_started", TIMEOUT)
        .await?;
    bridge.start_call.store(true, Ordering::SeqCst);
    let completed = timeout(
        TIMEOUT,
        app.start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread.id,
            input: vec![UserInput::Text {
                text: USER_CONTEXT.into(),
                text_elements: vec![],
            }],
            ..Default::default()
        }),
    )
    .await??;
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    let call = wait_for_mcp_tool_call_completed(&mut app, CALL_ID).await?;
    assert!(matches!(
        call.item.payload,
        ThreadItemPayload::McpToolCall {
            status: McpToolCallStatus::Completed,
            ..
        }
    ));
    timeout(TIMEOUT, bridge.shadow_entered.notified()).await?;
    bridge.live_finished.store(true, Ordering::SeqCst);
    bridge.release_shadow.notify_one();
    let event = app
        .wait_for_matching_json_log_event(
            "shadow comparison result",
            |event| {
                matches!(
                    event["fields"]["message"].as_str(),
                    Some("Guardian shadow verdict" | "Guardian shadow failure")
                )
            },
            TIMEOUT,
        )
        .await?;
    assert_eq!(bridge.shadow_verifications.load(Ordering::SeqCst), 1);
    if retire_receipt {
        assert_eq!(event["fields"]["message"], "Guardian shadow failure");
    } else {
        assert_eq!(event["fields"]["outcome"], "Deny");
    }
    app.shutdown_gracefully().await?;
    server.abort();
    mcp.abort();
    Ok(())
}
