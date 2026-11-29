//! Retry a foreground checkpoint inside its turn, without replaying tools or pre-compact hooks.
use super::*;
use crate::compact::CompactionAttempt;
use crate::hook_runtime::quota_recovery::QuotaRecovery;
use crate::hook_runtime::quota_recovery::RecoveryTarget;
use crate::hook_runtime::quota_recovery::recovery_cause;

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "foreground compaction serializes the same bounded turn recovery state as sampling"
)]
pub(super) async fn run_auto_compact(
    sess: &Arc<Session>,
    mut step_context: Arc<StepContext>,
    mut replacement_step_context: Arc<StepContext>,
    client_session: &mut ModelClientSession,
    reason: CompactionReason,
    phase: CompactionPhase,
    mut candidate: Option<Box<BackgroundCompactionCandidate>>,
) -> CodexResult<bool> {
    let turn = Arc::clone(&replacement_step_context.turn);
    let cancellation = replacement_step_context.turn_cancellation.clone();
    let recovery = turn
        .extension_data
        .get_or_init(|| tokio::sync::Mutex::new(QuotaRecovery::default()));
    let mut attempt = CompactionAttempt::Initial;
    loop {
        let admitted_settings = Arc::clone(&replacement_step_context.admitted_settings);
        let provider = client_session.provider();
        client_session.clear_dispatched_request();
        let result = run_auto_compact_once(
            sess,
            Arc::clone(&step_context),
            Arc::clone(&replacement_step_context),
            client_session,
            reason,
            phase,
            candidate.take(),
            attempt,
        )
        .await;
        let Err(error) = &result else {
            return result;
        };
        let Some(cause) = recovery_cause(error) else {
            return result;
        };
        if let Some(dispatched) = client_session.dispatched_request() {
            // The compactor can use a previous model. Guard against changes to
            // the real active turn, while charging the model actually sampled.
            let target = RecoveryTarget {
                settings: admitted_settings,
                sampled_model: dispatched.model,
                account_id: dispatched.account_id,
                auth_owner: dispatched.auth_owner,
                provider,
            };
            if let Some(outcome) = recovery
                .lock()
                .await
                .recover(sess, &turn, target, cause, &cancellation)
                .await
            {
                if cancellation.is_cancelled() {
                    return Err(CodexErr::TurnAborted);
                }
                refresh_client_session_after_hooks(
                    sess,
                    &turn,
                    std::slice::from_ref(&outcome),
                    client_session,
                )
                .await;
                let Some(committed) = outcome.recovery_commit.as_ref() else {
                    return Err(CodexErr::TurnAborted);
                };
                record_additional_contexts(sess, &turn, outcome.additional_contexts).await;
                step_context = sess
                    .capture_step_context(Arc::clone(&turn), &cancellation)
                    .await?;
                committed.bind(&step_context, client_session)?;
                replacement_step_context = Arc::clone(&step_context);
                attempt = CompactionAttempt::QuotaRecovery;
                continue;
            }
        }
        // An interrupt during the recovery hook is a cancellation, not a quota
        // error from the compaction attempt that preceded it.
        if cancellation.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        // The inner compactor defers quota errors until recovery has declined.
        // Preserve its original event policy for terminal failures.
        if !matches!(phase, CompactionPhase::PostTurn) {
            sess.track_turn_codex_error(turn.as_ref(), error);
            if !matches!(phase, CompactionPhase::PreTurn) {
                sess.send_event(
                    &turn,
                    EventMsg::Error(error.to_error_event(/*message_prefix*/ None)),
                )
                .await;
            }
        }
        return result;
    }
}
