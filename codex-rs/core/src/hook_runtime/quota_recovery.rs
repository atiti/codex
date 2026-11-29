//! Same-turn quota recovery runs only explicitly opted-in routing hooks.
//! One turn shares its attempt bound across sampling and foreground compaction.
use super::HookRuntimeOutcome;
use super::hook_permission_mode;
use super::inspect_routing_request;
use super::thread_spawn_subagent_hook_context;
use crate::guardian::GuardianReviewerProfiles;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_hooks::QuotaRecoveryCause;
use codex_hooks::QuotaRecoveryContextRejection;
use codex_hooks::QuotaRecoveryRoute;
use codex_hooks::UserPromptSubmitRequest;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_RECOVERY_PROPOSALS: usize = 8;

#[derive(Clone)]
pub(crate) struct RecoveryTarget {
    pub settings: Arc<crate::session::step_settings::ResolvedStepSettings>,
    pub sampled_model: String,
    pub account_id: Option<String>,
    pub provider: codex_model_provider::SharedModelProvider,
    pub auth_owner: Option<codex_login::AuthOwner>,
}

fn uses_request_owner(provider: &codex_model_provider::SharedModelProvider) -> bool {
    provider.runtime_auth().is_some()
        || !(provider.info().env_key.is_some()
            || provider.info().experimental_bearer_token.is_some()
            || (!provider.info().requires_openai_auth && provider.info().auth.is_none()))
}

pub(crate) fn actual_request_owner(
    provider: &codex_model_provider::SharedModelProvider,
    owner: Option<codex_login::AuthOwner>,
) -> Option<codex_login::AuthOwner> {
    owner.filter(|_| uses_request_owner(provider))
}

#[derive(Clone)]
pub(crate) struct RecoveryAdmission {
    pub target: RecoveryTarget,
    pub exhausted: Vec<QuotaRecoveryRoute>,
    pub expected_account_id: Option<String>,
    pub reviewer_profiles: Option<GuardianReviewerProfiles>,
    pub cancellation: CancellationToken,
    pub commit: Arc<OnceLock<RecoveryCommit>>,
    pub context_rejection: Arc<OnceLock<QuotaRecoveryContextRejection>>,
}

#[derive(Clone)]
pub(crate) struct RecoveryCommit {
    pub settings: Arc<crate::session::step_settings::ResolvedStepSettings>,
    pub provider: codex_model_provider::SharedModelProvider,
    pub auth_owner: Option<codex_login::AuthOwner>,
}

