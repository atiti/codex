//! Supplies host review preparation and context-dependent configuration.
//! Guardian's extension owns routing, execution, reporting and denial accounting.

#[path = "review_request.rs"]
mod request;
pub(super) use request::PreparedApproval;
pub(super) use request::ReviewApprovalBoundary;
pub(super) use request::ReviewAuthorization;
pub(crate) use request::ReviewEvidenceFence;

use crate::guardian_review::ReviewRetrieval;
use codex_analytics::GuardianApprovalRequestSource;
use codex_analytics::GuardianReviewAnalyticsResult;
use codex_core_plugins::PluginCommandAttribution;
use codex_features::Feature;
use codex_guardian_reviewer::GuardianAssessment;
use codex_guardian_reviewer::GuardianReviewError;
use codex_guardian_reviewer::GuardianReviewOutcome;
#[cfg(test)]
use codex_guardian_reviewer::GuardianReviewSessionLimits;
use codex_guardian_reviewer::ReviewDeadline;
use codex_guardian_reviewer::ReviewModel;
use codex_guardian_reviewer::run_before_review_deadline;
#[cfg(test)]
use codex_guardian_reviewer::run_with_retry;
use codex_login::AuthManager;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::openai_models::GuardianScope;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ReviewDecision;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::context::GuardianNodeReplPolicy;
use crate::context::GuardianReviewEvidence;
use crate::context_manager::ContextManager;
use crate::session::session::Session;

use super::ApprovalRequestReasons;
#[cfg(test)]
use super::GUARDIAN_REVIEW_TIMEOUT;
use super::GuardianApprovalRequest;
use super::GuardianReviewContext;
use super::GuardianReviewSessionManager;
use super::approval_request::format_guardian_action_pretty;
use super::approval_request::guardian_assessment_action;
use super::approval_request::guardian_request_target_item_id;
use super::approval_request::guardian_request_turn_id;
use super::approval_request::guardian_reviewed_action;
use super::review_session::GuardianReviewSessionParams;
use super::review_session::build_guardian_review_session_config;
use super::reviewer_profiles::ReviewerIdentity;
use super::reviewer_profiles::supports_subscription_profiles;

const GUARDIAN_PLUGIN_ATTRIBUTION_TIMEOUT: Duration = Duration::from_secs(5);

async fn plugin_attribution_for_guardian_request(
    context: &GuardianReviewContext,
    request: &GuardianApprovalRequest,
) -> Option<PluginCommandAttribution> {
    let turn = context.turn();
    match request {
        GuardianApprovalRequest::ExecCommand {
            environment_id,
            command,
            cwd,
            ..
        } => {
            let turn_environment =
                context
                    .environments()
                    .turn_environments()
                    .find(|environment| {
                        environment.selection.environment_id.as_str() == environment_id
                    })?;
            if turn_environment.environment().is_remote() {
                let file_system = turn_environment.environment().get_filesystem();
                turn.plugin_attribution_for_executor_command(command, cwd, file_system.as_ref())
                    .await
            } else {
                cwd.to_abs_path()
                    .ok()
                    .and_then(|cwd| turn.plugin_attribution_for_command(command, &cwd))
            }
        }
        _ => None,
    }
}

pub(crate) fn new_guardian_review_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) use codex_guardian_reviewer::routes_approval_policy_to_guardian;

#[derive(Clone)]
pub(crate) struct GuardianReviewOptions {
    /// Requires Guardian rather than a manual approval; cached evidence may still satisfy it.
    pub(crate) require_guardian: bool,
    pub(crate) plugin_attribution_override: Option<PluginCommandAttribution>,
    pub(crate) approval_request_source: GuardianApprovalRequestSource,
    pub(crate) external_cancel: Option<CancellationToken>,
    /// Escalate from extension fast approval to the synchronous Guardian reviewer.
    pub(crate) require_synchronous_review: bool,
}

pub(super) struct GuardianReviewSessionConfig {
    pub(super) spawn_config: crate::config::Config,
    pub(super) routed_auth_manager: Option<Arc<AuthManager>>,
    pub(super) reviewer_owner: Option<codex_login::AuthOwner>,
    pub(super) reviewer_static_credential: Option<codex_model_provider::StaticGuardianCredential>,
    pub(super) node_repl_policy: GuardianNodeReplPolicy,
    review_model: ReviewModel,
    deny_threshold_basis_points: Option<u16>,
    default_reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
}

