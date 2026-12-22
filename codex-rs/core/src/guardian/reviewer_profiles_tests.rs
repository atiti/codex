use super::*;
use codex_config::types::AuthCredentialsStoreMode;
use codex_login::AuthDotJson;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use core_test_support::responses::sse_response;
use pretty_assertions::assert_eq;
use wiremock::ResponseTemplate;

use crate::guardian::reviewer_profiles::GuardianReviewerProfile;
use crate::guardian::reviewer_profiles::GuardianReviewerProfiles;
use crate::guardian::reviewer_profiles::ReviewerProfiles;

const APPROVAL: &str = r#"{"risk_level":"low","user_authorization":"high","outcome":"allow","rationale":"Reviewed the documentation push."}"#;

async fn routed_guardian(
    base_url: &str,
    parent_home: &TempDir,
    fallback_home: &TempDir,
) -> anyhow::Result<(Arc<Session>, Arc<TurnContext>, Arc<AuthManager>)> {
    let (session, turn, _) =
        crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
            CodexAuth::from_api_key("actor-key"),
            Vec::new(),
            parent_home.path(),
            |config| {
                config.model_provider.base_url = Some(format!("{base_url}/v1"));
                config.cli_auth_credentials_store_mode = AuthCredentialsStoreMode::File;
                config
                    .features
                    .disable(Feature::RuntimeAgentInstances)
                    .unwrap();
            },
        )
        .await;
    let active = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        parent_home.path().join("routed"),
    );
    let mut provider =
        ModelProviderInfo::create_openai_provider(Some(format!("{base_url}/backend-api/codex")));
    provider.supports_websockets = false;
    turn.set_model_provider(
        "routed-openai".to_owned(),
        create_model_provider(provider, Some(Arc::clone(&active))),
    );

    let fallback: AuthDotJson = serde_json::from_value(serde_json::json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "id_token": "eyJhbGciOiJub25lIn0.eyJlbWFpbCI6InJldmlld2VyQGV4YW1wbGUudGVzdCJ9.signature",
            "access_token": "fallback-token",
            "refresh_token": "fallback-refresh",
            "account_id": "fallback-workspace"
        },
        "last_refresh": chrono::Utc::now()
    }))?;
    codex_login::save_auth(
        fallback_home.path(),
        &fallback,
        AuthCredentialsStoreMode::File,
        Default::default(),
    )?;
    turn.extension_data.insert(GuardianReviewerProfiles {
        current_name: Some("primary".to_owned()),
        fallbacks: vec![GuardianReviewerProfile {
            name: "fallback".to_owned(),
            codex_home: fallback_home.path().to_path_buf(),
        }],
    });
    crate::guardian::test_host::install(&session, &turn.config);
    seed_guardian_parent_history(&session, &turn).await;
    Ok((session, turn, active))
}

fn quota_reached() -> ResponseTemplate {
    ResponseTemplate::new(429).set_body_json(serde_json::json!({
        "error": {
            "type": "usage_limit_reached",
            "message": "Test quota reached",
            "plan_type": "pro"
        }
    }))
}

#[tokio::test]
async fn guardian_retries_quota_with_fallback_auth_and_fresh_response() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let requests = mount_response_sequence(
        &server,
        vec![
            quota_reached(),
            sse_response(sse(vec![
                ev_response_created("fallback-response"),
                ev_assistant_message("fallback-review", APPROVAL),
                ev_completed("fallback-response"),
            ])),
        ],
    )
    .await;
    let parent_home = tempfile::tempdir()?;
    let fallback_home = tempfile::tempdir()?;
    let (session, turn, _) = routed_guardian(&server.uri(), &parent_home, &fallback_home).await?;
    turn.extension_data.insert(crate::guardian::ParentResponse {
        id: "original-parent-response".to_owned(),
        routing_affinity: None,
    });

    let decision = review_approval_request(
        &session,
        &turn,
        "review-quota-fallback".to_owned(),
        guardian_exec_command_request("quota-fallback"),
        ApprovalRequestReasons::default(),
    )
    .await;

    assert_eq!(decision, ReviewDecision::Approved);
    let requests = requests.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests
            .iter()
            .map(|request| (
                request.path(),
                request.header("authorization"),
                request.header("chatgpt-account-id"),
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "/backend-api/codex/responses".to_owned(),
                Some("Bearer Access Token".to_owned()),
                Some("account_id".to_owned()),
            ),
            (
                "/backend-api/codex/responses".to_owned(),
                Some("Bearer fallback-token".to_owned()),
                Some("fallback-workspace".to_owned()),
            )
        ]
    );
    let primary = requests[0].body_json();
    let fallback = requests[1].body_json();
    assert_eq!(
        primary["client_metadata"]["parent_response_id"],
        "original-parent-response"
    );
    assert!(fallback["client_metadata"]["parent_response_id"].is_null());
    assert!(fallback["previous_response_id"].is_null());
    Ok(())
}

