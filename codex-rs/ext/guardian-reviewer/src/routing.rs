//! Resolves approval contributors and the synchronous fallback in one place.
//! Cached approvals still validate the bound action before recording their outcome.

use crate::ReviewDenials;
use crate::ReviewHost;
use codex_analytics::AnalyticsEventsClient;
use codex_extension_api::ApprovalDecision;
use codex_extension_api::ApprovalDecisionInput;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::GuardianV2Enabled;
use codex_extension_api::SynchronousApprovalReviewer;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::approvals::GuardianReviewReason;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::openai_models::GuardianScope;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::ReviewDecision;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// One captured action and its host-enforced constraints. Guardian derives the
/// contributor input and owns cancellation for the complete review operation.
pub struct ReviewRequest<'a, H> {
    /// Issuing action's model and turn, retained across yielded code cells.
    pub sampling_model: &'a str,
    pub turn_id: &'a str,
    /// Final serving value retained by the host for this action.
    pub serving_assessment: Option<bool>,
    pub host: H,
    pub approval_id: &'a str,
    pub tool_call_id: Option<&'a str>,
    /// Absent when the host could not render the action for review.
    pub action: Option<&'a serde_json::Value>,
    pub thread_id: ThreadId,
    pub thread_store: &'a ExtensionData,
    pub turn_store: &'a ExtensionData,
    pub category: GuardianScope,
    pub approval_policy: AskForApproval,
    pub approvals_reviewer: ApprovalsReviewer,
    pub require_guardian: bool,
    pub require_synchronous_review: bool,
    pub model_requires_review: bool,
    pub async_enabled: bool,
    pub retried: bool,
    pub escalated_exec: bool,
    pub full_access: bool,
    pub cancellation: CancellationToken,
    /// Overall review budget; None disables only the review deadline.
    pub timeout: Option<std::time::Duration>,
    /// Hosted evidence can first be read before synchronous review starts.
    pub host_deadline: Option<crate::ReviewDeadline>,
    pub model: &'a ModelInfo,
    pub telemetry: &'a SessionTelemetry,
    /// The host verified the assessment opt-in and an explicit OTLP log destination.
    pub log_assessments: bool,
    pub analytics: &'a AnalyticsEventsClient,
    pub metrics: Option<Arc<dyn ExtensionMetrics>>,
}

pub fn routes_approval_policy_to_guardian(
    policy: AskForApproval,
    reviewer: ApprovalsReviewer,
) -> bool {
    matches!(
        policy,
        AskForApproval::OnRequest | AskForApproval::Granular(_)
    ) && reviewer == ApprovalsReviewer::AutoReview
}

