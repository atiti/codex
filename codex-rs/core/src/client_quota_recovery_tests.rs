use super::*;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ModelRequestContributor;
use codex_extension_api::ModelRequestInput;
use codex_extension_api::ModelResponseInterceptor;
use codex_login::ExternalAuth;
use codex_login::ExternalAuthFuture;
use codex_login::ExternalAuthRefreshContext;
use pretty_assertions::assert_eq;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryScenario {
    OwnerChanged,
    OrdinaryOwnerChanged,
    SameOwner,
}

#[test_case::test_case(RecoveryScenario::OwnerChanged; "recovery rejects changed owner")]
#[test_case::test_case(RecoveryScenario::OrdinaryOwnerChanged; "ordinary request reprepares")]
#[test_case::test_case(RecoveryScenario::SameOwner; "successful recovery consumes guard")]
#[tokio::test]
async fn quota_recovery_owner_is_checked_after_http_budget_check(
    scenario: RecoveryScenario,
) -> anyhow::Result<()> {
    let aborted = scenario == RecoveryScenario::OwnerChanged;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"recovery\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"recovery\"}}\n\n",
                )),
        )
        .expect(u64::from(!aborted))
        .mount(&server)
        .await;
    let home = TempDir::new()?;
    let initial = CodexAuth::from_api_key("quota-test-owner-a");
    let manager =
        AuthManager::from_auth_for_testing_with_home(initial.clone(), home.path().to_path_buf());
    let credentials = Arc::new(Credentials(RwLock::new(initial)));
    manager.set_external_auth(credentials.clone()).await?;
    let mut provider =
        ModelProviderInfo::create_openai_provider(Some(format!("{}/v1", server.uri())));
    provider.supports_websockets = false;
    provider.request_max_retries = Some(0);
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
    if scenario != RecoveryScenario::OrdinaryOwnerChanged {
        session.bind_quota_recovery_owner(Some(admitted_owner.clone()));
    }
    let prompt = Arc::new(Prompt::default());
    let model = test_model_info();
    let telemetry = test_session_telemetry();
    let trace = InferenceTraceContext::disabled();
    let expected_token = if scenario == RecoveryScenario::SameOwner {
        "quota-test-owner-a"
    } else {
        "quota-test-owner-b"
    };
    let result = {
        let opening = session.open_model_response(
            &prompt,
            &model,
            &telemetry,
            crate::client::SamplingOptions {
                reasoning_effort: None,
                reasoning_summary: codex_protocol::config_types::ReasoningSummary::None,
                service_tier: None,
            },
            &metadata,
            &trace,
        );
        tokio::pin!(opening);
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut opening => panic!("request opened before the budget barrier"),
                _ = gate.wait() => {}
            }
            if scenario != RecoveryScenario::SameOwner {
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
    if aborted {
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("quota recovery must not use the replacement account"),
        };
        assert!(matches!(error.details(), CodexErrorDetails::TurnAborted));
    } else {
        let mut stream = result?.into_raw_stream()?;
        let mut completed = false;
        while let Some(event) = stream.next().await {
            completed |= matches!(event?, ResponseEvent::Completed { .. });
        }
        assert!(completed);
        assert!(session.quota_recovery_owner.is_none());
    }
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), usize::from(!aborted));
    if let Some(request) = requests.first() {
        assert_eq!(
            request.headers["authorization"].to_str()?,
            format!("Bearer {expected_token}"),
        );
    }
    assert_eq!(
        manager.auth_cached().expect("preserved auth").get_token()?,
        expected_token,
    );
    Ok(())
}
