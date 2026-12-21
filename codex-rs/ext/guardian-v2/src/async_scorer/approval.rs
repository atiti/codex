//! Owns approval routing and the choice between cached evidence and a fresh assessment.
//! Registration does not depend on the async scorer starting successfully.
//! Tool-linked approvals never reuse a score from a later action.

use super::authorization::ScoreAuthorization;
use super::config::GuardianV2Config;
use super::conversation::ConversationBackend;
use super::metrics::TOOL_CALL_LAG_METRIC;
use super::metrics::record_fast_decision;
use super::parent_compaction::requires_synchronous_review;
use super::score::CachedScore;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_extension_api::ApprovalDecision;
use codex_extension_api::ApprovalDecisionFreshness;
use codex_extension_api::ApprovalDecisionInput;
use codex_extension_api::ApprovalReviewContributor;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionMetrics;
use codex_protocol::approvals::GuardianReviewReason;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::mcp::is_node_repl_backed_connector;
use codex_protocol::openai_models::GuardianModelPolicy;
use codex_protocol::openai_models::GuardianReviewMode;
use codex_protocol::openai_models::GuardianScope;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::TruncationPolicy;
use std::sync::Arc;
use std::sync::Weak;

type DecisionWithFreshness = (ApprovalDecision, Option<ApprovalDecisionFreshness>);

pub(super) struct GuardianApprovalReviewer {
    pub(super) thread_manager: Weak<ThreadManager>,
}

impl ApprovalReviewContributor for GuardianApprovalReviewer {
    fn decide<'a>(
        &'a self,
        input: &'a ApprovalDecisionInput<'_>,
    ) -> ExtensionFuture<'a, Option<ApprovalDecision>> {
        Box::pin(async move {
            let (decision, freshness) = self.decide_with_freshness(input).await?;
            Some(if freshness.is_none_or(|is_current| is_current()) {
                decision
            } else {
                ApprovalDecision::Reviewed(codex_protocol::protocol::ReviewDecision::Abort)
            })
        })
    }

    fn decide_with_freshness<'a>(
        &'a self,
        input: &'a ApprovalDecisionInput<'_>,
    ) -> ExtensionFuture<'a, Option<DecisionWithFreshness>> {
        Box::pin(async move {
            // If the scorer is unavailable, the reviewer extension runs its synchronous fallback.
            let manager = self.thread_manager.upgrade()?;
            let Ok(thread) = manager.get_thread(input.thread_id).await else {
                record_fast_decision(input.metrics.as_deref(), "deferred", "scoring_failure");
                return None;
            };
            let config = input.turn_store.get::<codex_core::config::Config>()?;
            Some(self.decide_request(&thread, input, &config).await)
        })
    }
}

