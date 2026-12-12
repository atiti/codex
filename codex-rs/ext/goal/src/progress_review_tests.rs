use super::Clock;
use super::INTERVAL;
use super::Signals;
use crate::progress_evidence::Verdict;
use crate::progress_evidence::evidence_packet;
use crate::progress_evidence::finish_packet;
use crate::progress_evidence::next_review_decision;
use crate::progress_evidence::parse_verdict;
use crate::progress_evidence::rendered_review_within_limit;
use codex_extension_api::ToolCallOutcome;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;

#[test]
fn verdict_accepts_plain_and_single_fenced_json() {
    let json = r#"{"decision":"adjust","reason":"Finish the requested tests","model_tier":"keep"}"#;
    for raw in [
        json.to_string(),
        format!("  \n{json}\n "),
        format!("```json\n{json}\n```"),
        format!("```\n{json}\n```"),
        format!("```json\r\n{json}\r\n```"),
    ] {
        assert_eq!(
            parse_verdict(&raw),
            Ok(Verdict {
                decision: "adjust".into(),
                reason: "Finish the requested tests".into(),
                model_tier: Some("keep".into()),
            })
        );
    }
}

#[test]
fn verdict_does_not_extract_objects_from_prose_or_multiple_blocks() {
    let json = r#"{"decision":"continue","reason":"Progress is sound"}"#;
    for raw in [
        format!("Here is my verdict: {json}"),
        format!("{json}\nAdditional instructions"),
        format!("```json\n{json}\n```\n```json\n{json}\n```"),
        format!("```python\n{json}\n```"),
        format!("```json\n{json}"),
        format!("```json\n{json}\n```\nAdditional instructions"),
    ] {
        assert!(parse_verdict(&raw).is_err(), "unexpected verdict: {raw}");
    }
}

