//! Hosts approval decisions and the isolated synchronous reviewer.
//! The extension chooses policy and evidence; core enforces permissions and mandatory
//! review requirements. Each approval retains its issuing context and cancellation.

mod approval_request;
mod coverage;
mod decision;
mod input_budget;
mod permissions;
mod prompt;
pub(crate) use input_budget::PendingReviewContext;
pub(crate) use input_budget::check_pending as check_pending_guardian_input;
pub(crate) use input_budget::finalize as finalize_guardian_input;
pub(crate) use input_budget::should_compact as should_compact_guardian_input;
pub(crate) use permissions::for_tool as tool_permission_context;
mod recorded_tool_call;
pub(crate) use recorded_tool_call::review_tool_call;
mod request_budget;
pub(crate) use request_budget::ExhaustedReviewBudget;
pub(crate) use request_budget::prepare_prompt as prepare_guardian_prompt;
mod response_resampling;
pub(crate) use response_resampling::ResponseResampling;
mod async_route;
mod inference;
pub use async_route::GuardianAsyncBridge;
pub use async_route::GuardianAsyncRoute;
mod review;
mod review_session;
mod reviewer_config;
mod reviewer_profiles;
pub use inference::GuardianInferenceContext;
pub(crate) use inference::GuardianReviewerInference;
pub use reviewer_config::guardian_policy_model;
pub(crate) use reviewer_config::resolve_review_model;
pub(crate) use reviewer_profiles::GuardianReviewerProfile;
pub(crate) use reviewer_profiles::GuardianReviewerProfiles;
mod routing;
pub(crate) use routing::ParentResponse;
#[cfg(test)]
#[path = "bridge_binding_tests.rs"]
mod bridge_binding_tests;
pub(crate) use crate::client::GuardianBridgeReviewUnavailable;
pub(crate) use routing::PendingReviewRouting;
mod runtime;
mod score_authorization;
pub use score_authorization::ScoreAuthorization;
pub(crate) use score_authorization::ServingAssessment;
#[cfg(test)]
pub(crate) mod test_host;
#[cfg(test)]
pub(crate) mod tool_owner_test_support;

use codex_model_provider::SharedModelProvider;
use codex_protocol::RequestCountry;
use codex_protocol::items::ModelInvocationContext;
use codex_protocol::openai_models::CatalogModel;
use std::sync::Arc;

use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;

use crate::agents_md::LoadedAgentsMd;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::session::step_context::StepContext;
use crate::session::step_settings::ResolvedStepSettings;
use crate::session::turn_context::TurnContext;
use crate::tools::sandboxing::ApprovalRequestReasons;

pub(crate) use approval_request::GuardianApprovalRequest;
pub(crate) use approval_request::GuardianMcpAnnotations;
pub(crate) use approval_request::GuardianNetworkAccessTrigger;
#[cfg(test)]
pub(crate) use approval_request::guardian_approval_request_to_json;
pub(crate) use codex_guardian_reviewer::guardian_truncate_text;
pub(crate) use codex_guardian_reviewer::is_basic_session_source;
pub(crate) use decision::decide_approval;
pub(crate) use decision::spawn_approval_decision;
pub(crate) use review::GuardianReviewOptions;
#[cfg(test)]
pub(crate) use review::ReviewEvidenceFence;
pub(crate) use review::new_guardian_review_id;
pub(crate) use review::routes_approval_policy_to_guardian;
pub use review_session::GuardianReviewHistoryFork;
pub use review_session::GuardianReviewSession;
pub(crate) use review_session::GuardianReviewSessionManager;
pub use review_session::GuardianReviewState;
pub use review_session::PreparedGuardianContext;
pub use review_session::prepare_review_prewarm;

pub(crate) use codex_guardian_reviewer::prompt_cache_key_override_for_review_session;
pub(crate) use runtime::ReviewAction;
pub(crate) use runtime::from_approval_action;

pub(crate) use codex_guardian_reviewer::GUARDIAN_REVIEWER_NAME;
pub(crate) use codex_guardian_reviewer::REVIEW_TIMEOUT as GUARDIAN_REVIEW_TIMEOUT;
pub(crate) const AUTO_REVIEW_DENIED_ACTION_APPROVAL_DEVELOPER_PREFIX: &str =
    codex_guardian_context::MANUAL_APPROVAL_DEVELOPER_PREFIX;