impl RecoveryCommit {
    pub(crate) fn bind(
        &self,
        step: &crate::session::step_context::StepContext,
        client: &mut crate::client::ModelClientSession,
    ) -> codex_protocol::error::Result<()> {
        let turn = &step.turn;
        if !Arc::ptr_eq(&self.settings, &step.admitted_settings)
            || !turn.has_current_settings(&self.settings)
            || !Arc::ptr_eq(&self.provider, &turn.model_provider())
            || !Arc::ptr_eq(&self.provider, &client.provider())
            || self
                .auth_owner
                .as_ref()
                .is_some_and(|owner| !owner.is_current())
        {
            return Err(codex_protocol::error::CodexErr::TurnAborted);
        }
        client.bind_quota_recovery_owner(self.auth_owner.clone());
        Ok(())
    }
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
    if !uses_request_owner(provider) {
        return Ok((None, None));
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

#[derive(Clone)]
pub(crate) struct RecoveryHandlers {
    pub invocation_id: Uuid,
    pub handlers: Vec<codex_hooks::QuotaRecoveryHandler>,
}

/// Handlers inspected for the initial input while pre-turn compaction runs.
pub(crate) struct PreTurnRecoveryHandlers(pub Option<Arc<RecoveryHandlers>>);

pub(crate) fn recovery_handlers(turn: &TurnContext) -> Option<Arc<RecoveryHandlers>> {
    match turn.extension_data.get::<PreTurnRecoveryHandlers>() {
        Some(pending) => pending.0.clone(),
        None => turn.extension_data.get::<RecoveryHandlers>(),
    }
    .filter(|handlers| !handlers.handlers.is_empty())
}

pub(crate) fn recovery_cause(
    error: &codex_protocol::error::CodexErr,
) -> Option<QuotaRecoveryCause> {
    use codex_protocol::error::CodexErrorDetails;
    match error.details() {
        CodexErrorDetails::UsageLimitReached(_) | CodexErrorDetails::QuotaExceeded => {
            Some(QuotaRecoveryCause::Quota)
        }
        CodexErrorDetails::RateLimitExceeded(_) => Some(QuotaRecoveryCause::RateLimit),
        CodexErrorDetails::RetryLimit(error) if error.deployment_throttled => {
            Some(QuotaRecoveryCause::RateLimit)
        }
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct QuotaRecovery {
    exhausted: Vec<QuotaRecoveryRoute>,
    proposals: usize,
}

impl QuotaRecovery {
    pub(crate) async fn recover(
        &mut self,
        sess: &Arc<Session>,
        turn: &Arc<TurnContext>,
        target: RecoveryTarget,
        cause: QuotaRecoveryCause,
        cancellation: &CancellationToken,
    ) -> Option<HookRuntimeOutcome> {
        // Quota hops and candidates rejected before dispatch share one turn bound.
        if cancellation.is_cancelled() || self.proposals >= MAX_RECOVERY_PROPOSALS {
            return None;
        }
        let handlers = recovery_handlers(turn)?;
        if !target.still_current(turn) {
            super::emit_agentroute_notice(sess, turn, "route",
                "◆ QUOTA RECOVERY STOPPED · active route changed during sampling; quota was not attributed to the new route".into(),
            ).await;
            return None;
        }
        let failed = QuotaRecoveryRoute {
            cause,
            model_provider: turn.model_provider_id(),
            model: target.sampled_model.clone(),
            account_id: target.account_id.clone(),
        };
        if self.exhausted.iter().any(|route| {
            route.matches_route(
                &failed.model_provider,
                &failed.model,
                failed.account_id.as_deref(),
            )
        }) {
            return None;
        }
        self.exhausted.push(failed.clone());
        let mut request = UserPromptSubmitRequest {
            session_id: sess.session_id().into(),
            turn_id: turn.sub_id.clone(),
            subagent: thread_spawn_subagent_hook_context(sess, turn),
            #[allow(deprecated)]
            cwd: turn.cwd.clone(),
            transcript_path: sess.hook_transcript_path().await,
            model: failed.model,
            model_provider: failed.model_provider,
            inherited_model_provider: None,
            requested_backend: None,
            spawn_model_explicit: false,
            goal_id: None,
            account_id: failed.account_id,
            rate_limits: None,
            ordinary_usage_allowed: None,
            permission_mode: hook_permission_mode(turn.approval_policy()),
            // Routing metadata only: never appended to conversation history.
            prompt: "continue".into(),
            quota_recovery: Some(self.exhausted.clone()),
            quota_recovery_active_model: Some(target.settings.model_info.slug.clone()),
            quota_recovery_active_reasoning_effort: target
                .settings
                .effective_reasoning_effort()
                .as_ref()
                .map(ToString::to_string),
            quota_recovery_context_rejections: Vec::new(),
            quota_recovery_context_tokens: None,
            quota_recovery_policy_id: Some(handlers.invocation_id),
            quota_recovery_handlers: handlers.handlers.clone(),
        };
        while self.proposals < MAX_RECOVERY_PROPOSALS {
            let (rate_limits, _) = sess.capacity_snapshot().await;
            request.rate_limits = rate_limits;
            request.quota_recovery_context_tokens =
                u64::try_from(sess.get_total_token_usage().await).ok();
            // Do not let a routing hook attribute the old error to a new route or account.
            if cancellation.is_cancelled() || !target.still_current(turn) {
                return None;
            }
            self.proposals += 1;
            let admission = RecoveryAdmission {
                target: target.clone(),
                exhausted: self.exhausted.clone(),
                expected_account_id: None,
                reviewer_profiles: None,
                cancellation: cancellation.clone(),
                commit: Arc::new(OnceLock::new()),
                context_rejection: Arc::new(OnceLock::new()),
            };
            let mut outcome =
                inspect_routing_request(sess, turn, request.clone(), Some(admission.clone())).await;
            if let Some(rejected) = admission.context_rejection.get() {
                let rejected_routes = &mut request.quota_recovery_context_rejections;
                if rejected_routes.contains(rejected) {
                    return None;
                }
                rejected_routes.push(rejected.clone());
                continue;
            }
            if outcome.should_stop || !outcome.settings_updated {
                return None;
            }
            outcome.recovery_commit = Some(admission.commit.get()?.clone());
            let next = RecoveryHandlers {
                invocation_id: outcome.quota_recovery_handlers.as_ref()?.invocation_id,
                handlers: handlers.handlers.clone(),
            };
            if turn
                .extension_data
                .get::<PreTurnRecoveryHandlers>()
                .is_some()
            {
                turn.extension_data
                    .insert(PreTurnRecoveryHandlers(Some(Arc::new(next))));
            } else {
                turn.extension_data.insert(next);
            }
            return Some(outcome);
        }
        None
    }
}
