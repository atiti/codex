//! Request-scoped approval decisions. A review only satisfies the review gate; the host enforces permissions.

use std::sync::Arc;
use tokio::sync::watch;

use codex_guardian_context::CachedApprovalContext;
use codex_protocol::ThreadId;

use crate::ExtensionData;

/// Host-owned identity for the reviewer provider and credential owner.
/// A clone retains identity; a new provider or account must receive a new binding.
/// The validity callback must return false when credential ownership changes or is unknown.
#[derive(Clone)]
pub struct GuardianProviderBinding {
    retired: Arc<watch::Sender<bool>>,
    valid: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl GuardianProviderBinding {
    /// Construct a new binding for one verified provider/account generation.
    pub fn new(valid: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            retired: Arc::new(watch::Sender::new(/*init*/ false)),
            valid: Arc::new(valid),
        }
    }

    /// Retire the startup binding when an admitted route changes.
    pub fn retire(&self) {
        self.retired.send_replace(/*value*/ true);
    }

    /// Whether this route and credential ownership still apply.
    pub fn is_current(&self) -> bool {
        !*self.retired.borrow() && (self.valid)()
    }

    /// Wait for host retirement after an admitted change to the actor route.
    pub async fn retired(&self) {
        let _ = self.retired.subscribe().wait_for(|retired| *retired).await;
    }

    /// Only the same, still-valid provider/account generation may share async scores.
    pub fn is_compatible(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.retired, &other.retired) && self.is_current()
    }
}

impl std::fmt::Debug for GuardianProviderBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardianProviderBinding")
            .finish_non_exhaustive()
    }
}

/// Thread-local state installed only after Guardian V2's async classifier initializes.
pub struct GuardianV2Enabled;

/// A request-owned check for the contributor's authority at approval commit.
pub type ApprovalDecisionFreshness = Box<dyn FnOnce() -> bool + Send>;

/// Guardian's choice for one approval. Synchronous results pass through unchanged.
#[derive(Clone, Debug, PartialEq)]
pub enum ApprovalDecision {
    /// Existing async evidence allows this action without synchronous review.
    Allow,
    Reviewed(codex_protocol::protocol::ReviewDecision),
    AskUser,
}

/// Runs an extension-owned review already bound to an action by the host.
/// `None` requests the host user flow when automatic review exhausts its input budget
/// and host policy permits it. An optional async approval resolves only when current
/// cached evidence authorizes the action; it races the complete synchronous review.
pub trait SynchronousApprovalReviewer: Send + Sync {
    /// Returns this action's frozen reviewer identity when the host can verify it.
    fn guardian_provider_binding(&self) -> Option<&GuardianProviderBinding> {
        None
    }

    fn review<'a>(
        &'a self,
        reason: codex_protocol::approvals::GuardianReviewReason,
        async_approval: Option<crate::ExtensionFuture<'a, CachedApprovalContext>>,
    ) -> crate::ExtensionFuture<'a, Option<codex_protocol::protocol::ReviewDecision>>;
}

/// Inputs to Guardian's policy choice. Conversation and scores stay thread-owned.
pub struct ApprovalDecisionInput<'a> {
    /// Final serving value for this action. The host still requires fresh review when stale.
    pub serving_assessment: Option<bool>,
    pub approval_id: &'a str,
    /// Host tool invocation being approved, absent for approvals without a tool call.
    pub tool_call_id: Option<&'a str>,
    /// Host-resolved permission evidence; unavailable evidence cannot authorize cached approval.
    pub permissions: Option<&'a codex_guardian_context::PermissionContext>,
    pub action: &'a serde_json::Value,
    pub thread_id: ThreadId,
    pub thread_store: &'a ExtensionData,
    /// Captured configuration and evidence owned by the requesting turn.
    pub turn_store: &'a ExtensionData,
    pub category: codex_protocol::openai_models::GuardianScope,
    pub approval_policy: codex_protocol::protocol::AskForApproval,
    pub approvals_reviewer: codex_protocol::config_types::ApprovalsReviewer,
    pub require_guardian: bool,
    /// Existing retry and sensitive-action rules require a synchronous review.
    pub require_fresh_review: bool,
    pub full_access: bool,
    pub metrics: Option<Arc<dyn crate::ExtensionMetrics>>,
    pub synchronous_reviewer: &'a dyn SynchronousApprovalReviewer,
}

#[cfg(test)]
mod provider_binding_tests {
    use super::GuardianProviderBinding;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    #[test]
    fn binding_requires_same_live_owner_generation() {
        let owner_valid = Arc::new(AtomicBool::new(true));
        let valid = Arc::clone(&owner_valid);
        let original = GuardianProviderBinding::new(move || valid.load(Ordering::SeqCst));
        let clone = original.clone();
        let switched = GuardianProviderBinding::new(|| true);
        assert!(original.is_compatible(&clone));
        assert!(!original.is_compatible(&switched));
        owner_valid.store(false, Ordering::SeqCst);
        assert!(!original.is_compatible(&clone));
    }
}
