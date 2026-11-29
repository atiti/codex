use super::*;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ModelRequestContributor;
use codex_extension_api::ModelRequestInput;
use codex_extension_api::ModelResponseInterceptor;
use codex_login::ExternalAuth;
use codex_login::ExternalAuthFuture;
use codex_login::ExternalAuthRefreshContext;
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::RwLock;
use tokio::sync::Barrier;

struct Credentials(RwLock<CodexAuth>);

impl ExternalAuth for Credentials {
    fn resolve(&self) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Ok(self.0.read().expect("read credentials").clone()) })
    }

    fn refresh(&self, _: ExternalAuthRefreshContext) -> ExternalAuthFuture<'_, CodexAuth> {
        self.resolve()
    }
}

#[derive(Debug)]
struct BudgetGate(Mutex<Option<Arc<Barrier>>>);

impl ModelRequestContributor for BudgetGate {
    fn budget_exhausted<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, bool> {
        let gate = self.0.lock().expect("take budget gate").take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait().await;
                gate.wait().await;
            }
            false
        })
    }

    fn request(&self, _: ModelRequestInput<'_>) -> Option<Box<dyn ModelResponseInterceptor>> {
        None
    }
}

#[test]
fn quota_recovery_preserves_provider_state_filters_after_history_rebuild() {
    let client = test_model_client(SessionSource::Cli);
    let provider = create_model_provider(
        ModelProviderInfo::create_openai_provider(/*base_url*/ None),
        /*auth_manager*/ None,
    );
    let old_id = ResponseItemId::from_server("encitem_old_account".to_string());
    let foreign_id = ResponseItemId::from_server("encitem_other_provider".to_string());
    let current_id = ResponseItemId::from_server("encitem_current_account".to_string());
    let mut previous = client.new_session_for_mixed_provider_history(
        Arc::clone(&provider),
        HashSet::from([old_id.clone()]),
    );
    previous.require_portable_compaction();
    let mut rebuilt = client.new_session_for_provider(Arc::clone(&provider));
    rebuilt
        .foreign_provider_state_ids
        .insert(foreign_id.clone());
    rebuilt.preserve_route_on_history_rebuild(&previous);

    let reasoning = |id| ResponseItem::Reasoning {
        id,
        summary: Vec::new(),
        content: None,
        encrypted_content: Some("provider checkpoint".to_string()),
        internal_chat_message_metadata_passthrough: None,
    };
    let mut input = vec![
        reasoning(Some(old_id)),
        reasoning(Some(foreign_id)),
        reasoning(None),
        reasoning(Some(current_id.clone())),
    ];
    rebuilt.sanitize_compaction_recovery_input(&mut input, provider.info());
    assert_eq!(input, vec![reasoning(Some(current_id))]);
    assert!(rebuilt.requires_portable_compaction());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryScenario {
    OwnerChanged,
    OrdinaryOwnerChanged,
    OrdinaryOwnerChangedQuota,
    ChatGptQuota,
    StaticBearerQuota,
    HeaderOnlyQuota,
    SameOwner,
    HistoryRebuild,
}

#[test_case::test_case(RecoveryScenario::OwnerChanged; "recovery rejects changed owner")]
#[test_case::test_case(RecoveryScenario::OrdinaryOwnerChanged; "ordinary request reprepares")]
#[test_case::test_case(RecoveryScenario::OrdinaryOwnerChangedQuota; "quota is attributed to dispatched owner")]
#[test_case::test_case(RecoveryScenario::ChatGptQuota; "quota captures the dispatched ChatGPT account")]
#[test_case::test_case(RecoveryScenario::StaticBearerQuota; "static bearer is independent of ambient owner")]
#[test_case::test_case(RecoveryScenario::HeaderOnlyQuota; "credential header is independent of ambient owner")]
#[test_case::test_case(RecoveryScenario::SameOwner; "successful recovery keeps guard for later requests")]
#[test_case::test_case(RecoveryScenario::HistoryRebuild; "history rebuild retains the admitted owner")]
#[tokio::test]
async fn quota_recovery_owner_is_checked_after_http_budget_check(
    scenario: RecoveryScenario,
) -> anyhow::Result<()> {
    let aborted = scenario == RecoveryScenario::OwnerChanged;
    let static_bearer = scenario == RecoveryScenario::StaticBearerQuota;
    let header_only = scenario == RecoveryScenario::HeaderOnlyQuota;
    let ownerless = static_bearer || header_only;
    let chatgpt = scenario == RecoveryScenario::ChatGptQuota;
    let quota = scenario == RecoveryScenario::OrdinaryOwnerChangedQuota || ownerless || chatgpt;
    let rebuilt = scenario == RecoveryScenario::HistoryRebuild;
    let admitted_success = scenario == RecoveryScenario::SameOwner || rebuilt;
    let same_owner = admitted_success || chatgpt || ownerless;
    let server = MockServer::start().await;
    let response = if quota {
        ResponseTemplate::new(/*status*/ 429).set_body_json(serde_json::json!({
            "error": {"type": "usage_limit_reached", "resets_at": 1800000000}
        }))
    } else {
        ResponseTemplate::new(/*status*/ 200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"recovery\"}}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"recovery\"}}\n\n",
            ))
    };
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(response)
        .expect(u64::from(!aborted))
        .mount(&server)
        .await;
    let home = TempDir::new()?;
    let initial = if chatgpt || ownerless {
        CodexAuth::create_dummy_chatgpt_auth_for_testing()
    } else {
        CodexAuth::from_api_key("quota-test-owner-a")
    };
    let manager =
        AuthManager::from_auth_for_testing_with_home(initial.clone(), home.path().to_path_buf());
    let credentials = Arc::new(Credentials(RwLock::new(initial)));
    if !chatgpt && !ownerless {
        manager.set_external_auth(credentials.clone()).await?;
    }
    let mut provider =
        ModelProviderInfo::create_openai_provider(Some(format!("{}/v1", server.uri())));
    provider.supports_websockets = false;
    provider.request_max_retries = Some(0);
    if static_bearer {
        provider.experimental_bearer_token = Some("static-bearer".into());
    }
    if header_only {
        provider.requires_openai_auth = false;
        provider.http_headers = Some([("api-key".into(), "provider-key".into())].into());
    }
    let mut client = test_model_client(SessionSource::Cli);
    Arc::get_mut(&mut client.state)
        .expect("unique client state")
        .provider = create_model_provider(provider, Some(manager.clone()));
    let gate = Arc::new(Barrier::new(2));
    client.request_contributors = vec![Arc::new(BudgetGate(Mutex::new(Some(gate.clone()))))];
    let admitted_owner = client.auth_owner().expect("initial request owner");
    let metadata = test_responses_metadata_for_client(
        &client,
        /*turn_id*/ None,
        format!("{}:0", client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Turn,
    );
    let mut session = client.new_session();
    if aborted || admitted_success {
        session.bind_quota_recovery_owner(Some(admitted_owner.clone()));
    }
    let prompt = Arc::new(Prompt::default());
    let model = test_model_info();
    let telemetry = test_session_telemetry();
    let trace = InferenceTraceContext::disabled();
    let sampling = crate::client::SamplingOptions {
        reasoning_effort: None,
        reasoning_summary: codex_protocol::config_types::ReasoningSummary::None,
        service_tier: None,
    };
    let expected_token = if chatgpt || ownerless {
        "Access Token"
    } else if same_owner {
        "quota-test-owner-a"
    } else {
        "quota-test-owner-b"
    };
    let result = {
        let opening = session.open_model_response(
            &prompt,
            &model,
            &telemetry,
            sampling.clone(),
            &metadata,
            &trace,
        );
        tokio::pin!(opening);
        tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
            tokio::select! {
                _ = &mut opening => panic!("request opened before the budget barrier"),
                _ = gate.wait() => {}
            }
            if !same_owner {
                *credentials.0.write().expect("replace credentials") =
                    CodexAuth::from_api_key(expected_token);
                manager.reload().await;
                assert!(!admitted_owner.is_current());
            }
            let (result, _) = tokio::join!(&mut opening, gate.wait());
            result
        })
        .await?
    };
    if aborted || quota {
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("expected the request to fail"),
        };
        if aborted {
            assert!(matches!(error.details(), CodexErrorDetails::TurnAborted));
        } else {
            assert!(crate::hook_runtime::quota_recovery::recovery_cause(&error).is_some());
            let dispatched = session.dispatched_request().expect("request was sent");
            assert_eq!(dispatched.model, model.slug);
            assert_eq!(
                dispatched.account_id.as_deref(),
                chatgpt.then_some("account_id")
            );
            if ownerless {
                assert_eq!(dispatched.auth_owner, None);
            } else {
                assert_eq!(dispatched.auth_owner, Some(manager.auth_owner()));
                assert_eq!(dispatched.auth_owner == Some(admitted_owner), chatgpt);
            }
        }
    } else {
        let mut stream = result?.into_raw_stream()?;
        let mut completed = false;
        while let Some(event) = stream.next().await {
            completed |= matches!(event?, ResponseEvent::Completed { .. });
        }
        assert!(completed);
        if rebuilt {
            session.require_portable_compaction();
            let mut replacement =
                client.new_session_for_mixed_provider_history(session.provider(), HashSet::new());
            replacement.preserve_route_on_history_rebuild(&session);
            assert!(replacement.requires_portable_compaction());
            session = replacement;
        }
        if admitted_success {
            *credentials.0.write().expect("replace credentials") =
                CodexAuth::from_api_key("quota-test-owner-b");
            manager.reload().await;
            let Err(error) = session
                .open_model_response(&prompt, &model, &telemetry, sampling, &metadata, &trace)
                .await
            else {
                panic!("a later request must preserve the admitted owner");
            };
            assert!(matches!(error.details(), CodexErrorDetails::TurnAborted));
            assert!(session.dispatched_request().is_none());
        }
    }
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), usize::from(!aborted));
    if let Some(request) = requests.first() {
        if header_only {
            assert!(!request.headers.contains_key("authorization"));
            assert_eq!(request.headers["api-key"].to_str()?, "provider-key");
        } else {
            assert_eq!(
                request.headers["authorization"].to_str()?,
                format!(
                    "Bearer {}",
                    if static_bearer {
                        "static-bearer"
                    } else {
                        expected_token
                    }
                ),
            );
        }
        assert_eq!(
            request
                .headers
                .get("chatgpt-account-id")
                .map(|header| header.to_str())
                .transpose()?,
            chatgpt.then_some("account_id"),
        );
    }
    assert_eq!(
        manager.auth_cached().expect("preserved auth").get_token()?,
        if admitted_success {
            "quota-test-owner-b"
        } else {
            expected_token
        },
    );
    Ok(())
}
