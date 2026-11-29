use super::*;
use codex_model_provider_info::ModelProviderCapabilities;
use pretty_assertions::assert_eq;
use serde_json::json;

const IMAGE: &str = "data:image/png;base64,AAAA";
const NOTICE: &str =
    "[Earlier image summarized in the checkpoint; original attachment retained in saved history.]";

fn item(value: serde_json::Value) -> ResponseItem {
    serde_json::from_value(value).expect("response item")
}

fn user_with_images(text: &str, images: usize) -> ResponseItem {
    let mut content = vec![json!({"type":"input_text","text":text})];
    content.extend((0..images).map(|_| json!({"type":"input_image","image_url":IMAGE})));
    item(json!({"type":"message","role":"user","content":content}))
}

fn tool_output_with_images(call_id: &str, images: usize) -> ResponseItem {
    let output = (0..images)
        .map(|_| json!({"type":"input_image","image_url":IMAGE}))
        .collect::<Vec<_>>();
    item(json!({"type":"function_call_output","call_id":call_id,"output":output}))
}

fn total(history: &[ResponseItemEnvelope]) -> usize {
    history
        .iter()
        .map(|envelope| image_count(&envelope.item))
        .sum()
}

fn provider(name: &str, base_url: Option<&str>, cap: Option<u32>) -> ModelProviderInfo {
    ModelProviderInfo {
        name: name.to_owned(),
        base_url: base_url.map(str::to_owned),
        capabilities: cap.map(|max| ModelProviderCapabilities {
            max_input_images: Some(max),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn input_image_limit_defaults_only_for_azure_and_honors_overrides() {
    assert_eq!(input_image_limit(&provider("openai", None, None)), None);
    assert_eq!(
        input_image_limit(&provider(
            "custom",
            Some("https://api.example.com/v1"),
            None
        )),
        None
    );
    assert_eq!(input_image_limit(&provider("azure", None, None)), Some(50));
    assert_eq!(
        input_image_limit(&provider(
            "Foundry",
            Some("https://example.cognitiveservices.azure.com/openai/v1"),
            None
        )),
        Some(50)
    );
    assert_eq!(
        input_image_limit(&provider("azure", None, Some(10))),
        Some(10)
    );
    assert_eq!(
        input_image_limit(&provider("openai", None, Some(7))),
        Some(7)
    );
    assert_eq!(
        input_image_limit(&provider("azure", None, Some(0))),
        Some(0)
    );
}

#[test]
fn image_count_includes_user_tool_and_repeated_images() {
    assert_eq!(image_count(&user_with_images("hi", 0)), 0);
    // Identical payloads count as separate occurrences.
    assert_eq!(image_count(&user_with_images("hi", 3)), 3);
    assert_eq!(image_count(&tool_output_with_images("a", 2)), 2);
    assert_eq!(
        image_count(&item(json!({
            "type":"custom_tool_call_output","call_id":"c",
            "output":[{"type":"input_image","image_url":IMAGE},{"type":"input_text","text":"x"}]
        }))),
        1
    );
    assert_eq!(
        image_count(&item(
            json!({"type":"function_call_output","call_id":"t","output":"text only"})
        )),
        0
    );
}

#[test]
fn validate_input_accepts_at_limit_and_rejects_one_over() {
    let input = |images: usize| {
        (0..images)
            .map(|index| {
                if index % 2 == 0 {
                    user_with_images("u", 1)
                } else {
                    tool_output_with_images("a", 1)
                }
            })
            .collect::<Vec<_>>()
    };
    assert!(validate_input(&input(49), Some(50)).is_ok());
    assert!(validate_input(&input(50), Some(50)).is_ok());
    let err = validate_input(&input(51), Some(50)).expect_err("over the cap");
    assert!(matches!(
        err.details(),
        CodexErrorDetails::ImageLimitExceeded {
            count: 51,
            limit: 50
        }
    ));
    assert_eq!(
        err.to_codex_protocol_error(),
        codex_protocol::protocol::CodexErrorInfo::BadRequest
    );
    assert!(err.retry_delay(/*retry_count*/ 1).is_none());
}

#[test]
fn validate_input_without_limit_never_rejects_and_zero_rejects_any_image() {
    let many = vec![user_with_images("u", 200)];
    assert!(validate_input(&many, None).is_ok());
    assert!(validate_input(&[user_with_images("u", 0)], Some(0)).is_ok());
    assert!(validate_input(&[user_with_images("u", 1)], Some(0)).is_err());
}

#[test]
fn validate_current_input_counts_only_latest_user_message() {
    let input = vec![
        user_with_images("old", 40),
        tool_output_with_images("a", 40),
        user_with_images("current", 2),
    ];
    assert!(validate_current_input(&input, Some(2)).is_ok());
    assert!(validate_current_input(&input, Some(1)).is_err());
    assert!(validate_current_input(&[tool_output_with_images("a", 9)], Some(1)).is_ok());
}

fn history() -> Vec<ResponseItemEnvelope> {
    vec![
        item(json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]})),
        user_with_images("first", 2),
        item(json!({"type":"function_call","name":"shot","arguments":"{}","call_id":"a"})),
        tool_output_with_images("a", 2),
        user_with_images("second", 2),
        item(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]})),
        user_with_images("current", 1),
    ]
    .into_iter()
    .map(ResponseItemEnvelope::new)
    .collect()
}