/// Selects the thread's reviewer and leaves configuration resolution under the caller's deadline.
fn select_synchronous_reviewer<'a>(
    session: &'a Session,
    context: &'a GuardianReviewContext,
    reviewer: Option<&'a ReviewerIdentity>,
) -> Option<(
    Arc<GuardianReviewSessionManager>,
    impl Future<Output = anyhow::Result<GuardianReviewSessionConfig>>,
)> {
    Some((
        session.guardian_review_session()?,
        guardian_review_session_config(
            session,
            context,
            ReviewRetrieval::ConversationHistory,
            reviewer,
        ),
    ))
}

pub(super) async fn guardian_review_session_config(
    session: &Session,
    context: &GuardianReviewContext,
    retrieval: ReviewRetrieval,
    reviewer: Option<&ReviewerIdentity>,
) -> anyhow::Result<GuardianReviewSessionConfig> {
    let turn = context.turn();
    if !context.model_provider_owner_is_current() {
        anyhow::bail!("issuing provider credential owner changed before review");
    }
    let (provider_id, provider) = reviewer.map_or_else(
        || {
            (
                context.model_provider_id().to_owned(),
                Arc::clone(context.model_provider()),
            )
        },
        |reviewer| (reviewer.provider_id.clone(), Arc::clone(&reviewer.provider)),
    );
    let inference = super::GuardianInferenceContext::for_config(
        &turn.config,
        &session.services.thread_extension_data,
    )?;
    let effective_provider = inference
        .as_ref()
        .map_or(provider.as_ref(), |inference| inference.provider.as_ref());
    anyhow::ensure!(
        !super::review_session::uses_unverifiable_credentials(context.model_provider().info())
            && !super::review_session::uses_unverifiable_credentials(effective_provider.info()),
        "Guardian cannot verify the account for a provider with mutable external credentials"
    );
    let reviewer_owner = if let Some(reviewer) = reviewer {
        Some(reviewer.owner.clone())
    } else if codex_model_provider::provider_uses_first_party_auth_path(effective_provider.info())
        || effective_provider.runtime_auth().is_some()
    {
        Some(
            codex_model_provider::request_auth_owner(effective_provider)
                .filter(codex_login::AuthOwner::is_current)
                .ok_or_else(|| anyhow::anyhow!("reviewer credential owner is unavailable"))?,
        )
    } else {
        None
    };
    let reviewer_static_credential =
        codex_model_provider::StaticGuardianCredential::capture(effective_provider);
    if let Some(expected) = &reviewer_static_credential
        && provider_id == context.model_provider_id()
        && effective_provider.info() == context.model_provider().info()
        && context.static_guardian_credential() != Some(expected)
    {
        return Err(super::review_session::StaticGuardianReviewUnavailable.into());
    }
    let network_proxy = session.services.network_proxy.load_full();
    let live_network_config = match network_proxy.as_ref() {
        Some(network_proxy) => Some(network_proxy.proxy().current_cfg().await?),
        None => None,
    };
    let (review_model, guardian_model_info) =
        super::reviewer_config::resolve_review_model_with_provider(
            session,
            context,
            provider.as_ref(),
        )
        .await?;
    let reviewer_config = session
        .services
        .thread_extension_data
        .get::<codex_guardian_reviewer::ReviewerConfig<crate::config::Config>>()
        .ok_or_else(|| anyhow::anyhow!("Guardian reviewer configuration is not installed"))?;
    let model_messages = ResolvedModelMessages::from_model(&guardian_model_info);
    let mut routed_config = turn.config.as_ref().clone();
    let routed_auth_manager = if routed_config.guardian_model_provider.is_none() {
        routed_config.model_provider_id = provider_id;
        routed_config.model_provider = provider.info().clone();
        reviewer.map_or_else(
            || provider.auth_manager(),
            |reviewer| Some(Arc::clone(&reviewer.auth_manager)),
        )
    } else {
        None
    };
    let mut reviewer_config = (reviewer_config.0)(&routed_config)?;
    let (reasoning_summary, personality) = if let Some(inference) = &inference {
        inference.configure_reviewer(&mut reviewer_config);
        (Default::default(), None)
    } else {
        (context.reasoning_summary, context.personality)
    };
    let deny_threshold_basis_points = model_messages
        .auto_review()
        .deny_threshold_basis_points
        .filter(|_| reviewer_config.allows_guardian_threshold(guardian_model_info.origin));
    let mut spawn_config = build_guardian_review_session_config(
        reviewer_config,
        live_network_config,
        review_model.model.as_str(),
        review_model.reasoning_effort.clone(),
        reasoning_summary,
        personality,
        model_messages,
        deny_threshold_basis_points,
        retrieval,
    )?;
    if spawn_config.model_provider.tool_compatibility.is_some() {
        // Use the direct tool declarations required by the active provider.
        for feature in [
            Feature::CodeMode,
            Feature::CodeModeOnly,
            Feature::CodeModeHost,
        ] {
            spawn_config.features.disable(feature).map_err(|error| {
                anyhow::anyhow!(
                    "guardian review session could not disable incompatible `{}`: {error}",
                    feature.key()
                )
            })?;
        }
    }
    if context.model_info.computer_use_review_required() {
        spawn_config
            .features
            .enable(Feature::RetainClientDeveloperMessages)
            .map_err(|error| {
                anyhow::anyhow!(
                    "guardian review session could not preserve REPL developer policy: {error}"
                )
            })?;
    }
    if review_model.model != context.model_info.slug {
        spawn_config.model_context_window = None;
        spawn_config.model_auto_compact_token_limit = None;
    }
    anyhow::ensure!(
        context.model_provider_owner_is_current()
            && reviewer_owner
                .as_ref()
                .is_none_or(codex_login::AuthOwner::is_current),
        "reviewer credential owner changed during configuration"
    );
    Ok(GuardianReviewSessionConfig {
        spawn_config,
        routed_auth_manager,
        reviewer_owner,
        reviewer_static_credential,
        node_repl_policy: GuardianNodeReplPolicy::from_messages(model_messages),
        deny_threshold_basis_points,
        review_model,
        default_reasoning_effort: guardian_model_info.default_reasoning_level.clone(),
    })
}

