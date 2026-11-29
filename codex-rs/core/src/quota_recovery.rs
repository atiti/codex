//! Local proof of the ChatGPT account that sent a quota-rejected request.
use std::io::Write;
use std::path::Path;

use codex_login::CodexAuth;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;

/// Local expectation for a one-shot recovery. Never projected into request metadata.
pub(crate) struct Destination(pub String);

impl Destination {
    pub(crate) fn from_prompt(prompt: &str) -> Option<Self> {
        let marker = prompt.strip_prefix("[agentroute quota continuation ")?;
        let (header, _) = marker.split_once("] ")?;
        let destination = header.split_whitespace().nth(2)?;
        (destination.len() == 16 && destination.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| Self(destination.to_owned()))
    }
}

pub(crate) fn check_request_auth(
    auth: Option<&CodexAuth>,
    direct_oauth: bool,
    expected: Option<&str>,
) -> Result<Option<String>, CodexErr> {
    let auth = auth.filter(|_| direct_oauth);
    if let Some(expected) = expected
        && auth.and_then(CodexAuth::quota_login_fingerprint).as_deref() != Some(expected)
    {
        return Err(CodexErr::InvalidRequest(
            "quota continuation account no longer matches the approved route".to_owned(),
        ));
    }
    Ok(auth.and_then(CodexAuth::quota_account_fingerprint))
}

pub(crate) fn tag_error(mut error: CodexErr, fingerprint: Option<&str>) -> CodexErr {
    if matches!(error.details(), CodexErrorDetails::UsageLimitReached(_)) {
        error.set_quota_account_fingerprint(fingerprint.map(str::to_owned));
    }
    error
}

pub(crate) async fn persist(home: &Path, thread: ThreadId, turn: &str, error: &CodexErr) {
    let Some(fingerprint) = error.quota_account_fingerprint() else {
        return;
    };
    // No identifiers supplied by a prompt enter the file path.
    let Ok(turn_id) = uuid::Uuid::parse_str(turn) else {
        return;
    };
    let thread = thread.to_string();
    let directory = home.join("agentroute-quota-failures").join(&thread);
    let record = serde_json::json!({
        "version": 1,
        "thread_id": thread,
        "turn_id": turn,
        "account_fingerprint": fingerprint,
    });
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(&directory)?;
        let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
        serde_json::to_writer(&mut temporary, &record)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(directory.join(format!("{turn_id}.json")))?;
        Ok(())
    })
    .await;
    if !matches!(result, Ok(Ok(()))) {
        tracing::debug!("quota failure proof was not persisted");
    }
}