#[test]
fn bound_checkpoint_images_without_limit_or_under_limit_is_a_no_op() {
    let original = history();
    let mut unbounded = original.clone();
    bound_checkpoint_images(&mut unbounded, None).expect("no limit");
    assert_eq!(unbounded, original);
    // 7 images fit within the 80% target of a cap of 9.
    let mut within_target = original.clone();
    bound_checkpoint_images(&mut within_target, Some(9)).expect("within target");
    assert_eq!(within_target, original);
}

#[test]
fn bound_checkpoint_images_replaces_oldest_settled_images_and_keeps_current() {
    let mut bounded = history();
    // Cap 5 leaves a target of 4: one protected current image plus two settled ones.
    bound_checkpoint_images(&mut bounded, Some(5)).expect("bounded");
    assert_eq!(total(&bounded), 3);
    // Current input and the newest settled image message stay verbatim.
    assert_eq!(bounded[6], history()[6]);
    assert_eq!(bounded[4], history()[4]);
    // Older images become a model-visible notice instead of disappearing silently.
    assert_eq!(image_count(&bounded[3].item), 0);
    assert_eq!(image_count(&bounded[1].item), 0);
    let ResponseItem::FunctionCallOutput { output, .. } = &bounded[3].item else {
        panic!("tool output kept its shape");
    };
    let parts = output.content_items().expect("content items");
    assert_eq!(parts.len(), 2);
    assert!(parts.iter().all(|part| matches!(
        part,
        FunctionCallOutputContentItem::InputText { text } if text == NOTICE
    )));
    let ResponseItem::Message { content, .. } = &bounded[1].item else {
        panic!("message kept its shape");
    };
    assert_eq!(
        content
            .iter()
            .filter(|part| matches!(part, ContentItem::InputText { text } if text == NOTICE))
            .count(),
        2
    );
}

#[test]
fn bound_checkpoint_images_fails_without_mutation_when_protected_input_exceeds_limit() {
    let mut history = history();
    history.push(ResponseItemEnvelope::new(user_with_images("huge", 4)));
    let original = history.clone();
    let err = bound_checkpoint_images(&mut history, Some(3)).expect_err("current too large");
    assert!(matches!(
        err.details(),
        CodexErrorDetails::ImageLimitExceeded { count: 4, limit: 3 }
    ));
    assert_eq!(history, original);
}

fn current_with_id(images: usize) -> ResponseItem {
    let mut content = vec![json!({"type":"input_text","text":"current"})];
    content.extend((0..images).map(|_| json!({"type":"input_image","image_url":IMAGE})));
    item(json!({"type":"message","role":"user","id":"msg_current","content":content}))
}

fn checkpoint_only() -> Vec<ResponseItemEnvelope> {
    vec![ResponseItemEnvelope::new(item(
        json!({"type":"compaction","encrypted_content":"summary"}),
    ))]
}

#[test]
fn preserve_current_user_images_reinserts_dropped_current_input_when_over_limit() {
    let current = current_with_id(2);
    assert!(current.id().is_some());
    let original = vec![user_with_images("old", 3), current.clone()];
    let mut checkpoint = checkpoint_only();
    preserve_current_user_images(&original, &[None, None], &mut checkpoint, Some(4))
        .expect("preserved");
    assert_eq!(checkpoint.len(), 2);
    assert_eq!(checkpoint[0].item, current);
    assert!(matches!(
        checkpoint[1].item,
        ResponseItem::Compaction { .. }
    ));
}

