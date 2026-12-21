use super::*;
use crate::async_scorer::startup::sampler_config;
use codex_core::GuardianAsyncRoute;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::user_input::UserInput;
use pretty_assertions::assert_eq;
use wiremock::Mock;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;

async fn mount_actor(server: &wiremock::MockServer, response_id: &str) {
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"model": "gpt-5.5"})))
        .respond_with(responses::sse_response(responses::sse(vec![
            ev_assistant_message(response_id, "Ready"),
            ev_completed(response_id),
        ])))
        .mount(server)
        .await;
}

async fn mount_classifier(server: &wiremock::MockServer, reviewer: &str, delay: Duration) {
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"model": reviewer})))
        .respond_with(
            responses::sse_response(responses::sse(vec![
                ev_assistant_message("classifier", "low"),
                ev_completed("classifier"),
            ]))
            .set_delay(delay),
        )
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routed_classifier_uses_the_admitted_provider_and_reviewer_after_switch_back() -> Result<()>
{
    skip_if_no_network!(Ok(()));
    const KEY_ENV: &str = "AGENTROUTE_GUARDIAN_AZURE_TEST_KEY";
    if std::env::var_os(KEY_ENV).is_none() {
        // Set process credentials in a fresh test process, outside the
        // multithreaded runtime running the rest of the suite.
        let module = module_path!().split_once("::").unwrap().1;
        let output = tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                &format!("{module}::routed_classifier_uses_the_admitted_provider_and_reviewer_after_switch_back"),
                "--nocapture",
            ])
            .env(KEY_ENV, "azure-test-key")
            .output()
            .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let openai = responses::start_mock_server().await;
    let azure = responses::start_mock_server().await;
    mount_actor(&openai, "openai-actor").await;
    mount_actor(&azure, "azure-actor").await;
    mount_classifier(&openai, "openai-reviewer", Duration::ZERO).await;
    // Keep an old classification in flight while the actor switches back.
    mount_classifier(&azure, "azure-reviewer", Duration::from_secs(10)).await;
    let destination = azure.uri();
    let mut lifecycle = ExtensionRegistryBuilder::new();
    lifecycle.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let test = test_codex()
        .with_auth(CodexAuth::from_api_key("openai-test-key"))
        .with_extensions(Arc::new(lifecycle.build()))
        .with_model_info_override("gpt-5.5", |model| model.auto_review_model_override = None)
        .with_model("gpt-5.5")
        .with_pre_build_hook(|home| {
            let script = home.join("switch_provider.py");
            std::fs::write(&script, r#"import json, sys
prompt = json.load(sys.stdin)["prompt"]
provider = {"Azure": "agentroute-azure", "OpenAI": "openai"}.get(prompt)
if provider:
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "model": "gpt-5.5", "modelProvider": provider}}))
"#).unwrap();
            let hook = json!({"hooks": {"UserPromptSubmit": [{"hooks": [{
                "type": "command",
                "command": format!("python3 '{}'", script.display()),
            }]}]}});
            std::fs::write(home.join("hooks.json"), hook.to_string()).unwrap();
            std::fs::write(
                home.join("config.toml"),
                "[features.guardianv2]\nenabled = true\n[features.guardianv2.review_scope]\ncomputer_use_only = false\n",
            ).unwrap();
        })
        .with_config(move |config| {
            core_test_support::hooks::trust_discovered_hooks(config);
            config.features.enable(Feature::StepModelSwitching).unwrap();
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.guardian_policy_config = Some(TEST_GUARDIAN_POLICY.to_owned());
            config.model_provider.supports_websockets = false;
            config.model_provider.approval_review_model = Some("openai-reviewer".to_owned());
            config.model_providers.insert(config.model_provider_id.clone(), config.model_provider.clone());
            config.model_providers.insert(
                "agentroute-azure".into(),
                ModelProviderInfo {
                    name: "Azure".into(),
                    base_url: Some(format!("{destination}/v1")),
                    env_key: Some(KEY_ENV.to_owned()),
                    approval_review_model: Some("azure-reviewer".into()),
                    ..Default::default()
                },
            );
        })
        .build_with_auto_env(&openai)
        .await?;
    let mut builder = ExtensionRegistryBuilder::new();
    super::super::install(
        &mut builder,
        AuthManager::from_auth_for_testing(CodexAuth::from_api_key("openai-test-key")),
        Arc::downgrade(&test.thread_manager),
    );
    let registry = builder.build();
    let store = test.codex.thread_extension_data();
    let session_store = ExtensionData::new("route-test");
    registry.thread_lifecycle_contributors()[0]
        .on_thread_start(ThreadStartInput {
            config: &test.config,
            session_source: &SessionSource::Exec,
            persistent_thread_state_available: false,
            environments: &[],
            mcp_resource_client: None,
            extension_metrics: None,
            session_store: &session_store,
            thread_store: store,
        })
        .await;

    let mut previous: Option<Arc<GuardianAsyncRoute>> = None;
    for (prompt, server, provider, reviewer, key, expected_requests) in [
        (
            "Keep current route",
            &openai,
            "openai",
            "openai-reviewer",
            "openai-test-key",
            1,
        ),
        (
            "Azure",
            &azure,
            "agentroute-azure",
            "azure-reviewer",
            "azure-test-key",
            1,
        ),
        (
            "OpenAI",
            &openai,
            "openai",
            "openai-reviewer",
            "openai-test-key",
            2,
        ),
    ] {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: prompt.to_owned(),
                text_elements: Vec::new(),
            }]))
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        ThreadIdle::wait(&test.codex).await;
        let route = store
            .get::<GuardianAsyncRoute>()
            .expect("verified admitted route");
        assert_eq!(route.reviewer_provider_id(), provider);
        assert_eq!(route.reviewer_model(), Some(reviewer));
        if let Some(previous) = previous.take() {
            assert!(!previous.binding().is_current());
            assert!(!previous.binding().is_compatible(route.binding()));
        }
        let turn_store = ExtensionData::new(prompt);
        turn_store.insert(test.config.clone());
        registry.tool_lifecycle_contributors()[0]
            .on_tool_start_bound(
                ToolStartInput {
                    sampling_model: "gpt-5.5",
                    serving_assessment: None,
                    guardian_probe: None,
                    permissions: Box::pin(async { Some(Default::default()) }),
                    session_store: &session_store,
                    thread_store: store,
                    turn_store: &turn_store,
                    turn_id: prompt,
                    root_turn_id: None,
                    call_id: prompt,
                    originating_item_id: None,
                    tool_name: &ToolName::plain("read_file"),
                    mcp_tool: None,
                    payload: &ToolPayload::Function {
                        arguments: "{}".into(),
                    },
                    conversation_history: test.codex.conversation_history_snapshot().await,
                    source: ToolCallSource::Direct,
                },
                Some(route.binding()),
            )
            .await;
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            loop {
                let requests = server
                    .received_requests()
                    .await
                    .expect("recorded mock requests");
                let samples = requests
                    .iter()
                    .filter(|request| {
                        serde_json::from_slice::<serde_json::Value>(&request.body)
                            .is_ok_and(|body| body["model"] == reviewer)
                    })
                    .collect::<Vec<_>>();
                if samples.len() == expected_requests {
                    assert_eq!(
                        samples
                            .last()
                            .unwrap()
                            .headers
                            .get("authorization")
                            .unwrap()
                            .to_str()
                            .unwrap(),
                        format!("Bearer {key}")
                    );
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("classifier {reviewer} did not reach {provider}"))?;
        previous = Some(route);
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_classifier_uses_issuing_receipt_and_rejects_a_rotated_profile() -> Result<()> {
    skip_if_no_network!(Ok(()));
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::path;

    const FIRST: &str = "resp_111111111111111111111111";
    const SECOND: &str = "resp_222222222222222222222222";
    const THIRD: &str = "resp_333333333333333333333333";
    const RESPONSE_HEADER: &str = "x-agentroute-guardian-parent-response";
    const THREAD_HEADER: &str = "x-agentroute-guardian-parent-thread";
    let server = responses::start_mock_server().await;
    let first_profile_current = Arc::new(AtomicBool::new(true));
    let count = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |request: &wiremock::Request| {
            assert!(request.headers.get(RESPONSE_HEADER).is_none());
            assert!(request.headers.get(THREAD_HEADER).is_none());
            let response = [FIRST, SECOND, THIRD][count.fetch_add(1, Ordering::SeqCst)];
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created(response),
                ev_assistant_message(response, "Ready"),
                ev_completed(response),
            ]))
        })
        .mount(&server)
        .await;
    let classify = Arc::new(Mutex::new(Vec::new()));
    let profile_rotated_during_sampling = Arc::new(AtomicBool::new(false));
    let rotate = Arc::clone(&profile_rotated_during_sampling);
    let classifier_receipts = Arc::clone(&classify);
    Mock::given(method("POST"))
        .and(path("/v1/guardian/review"))
        .respond_with(move |request: &wiremock::Request| {
            let receipt = request
                .headers
                .get(RESPONSE_HEADER)
                .unwrap()
                .to_str()
                .unwrap();
            let issuer = request
                .headers
                .get(THREAD_HEADER)
                .unwrap()
                .to_str()
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            if receipt == SECOND {
                rotate.store(true, Ordering::SeqCst);
            }
            assert_eq!(body["model"], "claude-guardian");
            classifier_receipts
                .lock()
                .unwrap()
                .push((receipt.to_owned(), issuer.to_owned()));
            responses::sse_response(responses::sse(vec![
                ev_assistant_message("classifier", "low"),
                ev_completed("classifier"),
            ]))
        })
        .mount(&server)
        .await;
    let still_current = Arc::clone(&first_profile_current);
    Mock::given(method("POST"))
        .and(path("/v1/guardian/review/verify"))
        .respond_with(move |request: &wiremock::Request| {
            assert!(request.body.is_empty());
            assert!(request.headers.get(THREAD_HEADER).is_some());
            let receipt = request
                .headers
                .get(RESPONSE_HEADER)
                .unwrap()
                .to_str()
                .unwrap();
            if receipt == THIRD
                || (receipt == FIRST && still_current.load(Ordering::SeqCst))
                || (receipt == SECOND && !profile_rotated_during_sampling.load(Ordering::SeqCst))
            {
                ResponseTemplate::new(204)
            } else {
                ResponseTemplate::new(400)
                    .set_body_json(json!({"error":{"code":"guardian_binding_unavailable"}}))
            }
        })
        .mount(&server)
        .await;

    let mut lifecycle = ExtensionRegistryBuilder::new();
    lifecycle.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let base_url = format!("{}/v1", server.uri());
    let test = test_codex()
        .with_extensions(Arc::new(lifecycle.build()))
        .with_model_info_override("gpt-5.5", |model| model.auto_review_model_override = None)
        .with_pre_build_hook(|home| {
            std::fs::write(
                home.join("config.toml"),
                "[features.guardianv2]\nenabled = true\n[features.guardianv2.review_scope]\ncomputer_use_only = false\n",
            ).unwrap();
        })
        .with_config(move |config| {
            config.model_provider_id = "agentroute-claude".into();
            config.model_provider = ModelProviderInfo {
                name: "Claude bridge".into(),
                base_url: Some(base_url),
                http_headers: Some([("x-agentroute-guardian-bridge".into(), "1".into())].into()),
                approval_review_model: Some("claude-guardian".into()),
                ..Default::default()
            };
            config.model_providers.insert(config.model_provider_id.clone(), config.model_provider.clone());
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.guardian_policy_config = Some(TEST_GUARDIAN_POLICY.to_owned());
        })
        .build_with_auto_env(&server)
        .await?;
    let mut builder = ExtensionRegistryBuilder::new();
    super::super::install(
        &mut builder,
        AuthManager::from_auth_for_testing(CodexAuth::from_api_key("unused")),
        Arc::downgrade(&test.thread_manager),
    );
    let registry = builder.build();
    let store = test.codex.thread_extension_data();
    let session_store = ExtensionData::new("receipts");
    registry.thread_lifecycle_contributors()[0]
        .on_thread_start(ThreadStartInput {
            config: &test.config,
            session_source: &SessionSource::Exec,
            persistent_thread_state_available: false,
            environments: &[],
            mcp_resource_client: None,
            extension_metrics: None,
            session_store: &session_store,
            thread_store: store,
        })
        .await;
    let mut previous: Option<Arc<GuardianAsyncRoute>> = None;
    for (index, receipt) in [FIRST, SECOND, THIRD].into_iter().enumerate() {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: format!("Turn {index}"),
                text_elements: Vec::new(),
            }]))
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        ThreadIdle::wait(&test.codex).await;
        let route = store
            .get::<GuardianAsyncRoute>()
            .expect("issued Claude response");
        assert!(route.bridge().unwrap().reviews_on_bridge());
        if let Some(previous) = previous.take() {
            assert!(!previous.binding().is_compatible(route.binding()));
        }
        let turn_store = ExtensionData::new(receipt);
        turn_store.insert(test.config.clone());
        registry.tool_lifecycle_contributors()[0]
            .on_tool_start_bound(
                ToolStartInput {
                    sampling_model: "gpt-5.5",
                    serving_assessment: None,
                    guardian_probe: None,
                    permissions: Box::pin(async { Some(Default::default()) }),
                    session_store: &session_store,
                    thread_store: store,
                    turn_store: &turn_store,
                    turn_id: receipt,
                    root_turn_id: None,
                    call_id: receipt,
                    originating_item_id: None,
                    tool_name: &ToolName::plain("read_file"),
                    mcp_tool: None,
                    payload: &ToolPayload::Function {
                        arguments: "{}".into(),
                    },
                    conversation_history: test.codex.conversation_history_snapshot().await,
                    source: ToolCallSource::Direct,
                },
                Some(route.binding()),
            )
            .await;
        let backend = turn_store
            .get::<ConversationBackend>()
            .expect("receipt classifier backend");
        if receipt == SECOND {
            // The account changes after inference starts but before the
            // bridge's receipt check permits publication of the low score.
            tokio::time::timeout(ASYNC_TEST_TIMEOUT, route.binding().retired()).await?;
            assert!(
                backend
                    .progress
                    .inspect(Some(receipt))
                    .action_risk
                    .is_none()
            );
            assert_eq!(classify.lock().unwrap().last().unwrap().0, receipt);
            previous = Some(route);
            continue;
        }

        let mut updates = backend.progress.updates.subscribe();
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            while backend.progress.inspect(Some(receipt)).action_risk != Some(0.0) {
                updates.changed().await?;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        assert_eq!(
            classify.lock().unwrap().last().unwrap(),
            &(receipt.to_owned(), store.level_id().to_owned())
        );
        let action = json!({"tool":"read_file","id":receipt});
        let permissions = codex_guardian_context::PermissionContext::default();
        let input = codex_extension_api::ApprovalDecisionInput {
            serving_assessment: None,
            permissions: Some(&permissions),
            approval_id: receipt,
            tool_call_id: Some(receipt),
            action: &action,
            thread_id: ThreadId::from_string(store.level_id())?,
            thread_store: store,
            turn_store: &turn_store,
            category: GuardianScope::Shell,
            approval_policy: codex_protocol::protocol::AskForApproval::OnRequest,
            approvals_reviewer: ApprovalsReviewer::AutoReview,
            require_guardian: true,
            require_fresh_review: false,
            full_access: false,
            metrics: None,
            synchronous_reviewer: &CacheMiss {
                binding: route.binding(),
                thread_store: store,
                turn_store: &turn_store,
            },
        };
        let (decision, freshness) = registry
            .decide_approval_with_freshness(&input)
            .await
            .unwrap();
        assert_eq!(decision, codex_extension_api::ApprovalDecision::Allow);
        assert!(freshness.unwrap()());
        if index == 0 {
            first_profile_current.store(false, Ordering::SeqCst);
            let (decision, freshness) = registry
                .decide_approval_with_freshness(&input)
                .await
                .unwrap();
            assert_eq!(
                decision,
                codex_extension_api::ApprovalDecision::Reviewed(ReviewDecision::denied(
                    "cache miss"
                ))
            );
            assert!(freshness.is_none());
        }
        previous = Some(route);
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_claude_receipt_sends_no_transcript_to_hosted_classifier() -> Result<()> {
    skip_if_no_network!(Ok(()));
    use crate::async_scorer::sampler::LunaSamplerError;
    use crate::async_scorer::sampler::tests::sample_request;
    use codex_core::config::GuardianInferenceProvider;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::path;

    const ISSUER: &str = "resp_111111111111111111111111";
    let actor = responses::start_mock_server().await;
    let reviewer = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(responses::sse_response(responses::sse(vec![
            responses::ev_response_created(ISSUER),
            ev_assistant_message(ISSUER, "Ready"),
            ev_completed(ISSUER),
        ])))
        .mount(&actor)
        .await;
    let (observed, verification_started) = tokio::sync::oneshot::channel();
    let (release, verdict) = std::sync::mpsc::channel();
    let observed = Mutex::new(Some(observed));
    let verdict = Mutex::new(verdict);
    Mock::given(method("POST"))
        .and(path("/v1/guardian/review/verify"))
        .respond_with(move |request: &wiremock::Request| {
            assert_eq!(
                request.headers["x-agentroute-guardian-parent-response"],
                ISSUER
            );
            assert!(request.body.is_empty());
            observed.lock().unwrap().take().unwrap().send(()).unwrap();
            verdict
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            ResponseTemplate::new(400)
                .set_body_json(json!({"error":{"code":"guardian_binding_unavailable"}}))
        })
        .expect(1)
        .mount(&actor)
        .await;

    let mut lifecycle = ExtensionRegistryBuilder::new();
    lifecycle.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let actor_url = format!("{}/v1", actor.uri());
    let reviewer_url = format!("{}/v1", reviewer.uri());
    let test = test_codex()
        .with_auth(CodexAuth::from_api_key("hosted-reviewer-key"))
        .with_extensions(Arc::new(lifecycle.build()))
        .with_config(move |config| {
            config.features.enable(Feature::GuardianV2).unwrap();
            config.model_provider_id = "agentroute-claude".into();
            config.model_provider = ModelProviderInfo {
                name: "Claude bridge".into(),
                base_url: Some(actor_url),
                http_headers: Some([("x-agentroute-guardian-bridge".into(), "1".into())].into()),
                ..Default::default()
            };
            config.model_providers.insert(
                config.model_provider_id.clone(),
                config.model_provider.clone(),
            );
            let mut hosted = ModelProviderInfo::create_openai_provider(Some(reviewer_url));
            hosted.supports_websockets = false;
            hosted.approval_review_model = Some("hosted-sync-reviewer".into());
            config.guardian_model_provider = Some(Arc::new(GuardianInferenceProvider {
                id: "hosted-openai".into(),
                info: hosted,
            }));
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.guardian_policy_config = Some(TEST_GUARDIAN_POLICY.to_owned());
        })
        .build_with_auto_env(&actor)
        .await?;
    test.submit_text_turn("Keep the transcript private.")
        .await?;
    ThreadIdle::wait(&test.codex).await;
    let thread_store = test.codex.thread_extension_data();
    let route = thread_store
        .get::<GuardianAsyncRoute>()
        .expect("issued Claude response");
    assert_eq!(route.reviewer_provider_id(), "hosted-openai");
    assert!(!route.bridge().unwrap().reviews_on_bridge());
    let session_store = ExtensionData::new("hosted-bridge-verification");
    let sampler_config = sampler_config(
        &ThreadStartInput {
            config: &test.config,
            session_source: &SessionSource::Exec,
            persistent_thread_state_available: false,
            environments: &[],
            mcp_resource_client: None,
            extension_metrics: None,
            session_store: &session_store,
            thread_store,
        },
        Some(&route),
    )
    .await?;
    assert_eq!(sampler_config.classifier_model, MODEL);
    let sampler = LunaSampler::with_expected_owner(sampler_config, route.reviewer_owner().cloned());

    let assert_no_transcript = || async {
        // A hosted reviewer can fetch its model catalog and prewarm a
        // websocket independently of a review. The mock never upgrades, so no
        // frame follows a handshake. No transcript may reach it.
        for request in reviewer.received_requests().await.unwrap() {
            assert_eq!(request.method, http::Method::GET);
            let path = request.url.path();
            let websocket_handshake = path == "/v1/responses"
                && request
                    .headers
                    .get("upgrade")
                    .is_some_and(|value| value == "websocket");
            assert!(path.ends_with("/models") || websocket_handshake);
            assert!(request.body.is_empty());
            assert!(!format!("{:?}", request.headers).contains("Keep the transcript private."));
        }
    };
    let blocked = async {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, verification_started).await??;
        assert_no_transcript().await;
        release.send(())?;
        Ok::<(), anyhow::Error>(())
    };
    let (classification, blocked) = tokio::join!(sampler.sample(sample_request("parent")), blocked);
    blocked?;
    assert!(matches!(
        classification,
        Err(LunaSamplerError::IssuerReceiptStale)
    ));
    assert_no_transcript().await;
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
