//! Exercises async approval, recovered denials and shadow cancellation at the host boundary.

use super::*;
use crate::CachedApprovalState;
use crate::ReviewMetadata;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::GuardianApprovalRequestSource;
use codex_analytics::GuardianReviewedAction;
use codex_extension_api::ExtensionData;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::approvals::GuardianAssessmentAction;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::items::ModelInvocationContext;
use codex_protocol::openai_models::GuardianScope;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionSource;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::Notify;
use tokio::sync::Semaphore;

const SCORED: CachedApprovalContext = CachedApprovalContext {
    user_message_revision: 2,
    review_context_revision: 3,
    root_versions: Some((
        crate::GuardianAuthorizationVersion {
            root_runtime_id: Some([1; 16]),
            user_message_revision: 1,
            retained_context_complete: true,
        },
        1,
    )),
};

#[derive(Clone)]
struct GatedHost {
    shadow: Option<(CancellationToken, SessionTelemetry)>,
    started: Arc<Notify>,
    cleaning: Arc<Notify>,
    cleanup: Arc<Semaphore>,
    cleaned: Arc<AtomicBool>,
    evidence_recorded: Arc<AtomicBool>,
    published: Arc<std::sync::Mutex<Vec<&'static str>>>,
    state: ApprovalState,
    validations: Arc<AtomicUsize>,
    cached_policy_revision: Arc<AtomicUsize>,
    cached_evidence_revision: Arc<AtomicUsize>,
    cached_backend_active: Arc<AtomicBool>,
    busy_checks: Arc<AtomicUsize>,
}

impl ReviewHost for GatedHost {
    type Prepared = ReviewDeadline;
    // A public host can own Send evidence that is not Sync.
    type Evidence = std::cell::Cell<()>;

