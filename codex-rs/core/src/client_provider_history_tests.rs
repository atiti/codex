use super::auto_compaction_is_portable;

#[test]
fn compact_prompt_makes_automatic_compaction_portable() {
    assert!(auto_compaction_is_portable(
        Some("Summarize the conversation."),
        &[],
        "openai",
    ));
}

#[test]
fn missing_or_blank_compact_prompt_keeps_native_automatic_compaction() {
    assert!(!auto_compaction_is_portable(None, &[], "openai"));
    assert!(!auto_compaction_is_portable(Some(" \n\t"), &[], "openai"));
}