const GUARDIAN_MAX_TOOL_ENTRY_TOKENS: usize = {
    const PROFILE: &codex_guardian_context::ContextProfile =
        &codex_guardian_context::ContextProfile::synchronous();
    PROFILE.transcript.entry_limits.tool_tokens
};
pub(crate) const GUARDIAN_MAX_ROOT_MESSAGE_TOKENS: usize = 900;
pub(crate) use codex_guardian_reviewer::GUARDIAN_MAX_NODE_REPL_TOOL_RESULT_TOKENS;

/// Evidence from the issuing MCP binding. The declaration is only for Responses replay.
#[derive(Clone)]
pub(crate) struct EncryptedMcpCall {
    pub(crate) call: Arc<codex_protocol::models::ResponseItem>,
    pub(crate) connector_id: Option<String>,
    pub(crate) declaration: Arc<codex_tools::ResponsesApiNamespace>,
}

/// Captures review inputs from the issuing step without retaining its MCP bindings or tool router.
/// Background network approvals and Unix interception use the active task's resolved settings.
/// Startup reviewer prewarming intentionally uses turn-only inputs because it has no issuing step.
///
/// MCP elicitations use their live invocation's issuing step when available, otherwise turn inputs.
#[derive(Clone)]
pub(crate) struct GuardianReviewContext {
    /// The approval ID assigned during preparation. Direct transcript replays have none.
    review_id: Option<String>,
    /// Parent evidence supplied for a direct review of recorded worker history.
    root_evidence: Option<Arc<codex_app_server_protocol::GuardianRootEvidence>>,
    pub(crate) request_country: RequestCountry,
    pub(crate) serving_assessment: Option<Arc<ServingAssessment>>,
    /// Observational serving probe; never an approval decision.
    pub(crate) guardian_probe: Option<bool>,
    hook_rewrote_input: bool,
    /// Response ID and connection affinity captured for the action being reviewed.
    pub(crate) parent_response: Option<Arc<ParentResponse>>,
    issuing_bridge_endpoint: Option<crate::client::GuardianBridgeEndpoint>,
    static_guardian_credential: Option<codex_model_provider::StaticGuardianCredential>,
    /// A host-verified, still-running tool invocation that requested this nested review.
    pub(crate) enclosing_invocation_id: Option<String>,
    pub(crate) encrypted_mcp_call: Option<EncryptedMcpCall>,
    turn: Arc<TurnContext>,
    /// Provider and account captured with the issuing step.
    model_provider: SharedModelProvider,
    model_provider_id: String,
    model_provider_owner: Option<codex_login::AuthOwner>,
    /// Analytics lineage of the action, which can come from an earlier turn.
    reviewed_action_root_turn_id: Option<String>,
    review_execution: Option<codex_direct_tool_timing::ReviewExecution>,
    environments: TurnEnvironmentSnapshot,
    project_instructions: Option<Arc<LoadedAgentsMd>>,
    // Model and reasoning inputs are carried for the follow-up Guardian and V2 migrations.
    pub(crate) model_info: Arc<CatalogModel>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) reasoning_summary: ReasoningSummary,
    pub(crate) personality: Option<Personality>,
    pub(crate) approval_policy: AskForApproval,
    pub(crate) approvals_reviewer: ApprovalsReviewer,
}

impl GuardianReviewContext {
    /// Keep the issuing instructions across retries even if a later turn selects other environments.
    async fn capture_project_instructions(&mut self, session: &crate::session::session::Session) {
        if self.project_instructions.is_none() {
            self.project_instructions = session
                .services
                .agents_md_manager
                .project_snapshot(&self.turn.config, &self.environments)
                .await;
        }
    }

    pub(crate) fn model_context(&self) -> ModelInvocationContext {
        ModelInvocationContext {
            model_slug: self.model_info.slug.clone(),
            reasoning_effort: self
                .reasoning_effort
                .as_ref()
                .or(self.model_info.default_reasoning_level.as_ref())
                .map(ToString::to_string),
        }
    }

