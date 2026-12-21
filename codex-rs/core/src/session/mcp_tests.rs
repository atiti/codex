use super::*;
use crate::guardian::GuardianReviewContext;
use crate::guardian::tool_owner_test_support::ToolOwnerRoute;
use crate::guardian::tool_owner_test_support::ToolOwnerSession;
use crate::mcp_tool_call::McpToolApprovalMetadata;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::protocol::McpInvocation;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn plugin_install_elicitation_telemetry_metadata_requires_install_tool_suggestion() {
    let event = EventMsg::ElicitationRequest(ElicitationRequestEvent {
        turn_id: Some("turn-1".to_string()),
        server_name: "codex_apps".to_string(),
        environment_id: None,
        id: codex_protocol::mcp::RequestId::String("request-1".to_string()),
        request: codex_protocol::approvals::ElicitationRequest::Form {
            meta: Some(json!({
                "codex_approval_kind": "tool_suggestion",
                "suggest_type": "install",
                "tool_type": "plugin",
                "tool_id": "slack@openai-curated",
                "tool_name": "Slack",
            })),
            message: "Install Slack?".to_string(),
            requested_schema: json!({
                "type": "object",
                "properties": {},
            }),
        },
    });

    assert_eq!(
        plugin_install_elicitation_telemetry_metadata(&event),
        Some(PluginInstallElicitationTelemetryMetadata {
            tool_type: "plugin".to_string(),
            tool_id: "slack@openai-curated".to_string(),
            tool_name: "Slack".to_string(),
        })
    );

    let enable_event = EventMsg::ElicitationRequest(ElicitationRequestEvent {
        turn_id: Some("turn-1".to_string()),
        server_name: "codex_apps".to_string(),
        environment_id: None,
        id: codex_protocol::mcp::RequestId::String("request-2".to_string()),
        request: codex_protocol::approvals::ElicitationRequest::Form {
            meta: Some(json!({
                "codex_approval_kind": "tool_suggestion",
                "suggest_type": "enable",
                "tool_type": "plugin",
                "tool_id": "slack@openai-curated",
                "tool_name": "Slack",
            })),
            message: "Enable Slack?".to_string(),
            requested_schema: json!({
                "type": "object",
                "properties": {},
            }),
        },
    });

    assert_eq!(
        plugin_install_elicitation_telemetry_metadata(&enable_event),
        None
    );
}

#[derive(Clone, Copy, PartialEq)]
enum ElicitationOwner {
    SoleCall,
    NoCall,
    TwoCalls,
    FinishedNamedCall,
}

#[test_case::test_case(ToolOwnerRoute::ClaudeBridge, ElicitationOwner::SoleCall; "claude session with one running call")]
#[test_case::test_case(ToolOwnerRoute::StaticKey, ElicitationOwner::SoleCall; "static key session with one running call")]
#[test_case::test_case(ToolOwnerRoute::ClaudeBridge, ElicitationOwner::NoCall; "claude session with no running call")]
#[test_case::test_case(ToolOwnerRoute::StaticKey, ElicitationOwner::NoCall; "static key session with no running call")]
#[test_case::test_case(ToolOwnerRoute::ClaudeBridge, ElicitationOwner::TwoCalls; "claude session with two running calls")]
#[test_case::test_case(ToolOwnerRoute::StaticKey, ElicitationOwner::TwoCalls; "static key session with two running calls")]
#[test_case::test_case(ToolOwnerRoute::ClaudeBridge, ElicitationOwner::FinishedNamedCall; "claude session naming a finished call")]
#[test_case::test_case(ToolOwnerRoute::StaticKey, ElicitationOwner::FinishedNamedCall; "static key session naming a finished call")]
#[tokio::test]
async fn mcp_elicitation_review_uses_the_owning_calls_account(
    route: ToolOwnerRoute,
    owner: ElicitationOwner,
) -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    const SERVER: &str = "browser-use";
    let fixture = ToolOwnerSession::start(route, |config| {
        config
            .mcp_servers
            .set(
                serde_json::from_value(serde_json::json!({
                    SERVER: { "command": "missing-test-mcp-server" }
                }))
                .expect("MCP server configuration"),
            )
            .expect("MCP server");
    })
    .await?;
    let session = &fixture.session;
    session
        .spawn_task(
            Arc::clone(&fixture.turn),
            Vec::new(),
            crate::session::tests::NeverEndingTask {
                kind: crate::state::TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;
    session.mark_mcp_runtime_dirty(crate::McpRefreshReason::ExplicitInvalidation);
    session.refresh_mcp_if_dirty().await;

    let server_key = McpServerKey::unscoped(SERVER);
    let invocation = McpInvocation {
        server: SERVER.to_string(),
        environment_id: None,
        tool: "open".to_string(),
        arguments: None,
    };
    let running_calls = match owner {
        ElicitationOwner::SoleCall => 1,
        ElicitationOwner::NoCall => 0,
        ElicitationOwner::TwoCalls => 2,
        ElicitationOwner::FinishedNamedCall => 1,
    };
    let running = (0..running_calls)
        .map(|index| {
            session.register_mcp_tool_approval_metadata(
                &format!("call-{index}"),
                &server_key,
                &invocation,
                McpToolApprovalMetadata::default(),
                GuardianReviewContext::from(&fixture.issuing_step),
                /*environment_permissions*/ None,
                ApprovalsReviewer::AutoReview,
            )
        })
        .collect::<Vec<_>>();
    let mut meta = serde_json::Map::from_iter([
        ("codex_approval_kind".to_string(), "mcp_tool_call".into()),
        ("codex_request_type".to_string(), "approval_request".into()),
        ("tool_name".to_string(), "access_browser_origin".into()),
    ]);
    if owner == ElicitationOwner::FinishedNamedCall {
        meta.insert("callId".to_string(), "finished-call".into());
    }
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        session
            .mcp_elicitation_reviewer()
            .review(codex_mcp::ElicitationReviewRequest {
                server_name: SERVER.to_string(),
                server_key,
                request_id: rmcp::model::NumberOrString::Number(7),
                traceparent: None,
                elicitation: codex_rmcp_client::Elicitation::Mcp(
                    rmcp::model::ElicitRequestParams::FormElicitationParams {
                        meta: Some(rmcp::model::RequestMetaObject::from(meta)),
                        message: "Allow origin?".to_string(),
                        requested_schema: rmcp::model::ElicitationSchema::builder()
                            .build()
                            .expect("schema"),
                    },
                ),
            }),
    )
    .await??;
    let accepted = response
        .as_ref()
        .is_some_and(|response| response.action == rmcp::model::ElicitationAction::Accept);
    if owner == ElicitationOwner::SoleCall {
        assert!(accepted, "{response:?}");
        fixture.assert_reviewed_by_owner().await;
    } else {
        assert!(!accepted, "{response:?}");
        fixture.assert_nothing_sent_for_review().await;
    }
    drop(running);
    Ok(())
}