struct ReviewAttemptOptions {
    reviewer: Option<ReviewerIdentity>,
    authorization: Option<ReviewAuthorization>,
    external_cancel: Option<CancellationToken>,
    deadline: ReviewDeadline,
}

/// A prepared action and the parent transcript to use as evidence for it.
pub(super) struct ReviewInput {
    pub(super) session: Arc<Session>,
    pub(super) context: GuardianReviewContext,
    pub(super) history: ContextManager,
    pub(super) request: GuardianApprovalRequest,
    pub(super) reasons: ApprovalRequestReasons,
}

impl ReviewInput {
    fn into_params(
        self,
        config: GuardianReviewSessionConfig,
        category: GuardianScope,
        options: ReviewAttemptOptions,
    ) -> GuardianReviewSessionParams {
        GuardianReviewSessionParams {
            parent_session: self.session,
            parent_history: self.history,
            parent_context: self.context,
            spawn_config: config.spawn_config,
            routed_auth_manager: config.routed_auth_manager,
            reviewer_owner: config.reviewer_owner,
            reviewer_static_credential: config.reviewer_static_credential,
            node_repl_policy: config.node_repl_policy,
            request: self.request,
            category,
            reasons: self.reasons,
            reviewer: options.reviewer,
            authorization: options.authorization,
            deny_threshold_basis_points: config.deny_threshold_basis_points,
            review_model: config.review_model,
            external_cancel: options.external_cancel,
            deadline: options.deadline,
        }
    }

    /// Assess the recorded call in a Guardian session separate from the actor.
    /// The parent can reuse that session across calls.
    /// The caller enforces the deadline and cancellation during setup.
    pub(super) async fn assess_with_transcript_reviewer(
        self,
        deadline: ReviewDeadline,
        cancellation: &CancellationToken,
    ) -> Result<GuardianAssessment, GuardianReviewError> {
        let (pool, config) =
            select_synchronous_reviewer(&self.session, &self.context, /*reviewer*/ None)
                .ok_or_else(|| {
                    GuardianReviewError::session(anyhow::anyhow!(
                        "Guardian reviewer is unavailable"
                    ))
                })?;
        let config = config.await.map_err(GuardianReviewError::prompt_build)?;
        let category = self.request.guardian_scope();
        let params = self.into_params(
            config,
            category,
            ReviewAttemptOptions {
                reviewer: None,
                authorization: None,
                external_cancel: Some(cancellation.clone()),
                deadline,
            },
        );
        let (outcome, _) = Box::pin(super::review_session::run_guardian_review_session(
            pool, params,
        ))
        .await;
        outcome.into_assessment()
    }
}

