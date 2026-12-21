use super::*;
use crate::config::Constrained;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use pretty_assertions::assert_eq;
use tokio_util::sync::CancellationToken;

#[test_case::test_case(false, false, false; "optional review requests manual approval")]
#[test_case::test_case(true, false, false; "mandatory review denies")]
#[test_case::test_case(true, true, false; "full access follows existing policy")]
#[test_case::test_case(false, false, true; "cancelled review aborts")]
#[tokio::test]
async fn unverifiable_reviewer_respects_guardian_policy(
    require_guardian: bool,
    full_access: bool,
    cancelled: bool,
) {
    let (session, turn, _events) =
        crate::session::tests::make_session_and_context_with_auth_and_config_and_rx(
            codex_login::CodexAuth::from_api_key("test-reviewer"),
            Vec::new(),
            |config| {
                config.approvals_reviewer = ApprovalsReviewer::AutoReview;
                config.permissions.approval_policy = Constrained::allow_any(if full_access {
                    config
                        .permissions
                        .set_permission_profile(PermissionProfile::Disabled)
                        .expect("configure full access");
                    AskForApproval::Never
                } else {
                    AskForApproval::OnRequest
                });
            },
        )
        .await;
    let provider = codex_model_provider::create_model_provider(
        codex_model_provider_info::ModelProviderInfo {
            name: codex_model_provider_info::GCP_PROVIDER_NAME.to_owned(),
            ..Default::default()
        },
        /*auth_manager*/ None,
    );
    turn.set_model_provider("dynamic-credentials".to_owned(), provider);
    let cancel = CancellationToken::new();
    if cancelled {
        cancel.cancel();
    }
    let actual = decide_approval(
        session,
        &turn,
        "review".to_owned(),
        GuardianApprovalRequest::ApplyPatch {
            id: "patch".to_owned(),
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
            cwd: codex_utils_path_uri::PathUri::parse("file:///tmp").unwrap(),
            files: Vec::new(),
            patch: String::new(),
        },
        ApprovalRequestReasons::default(),
        GuardianReviewOptions {
            require_guardian,
            plugin_attribution_override: None,
            approval_request_source: codex_analytics::GuardianApprovalRequestSource::MainTurn,
            external_cancel: Some(cancel),
            require_synchronous_review: false,
        },
    )
    .await;
    let expected = if cancelled {
        Some(ReviewDecision::Abort)
    } else if full_access {
        Some(ReviewDecision::Approved)
    } else if require_guardian {
        Some(ReviewDecision::denied(
            "Guardian cannot verify the account for a provider with mutable external credentials",
        ))
    } else {
        None
    };
    assert_eq!(actual, expected);
}