    async fn capture_cached_approval_freshness(&self) -> Option<CachedApprovalFreshness> {
        let policy = Arc::clone(&self.cached_policy_revision);
        let evidence = Arc::clone(&self.cached_evidence_revision);
        let captured_policy = policy.load(Ordering::SeqCst);
        let captured_evidence = evidence.load(Ordering::SeqCst);
        let busy = Arc::clone(&self.busy_checks);
        let changes_while_busy = matches!(self.state, ApprovalState::ImmediateBusyThenChanged);
        Some(Box::new(move || {
            if busy
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                if changes_while_busy {
                    evidence.fetch_add(1, Ordering::SeqCst);
                }
                CachedApprovalState::Busy
            } else if policy.load(Ordering::SeqCst) == captured_policy
                && evidence.load(Ordering::SeqCst) == captured_evidence
            {
                CachedApprovalState::Current
            } else {
                CachedApprovalState::Changed
            }
        }))
    }

    fn allows_late_cached_approval(&self) -> bool {
        !matches!(self.state, ApprovalState::LateScoreDisabled)
    }

    fn permissions(&self) -> Option<codex_guardian_context::PermissionContext> {
        None
    }
    async fn servicing_turn(&self) -> Option<(String, Arc<ModelInfo>)> {
        if matches!(self.state, ApprovalState::ReportedApprovalRevoked) {
            self.started.notify_one();
            let _permit = self.cleanup.acquire().await.unwrap();
        }
        None
    }
    fn validate_action(&self) -> Result<(&str, Option<&str>), ReviewDecision> {
        if matches!(self.state, ApprovalState::ImmediateBackendRetired) {
            // Common validation runs after the claiming contributor returned Allow.
            self.cached_backend_active.store(false, Ordering::SeqCst);
        }
        Ok(("turn", Some("call")))
    }
    fn start_shadow(
        &self,
        _: &str,
        _: GuardianReviewReason,
    ) -> Option<(DropGuard, crate::CohortSample)> {
        let (cancel, telemetry) = self.shadow.as_ref()?;
        let [live, _] = crate::CohortSample::start(
            telemetry,
            GuardianScope::Permissions,
            std::time::Instant::now(),
        );
        Some((cancel.clone().drop_guard(), live))
    }
    async fn prepare(
        &self,
        approval_id: &str,
        reason: GuardianReviewReason,
        deadline: ReviewDeadline,
        _: &CancellationToken,
    ) -> Result<(Self::Prepared, ReviewReport), ReviewDecision> {
        // Make a fresh timeout at verdict time distinguishable from the original deadline.
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        Ok((
            deadline,
            ReviewReport::new(ReviewMetadata {
                thread_id: "thread".into(),
                turn_id: "turn".into(),
                root_turn_id: None,
                turn_trigger: None,
                review_id: approval_id.into(),
                target_item_id: Some("call".into()),
                plugin_id: None,
                script_path: None,
                approval_request_source: GuardianApprovalRequestSource::MainTurn,
                reviewed_action: GuardianReviewedAction::RequestPermissions {},
                action: Some(GuardianAssessmentAction::RequestPermissions {
                    reason: None,
                    permissions: Default::default(),
                }),
                review_reason: reason,
                timeout: Some(crate::REVIEW_TIMEOUT),
                model_context: ModelInvocationContext {
                    model_slug: "test".into(),
                    reasoning_effort: None,
                },
            }),
        ))
    }
    async fn attempt(
        &self,
        preparation_deadline: &Self::Prepared,
        deadline: ReviewDeadline,
        cancellation: &CancellationToken,
    ) -> (
        GuardianReviewOutcome,
        GuardianReviewAnalyticsResult,
        Option<Self::Evidence>,
    ) {
        assert_eq!(deadline, *preparation_deadline);
        if matches!(self.state, ApprovalState::RecoveredDenial) {
            deadline.wait().await;
        } else if matches!(self.state, ApprovalState::LateScoreDisabled) {
            self.started.notify_one();
            let _permit = self.cleanup.acquire().await.unwrap();
        } else if !matches!(
            self.state,
            ApprovalState::ReportedApprovalRevoked
                | ApprovalState::FreshApproval
                | ApprovalState::NoTrackerApproval
                | ApprovalState::NoTrackerRevoked
        ) {
            self.started.notify_one();
            cancellation.cancelled().await;
            self.cleaning.notify_one();
            let _permit = self.cleanup.acquire().await.unwrap();
            self.cleaned.store(true, Ordering::SeqCst);
        }
        (
            GuardianReviewOutcome::Completed(
                crate::parse_guardian_assessment(
                    if matches!(
                        self.state,
                        ApprovalState::ReportedApprovalRevoked
                            | ApprovalState::FreshApproval
                            | ApprovalState::NoTrackerApproval
                            | ApprovalState::NoTrackerRevoked
                    ) {
                        r#"{"outcome":"allow","rationale":"Preliminary approval"}"#
                    } else {
                        r#"{"outcome":"deny","rationale":"First denial"}"#
                    },
                    /*deny_threshold_basis_points*/ None,
                )
                .unwrap(),
            ),
            GuardianReviewAnalyticsResult::without_session(),
            Some(std::cell::Cell::new(())),
        )
    }
    async fn cached_approval_context(&self, _: &Self::Prepared) -> Option<CachedApprovalContext> {
        self.validations.fetch_add(/*val*/ 1, Ordering::SeqCst);
        let mut current = SCORED;
        let (authorization, context) = current.root_versions.as_mut().unwrap();
        match self.state {
            ApprovalState::Invalidated => return None,
            ApprovalState::Revoked => authorization.user_message_revision += 1,
            ApprovalState::ContextChanged => *context += 1,
            ApprovalState::WorkerRevoked => current.user_message_revision += 1,
            ApprovalState::WorkerContextChanged => current.review_context_revision += 1,
            ApprovalState::Current
            | ApprovalState::Cancelled
            | ApprovalState::ToolCancelledWithShadow
            | ApprovalState::RecoveredDenial
            | ApprovalState::ReportedApprovalRevoked
            | ApprovalState::FreshApproval
            | ApprovalState::NoTrackerApproval
            | ApprovalState::NoTrackerRevoked
            | ApprovalState::ImmediateCurrent
            | ApprovalState::ImmediateBusy
            | ApprovalState::ImmediateBusyThenChanged
            | ApprovalState::ImmediatePolicyChanged
            | ApprovalState::ImmediateEvidenceChanged
            | ApprovalState::ImmediateBackendCurrent
            | ApprovalState::ImmediateBackendRetired
            | ApprovalState::LateScoreDisabled => {}
        }
        Some(current)
    }
    async fn emit(&self, event: EventMsg) {
        use codex_protocol::protocol::GuardianAssessmentStatus;
        let recorded = match event {
            EventMsg::GuardianWarning(_) => "warning",
            EventMsg::GuardianAssessment(event)
                if event.status == GuardianAssessmentStatus::Approved =>
            {
                if matches!(self.state, ApprovalState::NoTrackerRevoked) {
                    self.started.notify_one();
                    let _permit = self.cleanup.acquire().await.unwrap();
                }
                "approved"
            }
            EventMsg::GuardianAssessment(event)
                if event.status == GuardianAssessmentStatus::Denied =>
            {
                "denied"
            }
            _ => return,
        };
        self.published.lock().unwrap().push(recorded);
    }

    fn publish_approval(
        &self,
        warning: Option<&str>,
        event: Option<&GuardianAssessmentEvent>,
    ) -> bool {
        if !matches!(self.state, ApprovalState::FreshApproval) {
            return false;
        }
        let mut published = self.published.lock().unwrap();
        assert!(warning.is_some());
        published.push("warning");
        assert_eq!(
            event.unwrap().status,
            codex_protocol::protocol::GuardianAssessmentStatus::Approved
        );
        published.push("approved");
        true
    }

    fn finalize_approval(
        &self,
        _: &Self::Prepared,
        _: Option<&Self::Evidence>,
        _: ReviewDeadline,
        _: &CancellationToken,
    ) -> impl Future<Output = Result<(), GuardianReviewError>> + Send {
        let stale = matches!(
            self.state,
            ApprovalState::ReportedApprovalRevoked | ApprovalState::NoTrackerRevoked
        ) && self.cleaned.load(Ordering::SeqCst);
        std::future::ready(if stale {
            Err(GuardianReviewError::StaleAuthorization)
        } else {
            Ok(())
        })
    }

    async fn record_evidence(
        &self,
        _: &Self::Prepared,
        _: Self::Evidence,
        _: &GuardianAssessmentEvent,
    ) {
        self.evidence_recorded.store(true, Ordering::SeqCst);
    }

    fn record_approved_evidence(
        &self,
        _: &Self::Prepared,
        _: Self::Evidence,
        _: &GuardianAssessmentEvent,
    ) {
        if matches!(self.state, ApprovalState::FreshApproval) {
            self.evidence_recorded.store(true, Ordering::SeqCst);
        }
    }
    async fn interrupt(&self, _: &str, _: EventMsg, _: ErrorEvent) {
        panic!("cached approval must not interrupt the parent");
    }
}