#[test]
fn preserve_current_user_images_leaves_ordinary_compactions_unchanged() {
    let original = vec![user_with_images("old", 3), current_with_id(2)];
    for limit in [None, Some(5), Some(50)] {
        let mut checkpoint = checkpoint_only();
        preserve_current_user_images(&original, &[None, None], &mut checkpoint, limit)
            .expect("no-op");
        assert_eq!(checkpoint, checkpoint_only(), "limit {limit:?}");
    }
    // Without current images there is nothing to preserve.
    let mut checkpoint = checkpoint_only();
    preserve_current_user_images(
        &[user_with_images("old", 9), user_with_images("t", 0)],
        &[None, None],
        &mut checkpoint,
        Some(1),
    )
    .expect("no current images");
    assert_eq!(checkpoint, checkpoint_only());
}

#[test]
fn preserve_current_user_images_keeps_legacy_resumed_items_without_ids() {
    // Resumed legacy rollouts may carry a pasted image in a user message with no id.
    let legacy = user_with_images("pasted", 1);
    assert!(legacy.id().is_none());
    let original = vec![user_with_images("old", 3), legacy];
    for limit in [None, Some(50), Some(2)] {
        let mut checkpoint = checkpoint_only();
        preserve_current_user_images(&original, &[None, None], &mut checkpoint, limit)
            .expect("legacy compaction must not fail");
        assert_eq!(checkpoint, checkpoint_only(), "limit {limit:?}");
    }
}

#[test]
fn request_formatting_preserves_image_occurrence_count() {
    // The pre-send budget counts the raw prompt instead of a formatted clone.
    let prompt = crate::client_common::Prompt {
        input: history()
            .into_iter()
            .map(|envelope| envelope.item)
            .collect(),
        ..Default::default()
    };
    let raw = prompt.input.iter().map(image_count).sum::<usize>();
    let mut model_info = codex_models_manager::model_info::model_info_from_slug("gpt-5.4");
    for (lite, original_detail) in [(false, true), (false, false), (true, false)] {
        model_info.use_responses_lite = lite;
        model_info.supports_image_detail_original = original_detail;
        let formatted = prompt.get_formatted_input_for_request(&model_info);
        assert_eq!(formatted.iter().map(image_count).sum::<usize>(), raw);
    }
}

#[test]
fn checkpoint_target_leaves_headroom_below_the_cap() {
    assert_eq!(CHECKPOINT_IMAGE_HEADROOM_PERCENT, 80);
    assert_eq!(checkpoint_image_target(50), 40);
    assert_eq!(checkpoint_image_target(9), 7);
    assert_eq!(checkpoint_image_target(1), 0);
    assert_eq!(checkpoint_image_target(0), 0);
}

#[test]
fn bound_checkpoint_images_trims_to_target_even_when_total_is_within_cap() {
    // 7 images fit the cap of 7, but the checkpoint keeps only 5 (80%).
    let mut bounded = history();
    bound_checkpoint_images(&mut bounded, Some(7)).expect("bounded");
    assert_eq!(total(&bounded), 5);
    assert_eq!(bounded[6], history()[6]);
    assert_eq!(bounded[4], history()[4]);
    assert_eq!(bounded[3], history()[3]);
    assert_eq!(image_count(&bounded[1].item), 0);
}

#[test]
fn bound_checkpoint_images_allows_protected_input_between_target_and_cap() {
    let mut history = history();
    history.push(ResponseItemEnvelope::new(user_with_images("batch", 5)));
    // Target is 4, but protected current input may use the full cap of 5.
    bound_checkpoint_images(&mut history, Some(5)).expect("protected within cap");
    assert_eq!(total(&history), 5);
    assert_eq!(image_count(&history[7].item), 5);
}

#[test]
fn validate_envelopes_checks_assembled_history() {
    let history = history();
    assert!(validate_envelopes(&history, None).is_ok());
    assert!(validate_envelopes(&history, Some(7)).is_ok());
    let err = validate_envelopes(&history, Some(6)).expect_err("over cap");
    assert!(matches!(
        err.details(),
        CodexErrorDetails::ImageLimitExceeded { count: 7, limit: 6 }
    ));
}
