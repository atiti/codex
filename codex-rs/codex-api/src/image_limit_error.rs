//! Recognize only the provider's explicit image-count rejection, not generic HTTP 400s.
//!
//! Proxies such as LiteLLM often rewrite or wrap Azure's error envelope (for example
//! `type`/`param` become null and the message gains a prefix, or the upstream JSON is
//! embedded as an escaped string). Matching is therefore keyed on Azure's exact
//! image-count sentence and its numeric cap, wherever it appears in the body.

use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;

const PREFIX: &str = "Exceeded maximum number of images (";
const SUFFIX: &str = ") allowed in the request";
const MAX_PLAUSIBLE_LIMIT: usize = 10_000;

pub(super) fn provider_image_limit_error(body: &str) -> Option<CodexErr> {
    let limit = reported_image_limit(body)?;
    Some(
        CodexErrorDetails::ImageLimitExceeded {
            // The body supplies the cap, not the exact count. The failed request
            // was at least one over it; local preflight retains the exact count.
            count: limit + 1,
            limit,
        }
        .into(),
    )
}

/// Return the cap from the first well-formed image-count sentence in `text`.
fn reported_image_limit(text: &str) -> Option<usize> {
    let mut rest = text;
    while let Some(start) = rest.find(PREFIX) {
        let after = &rest[start + PREFIX.len()..];
        let digits_end = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        if digits_end > 0
            && after[digits_end..].starts_with(SUFFIX)
            && let Ok(limit) = after[..digits_end].parse::<usize>()
            && (1..=MAX_PLAUSIBLE_LIMIT).contains(&limit)
        {
            return Some(limit);
        }
        rest = after;
    }
    None
}
