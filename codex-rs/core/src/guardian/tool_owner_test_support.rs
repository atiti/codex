//! A session whose running tool call was issued on a Claude bridge or a static-key provider.

use std::sync::Arc;

use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use core_test_support::responses;

use super::ParentResponse;
use crate::client::GuardianBridgeEndpoint;
use crate::config::Config;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;

const ISSUING_RESPONSE: &str = "resp_0123456789abcdef01234567";
const LATER_RESPONSE: &str = "resp_123456789abcdef012345678";
const STATIC_KEY: &str = "synthetic-static-tool-owner";

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ToolOwnerRoute {
    ClaudeBridge,
    StaticKey,
}

pub(crate) struct ToolOwnerSession {
    pub(crate) route: ToolOwnerRoute,
    pub(crate) server: wiremock::MockServer,
    pub(crate) session: Arc<Session>,
    pub(crate) turn: Arc<TurnContext>,
    pub(crate) events: async_channel::Receiver<Event>,
    /// The step that issued the running tool call.
    pub(crate) issuing_step: Arc<StepContext>,
}

impl ToolOwnerSession {
    pub(crate) async fn start(
        route: ToolOwnerRoute,
        configure: impl FnOnce(&mut Config),
    ) -> anyhow::Result<Self> {
        let server = responses::start_mock_server().await;
        let base_url = format!("{}/v1", server.uri());
        let review_path = match route {
            ToolOwnerRoute::ClaudeBridge => "/v1/guardian/review",
            ToolOwnerRoute::StaticKey => "/v1/responses",
        };
        wiremock::Mock::given(wiremock::matchers::path("/v1/guardian/review/verify"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(review_path))
            .respond_with(responses::sse_response(responses::sse(vec![
                responses::ev_response_created("review"),
                responses::ev_assistant_message("review", r#"{"outcome":"allow"}"#),
                responses::ev_completed("review"),
            ])))
            .mount(&server)
            .await;

        let home = tempfile::tempdir()?;
        let (session, turn, events) =
            crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
                codex_login::CodexAuth::from_api_key("synthetic-session-account"),
                Vec::new(),
                home.path(),
                |config| {
                    config.model_provider.base_url = Some(base_url);
                    config.model_provider.supports_websockets = false;
                    config.model_provider.requires_openai_auth = false;
                    config.model_provider.env_http_headers = None;
                    match route {
                        ToolOwnerRoute::ClaudeBridge => {
                            config.model_provider_id = "agentroute-claude".to_owned();
                            config.model_provider.http_headers =
                                Some([("x-agentroute-guardian-bridge".into(), "1".into())].into());
                        }
                        ToolOwnerRoute::StaticKey => {
                            config.model_provider.experimental_bearer_token =
                                Some(STATIC_KEY.into());
                        }
                    }
                    config.model_providers.insert(
                        config.model_provider_id.clone(),
                        config.model_provider.clone(),
                    );
                    config.approvals_reviewer = codex_config::types::ApprovalsReviewer::AutoReview;
                    config
                        .permissions
                        .approval_policy
                        .set(AskForApproval::OnRequest)
                        .expect("approval policy");
                    configure(config);
                },
            )
            .await;
        crate::guardian::test_host::install(&session, &turn.config);
        // A later response of the same turn must never stand in for the issuing one.
        turn.extension_data.insert(ParentResponse {
            id: LATER_RESPONSE.to_owned(),
            routing_affinity: None,
        });

        let mut issuing_step = StepContext::for_test(Arc::clone(&turn));
        let step = Arc::make_mut(&mut issuing_step);
        step.issuing_response = Some(Arc::new(ParentResponse {
            id: ISSUING_RESPONSE.to_owned(),
            routing_affinity: None,
        }));
        match route {
            ToolOwnerRoute::ClaudeBridge => {
                step.issuing_bridge_endpoint =
                    GuardianBridgeEndpoint::from_provider(step.model_provider.info());
                assert!(step.issuing_bridge_endpoint.is_some());
            }
            ToolOwnerRoute::StaticKey => {
                step.static_guardian_credential =
                    codex_model_provider::StaticGuardianCredential::capture(
                        step.model_provider.as_ref(),
                    );
                assert!(step.static_guardian_credential.is_some());
            }
        }

        Ok(Self {
            route,
            server,
            session,
            turn,
            events,
            issuing_step,
        })
    }

    async fn reviews(&self) -> Vec<wiremock::Request> {
        self.server
            .received_requests()
            .await
            .expect("recorded requests")
            .into_iter()
            .filter(|request| request.method == "POST")
            .collect()
    }

    /// The review ran on the owning call's route with its receipt or credential.
    pub(crate) async fn assert_reviewed_by_owner(&self) {
        let reviews = self.reviews().await;
        assert!(!reviews.is_empty());
        for request in reviews {
            match self.route {
                ToolOwnerRoute::ClaudeBridge => {
                    assert!(request.url.path().starts_with("/v1/guardian/review"));
                    assert_eq!(
                        request.headers["x-agentroute-guardian-parent-response"],
                        ISSUING_RESPONSE
                    );
                }
                ToolOwnerRoute::StaticKey => {
                    assert_eq!(
                        request.headers["authorization"],
                        format!("Bearer {STATIC_KEY}").as_str()
                    );
                }
            }
        }
    }

    pub(crate) async fn assert_nothing_sent_for_review(&self) {
        assert!(self.reviews().await.is_empty());
    }
}
