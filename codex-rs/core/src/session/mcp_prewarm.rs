//! Best-effort MCP prewarming.
//!
//! A bounded channel coalesces refresh requests. The worker only prepares the
//! newest thread state; exact model steps remain the correctness path.
//!
//! Credential renewals (for example a ChatGPT token refresh rewriting
//! `auth.json`) only mark the runtime dirty. Every consumer of MCP state
//! (turn start, tool calls, status and resource reads) reconciles first and
//! detects stale credentials itself, so rebuilding every loaded thread at once
//! would only start a full set of replacement connections and Apps catalog
//! fetches per thread, including idle threads and finished subagents.

use super::*;
use crate::McpRefreshReason;
use codex_otel::current_span_w3c_trace_context;
use codex_otel::set_parent_from_w3c_trace_context;
use codex_protocol::protocol::W3cTraceContext;
use tracing::Instrument;
use codex_login::AuthChangeState;

impl Session {
    pub(crate) fn reproject_mcp_on_next_turn(&self) {
        self.mcp_refresh.request_for_next_turn();
    }

    pub(crate) fn start_deferred_mcp_reprojection(&self) {
        if self.mcp_refresh.claim_for_turn_start() {
            self.request_mcp_runtime_reprojection(McpRefreshReason::ExplicitInvalidation);
        }
    }

    pub(crate) fn request_mcp_runtime_refresh(&self, reason: McpRefreshReason) {
        // Plugin changes can reuse connections but still change their skill resources.
        self.services.mcp_runtime.invalidate_resource_caches();
        self.request_mcp_runtime_reprojection(reason);
    }

    /// Reproject contributor state without invalidating cached MCP resources.
    pub(crate) fn request_mcp_runtime_reprojection(&self, reason: McpRefreshReason) {
        self.mark_mcp_runtime_dirty(reason);
        self.schedule_mcp_prewarm();
    }

    pub(super) fn start_mcp_prewarm_worker(
        self: &Arc<Self>,
        requests: async_channel::Receiver<Option<W3cTraceContext>>,
        mut auth_changes: tokio::sync::watch::Receiver<u64>,
    ) {
        let session = Arc::downgrade(self);
        let shutdown = self.mcp_prewarm_shutdown.clone();
        let auth_states = self.services.auth_manager.auth_change_state_receiver();
        let mut observed_auth = *auth_states.borrow();
        let worker = self.services.runtime_handle.spawn(async move {
            loop {
                let (auth_changed, parent_trace) = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    request = requests.recv() => {
                        let Ok(parent_trace) = request else {
                            break;
                        };
                        (false, parent_trace)
                    },
                    auth_change = auth_changes.changed() => {
                        if auth_change.is_err() {
                            break;
                        }
                        (true, None)
                    },
                };
                let Some(session) = session.upgrade() else {
                    break;
                };
                if auth_changed {
                    session.mark_mcp_runtime_dirty(McpRefreshReason::AuthChangeNotification);
                    let latest_auth = *auth_states.borrow();
                    let renewal_only = is_credential_renewal(observed_auth, latest_auth);
                    observed_auth = latest_auth;
                    if renewal_only {
                        // Rebuild lazily when this thread next needs MCP state.
                        continue;
                    }
                }
                let span = tracing::info_span!("mcp.runtime.prewarm", auth_changed);
                if let Some(parent_trace) = parent_trace {
                    set_parent_from_w3c_trace_context(&span, &parent_trace);
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = session.refresh_mcp_if_dirty().instrument(span) => {},
                }
            }
        });
        *self
            .mcp_prewarm_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(worker);
    }

    pub(super) fn schedule_mcp_prewarm(&self) {
        let _ = self
            .mcp_prewarm_tx
            .try_send(current_span_w3c_trace_context());
    }

    pub(super) async fn stop_mcp_prewarm_worker(&self) {
        self.mcp_prewarm_shutdown.cancel();
        let worker = self
            .mcp_prewarm_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(worker) = worker
            && let Err(error) = worker.await
        {
            warn!(%error, "MCP prewarm worker stopped unexpectedly");
        }
    }
}

/// Whether an auth change only renewed credentials for the same account and login.
///
/// Identity changes (login, logout, account or workspace switch) still rebuild
/// eagerly so connections and event streams bound to the previous account are
/// released promptly.
fn is_credential_renewal(previous: AuthChangeState, latest: AuthChangeState) -> bool {
    previous.owner_generation == latest.owner_generation
        && previous.source_generation == latest.source_generation
        && previous.login_generation == latest.login_generation
}

#[cfg(test)]
#[path = "mcp_prewarm_tests.rs"]
mod tests;
