//! Validate a quota fallback before publishing its route.
use crate::session::turn_context::TurnContext;
use codex_hooks::QuotaRecoveryRoute;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct RecoveryTarget {
    pub settings: Arc<crate::session::step_settings::ResolvedStepSettings>,
    pub sampled_model: String,
    pub provider: codex_model_provider::SharedModelProvider,
    pub auth_owner: Option<codex_login::AuthOwner>,
}

pub(crate) fn request_owner(
    provider: &codex_model_provider::SharedModelProvider,
) -> Option<codex_login::AuthOwner> {
    if provider.runtime_auth().is_none()
        && (provider.info().env_key.is_some()
            || provider.info().experimental_bearer_token.is_some())
    {
        None
    } else {
        codex_model_provider::request_auth_owner(provider.as_ref())
    }
}

#[derive(Clone)]
pub(crate) struct RecoveryAdmission {
    pub target: RecoveryTarget,
    pub exhausted: Vec<QuotaRecoveryRoute>,
    pub cancellation: CancellationToken,
}

impl RecoveryTarget {
    pub(crate) fn still_current(&self, turn: &TurnContext) -> bool {
        turn.has_current_settings(&self.settings)
            && Arc::ptr_eq(&self.provider, &turn.model_provider())
            && self
                .auth_owner
                .as_ref()
                .is_none_or(codex_login::AuthOwner::is_current)
    }
}

/// Resolve the identity used by this provider, never an unrelated ambient login.
/// A static bearer token does not have a ChatGPT account owner.
pub(crate) async fn request_identity(
    provider: &codex_model_provider::SharedModelProvider,
) -> Result<(Option<String>, Option<codex_login::AuthOwner>), String> {
    if provider.runtime_auth().is_some()
        || provider.info().env_key.is_some()
        || provider.info().experimental_bearer_token.is_some()
    {
        let resolved = provider
            .request_auth(None)
            .await
            .map_err(|_| "quota recovery request authentication is unavailable".to_string())?;
        if provider.runtime_auth().is_some() {
            let runtime = resolved
                .runtime
                .ok_or_else(|| "quota recovery runtime owner is unavailable".to_string())?;
            return Ok((
                runtime.auth().get_account_id(),
                Some(runtime.auth_owner().clone()),
            ));
        }
        return Ok((
            resolved.credential.and_then(|auth| auth.get_account_id()),
            None,
        ));
    }
    let auth = provider.auth().await;
    let owner =
        if let (Some(manager), Some(auth)) = (provider.auth_manager(), auth.as_ref()) {
            Some(manager.auth_owner_for(auth).ok_or_else(|| {
                "quota recovery account changed during authentication".to_string()
            })?)
        } else {
            codex_model_provider::request_auth_owner(provider.as_ref())
        };
    Ok((auth.and_then(|auth| auth.get_account_id()), owner))
}

#[cfg(test)]
#[path = "quota_recovery_tests.rs"]
mod tests;