impl<H: ReviewHost> ReviewRequest<'_, H> {
    pub async fn decide<C: Sync>(
        mut self,
        registry: &ExtensionRegistry<C>,
    ) -> Option<ReviewDecision> {
        // Include fast decisions, preparation and cancellation, not just model review time.
        let _decision_timer = self
            .telemetry
            .start_timer("codex.guardian.decision.duration_ms", &[])
            .ok();
        let _blocking = self
            .thread_store
            .get::<crate::ReviewBlocking>()
            .map(|blocking| blocking.enter());
        let runtime = self.thread_store.get::<crate::ReviewerTasks>();
        let _task = runtime.as_ref().map(|runtime| runtime.tasks.token());
        if runtime
            .as_ref()
            .is_some_and(|runtime| runtime.cancellation.is_cancelled())
        {
            return Some(ReviewDecision::Abort);
        }
        let cancellation = self.cancellation.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        self.cancellation = cancellation.clone();
        let decision = async {
            if self.full_access {
                return Some(match self.host.validate_action() {
                    Ok(_) => ReviewDecision::Approved,
                    Err(decision) => decision,
                });
            }
            let Some(action) = self.action else {
                return Some(ReviewDecision::denied(
                    "automatic approval review could not prepare the action",
                ));
            };
            let require_fresh_review = self.require_synchronous_review
                || (self.model_requires_review && !self.async_enabled)
                || self.cancellation.is_cancelled()
                || self.retried
                || self.escalated_exec;
            let cache_deadline = self
                .host_deadline
                .unwrap_or_else(|| crate::ReviewDeadline::from_timeout(self.timeout));
            let cached_preparation = if require_fresh_review {
                None
            } else {
                Some(
                    crate::run_before_review_deadline(
                        cache_deadline,
                        Some(&self.cancellation),
                        async {
                            let servicing_turn =
                                self.host.servicing_turn().await.map(|(turn_id, _)| turn_id);
                            let freshness = self.host.capture_cached_approval_freshness().await;
                            (servicing_turn, freshness)
                        },
                    )
                    .await,
                )
            };
            let permissions = self.host.permissions();
            let input = ApprovalDecisionInput {
                serving_assessment: self.serving_assessment,
                permissions: permissions.as_ref(),
                approval_id: self.approval_id,
                tool_call_id: self.tool_call_id,
                action,
                thread_id: self.thread_id,
                thread_store: self.thread_store,
                turn_store: self.turn_store,
                category: self.category,
                approval_policy: self.approval_policy,
                approvals_reviewer: self.approvals_reviewer,
                require_guardian: self.require_guardian,
                require_fresh_review: require_fresh_review,
                full_access: self.full_access,
                metrics: self.metrics.clone(),
                synchronous_reviewer: &self,
            };
            match registry.decide_approval_with_freshness(&input).await {
                Some((ApprovalDecision::Reviewed(decision), _)) => Some(decision),
                Some((ApprovalDecision::Allow, contributor_freshness))
                    if !input.require_fresh_review =>
                {
                    Some(
                        match cached_preparation.expect("cached approval was prepared") {
                            Ok((servicing_turn, freshness)) => {
                                self.commit_cached_approval(
                                    servicing_turn.as_deref(),
                                    cache_deadline,
                                    freshness,
                                    contributor_freshness,
                                )
                                .await
                            }
                            Err(crate::GuardianReviewSessionOutcome::TimedOut) => {
                                ReviewDecision::TimedOut
                            }
                            Err(_) => ReviewDecision::Abort,
                        },
                    )
                }
                Some((ApprovalDecision::Allow, _)) => {
                    self.review(
                        GuardianReviewReason::FreshRequired,
                        /*async_approval*/ None,
                    )
                    .await
                }
                Some((ApprovalDecision::AskUser, _)) if !self.require_guardian => None,
                None if !self.require_guardian
                    && !routes_approval_policy_to_guardian(
                        self.approval_policy,
                        self.approvals_reviewer,
                    ) =>
                {
                    None
                }
                None | Some((ApprovalDecision::AskUser, _)) => {
                    self.review(GuardianReviewReason::Policy, /*async_approval*/ None)
                        .await
                }
            }
        };
        let decision =
            crate::with_root_evidence_limits(self.host_deadline, &cancellation, decision);
        tokio::pin!(decision);
        let result = if let Some(runtime) = runtime.as_ref() {
            tokio::select! {
                biased;
                _ = runtime.cancellation.cancelled() => {
                    cancellation.cancel();
                    // Drive cancellation through reporting and agent cleanup before releasing
                    // the tracked operation. Parent stop joins this work before closing history.
                    decision.await
                }
                result = &mut decision => result,
            }
        } else {
            decision.await
        };
        if cancellation.is_cancelled()
            || runtime
                .as_ref()
                .is_some_and(|runtime| runtime.cancellation.is_cancelled())
        {
            Some(ReviewDecision::Abort)
        } else {
            result
        }
    }

    pub(super) async fn cached_approval(&self, deadline: crate::ReviewDeadline) -> ReviewDecision {
        let servicing_turn = self.host.servicing_turn().await.map(|(turn_id, _)| turn_id);
        self.commit_cached_approval(
            servicing_turn.as_deref(),
            deadline,
            /*freshness*/ None,
            /*contributor_freshness*/ None,
        )
        .await
    }

    async fn commit_cached_approval(
        &self,
        servicing_turn: Option<&str>,
        deadline: crate::ReviewDeadline,
        freshness: Option<crate::CachedApprovalFreshness>,
        contributor_freshness: Option<codex_extension_api::ApprovalDecisionFreshness>,
    ) -> ReviewDecision {
        // Repeat every check after waiting. Nothing below the loop yields before the approval.
        let (turn_id, item_id) = loop {
            let target = match self.host.validate_action() {
                Ok(target) => target,
                Err(decision) => return decision,
            };
            if self.cancellation.is_cancelled() {
                return ReviewDecision::Abort;
            }
            if deadline.is_elapsed() {
                return ReviewDecision::TimedOut;
            }
            match freshness.as_ref().map(|state| state()) {
                None | Some(crate::CachedApprovalState::Current) => break target,
                Some(crate::CachedApprovalState::Changed) => return ReviewDecision::Abort,
                Some(crate::CachedApprovalState::Busy) => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        };
        if self
            .host
            .guardian_provider_binding()
            .is_some_and(|binding| !binding.is_current())
        {
            return ReviewDecision::denied(
                "reviewer provider or account changed during cached approval",
            );
        }
        if contributor_freshness.is_some_and(|is_current| !is_current())
            || self.cancellation.is_cancelled()
        {
            return ReviewDecision::Abort;
        }
        if deadline.is_elapsed() {
            return ReviewDecision::TimedOut;
        }
        if let Some(servicing_turn) = servicing_turn {
            ReviewDenials::for_thread(self.thread_store).record_non_denial_now(servicing_turn);
        }
        if self.thread_store.get::<GuardianV2Enabled>().is_some() {
            self.analytics
                .track_guardian_v2_event(codex_analytics::GuardianV2Event {
                    thread_id: self.thread_id.to_string(),
                    turn_id: turn_id.to_owned(),
                    item_id: item_id.map(str::to_owned),
                    model: Some(self.model.slug.clone()),
                    occurred_at_ms: codex_analytics::now_unix_millis(),
                    kind: codex_analytics::GuardianV2EventKind::FastDecision {
                        decision: "approved",
                    },
                });
        }
        ReviewDecision::Approved
    }
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod tests;