impl GuardianApprovalReviewer {
    #[tracing::instrument(skip_all, fields(approval_id = input.approval_id))]
    async fn decide_request(
        &self,
        thread: &Arc<CodexThread>,
        input: &ApprovalDecisionInput<'_>,
        config: &codex_core::config::Config,
    ) -> DecisionWithFreshness {
        if input.full_access {
            return (ApprovalDecision::Allow, None);
        }
        if !input.require_guardian
            && (input.approvals_reviewer == ApprovalsReviewer::User
                || !matches!(
                    input.approval_policy,
                    AskForApproval::OnRequest | AskForApproval::Granular(_)
                ))
        {
            return (ApprovalDecision::AskUser, None);
        }
        let model = input
            .thread_store
            .get::<codex_protocol::openai_models::ModelInfo>();
        let has_explicit_guardian_provider = config.guardian_model_provider.is_some();
        let backend = ConversationBackend::for_turn(input.thread_store, input.turn_store);
        let classifier_model = backend
            .as_ref()
            .map_or(super::sampler::MODEL, |backend| backend.sampler.model());
        let guardian_classifier_result = GuardianV2Config::explicit_guardian_classifier_model(
            config,
            input.thread_store,
            classifier_model,
        )
        .await;
        let guardian_config = input
            .thread_store
            .get::<GuardianV2Config>()
            .map(|config| (*config).clone())
            .map_or_else(|| GuardianV2Config::resolve(config), Ok)
            .and_then(|config| match &guardian_classifier_result {
                Ok(Some(model)) => config.with_classifier_defaults(Some(model)),
                Ok(None) => Ok(config),
                Err(error) => Err(error.clone()),
            })
            .ok();
        let guardian_classifier_model = guardian_classifier_result.ok().flatten();
        let review_scope_model = if has_explicit_guardian_provider {
            guardian_classifier_model.as_deref()
        } else {
            model.as_deref()
        };
        let requirements = config.config_layer_stack.requirements();
        let mut policy = guardian_config.as_ref().map_or_else(
            || {
                codex_config::GuardianPolicyLoader::new(Some(
                    &codex_features::FeatureToml::Enabled(true),
                ))
                .resolve(review_scope_model, requirements)
            },
            |config| config.policy_for_model(review_scope_model, requirements),
        );
        if has_explicit_guardian_provider {
            if guardian_config.is_none() {
                policy.disable_scoring();
            }
            requirements.constrain_guardian_policy(
                &mut policy,
                model.as_ref().map(|model| model.slug.as_str()),
            );
        }
        // Live mandatory restrictions may harden the turn's captured policy.
        thread
            .config()
            .await
            .config_layer_stack
            .requirements()
            .constrain_guardian_policy(
                &mut policy,
                model.as_ref().map(|model| model.slug.as_str()),
            );
        let mode = policy.review_mode(input.category);
        if mode != GuardianReviewMode::Adaptive {
            record_fast_decision(input.metrics.as_deref(), "deferred", "out_of_scope");
        }
        if mode == GuardianReviewMode::Disabled && !input.require_guardian {
            return (ApprovalDecision::AskUser, None);
        }
        let binding_matches = backend.as_ref().is_some_and(|backend| {
            backend.accepts_binding(input.synchronous_reviewer.guardian_provider_binding())
        });
        let adaptive = mode == GuardianReviewMode::Adaptive && !input.require_fresh_review;
        if adaptive && let Some(metrics) = input.metrics.as_deref() {
            metrics.counter("codex.guardian_v2.adaptive_review", /*inc*/ 1, &[]);
        }
        let reason = if input.require_fresh_review {
            GuardianReviewReason::FreshRequired
        } else if !adaptive {
            GuardianReviewReason::Policy
        } else if let Some(cache) = backend.as_ref().filter(|_| binding_matches) {
            match (
                input.permissions,
                input.serving_assessment,
                guardian_config.as_ref(),
            ) {
                (None, _, _) => {
                    record_fast_decision(
                        input.metrics.as_deref(),
                        "deferred",
                        "permission_resolution_error",
                    );
                    GuardianReviewReason::AuthorizationChanged
                }
                (Some(_), Some(true), _) => GuardianReviewReason::ElevatedRisk,
                (Some(_), Some(false), _) => {
                    let history = thread.conversation_history_snapshot().await;
                    if requires_synchronous_review(history.as_ref()) {
                        GuardianReviewReason::IncompatibleCompaction
                    } else if let Some(approval) =
                        allow_with_freshness(thread, input, cache, /*score*/ None).await
                    {
                        return approval;
                    } else {
                        GuardianReviewReason::AuthorizationChanged
                    }
                }
                (Some(permissions), None, Some(config)) => {
                    match cached_evidence(
                        thread,
                        input,
                        cache,
                        permissions,
                        config,
                        &policy,
                        input.metrics.as_deref(),
                    )
                    .await
                    {
                        Ok(score) => {
                            if let Some(approval) =
                                allow_with_freshness(thread, input, cache, Some(score)).await
                            {
                                return approval;
                            }
                            GuardianReviewReason::AuthorizationChanged
                        }
                        Err(reason) => reason,
                    }
                }
                (Some(_), None, None) => {
                    record_fast_decision(input.metrics.as_deref(), "deferred", "scoring_failure");
                    GuardianReviewReason::ScoringFailure
                }
            }
        } else {
            GuardianReviewReason::AuthorizationChanged
        };
        tracing::debug!(
            decision_source = "synchronous_assessment",
            ?reason,
            "reviewing approval"
        );
        if let Some(metrics) = input.metrics.as_deref() {
            metrics.counter(
                "codex.guardian.review.route",
                /*inc*/ 1,
                &[
                    (
                        "route",
                        if input.serving_assessment.is_some() {
                            "serving_assessment"
                        } else if adaptive {
                            "async_fallback"
                        } else {
                            "required_sync"
                        },
                    ),
                    ("reason", reason.into()),
                ],
            );
        }
        match input
            .synchronous_reviewer
            // Once synchronous review begins, it owns this decision. Any
            // concurrent score can still serve subsequent eligible actions.
            .review(reason, /*async_approval*/ None)
            .await
        {
            Some(decision) => (ApprovalDecision::Reviewed(decision), None),
            None => (ApprovalDecision::AskUser, None),
        }
    }
}

