use super::request_identity;
use super::request_owner;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;

#[tokio::test]
async fn quota_recovery_bearer_identity_does_not_use_ambient_chatgpt_account() {
    let ambient =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    assert_eq!(
        ambient
            .auth_cached()
            .and_then(|auth| auth.get_account_id())
            .as_deref(),
        Some("account_id")
    );
    let provider = create_model_provider(
        ModelProviderInfo {
            experimental_bearer_token: Some("test-provider-key".into()),
            ..Default::default()
        },
        Some(ambient),
    );
    let (account, owner) = request_identity(&provider)
        .await
        .expect("provider identity");
    assert_eq!(account, None);
    assert!(owner.is_none());
    assert!(request_owner(&provider).is_none());
}