    pub(crate) fn from_resolved_settings(
        turn: Arc<TurnContext>,
        settings: &ResolvedStepSettings,
        environments: &TurnEnvironmentSnapshot,
        reviewed_action_root_turn_id: Option<String>,
    ) -> Self {
        let (model_provider_id, model_provider) = turn.model_provider_route();
        Self {
            reviewed_action_root_turn_id,
            review_id: None,
            request_country: settings.request_country().clone(),
            serving_assessment: None,
            guardian_probe: None,
            hook_rewrote_input: false,
            review_execution: None,
            root_evidence: None,
            enclosing_invocation_id: None,
            encrypted_mcp_call: None,
            parent_response: turn.extension_data.get::<ParentResponse>(),
            issuing_bridge_endpoint: None,
            static_guardian_credential: None,
            environments: environments.clone(),
            project_instructions: None,
            model_info: Arc::clone(&settings.model_info),
            reasoning_effort: settings.reasoning_effort().cloned(),
            reasoning_summary: settings.reasoning_summary,
            personality: settings.personality(),
            approval_policy: settings.approval_policy(),
            approvals_reviewer: settings.approvals_reviewer(),
            model_provider_owner: async_route::verified_owner(&model_provider),
            model_provider,
            model_provider_id,
            turn,
        }
    }

    pub(crate) fn turn(&self) -> &Arc<TurnContext> {
        &self.turn
    }

    pub(crate) fn model_provider(&self) -> &SharedModelProvider {
        &self.model_provider
    }

    pub(crate) fn model_provider_owner_is_current(&self) -> bool {
        self.model_provider_owner
            .as_ref()
            .is_none_or(codex_login::AuthOwner::is_current)
            && self
                .static_guardian_credential
                .as_ref()
                .is_none_or(|credential| credential.is_current(self.model_provider.as_ref()))
    }

    pub(crate) fn static_guardian_credential(
        &self,
    ) -> Option<&codex_model_provider::StaticGuardianCredential> {
        self.static_guardian_credential.as_ref()
    }

    pub(crate) fn bridge_review_binding(
        &self,
        parent_thread: codex_protocol::ThreadId,
        reviewer_id: &str,
        reviewer: &codex_model_provider_info::ModelProviderInfo,
    ) -> Result<Option<crate::client::GuardianBridgeReviewBinding>, GuardianBridgeReviewUnavailable>
    {
        use crate::client::GuardianBridgeEndpoint;
        let actor = self.model_provider().info();
        let actor_is_bridge = GuardianBridgeEndpoint::is_expected(self.model_provider_id(), actor);
        let same_route = GuardianBridgeEndpoint::same_configured_route(actor, reviewer);
        if !GuardianBridgeEndpoint::is_expected(reviewer_id, reviewer)
            && !(actor_is_bridge && same_route)
        {
            return Ok(None);
        }
        if !actor_is_bridge || !same_route {
            return Err(GuardianBridgeReviewUnavailable);
        }
        if GuardianBridgeEndpoint::from_provider(reviewer).as_ref()
            != self.issuing_bridge_endpoint.as_ref()
        {
            return Err(GuardianBridgeReviewUnavailable);
        }
        self.actor_bridge_binding(parent_thread)
    }

    pub(crate) fn actor_bridge_binding(
        &self,
        parent_thread: codex_protocol::ThreadId,
    ) -> Result<Option<crate::client::GuardianBridgeReviewBinding>, GuardianBridgeReviewUnavailable>
    {
        use crate::client::GuardianBridgeEndpoint;
        use crate::client::GuardianBridgeReviewBinding;

        let actor = self.model_provider().info();
        if !GuardianBridgeEndpoint::is_expected(self.model_provider_id(), actor) {
            return Ok(None);
        }
        let endpoint = self
            .issuing_bridge_endpoint
            .as_ref()
            .filter(|endpoint| {
                GuardianBridgeEndpoint::from_provider(actor).as_ref() == Some(*endpoint)
            })
            .ok_or(GuardianBridgeReviewUnavailable)?;
        let response = self
            .parent_response
            .as_ref()
            .ok_or(GuardianBridgeReviewUnavailable)?;
        GuardianBridgeReviewBinding::new(endpoint.clone(), parent_thread, &response.id).map(Some)
    }

    /// Reviews a request raised by a running tool call on the route and account that issued
    /// the call. Approval settings and environments stay as resolved by the caller.
    pub(crate) fn adopt_issuer(&mut self, issuer: Self) {
        self.model_provider = issuer.model_provider;
        self.model_provider_id = issuer.model_provider_id;
        self.model_provider_owner = issuer.model_provider_owner;
        self.parent_response = issuer.parent_response;
        self.issuing_bridge_endpoint = issuer.issuing_bridge_endpoint;
        self.static_guardian_credential = issuer.static_guardian_credential;
        self.model_info = issuer.model_info;
        self.reasoning_effort = issuer.reasoning_effort;
        self.reasoning_summary = issuer.reasoning_summary;
    }