#[tokio::test]
async fn guardian_without_fallback_profiles_uses_the_routed_provider_auth() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let requests = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("routed-response"),
            ev_assistant_message("routed-review", APPROVAL),
            ev_completed("routed-response"),
        ]),
    )
    .await;
    let parent_home = tempfile::tempdir()?;
    let fallback_home = tempfile::tempdir()?;
    let (session, turn, _) = routed_guardian(&server.uri(), &parent_home, &fallback_home).await?;
    turn.extension_data.remove::<GuardianReviewerProfiles>();

    let decision = review_approval_request(
        &session,
        &turn,
        "review-routed-provider".to_owned(),
        guardian_exec_command_request("routed-provider"),
        ApprovalRequestReasons::default(),
    )
    .await;

    assert_eq!(decision, ReviewDecision::Approved);
    let request = requests.single_request();
    assert_eq!(
        (request.path(), request.header("authorization")),
        (
            "/backend-api/codex/responses".to_owned(),
            Some("Bearer Access Token".to_owned()),
        )
    );
    Ok(())
}

#[tokio::test]
async fn guardian_does_not_retry_quota_with_an_opaque_parent_checkpoint() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let requests = mount_response_sequence(&server, vec![quota_reached()]).await;
    let parent_home = tempfile::tempdir()?;
    let fallback_home = tempfile::tempdir()?;
    let (session, turn, _) = routed_guardian(&server.uri(), &parent_home, &fallback_home).await?;
    let mut history = session.clone_history().await.annotated_items().to_vec();
    history.push(codex_history::ResponseItemEnvelope::new(
        ResponseItem::ContextCompaction {
            id: Some(codex_protocol::ResponseItemId::from_server(
                "cmp_actor".to_owned(),
            )),
            encrypted_content: Some("opaque actor checkpoint".to_owned()),
            internal_chat_message_metadata_passthrough: None,
        },
    ));
    let (window_number, window_ids) = session.advance_auto_compact_window().await;
    session
        .replace_compacted_history(
            history,
            turn.to_turn_context_item(),
            crate::context::world_state::WorldStateSnapshot::default(),
            /*rejected_audio_file_ids*/ Default::default(),
            crate::compact::CompactedHistoryMetadata {
                checkpoint_account: None,
                input_goal_ids: Default::default(),
                message: String::new(),
                window_number,
                window_ids,
                compaction_response_id: None,
                compaction_model_hash: Some("test-checkpoint".to_owned()),
                reviewer_compaction_hash: Some("test-checkpoint".to_owned()),
                model_provider_id: turn.model_provider_id(),
            },
        )
        .await;

    let decision = review_approval_request(
        &session,
        &turn,
        "review-private-checkpoint".to_owned(),
        guardian_exec_command_request("private-checkpoint"),
        ApprovalRequestReasons::default(),
    )
    .await;

    assert!(matches!(decision, ReviewDecision::Denied { .. }));
    assert_eq!(requests.requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn encrypted_mcp_evidence_keeps_review_on_its_issuing_account() -> anyhow::Result<()> {
    let parent_home = tempfile::tempdir()?;
    let fallback_home = tempfile::tempdir()?;
    let (_, turn, _) = routed_guardian("http://localhost:1", &parent_home, &fallback_home).await?;
    let mut context = GuardianReviewContext::from(&turn);
    context.encrypted_mcp_call = Some(crate::guardian::EncryptedMcpCall {
        call: Arc::new(ResponseItem::Other),
        connector_id: Some("test-connector".to_owned()),
        declaration: Arc::new(codex_tools::ResponsesApiNamespace {
            name: "mcp__test".to_owned(),
            description: String::new(),
            tools: Vec::new(),
        }),
    });
    let mut profiles = ReviewerProfiles::capture(&context).expect("routed primary account");
    let fallback = profiles
        .advance(
            &turn,
            codex_guardian_reviewer::ReviewDeadline::from_timeout(Some(Duration::from_secs(5))),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(fallback, None);
    assert!(!profiles.active().fallback);
    Ok(())
}

#[tokio::test]
async fn guardian_aborts_approval_when_the_routed_account_logs_out() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
    let (server, _) = start_streaming_sse_server(vec![vec![
        StreamingSseChunk {
            gate: None,
            body: sse(vec![ev_response_created("review-before-logout")]),
        },
        StreamingSseChunk {
            gate: Some(finish_rx),
            body: sse(vec![
                ev_assistant_message("stale-approval", APPROVAL),
                ev_completed("review-before-logout"),
            ]),
        },
    ]])
    .await;
    let parent_home = tempfile::tempdir()?;
    let fallback_home = tempfile::tempdir()?;
    let (session, turn, active) =
        routed_guardian(server.uri(), &parent_home, &fallback_home).await?;
    let owner = active.auth_owner();

    let (decision, ()) = tokio::join!(
        review_approval_request(
            &session,
            &turn,
            "review-stale-owner".to_owned(),
            guardian_exec_command_request("stale-owner"),
            ApprovalRequestReasons::default(),
        ),
        async {
            tokio::time::timeout(Duration::from_secs(5), server.wait_for_request_count(1))
                .await
                .expect("primary reviewer sends a request before logout");
            active.logout().await.unwrap();
            assert!(!owner.is_current());
            let _ = finish_tx.send(());
        }
    );

    assert_eq!(decision, ReviewDecision::Abort);
    assert_eq!(server.requests().await.len(), 1);
    server.shutdown().await;
    Ok(())
}
