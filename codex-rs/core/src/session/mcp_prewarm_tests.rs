use super::*;
use crate::session::tests::make_session_and_context;
use pretty_assertions::assert_eq;
use std::collections::BTreeSet;
use std::time::Duration;

fn state(owner: u64, source: u64, login: u64, generation: u64) -> AuthChangeState {
    AuthChangeState {
        generation,
        owner_generation: owner,
        source_generation: source,
        login_generation: login,
    }
}

#[test]
fn credential_renewal_requires_unchanged_identity() {
    let previous = state(1, 1, 1, 7);
    assert!(is_credential_renewal(previous, state(1, 1, 1, 8)));
    assert!(!is_credential_renewal(previous, state(2, 1, 1, 8)));
    assert!(!is_credential_renewal(previous, state(1, 2, 1, 8)));
    assert!(!is_credential_renewal(previous, state(1, 1, 2, 8)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credential_renewal_marks_idle_sessions_dirty_without_refreshing() {
    const SESSIONS: usize = 4;
    let (auth_tx, _auth_rx) = tokio::sync::watch::channel(0_u64);
    let mut sessions = Vec::new();
    // Keep request senders alive so workers only react to the auth notification.
    let mut request_senders = Vec::new();
    for _ in 0..SESSIONS {
        let (session, _turn) = make_session_and_context().await;
        let session = Arc::new(session);
        // Start from a clean runtime so only the auth notification is pending.
        session.refresh_mcp_if_dirty().await;
        assert!(!session.mcp_refresh.is_pending());
        let (request_tx, request_rx) = async_channel::bounded(1);
        session.start_mcp_prewarm_worker(request_rx, auth_tx.subscribe());
        request_senders.push(request_tx);
        sessions.push(session);
    }

    // A token refresh bumps the revision without changing the account identity.
    auth_tx.send_modify(|revision| *revision += 1);

    let expected = BTreeSet::from([McpRefreshReason::AuthChangeNotification]);
    for session in &sessions {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !session.mcp_refresh.is_pending() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("auth change should mark the runtime dirty");
    }
    // Give an eager worker ample time to claim the invalidation.
    tokio::time::sleep(Duration::from_millis(200)).await;
    for session in &sessions {
        let pending = session.mcp_refresh.take_pending();
        assert_eq!(pending, expected, "idle sessions must not refresh eagerly");
        session
            .mcp_refresh
            .invalidate(McpRefreshReason::AuthChangeNotification);
    }

    // The next consumer of MCP state performs the deferred refresh.
    for session in &sessions {
        session.refresh_mcp_if_dirty().await;
        assert!(!session.mcp_refresh.is_pending());
    }

    for session in &sessions {
        session.stop_mcp_prewarm_worker().await;
    }
    drop(request_senders);
}

#[tokio::test]
async fn explicit_prewarm_request_still_refreshes() {
    let (session, _turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let (_auth_tx, auth_rx) = tokio::sync::watch::channel(0_u64);
    let (request_tx, request_rx) = async_channel::bounded(1);
    session.start_mcp_prewarm_worker(request_rx, auth_rx);

    session.mark_mcp_runtime_dirty(McpRefreshReason::ExplicitInvalidation);
    request_tx
        .send(/*trace_context*/ None)
        .await
        .expect("worker accepts requests");
    tokio::time::timeout(Duration::from_secs(5), async {
        while session.mcp_refresh.is_pending() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("prewarm request should publish the pending refresh");

    session.stop_mcp_prewarm_worker().await;
}
