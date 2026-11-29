//! Same-turn quota recovery runs only explicitly opted-in routing hooks.
//! One turn shares its attempt bound across sampling and foreground compaction.
use super::HookRuntimeOutcome;
use super::hook_permission_mode;
use super::inspect_routing_request;
use super::thread_spawn_subagent_hook_context;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_async_utils::OrCancelExt;
use codex_hooks::QuotaRecoveryRoute;
use codex_hooks::UserPromptSubmitRequest;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct RecoveryTarget {
    pub settings: Arc<crate::session::step_settings::ResolvedStepSettings>,
    pub sampled_model: String,
    pub provider: codex_model_provider::SharedModelProvider,
    pub auth_owner: Option<codex_login::AuthOwner>,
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

pub(crate) struct RecoveryHandlers(pub Vec<codex_hooks::QuotaRecoveryHandler>);

/// Captures the actual request when a previous-model compactor falls back internally.
#[derive(Default)]
pub(crate) struct CompactionRecoveryTarget(pub std::sync::Mutex<Option<String>>);

pub(crate) fn is_quota(error: &codex_protocol::error::CodexErr) -> bool {
    matches!(
        error.details(),
        codex_protocol::error::CodexErrorDetails::UsageLimitReached(_)
            | codex_protocol::error::CodexErrorDetails::QuotaExceeded
    )
}

#[derive(Default)]
pub(crate) struct QuotaRecovery {
    exhausted: Vec<QuotaRecoveryRoute>,
}

impl QuotaRecovery {
    pub(crate) async fn recover(
        &mut self,
        sess: &Arc<Session>,
        turn: &Arc<TurnContext>,
        target: RecoveryTarget,
        cancellation: &CancellationToken,
    ) -> Option<HookRuntimeOutcome> {
        // Hard bound independent of hook policy or the number of configured accounts.
        if cancellation.is_cancelled() || self.exhausted.len() >= 8 {
            return None;
        }
        let handlers = turn.extension_data.get::<RecoveryHandlers>()?;
        if handlers.0.is_empty() {
            return None;
        }
        if !target.still_current(turn) {
            super::emit_agentroute_notice(sess, turn, "route",
                "◆ QUOTA RECOVERY STOPPED · active route changed during sampling; quota was not attributed to the new route".into(),
            ).await;
            return None;
        }
        let failed = QuotaRecoveryRoute {
            model_provider: turn.model_provider_id(),
            model: target.sampled_model.clone(),
            account_id: target
                .provider
                .auth()
                .await
                .and_then(|auth| auth.get_account_id()),
        };
        if self.exhausted.contains(&failed) {
            return None;
        }
        self.exhausted.push(failed.clone());
        let (rate_limits, _) = sess.capacity_snapshot().await;
        let transcript_path = sess.hook_transcript_path().await;
        // Account and settings can change while credentials/capacity are read.
        // Do not let a routing hook attribute the old error to the new owner.
        if !target.still_current(turn) {
            return None;
        }
        let request = UserPromptSubmitRequest {
            session_id: sess.session_id().into(),
            turn_id: turn.sub_id.clone(),
            subagent: thread_spawn_subagent_hook_context(sess, turn),
            #[allow(deprecated)]
            cwd: turn.cwd.clone(),
            transcript_path,
            model: failed.model,
            model_provider: failed.model_provider,
            inherited_model_provider: None,
            requested_backend: None,
            spawn_model_explicit: false,
            goal_id: None,
            account_id: failed.account_id,
            rate_limits,
            ordinary_usage_allowed: None,
            permission_mode: hook_permission_mode(turn.approval_policy()),
            // Routing metadata only: never appended to conversation history.
            prompt: "continue".into(),
            quota_recovery: Some(self.exhausted.clone()),
            quota_recovery_active_model: Some(target.settings.model_info.slug.clone()),
            quota_recovery_handlers: handlers.0.clone(),
        };
        let outcome = inspect_routing_request(sess, turn, request, Some(target))
            .or_cancel(cancellation)
            .await
            .ok()?;
        if outcome.should_stop
            || !outcome.settings_updated
            || cancellation.is_cancelled()
            || self.exhausted.contains(&active_route(turn).await)
        {
            return None;
        }
        let context = crate::session::context_window::context_window_token_status(sess, turn).await;
        if context.full_context_window_limit.is_none() || context.full_context_window_limit_reached
        {
            super::emit_agentroute_notice(sess, turn, "route",
                "◆ QUOTA RECOVERY STOPPED · destination context capacity is unknown or insufficient".into(),
            ).await;
            return None;
        }
        Some(outcome)
    }
}

pub(crate) async fn active_route(turn: &TurnContext) -> QuotaRecoveryRoute {
    QuotaRecoveryRoute {
        model_provider: turn.model_provider_id(),
        model: turn.capture_current_model_info().slug.clone(),
        account_id: turn
            .model_provider()
            .auth()
            .await
            .and_then(|auth| auth.get_account_id()),
    }
}