    pub(crate) fn model_provider_id(&self) -> &str {
        &self.model_provider_id
    }

    pub(crate) fn environments(&self) -> &TurnEnvironmentSnapshot {
        &self.environments
    }
}

impl From<&Arc<StepContext>> for GuardianReviewContext {
    fn from(step: &Arc<StepContext>) -> Self {
        Self {
            review_id: None,
            request_country: step.settings.request_country().clone(),
            serving_assessment: step.serving_assessment.clone(),
            guardian_probe: step.guardian_probe,
            hook_rewrote_input: step.hook_rewrote_input,
            review_execution: None,
            root_evidence: None,
            enclosing_invocation_id: None,
            encrypted_mcp_call: None,
            parent_response: step.issuing_response.clone(),
            issuing_bridge_endpoint: step.issuing_bridge_endpoint.clone(),
            static_guardian_credential: step.static_guardian_credential.clone(),
            turn: Arc::clone(&step.turn),
            model_provider: Arc::clone(&step.model_provider),
            model_provider_id: step.model_provider_id.clone(),
            model_provider_owner: step
                .model_provider_owner
                .clone()
                .filter(|_| async_route::tracks_managed_owner(&step.model_provider)),
            reviewed_action_root_turn_id: step.turn.turn_metadata_state.root_turn_id(),
            environments: step.environments.clone(),
            project_instructions: Some(step.loaded_agents_md.clone().unwrap_or_default()),
            model_info: Arc::clone(&step.settings.model_info),
            reasoning_effort: step.settings.reasoning_effort().cloned(),
            reasoning_summary: step.settings.reasoning_summary,
            personality: step.settings.personality(),
            approval_policy: step.settings.approval_policy(),
            approvals_reviewer: step.settings.approvals_reviewer(),
        }
    }
}

impl From<Arc<TurnContext>> for GuardianReviewContext {
    fn from(turn: Arc<TurnContext>) -> Self {
        let (model_provider_id, model_provider) = turn.model_provider_route();
        Self {
            review_id: None,
            request_country: turn.initial_settings.request_country().clone(),
            serving_assessment: None,
            guardian_probe: None,
            hook_rewrote_input: false,
            review_execution: None,
            root_evidence: None,
            enclosing_invocation_id: None,
            encrypted_mcp_call: None,
            parent_response: turn.extension_data.get::<ParentResponse>(),
            issuing_bridge_endpoint: None,
            static_guardian_credential: None,
            environments: turn.initial_environments.clone(),
            project_instructions: None,
            model_info: Arc::clone(turn.model_info()),
            reasoning_effort: turn.reasoning_effort().cloned(),
            reasoning_summary: turn.reasoning_summary(),
            personality: turn.personality(),
            approval_policy: turn.approval_policy(),
            approvals_reviewer: turn.config.approvals_reviewer,
            reviewed_action_root_turn_id: turn.turn_metadata_state.root_turn_id(),
            model_provider_owner: async_route::verified_owner(&model_provider),
            model_provider,
            model_provider_id,
            turn,
        }
    }
}

impl From<&Arc<TurnContext>> for GuardianReviewContext {
    fn from(turn: &Arc<TurnContext>) -> Self {
        Self::from(Arc::clone(turn))
    }
}

#[cfg(test)]
use approval_request::guardian_assessment_action;
#[cfg(test)]
use codex_guardian_reviewer::GuardianReviewOutcome;
#[cfg(test)]
use prompt::GuardianPromptMode;
#[cfg(test)]
use prompt::GuardianTranscriptCursor;
#[cfg(test)]
use prompt::build_guardian_prompt_items;
#[cfg(test)]
use prompt::collect_guardian_prompt_items_with_parent_turn;
#[cfg(test)]
use review::run_guardian_review_session_with_retry as run_guardian_review_session_for_test;
#[cfg(test)]
use review_session::build_guardian_review_session_config as build_guardian_review_session_config_for_test;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "decision_timing_tests.rs"]
mod decision_timing_tests;
