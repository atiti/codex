//! An opaque parent checkpoint can hide evidence that the classifier must review.

use codex_extension_api::ConversationHistorySnapshot;

pub(super) fn requires_synchronous_review(history: &dyn ConversationHistorySnapshot) -> bool {
    // A matching model hash cannot identify the account that produced the
    // checkpoint. An independent transcript restored without its own backup
    // can also be incomplete. The history snapshot exposes no completeness
    // proof for all approval evidence in either case.
    history.latest_compaction().is_some()
}