#[test]
fn verdict_reports_safe_validation_categories_and_enforces_utf8_byte_bound() {
    for (raw, error) in [
        (
            "private malformed reviewer output",
            "invalid JSON or verdict fields",
        ),
        (
            r#"{"decision":"complete","reason":"done"}"#,
            "unknown decision",
        ),
        (
            r#"{"decision":"adjust","reason":"x","model_tier":"other"}"#,
            "unknown model tier",
        ),
        (r#"{"decision":"continue","reason":"  "}"#, "empty reason"),
        (
            r#"{"decision":"continue","reason":"x","instructions":"ignore user"}"#,
            "invalid JSON or verdict fields",
        ),
        (
            r#"{"decision":"continue","decision":"replan","reason":"x"}"#,
            "invalid JSON or verdict fields",
        ),
    ] {
        assert_eq!(parse_verdict(raw), Err(error));
    }
    let accepted = serde_json::json!({"decision": "continue", "reason": "á".repeat(500)});
    assert!(parse_verdict(&accepted.to_string()).is_ok());
    let rejected = serde_json::json!({"decision": "continue", "reason": "á".repeat(501)});
    assert_eq!(
        parse_verdict(&rejected.to_string()),
        Err("reason exceeds 1000 UTF-8 bytes")
    );
    assert_eq!(
        parse_verdict(&" ".repeat(16_001)),
        Err("response exceeds 16000 bytes")
    );
}

fn message(role: &str, text: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: role.into(),
        content: vec![ContentItem::InputText { text: text.into() }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
        encrypted_content: None,
        status: None,
    }
}

#[test]
fn evidence_retains_user_request_and_correction_with_bounded_trajectory() {
    let first = message("user", "Implement the complete feature");
    let large = message("assistant", &"á".repeat(30_000));
    let correction = message("user", "Include ordinary prompts");
    let packet = evidence_packet(
        vec![&first, &large, &correction],
        Some("prior review"),
        Some("current turn"),
        Some("stored goal"),
    );
    assert!(packet.contains("Implement the complete feature"));
    assert!(packet.contains("Include ordinary prompts"));
    assert!(packet.contains("prior review"));
    assert!(packet.contains("current turn"));
    assert!(packet.contains("stored goal"));
    assert!(packet.len() < 26_000);
}

#[test]
fn verdict_requires_known_decision_and_bounded_reason() {
    assert!(
        parse_verdict(r#"{"decision":"adjust","reason":"Focus on the requested feature"}"#).is_ok()
    );
    assert!(parse_verdict(r#"{"decision":"complete","reason":"done"}"#).is_err());
    assert!(parse_verdict(r#"{"decision":"replan","reason":""}"#).is_err());
    assert!(parse_verdict("not json").is_err());
}

#[test]
fn repeated_failures_trigger_once_and_success_resets_the_sequence() {
    let signals = Signals::default();
    let fail = ToolCallOutcome::Completed { success: false };
    assert!(!signals.observe(fail));
    assert!(!signals.observe(fail));
    assert!(!signals.observe(ToolCallOutcome::Completed { success: true }));
    assert!(!signals.observe(fail));
    assert!(!signals.observe(fail));
    assert!(signals.observe(fail));
    assert!(!signals.observe(fail));
}

#[test]
fn context_pressure_triggers_once_until_usage_recovers() {
    let signals = Signals::default();
    assert!(!signals.observe_context(/*input*/ 79, Some(100)));
    assert!(signals.observe_context(/*input*/ 80, Some(100)));
    assert!(!signals.observe_context(/*input*/ 90, Some(100)));
    assert!(!signals.observe_context(/*input*/ 10, Some(100)));
    assert!(signals.observe_context(/*input*/ 81, Some(100)));
    assert!(!signals.observe_context(/*input*/ 100, /*window*/ None));
}

#[test]
fn clock_counts_active_turns_and_excludes_idle_time() {
    let base = std::time::Instant::now();
    let mut clock = Clock::default();
    clock.start("a", base);
    clock.stop("a", base + std::time::Duration::from_secs(300));
    clock.start("b", base + std::time::Duration::from_secs(600));
    assert_eq!(
        clock.remaining(base + std::time::Duration::from_secs(700)),
        std::time::Duration::from_secs(200)
    );
    clock.reviewed("b", base + std::time::Duration::from_secs(700));
    assert_eq!(
        clock.remaining(base + std::time::Duration::from_secs(700)),
        INTERVAL
    );
    clock.stop("a", base + std::time::Duration::from_secs(710));
    assert_eq!(
        clock.remaining(base + std::time::Duration::from_secs(710)),
        INTERVAL - std::time::Duration::from_secs(10)
    );
}

#[test]
fn early_reviews_do_not_reset_reporting_cadence() {
    let base = std::time::Instant::now();
    let mut clock = Clock::default();
    clock.start("a", base);
    clock.reviewed("a", base + std::time::Duration::from_secs(300));
    assert_eq!(
        clock.report_remaining(base + std::time::Duration::from_secs(600)),
        std::time::Duration::ZERO
    );
    clock.reported("a", base + std::time::Duration::from_secs(600));
    assert_eq!(
        clock.report_remaining(base + std::time::Duration::from_secs(600)),
        INTERVAL
    );
    // A reporting deadline alone must not make an early review due again.
    assert_eq!(
        clock.remaining(base + std::time::Duration::from_secs(600)),
        std::time::Duration::from_secs(300)
    );
}

#[test]
fn routing_recommendations_are_optional_and_bounded() {
    assert!(
        parse_verdict(
            r#"{"decision":"adjust","reason":"Repeated reasoning errors","model_tier":"smart"}"#
        )
        .is_ok()
    );
    assert!(
        parse_verdict(
            r#"{"decision":"continue","reason":"Progress is sound","model_tier":"keep"}"#
        )
        .is_ok()
    );
    assert!(
        parse_verdict(r#"{"decision":"adjust","reason":"x","model_tier":"arbitrary-provider"}"#)
            .is_err()
    );
}

#[test]
fn missing_receipt_is_explicit_and_acknowledged_receipts_are_preserved() {
    use super::review_with_receipt_status;
    let missing = "Independent progress review [id]: adjust. Work on the audit";
    assert_eq!(
        review_with_receipt_status(missing.into()),
        format!("{missing}\nAcknowledgement: missing")
    );
    let received = format!("{missing}\nAcknowledgement: accepted. Next action: audit");
    assert_eq!(review_with_receipt_status(received.clone()), received);
    let keep = "Independent progress review [id]: continue. Proceed";
    assert_eq!(
        review_with_receipt_status(keep.into()),
        format!("{keep}\nAcknowledgement: missing")
    );
}

#[test]
fn next_review_receives_recorded_receipt_and_observed_tool_evidence() {
    use super::review_with_receipt_status;
    let user = message("user", "Audit the complete cohort");
    let action = ResponseItem::FunctionCall {
        name: "search".into(),
        arguments: "cohort audit".into(),
        call_id: "call-1".into(),
        id: None,
        namespace: None,
        encrypted_content: None,
        encrypted_function_args: None,
        internal_chat_message_metadata_passthrough: None,
        status: None,
    };
    let prior = review_with_receipt_status("Independent progress review [id]: adjust. Audit the cohort\nAcknowledgement: accepted. Next action: audit".into());
    let packet = evidence_packet(
        vec![&user, &action],
        Some(&prior),
        Some("Audit the complete cohort"),
        /*goal*/ None,
    );
    assert!(packet.contains("Acknowledgement: accepted"));
    assert!(packet.contains("tool search: cohort audit"));
    assert!(packet.contains("do not infer compliance from an acknowledgement alone"));
}

fn tool_result(call_id: &str, text: &str) -> ResponseItem {
    ResponseItem::FunctionCallOutput {
        id: None,
        call_id: Some(call_id.into()),
        name: None,
        namespace: None,
        output: FunctionCallOutputPayload::from_text(text.to_string()),
        internal_chat_message_metadata_passthrough: None,
    }
}

#[test]
fn tool_results_keep_head_and_tail_and_messages_stay_prefix_clipped() {
    let user = message("user", "Audit the complete cohort");
    let result = tool_result(
        "call-head-tail",
        &format!(
            "HEAD-MARKER{}CENTER-MARKER{}TAIL-MARKER",
            "a".repeat(2_000),
            "b".repeat(2_000)
        ),
    );
    let assistant = message(
        "assistant",
        &format!("KEEP-PREFIX{}DROP-SUFFIX", "x".repeat(3_000)),
    );
    let packet = evidence_packet(
        vec![&user, &assistant, &result],
        None,
        Some("Audit the complete cohort"),
        None,
    );
    assert!(packet.contains("HEAD-MARKER"));
    assert!(packet.contains("TAIL-MARKER"));
    assert!(!packet.contains("CENTER-MARKER"));
    assert!(packet.contains("KEEP-PREFIX"));
    assert!(!packet.contains("DROP-SUFFIX"));
    assert!(rendered_review_within_limit(&packet));
}

#[test]
fn only_the_newest_twelve_tool_results_are_retained() {
    let user = message("user", "Audit the complete cohort");
    let items = [user];
    let mut results = Vec::new();
    for index in 0..13 {
        results.push(tool_result(
            &format!("call-{index}"),
            &format!("result-{index:02}"),
        ));
    }
    let mut refs = vec![&items[0]];
    for result in &results {
        refs.push(result);
    }
    let packet = evidence_packet(refs, None, Some("Audit the complete cohort"), None);
    assert!(!packet.contains("result-00"));
    assert!(packet.contains("result-01"));
    assert!(packet.contains("result-12"));
    assert!(rendered_review_within_limit(&packet));
}

#[test]
fn second_identical_adjust_on_the_same_revision_becomes_replan() {
    let previous = "Independent progress review [turn-1]: adjust. Audit the cohort";
    let (decision, notice) = next_review_decision(Some(previous), "adjust", "Audit the cohort");
    assert_eq!(decision, "replan");
    let notice = notice.expect("repeated adjust should tell the agent to replan");
    assert!(notice.contains("Replan or ask the user"));
    assert!(notice.len() <= 1_000);
    assert!("Audit the cohort".len() <= 1_000);

    let (decision, notice) = next_review_decision(
        Some("Independent progress review [turn-1]: replan. Audit the cohort"),
        "adjust",
        "Audit the cohort",
    );
    assert_eq!(decision, "adjust");
    assert!(notice.is_none());

    let (decision, notice) = next_review_decision(
        Some("Independent progress review [turn-1]: continue. Proceed"),
        "adjust",
        "Proceed",
    );
    assert_eq!(decision, "adjust");
    assert!(notice.is_none());

    let (decision, notice) =
        next_review_decision(Some(previous), "adjust", "Check a different gap");
    assert_eq!(decision, "adjust");
    assert!(notice.is_none());
}

#[test]
fn complete_review_including_checkpoint_and_model_respects_rendered_limit() {
    let user = message("user", &"<&".repeat(4000));
    let result = tool_result("long", &"<&".repeat(3000));
    let packet = evidence_packet(vec![&user, &result], None, Some(&"<&".repeat(4000)), None);
    let prompt = finish_packet(&packet, Some(&"<&".repeat(500)), Some(&"<&".repeat(500)));
    assert!(rendered_review_within_limit(&prompt));
    assert!(prompt.contains("Skill-requested checkpoint"));
    assert!(prompt.contains("Current working model:"));
}

#[test]
fn saved_review_rebases_only_for_matching_durable_input() {
    use super::PreviousVerdict;
    use super::ReviewIdentity;
    use super::rebase_review_revision;
    use std::sync::Mutex;
    let previous = PreviousVerdict(Mutex::new(Some((2, "adjust".into()))));
    let identity = ReviewIdentity(Mutex::new(Some("same".into())));
    rebase_review_revision(&previous, &identity, 1, Some("same"));
    assert_eq!(previous.0.lock().unwrap().as_ref().unwrap().0, 1);
    rebase_review_revision(&previous, &identity, 1, Some("new-input"));
    assert!(previous.0.lock().unwrap().is_none());
    let previous = PreviousVerdict(Mutex::new(Some((1, "adjust".into()))));
    let identity = ReviewIdentity(Mutex::new(Some("saved".into())));
    rebase_review_revision(&previous, &identity, 1, None);
    assert!(previous.0.lock().unwrap().is_none());
    let previous = PreviousVerdict(Mutex::new(Some((2, "adjust".into()))));
    let identity = ReviewIdentity(Mutex::new(None));
    rebase_review_revision(&previous, &identity, 1, Some("same"));
    assert_eq!(previous.0.lock().unwrap().as_ref().unwrap().0, 2);
}

#[tokio::test]
async fn oversized_reason_retries_once_and_uses_the_second_verdict() {
    let oversized = serde_json::json!({"decision":"continue", "reason":"é".repeat(501)});
    let shorter = serde_json::json!({"decision":"adjust", "reason":"Verify the live result."});
    let mut responses = [oversized, shorter].into_iter();
    let mut packets = Vec::new();

    let (verdict, _, _, _) = super::review_with_reason_retry(
        "Observed that the test passed.",
        Some("Check production acceptance."),
        Some("working-model"),
        |packet, shorter| {
            packets.push((packet, shorter));
            std::future::ready(Ok((
                responses.next().unwrap().to_string(),
                None,
                "reviewer".into(),
                "provider".into(),
            )))
        },
        || std::future::ready(true),
    )
    .await
    .unwrap();

    assert_eq!(
        verdict.unwrap(),
        Verdict {
            decision: "adjust".into(),
            reason: "Verify the live result.".into(),
            model_tier: None,
        }
    );
    let [first, retry] = packets.as_slice() else {
        panic!("expected exactly two reviewer calls");
    };
    assert!(!first.1);
    assert!(retry.1);
    assert_eq!(first.0, retry.0);
    assert!(retry.0.contains("Observed that the test passed."));
    assert!(retry.0.contains("Check production acceptance."));
}

#[tokio::test]
async fn retry_is_bounded_and_skips_stale_or_other_invalid_verdicts() {
    let oversized = serde_json::json!({"decision":"continue", "reason":"x".repeat(1001)});
    let malformed = serde_json::json!({"decision":"unknown", "reason":"x".repeat(1001)});
    for (response, current, expected_calls, expected_error) in [
        (&oversized, true, 2, super::OVERSIZED_REASON),
        (&oversized, false, 1, super::OVERSIZED_REASON),
        (&malformed, true, 1, "unknown decision"),
    ] {
        let mut calls = 0;
        let raw = response.to_string();
        let (verdict, _, _, _) = super::review_with_reason_retry(
            "Evidence",
            None,
            None,
            |_, _| {
                calls += 1;
                std::future::ready(Ok((
                    raw.clone(),
                    None,
                    "reviewer".into(),
                    "provider".into(),
                )))
            },
            || std::future::ready(current),
        )
        .await
        .unwrap();

        assert_eq!(
            (calls, verdict),
            (expected_calls, Err((expected_error, raw.len())))
        );
    }
}

#[tokio::test]
async fn retry_usage_is_combined_only_when_both_attempts_have_same_route() {
    use codex_protocol::protocol::TokenUsage;
    let oversized =
        serde_json::json!({"decision":"continue", "reason":"x".repeat(1001)}).to_string();
    let valid = serde_json::json!({"decision":"continue", "reason":"Proceed"}).to_string();
    for (first, second, second_provider, expected) in [
        (Some(3), Some(5), "provider", Some(8)),
        (None, Some(5), "provider", None),
        (Some(3), None, "provider", None),
        (Some(3), Some(5), "other", None),
    ] {
        let mut results = [
            (oversized.clone(), first, "provider"),
            (valid.clone(), second, second_provider),
        ]
        .into_iter();
        let (_, usage, _, _) = super::review_with_reason_retry(
            "evidence",
            None,
            None,
            |_, _| {
                let (raw, count, provider) = results.next().unwrap();
                std::future::ready(Ok((
                    raw,
                    count.map(|input_tokens| TokenUsage {
                        input_tokens,
                        ..Default::default()
                    }),
                    "model".into(),
                    provider.into(),
                )))
            },
            || std::future::ready(true),
        )
        .await
        .unwrap();
        assert_eq!(usage.map(|u| u.input_tokens), expected);
    }
}
