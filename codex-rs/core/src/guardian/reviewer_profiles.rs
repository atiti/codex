//! Selects a turn's reviewer-only subscription account after a typed quota error.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use codex_features::Feature;
use codex_guardian_reviewer::ReviewDeadline;
use codex_guardian_reviewer::run_before_review_deadline;
use codex_login::AuthConfig;
use codex_login::AuthManager;
use codex_login::AuthManagerConfig;
use codex_login::AuthOwner;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::auth::AuthMode;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;

use super::GuardianReviewContext;
use crate::context_manager::ContextManager;
use crate::session::turn_context::TurnContext;

#[derive(Debug, Clone)]
pub(crate) struct GuardianReviewerProfiles {
    pub(crate) current_name: Option<String>,
    pub(crate) fallbacks: Vec<GuardianReviewerProfile>,
}

#[derive(Debug, Clone)]
pub(crate) struct GuardianReviewerProfile {
    pub(crate) name: String,
    pub(crate) codex_home: PathBuf,
}

/// Auth source and owner captured for one reviewer. Never use a previous reviewer's
/// cached history under a different owner, even if its display name is the same.
#[derive(Clone)]
pub(super) struct ReviewerIdentity {
    name: Option<String>,
    pub(super) provider_id: String,
    pub(super) provider: SharedModelProvider,
    pub(super) auth_manager: Arc<AuthManager>,
    pub(super) owner: AuthOwner,
    parent_owner: AuthOwner,
    pub(super) fallback: bool,
}

impl ReviewerIdentity {
    pub(super) fn is_current(&self, turn: &TurnContext) -> bool {
        self.owner.is_current()
            && self.parent_owner.is_current()
            && self.provider_id == turn.model_provider_id()
            && Arc::ptr_eq(&self.provider, &turn.model_provider())
    }
}

pub(super) struct ReviewerProfiles {
    active: ReviewerIdentity,
    fallbacks: VecDeque<GuardianReviewerProfile>,
}

pub(super) fn supports_subscription_profiles(info: &ModelProviderInfo) -> bool {
    info.supports_codex_backend_routes() && provider_uses_first_party_auth_path(info)
}

/// An opaque summary can be the only remaining record of relevant authorization.
pub(super) fn has_opaque_parent_checkpoint(history: &ContextManager) -> bool {
    history
        .annotated_items()
        .iter()
        .any(|entry| match &entry.item {
            ResponseItem::Compaction {
                encrypted_content, ..
            }
            | ResponseItem::ContextCompaction {
                encrypted_content: Some(encrypted_content),
                ..
            } => !encrypted_content.is_empty(),
            _ => false,
        })
}

impl ReviewerProfiles {
    pub(super) fn capture(context: &GuardianReviewContext) -> Option<Self> {
        let turn = context.turn();
        let profiles = turn.extension_data.get::<GuardianReviewerProfiles>()?;
        let provider_id = context.model_provider_id().to_owned();
        let provider = Arc::clone(context.model_provider());
        if turn.config.guardian_model_provider.is_some()
            || turn.config.features.enabled(Feature::RuntimeAgentInstances)
            || provider.runtime_auth().is_some()
            || !supports_subscription_profiles(provider.info())
        {
            return None;
        }
        let auth_manager = provider.auth_manager()?;
        let auth = auth_manager.auth_cached()?;
        if !matches!(
            auth.api_auth_mode(),
            AuthMode::Chatgpt | AuthMode::ChatgptAuthTokens
        ) {
            return None;
        }
        let owner = auth_manager.auth_owner_for(&auth)?;
        Some(Self {
            active: ReviewerIdentity {
                name: profiles.current_name.clone(),
                provider_id,
                provider,
                parent_owner: owner.clone(),
                owner,
                auth_manager,
                fallback: false,
            },
            fallbacks: if context.encrypted_mcp_call.is_none() {
                profiles.fallbacks.iter().cloned().collect()
            } else {
                // Encrypted evidence is only valid on the owner that issued the MCP call.
                VecDeque::new()
            },
        })
    }

    pub(super) fn active(&self) -> ReviewerIdentity {
        self.active.clone()
    }

    pub(super) async fn advance(
        &mut self,
        turn: &TurnContext,
        deadline: ReviewDeadline,
        cancellation: &CancellationToken,
    ) -> Option<(String, String)> {
        if !self.active.is_current(turn) {
            return None;
        }
        let config = &turn.config;
        while let Some(profile) = self.fallbacks.pop_front() {
            let selected = run_before_review_deadline(deadline, Some(cancellation), async {
                let manager = AuthManager::shared_for_auxiliary_client(AuthConfig {
                    codex_home: profile.codex_home,
                    auth_credentials_store_mode: config.cli_auth_credentials_store_mode(),
                    keyring_backend_kind: config.auth_keyring_backend_kind(),
                    forced_login_method: config.forced_login_method(),
                    chatgpt_base_url: Some(config.chatgpt_base_url()),
                    forced_chatgpt_workspace_id: config.forced_chatgpt_workspace_id(),
                    managed_auth_policy: config.managed_auth_policy(),
                    auth_route_config: config.auth_route_config(),
                })
                .await
                .ok()?;
                let auth = manager.auth().await?;
                let owner = manager.auth_owner_for(&auth)?;
                (auth.api_auth_mode() == AuthMode::Chatgpt).then_some((manager, owner))
            })
            .await
            .ok()?;
            if !self.active.is_current(turn) {
                return None;
            }
            let Some((auth_manager, owner)) = selected else {
                tracing::warn!(profile = %profile.name, "reviewer fallback profile has no permitted ChatGPT login");
                continue;
            };
            let from = self.active.name.clone().unwrap_or_else(|| "current".into());
            let to = profile.name;
            self.active = ReviewerIdentity {
                name: Some(to.clone()),
                auth_manager,
                owner,
                fallback: true,
                ..self.active.clone()
            };
            return Some((from, to));
        }
        None
    }
}