async fn allow_with_freshness(
    thread: &Arc<CodexThread>,
    input: &ApprovalDecisionInput<'_>,
    cache: &Arc<ConversationBackend>,
    score: Option<CachedScore>,
) -> Option<DecisionWithFreshness> {
    // The bridge is the authority on the receipt's credential generation.
    // Once this last async check completes, the common reviewer synchronously
    // validates native authority and consumes the exact backend/score guard.
    if !cache.sampler.verify_issuing_bridge().await
        || !cache.accepts_binding(input.synchronous_reviewer.guardian_provider_binding())
    {
        return None;
    }
    let thread = Arc::clone(thread);
    let cache = Arc::clone(cache);
    let binding = input
        .synchronous_reviewer
        .guardian_provider_binding()
        .cloned();
    let call_id = input.tool_call_id.map(str::to_owned);
    let is_current = move || {
        // The callback is consumed at the final decision boundary. A new
        // classifier may use the same provider binding or turn marker.
        cache.is_current_for_thread(thread.thread_extension_data())
            && score.is_none_or(|expected| cache.progress.inspect(call_id.as_deref()) == expected)
            && cache.accepts_binding(binding.as_ref())
    };
    Some((ApprovalDecision::Allow, Some(Box::new(is_current))))
}

/// Returns success only for cached evidence eligible at the initial decision.
async fn cached_evidence(
    thread: &CodexThread,
    input: &ApprovalDecisionInput<'_>,
    cache: &ConversationBackend,
    permissions: &codex_guardian_context::PermissionContext,
    config: &GuardianV2Config,
    policy: &GuardianModelPolicy,
    metrics: Option<&dyn ExtensionMetrics>,
) -> Result<CachedScore, GuardianReviewReason> {
    let store = input.thread_store;
    // Elicitations and intercepted execs can expand beyond the original scored action.
    let action = codex_guardian_context::action_for_review(input.action.clone());
    let max_action_bytes = TruncationPolicy::Tokens(config.max_action_tokens).byte_budget();
    let action_fits = serde_json::to_string_pretty(&action)
        .is_ok_and(|action| action.len().saturating_add(1) <= max_action_bytes);
    let permitted = constrained_live_policy(thread, store, policy).await;
    let history = thread.conversation_history_snapshot().await;
    let cached = cache.progress.inspect(input.tool_call_id);
    if let Some(metrics) = metrics {
        metrics.counter(
            "codex.guardian_v2.score_readiness",
            /*inc*/ 1,
            &[(
                "ready",
                if cached.action_risk.is_some() {
                    "true"
                } else {
                    "false"
                },
            )],
        );
    }
    if !action_fits || cached.oversized {
        record_fast_decision(metrics, "deferred", "scoring_failure");
        return Err(GuardianReviewReason::ScoringFailure);
    }
    if requires_synchronous_review(history.as_ref()) {
        record_fast_decision(metrics, "deferred", "incompatible_compaction");
        return Err(GuardianReviewReason::IncompatibleCompaction);
    }
    let action = input.action;
    if input.category == GuardianScope::ComputerUse
        && policy.allows_initial_cua_call()
        && matches!(
            action.get("tool_name").and_then(serde_json::Value::as_str),
            Some("js" | "browser_js")
        )
        && is_node_repl_backed_connector(
            action
                .get("server")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
            action
                .get("connector_id")
                .and_then(serde_json::Value::as_str),
        )
        && cached.js_executions == 1
    {
        if !permitted.allows_initial_cua_call()
            || permitted.review_mode(input.category) != GuardianReviewMode::Adaptive
        {
            return Err(GuardianReviewReason::Policy);
        }
        if !cache.accepts_binding(input.synchronous_reviewer.guardian_provider_binding()) {
            return Err(GuardianReviewReason::AuthorizationChanged);
        }
        record_fast_decision(metrics, "approved", "initial_cua_call");
        return Ok(cached);
    }
    let Ok(current) = ScoreAuthorization::current(thread, permissions).await else {
        record_fast_decision(metrics, "deferred", "root_evidence_unavailable");
        return Err(GuardianReviewReason::AuthorizationChanged);
    };
    // Classification may publish or fail while authorization and live policy are collected.
    let permitted = constrained_live_policy(thread, store, policy).await;
    let cached = cache.progress.inspect(input.tool_call_id);
    if let Some(metrics) = metrics
        && let Some(sampled_at) = cached.sampled_at
    {
        // Age of the sampled input, including inference time; not time since publication.
        let age = std::time::SystemTime::now()
            .duration_since(sampled_at)
            .unwrap_or_default();
        metrics.histogram(
            "codex.guardian_v2.score_age_ms",
            i64::try_from(age.as_millis()).unwrap_or(i64::MAX),
            &[],
        );
    }
    if cached.oversized {
        record_fast_decision(metrics, "deferred", "scoring_failure");
        return Err(GuardianReviewReason::ScoringFailure);
    }
    // Root omissions remain visible to the classifier but do not veto a matching cached score.
    if !current.local.retained_context_complete {
        record_fast_decision(metrics, "deferred", "incomplete_authorization");
        return Err(GuardianReviewReason::Policy);
    }
    let lag = cached.lag;
    if let Some(metrics) = metrics {
        metrics.histogram(
            TOOL_CALL_LAG_METRIC,
            i64::try_from(lag).unwrap_or(i64::MAX),
            &[],
        );
    }
    // Reuse the latest thread score within the lag limit, even across categories
    // and while the current action's async score is still in flight.
    let (reason, label) = match cached.action_risk {
        None if cached.has_unscored_failure => {
            (GuardianReviewReason::ScoringFailure, "scoring_failure")
        }
        None => (GuardianReviewReason::MissingScore, "missing_score"),
        _ if lag > config.max_tool_call_lag => {
            if let Some(metrics) = metrics {
                metrics.counter(
                    super::metrics::REVIEW_FALLBACK_METRIC,
                    /*inc*/ 1,
                    &[("fallback_reason", "score_lag")],
                );
            }
            (GuardianReviewReason::StaleScore, "stale_score")
        }
        _ if cached.has_unscored_failure => {
            (GuardianReviewReason::ScoringFailure, "scoring_failure")
        }
        Some(score) if score < config.review_threshold => {
            if cached.authorization.as_ref() != Some(&current) {
                (
                    GuardianReviewReason::AuthorizationChanged,
                    "authorization_changed",
                )
            } else if input.tool_call_id.is_some() && !cached.score_at_or_before_action {
                // Apply action ordering to both initial and pending approvals. Intercepted
                // actions without a tool-call ID retain their existing thread-level checks.
                (GuardianReviewReason::MissingScore, "missing_score")
            } else {
                // A pending review can receive a late score after requirements tighten.
                if permitted.review_mode(input.category) != GuardianReviewMode::Adaptive {
                    return Err(GuardianReviewReason::Policy);
                }
                if !cache.accepts_binding(input.synchronous_reviewer.guardian_provider_binding()) {
                    return Err(GuardianReviewReason::AuthorizationChanged);
                }
                record_fast_decision(metrics, "approved", "low_risk");
                return Ok(cached);
            }
        }
        Some(score) if score >= config.review_threshold => {
            (GuardianReviewReason::ElevatedRisk, "elevated_risk")
        }
        Some(_) => (GuardianReviewReason::InvalidScore, "invalid_score"),
    };
    tracing::debug!(
        approval_id = input.approval_id,
        fallback_reason = label,
        "requesting synchronous review"
    );
    record_fast_decision(metrics, "deferred", label);
    Err(reason)
}

async fn constrained_live_policy(
    thread: &CodexThread,
    store: &ExtensionData,
    policy: &GuardianModelPolicy,
) -> GuardianModelPolicy {
    let mut permitted = policy.clone();
    thread
        .config()
        .await
        .config_layer_stack
        .requirements()
        .constrain_guardian_policy(
            &mut permitted,
            store
                .get::<codex_protocol::openai_models::ModelInfo>()
                .as_ref()
                .map(|model| model.slug.as_str()),
        );
    permitted
}
