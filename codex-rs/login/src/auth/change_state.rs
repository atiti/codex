//! Tracks credential changes separately from ownership changes, before notifications coalesce.

use super::AuthManager;
use super::CodexAuth;
use std::sync::Arc;

/// An account owner within a particular credential source, retained by in-flight work.
#[derive(Clone)]
pub struct AuthOwner {
    manager: Arc<AuthManager>,
    generation: u64,
}

impl AuthOwner {
    pub(super) fn new(manager: Arc<AuthManager>, generation: u64) -> Self {
        Self {
            manager,
            generation,
        }
    }

    /// Watch credential changes from the source that owns this work.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<AuthChangeState> {
        self.manager.auth_change_state_receiver()
    }

    pub fn is_current(&self) -> bool {
        self.changes().borrow().owner_generation == self.generation
    }

    /// Identity of this owner that means the same account after a process restart.
    ///
    /// Only a stored ChatGPT login, whose user, workspace and login survive a token refresh, and
    /// a plain API key qualify. External, delegated and incomplete credentials return `None`.
    pub fn durable_identity(&self) -> Option<DurableAuthIdentity> {
        if self.manager.has_external_auth() || self.manager.is_workload_identity_selected() {
            return None;
        }
        let auth = self.manager.auth_cached()?;
        let fields = match &auth {
            CodexAuth::ApiKey(_) if auth.api_workload_identity().is_none() => {
                vec!["api-key".to_owned(), auth.api_key()?.to_owned()]
            }
            CodexAuth::Chatgpt(_) => vec![
                "chatgpt".to_owned(),
                auth.get_chatgpt_user_id()?,
                auth.get_account_id()?,
                // A new login to the same account is a new owner, as it is within one process.
                login_owner_id(Some(&auth)).unwrap_or_else(|| "unrecorded".to_owned()),
            ],
            _ => return None,
        };
        // Read the credential first, then prove that it still belongs to this owner.
        (fields.iter().all(|field| !field.trim().is_empty())
            && self.manager.auth_owner_for(&auth).as_ref() == Some(self))
        .then_some(DurableAuthIdentity(fields))
    }
}

/// Account identity fields for a keyed digest. They can contain an API key, so never store or
/// log them directly.
#[derive(Clone, Eq, PartialEq)]
pub struct DurableAuthIdentity(Vec<String>);

impl DurableAuthIdentity {
    pub fn fields(&self) -> impl Iterator<Item = &[u8]> {
        self.0.iter().map(String::as_bytes)
    }
}

impl std::fmt::Debug for DurableAuthIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableAuthIdentity")
            .finish_non_exhaustive()
    }
}

impl PartialEq for AuthOwner {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.manager, &other.manager) && self.generation == other.generation
    }
}

impl Eq for AuthOwner {}

impl std::fmt::Debug for AuthOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthOwner")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Opaque revisions local to one auth manager. Consumers must reset on reconnect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuthChangeState {
    /// Advances on cached credential changes and explicit invalidation of pending reads.
    pub generation: u64,
    /// Advances on login, logout, or changes of user, workspace, service account, or auth mode.
    /// Credential changes with incomplete owner identity also advance this revision.
    /// Losing login metadata alone preserves the account owner.
    pub owner_generation: u64,
    /// Advances on an underlying actor credential/source change, including a new OAuth login.
    /// Renewal within an identifiable OAuth session or WIF subject preserves this revision.
    pub source_generation: u64,
    /// Preserves strict login ownership for EMA, including loss of login metadata.
    pub login_generation: u64,
}

/// Whether request preparation can use the credentials it selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestAuthChange {
    Unchanged,
    CredentialsChanged,
    OwnerChanged,
}

impl AuthChangeState {
    /// Compare a completed attempt with its original owner and starting credential revision.
    pub fn compare_for_request(&self, expected_owner: u64, prepared: Self) -> RequestAuthChange {
        if self.owner_generation != expected_owner {
            RequestAuthChange::OwnerChanged
        } else if self.generation != prepared.generation {
            RequestAuthChange::CredentialsChanged
        } else {
            RequestAuthChange::Unchanged
        }
    }
}

pub(super) fn same_owner(previous: Option<&CodexAuth>, current: Option<&CodexAuth>) -> bool {
    let (Some(previous), Some(current)) = (previous, current) else {
        return false;
    };
    if previous.api_auth_mode() != current.api_auth_mode() {
        return false;
    }
    if let Some(subject) = previous.api_workload_identity() {
        return current.api_workload_identity() == Some(subject);
    }
    let (Some(user), Some(workspace)) = (previous.get_chatgpt_user_id(), previous.get_account_id())
    else {
        return false;
    };
    let current_login = login_owner_id(Some(current));
    (current_login.is_none() || login_owner_id(Some(previous)) == current_login)
        && !user.trim().is_empty()
        && !workspace.trim().is_empty()
        && current.get_chatgpt_user_id().as_ref() == Some(&user)
        && current.get_account_id().as_ref() == Some(&workspace)
}

pub(super) fn same_login(previous: Option<&CodexAuth>, current: Option<&CodexAuth>) -> bool {
    same_owner(previous, current) && login_owner_id(previous) == login_owner_id(current)
}

fn login_owner_id(auth: Option<&CodexAuth>) -> Option<String> {
    auth.and_then(|auth| auth.get_token_data().ok())
        .and_then(|tokens| tokens.login_owner_id)
}
