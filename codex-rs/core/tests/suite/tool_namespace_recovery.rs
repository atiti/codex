use anyhow::Result;
use codex_features::Feature;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::fs;

/// A saved old-Claude call resumes through the Azure request path. Only the
/// request copy gains identity; the completed command and rollout stay intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_claude_call_recovers_namespace_without_repeating_effect() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let call_id = "toolu_legacy_effect";
    responses::mount_sse_sequence(
        &source,
        vec![
            responses::sse(vec![
                responses::ev_function_call(
                    call_id,
                    "exec_command",
                    &json!({"cmd":"printf x >> effect.txt; printf completed-once"}).to_string(),
                ),
                responses::ev_completed("tool-response"),
            ]),
            responses::sse_completed("saved"),
        ],
    )
    .await;
    let fallback =
        responses::mount_sse_once(&destination, responses::sse_completed("resumed")).await;
    let initial = test_codex()
        .with_model("gpt-5.5")
        .with_model_info_override("gpt-5.5", |model| model.use_responses_lite = true)
        .with_config(|config| {
            config.model_provider_id = "agentroute-claude".into();
            config.model_provider.supports_websockets = false;
            config.features.enable(Feature::IncrementalTools).unwrap();
            config.model_post_turn_compact_threshold_percent = 0;
        })
        .build_with_auto_env(&source)
        .await?;
    initial.submit_turn("Perform the effect once").await?;
    let effect_path = initial.cwd_path().join("effect.txt");
    assert_eq!(fs::read_to_string(&effect_path)?, "x");
    let home = initial.home.clone();
    let path = initial
        .session_configured
        .rollout_path
        .clone()
        .expect("saved rollout");
    initial.codex.shutdown_and_wait().await?;
    let before = fs::read(&path)?;
    let resumed = test_codex()
        .with_model("gpt-5.5")
        .with_model_info_override("gpt-5.5", |model| model.use_responses_lite = true)
        .with_config(|config| {
            config.model_provider_id = "agentroute-azure".into();
            config.model_provider.supports_websockets = false;
            config.features.enable(Feature::IncrementalTools).unwrap();
            config.model_post_turn_compact_threshold_percent = 0;
        })
        .resume(&destination, home, path.clone())
        .await?;
    resumed
        .submit_turn("Continue from the completed effect")
        .await?;
    resumed.codex.shutdown_and_wait().await?;
    assert!(fs::read(path)?.starts_with(&before));
    assert_eq!(fs::read_to_string(effect_path)?, "x");
    let request = fallback.single_request();
    let input = request.input();
    let call = input
        .iter()
        .find(|item| item["type"] == "function_call" && item["call_id"] == call_id)
        .expect("saved call");
    assert_eq!(call["namespace"], "functions");
    assert!(
        request
            .function_call_output_text(call_id)
            .expect("saved output")
            .contains("completed-once")
    );
    let saved: Vec<serde_json::Value> = String::from_utf8(before)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert!(saved.iter().any(|line| {
        let item = &line["payload"];
        item["type"] == "function_call"
            && item["call_id"] == call_id
            && item.get("namespace").is_none()
    }));
    Ok(())
}