/// Runs the guardian in a locked-down reusable review session.
///
/// The guardian itself should not mutate state or trigger further approvals, so
/// it is pinned to a read-only sandbox with `approval_policy = never` and
/// nonessential agent features disabled. When the cached trunk session is idle,
/// later approvals append onto that same guardian conversation to preserve a
/// stable prompt-cache key. If the trunk is already busy, the review runs in an
/// ephemeral fork from the last committed trunk rollout so parallel approvals
/// do not block each other or mutate the cached thread. The trunk is recreated
/// when the effective review-session config changes, and any future compaction
/// must continue to preserve the guardian policy as exact top-level developer
/// context. It may still reuse the parent's managed-network allowlist for
/// read-only checks, but it intentionally runs without inherited exec-policy
/// rules.
async fn run_guardian_review_session_before_deadline(
    session: Arc<Session>,
    mut context: GuardianReviewContext,
    request: GuardianApprovalRequest,
    category: GuardianScope,
    reasons: ApprovalRequestReasons,
    options: ReviewAttemptOptions,
) -> (GuardianReviewOutcome, GuardianReviewAnalyticsResult) {
    if options
        .reviewer
        .as_ref()
        .is_some_and(|reviewer| !reviewer.is_current(context.turn()))
    {
        return (
            GuardianReviewOutcome::Error(GuardianReviewError::Cancelled),
            GuardianReviewAnalyticsResult::without_session(),
        );
    }
    let Some((pool, config)) =
        select_synchronous_reviewer(&session, &context, options.reviewer.as_ref())
    else {
        return (
            GuardianReviewOutcome::Error(GuardianReviewError::prompt_build(anyhow::anyhow!(
                "Guardian extension is not installed for this thread"
            ))),
            GuardianReviewAnalyticsResult::without_session(),
        );
    };
    let session_config = match run_before_review_deadline(
        options.deadline,
        options.external_cancel.as_ref(),
        config,
    )
    .await
    {
        Ok(Ok(session_config)) => session_config,
        Ok(Err(err)) => {
            return (
                GuardianReviewOutcome::Error(
                    super::review_session::reviewer_unavailability_reason(&err).map_or_else(
                        || GuardianReviewError::prompt_build(err),
                        |reason| GuardianReviewError::ReviewerUnavailable { reason },
                    ),
                ),
                GuardianReviewAnalyticsResult::without_session(),
            );
        }
        Err(outcome) => {
            return (
                outcome.into(),
                GuardianReviewAnalyticsResult::without_session(),
            );
        }
    };
    if let Some(reviewer) = &options.reviewer {
        if !reviewer.is_current(context.turn())
            || session_config.spawn_config.model_provider_id != reviewer.provider_id
            || session_config.spawn_config.model_provider.base_url
                != reviewer.provider.info().base_url
            || !supports_subscription_profiles(&session_config.spawn_config.model_provider)
        {
            return (
                GuardianReviewOutcome::Error(GuardianReviewError::Cancelled),
                GuardianReviewAnalyticsResult::without_session(),
            );
        }
        if reviewer.fallback {
            // Response IDs and connection affinity belong to the issuing account.
            context.parent_response = None;
        }
    }
    let input = ReviewInput {
        history: session.clone_history().await,
        session,
        context,
        request,
        reasons,
    };
    let params = input.into_params(session_config, category, options);
    let (session_outcome, session_analytics_result) = Box::pin(
        super::review_session::run_guardian_review_session(pool, params),
    )
    .await;

    (session_outcome.into(), session_analytics_result)
}

#[cfg(test)]
pub(super) async fn run_guardian_review_session_with_retry(
    session: Arc<Session>,
    context: impl Into<GuardianReviewContext>,
    request: GuardianApprovalRequest,
    reasons: ApprovalRequestReasons,
    external_cancel: Option<CancellationToken>,
    max_attempts: i64,
) -> (GuardianReviewOutcome, GuardianReviewAnalyticsResult) {
    run_guardian_review_session_with_retry_before_deadline(
        session,
        context,
        request,
        reasons,
        external_cancel,
        GuardianReviewSessionLimits {
            max_attempts,
            deadline: ReviewDeadline::from_timeout(Some(GUARDIAN_REVIEW_TIMEOUT)),
        },
    )
    .await
}

#[cfg(test)]
async fn run_guardian_review_session_with_retry_before_deadline(
    session: Arc<Session>,
    context: impl Into<GuardianReviewContext>,
    request: GuardianApprovalRequest,
    reasons: ApprovalRequestReasons,
    external_cancel: Option<CancellationToken>,
    limits: GuardianReviewSessionLimits,
) -> (GuardianReviewOutcome, GuardianReviewAnalyticsResult) {
    let context = context.into();
    let (outcome, analytics, _) = run_with_retry(
        limits,
        external_cancel.as_ref(),
        /*telemetry*/ None,
        |deadline| {
            let attempt = run_guardian_review_session_before_deadline(
                Arc::clone(&session),
                context.clone(),
                request.clone(),
                request.guardian_scope(),
                reasons.clone(),
                ReviewAttemptOptions {
                    reviewer: None,
                    authorization: None,
                    external_cancel: external_cancel.clone(),
                    deadline,
                },
            );
            async move {
                let (outcome, analytics) = attempt.await;
                (outcome, analytics, None::<()>)
            }
        },
    )
    .await;
    (outcome, analytics)
}