#[derive(Clone, Copy)]
enum ApprovalState {
    Current,
    Invalidated,
    Revoked,
    ContextChanged,
    WorkerRevoked,
    WorkerContextChanged,
    Cancelled,
    ToolCancelledWithShadow,
    RecoveredDenial,
    ReportedApprovalRevoked,
    FreshApproval,
    NoTrackerApproval,
    NoTrackerRevoked,
    ImmediateCurrent,
    ImmediateBusy,
    ImmediateBusyThenChanged,
    ImmediatePolicyChanged,
    ImmediateEvidenceChanged,
    ImmediateBackendCurrent,
    ImmediateBackendRetired,
    LateScoreDisabled,
}

struct GatedInitialAllow(GatedHost);

impl codex_extension_api::ApprovalReviewContributor for GatedInitialAllow {
    fn decide<'a>(
        &'a self,
        _: &'a codex_extension_api::ApprovalDecisionInput<'_>,
    ) -> ExtensionFuture<'a, Option<codex_extension_api::ApprovalDecision>> {
        Box::pin(async move {
            self.0.started.notify_one();
            let _permit = self.0.cleanup.acquire().await.unwrap();
            Some(codex_extension_api::ApprovalDecision::Allow)
        })
    }

    fn decide_with_freshness<'a>(
        &'a self,
        input: &'a codex_extension_api::ApprovalDecisionInput<'_>,
    ) -> ExtensionFuture<
        'a,
        Option<(
            codex_extension_api::ApprovalDecision,
            Option<codex_extension_api::ApprovalDecisionFreshness>,
        )>,
    > {
        Box::pin(async move {
            let decision = self.decide(input).await?;
            let freshness = matches!(
                self.0.state,
                ApprovalState::ImmediateBackendCurrent | ApprovalState::ImmediateBackendRetired
            )
            .then(|| {
                let active = Arc::clone(&self.0.cached_backend_active);
                Box::new(move || active.load(Ordering::SeqCst))
                    as codex_extension_api::ApprovalDecisionFreshness
            });
            Some((decision, freshness))
        })
    }
}

#[test_case::test_case(ApprovalState::Current; "current action")]
#[test_case::test_case(ApprovalState::Invalidated; "invalidated action")]
#[test_case::test_case(ApprovalState::Revoked; "root revokes permission after late low")]
#[test_case::test_case(ApprovalState::ContextChanged; "root review context changes after late low")]
#[test_case::test_case(ApprovalState::WorkerRevoked; "worker authorization changes after late low")]
#[test_case::test_case(ApprovalState::WorkerContextChanged; "worker review context changes after late low")]
#[test_case::test_case(ApprovalState::Cancelled; "cancelled action")]
#[test_case::test_case(ApprovalState::ToolCancelledWithShadow; "tool cancellation stops the shadow during live cleanup")]
#[test_case::test_case(ApprovalState::RecoveredDenial; "hosted timeout retains denial")]
#[test_case::test_case(ApprovalState::ReportedApprovalRevoked; "evidence revoked during final bookkeeping")]
#[test_case::test_case(ApprovalState::FreshApproval; "approval publishes before subsequent tool events")]
#[test_case::test_case(ApprovalState::NoTrackerApproval; "approval without a task tracker")]
#[test_case::test_case(ApprovalState::NoTrackerRevoked; "approval without a tracker is revoked during delivery")]
#[test_case::test_case(ApprovalState::ImmediateCurrent; "immediate cached approval with unchanged authority")]
#[test_case::test_case(ApprovalState::ImmediateBusy; "immediate cached approval waits for busy state")]
#[test_case::test_case(ApprovalState::ImmediateBusyThenChanged; "authority changes while the state is busy")]
#[test_case::test_case(ApprovalState::ImmediatePolicyChanged; "immediate cached approval rejects changed policy")]
#[test_case::test_case(ApprovalState::ImmediateEvidenceChanged; "immediate cached approval rejects changed evidence")]
#[test_case::test_case(ApprovalState::ImmediateBackendCurrent; "immediate cached approval accepts its active backend")]
#[test_case::test_case(ApprovalState::ImmediateBackendRetired; "immediate cached approval rejects its backend retiring at commit")]
#[test_case::test_case(ApprovalState::LateScoreDisabled; "late score cannot replace the pending verdict")]
#[tokio::test(start_paused = true)]
async fn review_handles_async_approval_and_timeout(state: ApprovalState) {
    let host = GatedHost {
        shadow: None,
        started: Arc::new(Notify::new()),
        cleaning: Arc::new(Notify::new()),
        cleanup: Arc::new(Semaphore::new(/*permits*/ 0)),
        cleaned: Arc::new(AtomicBool::new(/*v*/ false)),
        evidence_recorded: Arc::new(AtomicBool::new(/*v*/ false)),
        published: Arc::new(std::sync::Mutex::new(Vec::new())),
        state,
        validations: Arc::new(AtomicUsize::new(/*v*/ 0)),
        cached_policy_revision: Arc::new(AtomicUsize::new(/*v*/ 0)),
        cached_evidence_revision: Arc::new(AtomicUsize::new(/*v*/ 0)),
        cached_backend_active: Arc::new(AtomicBool::new(/*v*/ true)),
        busy_checks: Arc::default(),
    };
    let thread_id = ThreadId::new();
    let store = ExtensionData::new(thread_id.to_string());
    let runtime = Arc::new(crate::ReviewerTasks::default());
    if !matches!(
        state,
        ApprovalState::NoTrackerApproval | ApprovalState::NoTrackerRevoked
    ) {
        store.insert_arc(Arc::clone(&runtime));
    }
    let model: ModelInfo = serde_json::from_value(json!({
        "slug":"test", "display_name":"test", "supported_reasoning_levels":[],
        "shell_type":"unified_exec", "visibility":"list", "supported_in_api":true,
        "priority":0, "support_verbosity":false,
        "truncation_policy":{"mode":"bytes","limit":10000}, "experimental_supported_tools":[]
    }))
    .unwrap();
    let telemetry = SessionTelemetry::new(
        thread_id,
        "test",
        "test",
        /*account_id*/ None,
        /*account_email*/ None,
        /*auth_mode*/ None,
        "test".into(),
        /*log_user_prompts*/ false,
        "test".into(),
        SessionSource::Exec,
    );
    let analytics = AnalyticsEventsClient::disabled();
    let action = json!({});
    let request = ReviewRequest {
        sampling_model: "test",
        turn_id: "turn",
        serving_assessment: None,
        host: host.clone(),
        approval_id: "approval",
        tool_call_id: Some("call"),
        action: Some(&action),
        thread_id,
        thread_store: &store,
        turn_store: &store,
        category: GuardianScope::Permissions,
        approval_policy: AskForApproval::OnRequest,
        approvals_reviewer: ApprovalsReviewer::AutoReview,
        require_guardian: false,
        require_synchronous_review: false,
        model_requires_review: false,
        async_enabled: true,
        retried: false,
        escalated_exec: false,
        full_access: false,
        cancellation: CancellationToken::new(),
        timeout: Some(crate::REVIEW_TIMEOUT),
        host_deadline: matches!(state, ApprovalState::RecoveredDenial)
            .then(|| ReviewDeadline::from_timeout(Some(crate::REVIEW_TIMEOUT))),
        model: &model,
        telemetry: &telemetry,
        log_assessments: false,
        analytics: &analytics,
        metrics: None,
    };
    let expected = match state {
        ApprovalState::ImmediateCurrent
        | ApprovalState::ImmediateBusy
        | ApprovalState::ImmediateBusyThenChanged
        | ApprovalState::ImmediatePolicyChanged
        | ApprovalState::ImmediateEvidenceChanged
        | ApprovalState::ImmediateBackendCurrent
        | ApprovalState::ImmediateBackendRetired => {
            let mut registry = codex_extension_api::ExtensionRegistryBuilder::<()>::default();
            registry.approval_review_contributor(Arc::new(GatedInitialAllow(host.clone())));
            let registry = registry.build();
            let decision = request.decide(&registry);
            tokio::pin!(decision);
            tokio::select! {
                _ = &mut decision => panic!("initial cache returned before contributor evaluation"),
                () = host.started.notified() => {}
            }
            match state {
                ApprovalState::ImmediateBusy | ApprovalState::ImmediateBusyThenChanged => {
                    host.busy_checks.store(/*val*/ 3, Ordering::SeqCst);
                }
                ApprovalState::ImmediatePolicyChanged => {
                    host.cached_policy_revision.fetch_add(1, Ordering::SeqCst);
                }
                ApprovalState::ImmediateEvidenceChanged => {
                    host.cached_evidence_revision.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            host.cleanup.add_permits(/*n*/ 1);
            assert_eq!(
                decision.await,
                Some(
                    if matches!(
                        state,
                        ApprovalState::ImmediateCurrent
                            | ApprovalState::ImmediateBusy
                            | ApprovalState::ImmediateBackendCurrent
                    ) {
                        ReviewDecision::Approved
                    } else {
                        ReviewDecision::Abort
                    }
                )
            );
            return;
        }
        ApprovalState::LateScoreDisabled => {
            let score_available = Notify::new();
            let score_polled = AtomicBool::new(false);
            let decision = request.review(
                GuardianReviewReason::MissingScore,
                Some(Box::pin(async {
                    score_available.notified().await;
                    score_polled.store(true, Ordering::SeqCst);
                    SCORED
                })),
            );
            tokio::pin!(decision);
            tokio::select! {
                _ = &mut decision => panic!("review returned before inference finished"),
                () = host.started.notified() => {}
            }
            host.cached_evidence_revision.fetch_add(1, Ordering::SeqCst);
            score_available.notify_one();
            host.cleanup.add_permits(/*n*/ 1);
            assert!(
                matches!(decision.await, Some(ReviewDecision::Denied { rejection })
                if rejection.contains("First denial"))
            );
            assert!(!score_polled.load(Ordering::SeqCst));
            return;
        }
        ApprovalState::Current => ReviewDecision::Approved,
        ApprovalState::Invalidated
        | ApprovalState::Revoked
        | ApprovalState::ContextChanged
        | ApprovalState::WorkerRevoked
        | ApprovalState::WorkerContextChanged
        | ApprovalState::Cancelled => ReviewDecision::Abort,
        ApprovalState::ToolCancelledWithShadow => {
            let turn = CancellationToken::new();
            let shadow = CancellationToken::new();
            let mut request = request;
            request.cancellation = turn.child_token();
            request.host.shadow = Some((shadow.clone(), telemetry.clone()));
            let review = request.review(
                GuardianReviewReason::FreshRequired,
                /*async_approval*/ None,
            );
            tokio::pin!(review);
            tokio::select! {
                _ = &mut review => panic!("live review returned before cleanup was released"),
                () = async {
                    host.started.notified().await;
                    assert!(!shadow.is_cancelled());
                    request.cancellation.cancel();
                    host.cleaning.notified().await;
                } => {}
            }
            assert!(!turn.is_cancelled());
            assert!(shadow.is_cancelled());
            host.cleanup.add_permits(/*n*/ 1);
            let _ = review.await;
            assert!(host.cleaned.load(Ordering::SeqCst));
            return;
        }
        ApprovalState::ReportedApprovalRevoked | ApprovalState::NoTrackerRevoked => {
            let review = request.review(
                GuardianReviewReason::MissingScore,
                /*async_approval*/ None,
            );
            tokio::pin!(review);
            tokio::select! {
                _ = &mut review => panic!("verdict returned before its event was published"),
                () = host.started.notified() => {}
            }
            host.cleaned.store(true, Ordering::SeqCst);
            host.cleanup.add_permits(/*n*/ 1);
            let decision = review.await;
            assert!(
                matches!(decision, Some(ReviewDecision::Denied { rejection })
                if rejection.contains("authorization changed"))
            );
            assert!(!host.evidence_recorded.load(Ordering::SeqCst));
            let published = host.published.lock().unwrap();
            if matches!(state, ApprovalState::NoTrackerRevoked) {
                assert_eq!(*published, vec!["warning", "approved", "warning", "denied"]);
            } else {
                assert_eq!(*published, vec!["warning", "denied"]);
            }
            return;
        }
        ApprovalState::FreshApproval | ApprovalState::NoTrackerApproval => {
            let decision = request
                .review(
                    GuardianReviewReason::MissingScore,
                    /*async_approval*/ None,
                )
                .await;
            assert_eq!(decision, Some(ReviewDecision::Approved));
            assert_eq!(
                host.evidence_recorded.load(Ordering::SeqCst),
                matches!(state, ApprovalState::FreshApproval)
            );
            let mut published = host.published.lock().unwrap();
            published.push("tool result");
            assert_eq!(*published, vec!["warning", "approved", "tool result"]);
            return;
        }
        ApprovalState::RecoveredDenial => {
            let decision = request
                .review(
                    GuardianReviewReason::MissingScore,
                    /*async_approval*/ None,
                )
                .await;
            assert!(
                matches!(decision, Some(ReviewDecision::Denied { rejection })
                if rejection.contains("First denial"))
            );
            assert!(host.evidence_recorded.load(Ordering::SeqCst));
            return;
        }
    };
    let decision = request.review(
        GuardianReviewReason::MissingScore,
        Some(Box::pin(async {
            host.started.notified().await;
            if matches!(state, ApprovalState::Cancelled) {
                request.cancellation.cancel();
            }
            SCORED
        })),
    );
    tokio::pin!(decision);
    let decision = tokio::select! {
        biased;
        decision = &mut decision => decision,
        () = host.cleaning.notified() => panic!("async decision waited for the cancelled review to drain"),
    };
    assert_eq!(decision, Some(expected));
    assert_eq!(host.validations.load(Ordering::SeqCst), 1);
    host.cleaning.notified().await;
    assert!(!host.cleaned.load(Ordering::SeqCst));
    assert_eq!(runtime.tasks.len(), 1);
    runtime.tasks.close();
    host.cleanup.add_permits(/*n*/ 1);
    runtime.tasks.wait().await;
    assert!(host.cleaned.load(Ordering::SeqCst));
    assert!(!host.evidence_recorded.load(Ordering::SeqCst));
}
