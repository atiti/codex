//! Quota recovery stays inside one turn, after committed tool outputs, and is opt-in.
use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_features::Feature;
use codex_model_provider_info::ModelProviderCapabilities;
use codex_model_provider_info::RemoteCompactionSupport;
use codex_model_provider_info::built_in_model_providers;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::fs_wait;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_successful_turn;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::fs;
use std::path::Path;
use wiremock::ResponseTemplate;

fn denial() -> ResponseTemplate {
    ResponseTemplate::new(429).set_body_json(json!({
        "error": {"type": "usage_limit_reached", "resets_at": 1800000000}
    }))
}

#[test_case::test_case(true; "a fitting proposal advances recovery")]
#[test_case::test_case(false; "a repeated context rejection stops recovery")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_retries_only_native_context_rejections(make_progress: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let initial = responses::mount_response_sequence(&source, vec![denial()]).await;
    let final_request = if make_progress {
        Some(responses::mount_sse_once(&destination, responses::sse_completed("finished")).await)
    } else {
        None
    };
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    let codex = test_codex()
        .with_model_info_override("gpt-5.4", |info| {
            info.context_window = Some(1);
            info.max_context_window = Some(1);
            info.effective_context_window_percent = 100;
        })
        .with_model("gpt-5.5")
        .with_pre_build_hook(move |home| {
            install_hooks(home, /*opt_in*/ true, /*gated*/ false);
            let path = home.join("route.py");
            let script = fs::read_to_string(&path).expect("read quota fixture");
            let choice = if make_progress {
                "'gpt-5.5' if p.get('quota_recovery_context_rejections') else 'gpt-5.4'"
            } else {
                "'gpt-5.4'"
            };
            fs::write(
                path,
                script.replace("'model': 'gpt-5.5'", &format!("'model': {choice}")),
            )
            .expect("write context admission fixture");
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("enable model switching");
            config.model_post_turn_compact_threshold_percent = 0;
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    let prompt = "Record this multi-token user input before attempting recovery.";
    codex.submit_turn(prompt).await?;
    let _ = initial.single_request();
    if let Some(request) = final_request {
        let request = request.single_request();
        assert_eq!(request.body_json()["model"], "gpt-5.5");
        assert!(request.body_contains_text(prompt));
    } else {
        assert!(
            destination
                .received_requests()
                .await
                .expect("capture destination requests")
                .is_empty()
        );
    }
    let rows: Vec<serde_json::Value> =
        fs::read_to_string(codex.codex_home_path().join("routing.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
    assert_eq!(rows.len(), 3);
    assert!(rows[0]["quota_recovery_context_tokens"].is_null());
    assert!(
        rows[1]["quota_recovery_context_tokens"]
            .as_u64()
            .is_some_and(|used| used > 1)
    );
    assert!(rows[1]["quota_recovery_context_rejections"].is_null());
    assert_eq!(
        rows[2]["quota_recovery_context_rejections"],
        json!([
            {"model_provider": "destination-test", "model": "gpt-5.4"},
        ])
    );
    assert_eq!(
        rows[1]["quota_recovery_policy_id"],
        rows[0]["routing_invocation_id"]
    );
    assert_eq!(
        rows[2]["quota_recovery_policy_id"],
        rows[1]["quota_recovery_policy_id"]
    );
    assert_ne!(
        rows[2]["routing_invocation_id"],
        rows[1]["routing_invocation_id"]
    );
    assert_eq!(rows[2]["quota_recovery"], rows[1]["quota_recovery"]);
    Ok(())
}

fn install_hooks(home: &Path, opt_in: bool, gated: bool) {
    let script = format!(
        r#"import json, sys, time
from pathlib import Path
p = json.load(sys.stdin)
home = Path({home:?})
with (home / 'routing.jsonl').open('a') as f:
    f.write(json.dumps(p) + '\n')
if not p.get('quota_recovery'):
    print(json.dumps({{'hookSpecificOutput': {{'hookEventName': 'UserPromptSubmit', 'recoverOnQuota': {opt_in}}}}}))
if p.get('quota_recovery'):
    (home / 'recovery-started').touch()
    if {gated}:
        while not (home / 'release').exists():
            time.sleep(0.01)
    print(json.dumps({{'hookSpecificOutput': {{'hookEventName': 'UserPromptSubmit',
        'model': 'gpt-5.5', 'modelProvider': 'destination-test',
        'reasoningEffort': 'high', 'requireAppliedRoute': True, 'stripProviderState': True}}}}))
"#,
        home = home.to_string_lossy(),
        gated = if gated { "True" } else { "False" },
        opt_in = if opt_in { "True" } else { "False" }
    );
    fs::write(home.join("route.py"), script).expect("quota recovery test fixture");
    fs::write(home.join("unrelated.py"), format!(
        "from pathlib import Path\np = Path({:?})\np.write_text(p.read_text() + 'x' if p.exists() else 'x')\n",
        home.join("unrelated-count").to_string_lossy(),
    )).expect("quota recovery test fixture");
    fs::write(home.join("hooks.json"), json!({"hooks": {"UserPromptSubmit": [{"hooks": [
        {"type": "command", "command": format!("python3 {}", home.join("route.py").display()),
},
        {"type": "command", "command": format!("python3 {}", home.join("unrelated.py").display())}
    ]}]}}).to_string()).expect("quota recovery test fixture");
}

#[test_case::test_case(false; "probed account was replaced before admission")]
#[test_case::test_case(true; "probed account remains eligible")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_binds_destination_to_the_probed_account(
    account_matches: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let target = responses::start_mock_server().await;
    let source_requests = responses::mount_response_sequence(&source, vec![denial()]).await;
    let target_requests = if account_matches {
        Some(responses::mount_sse_once(&target, responses::sse_completed("done")).await)
    } else {
        None
    };
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", target.uri()));
    provider.supports_websockets = false;
    let current_account = if account_matches {
        "account-b"
    } else {
        "account-c"
    };
    let test = test_codex()
        .with_pre_build_hook(move |home| {
            let profile = home.join("destination-profile");
            fs::create_dir(&profile).expect("create destination profile");
            fs::write(profile.join("auth.json"), json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "id_token": "e30.e30.signature",
                    "access_token": "destination-access-token",
                    "refresh_token": "destination-refresh-token",
                    "account_id": current_account,
                },
                "last_refresh": chrono::Utc::now(),
            }).to_string()).expect("write fixture profile credentials");
            install_hooks(home, /*opt_in*/ true, /*gated*/ false);
            let route = home.join("route.py");
            let script = fs::read_to_string(&route).expect("read route fixture");
            fs::write(route, script.replace(
                "'reasoningEffort': 'high',",
                "'reasoningEffort': 'high', 'quotaRecoveryExpectedAccountId': 'account-b',\n        'chatgptProfileHome': str(home / 'destination-profile'),",
            )).expect("write recovery account route");
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config.features.enable(Feature::StepModelSwitching).expect("enable quota recovery");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_providers.insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Continue on an eligible account".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    if let Some(target_requests) = target_requests {
        wait_for_successful_turn(&test.codex).await;
        assert_eq!(
            target_requests
                .single_request()
                .header("chatgpt-account-id")
                .as_deref(),
            Some("account-b")
        );
    } else {
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        assert!(
            target
                .received_requests()
                .await
                .expect("capture target requests")
                .is_empty()
        );
    }
    let _ = source_requests.single_request();
    assert!(test.codex_home_path().join("recovery-started").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_pre_turn_ignores_stopped_initial_handler() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let initial = responses::mount_response_sequence(
        &source,
        vec![
            responses::sse_response(responses::sse(vec![
                responses::ev_assistant_message("first", "saved progress"),
                responses::ev_completed_with_tokens("before", 120_000),
            ])),
            denial(),
        ],
    )
    .await;
    let fallback = responses::mount_sse_once(
        &destination,
        responses::sse(vec![responses::ev_completed("unexpected")]),
    )
    .await;
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_pre_build_hook(|home| {
            install_hooks(home, /*opt_in*/ true, /*gated*/ false);
            let stop = home.join("stop.py");
            fs::write(
                &stop,
                r#"import json, sys
p = json.load(sys.stdin)
if p.get("prompt") == "stop":
    print(json.dumps({"continue": False, "stopReason": "stop this input"}))
"#,
            )
            .expect("write stop hook");
            let path = home.join("hooks.json");
            let mut hooks: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).expect("read hooks")).expect("parse hooks");
            hooks["hooks"]["UserPromptSubmit"][0]["hooks"]
                .as_array_mut()
                .expect("hook list")
                .push(json!({"type": "command", "command": format!("python3 {}", stop.display())}));
            fs::write(path, hooks.to_string()).expect("configure stop hook");
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("enable quota recovery");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_provider.capabilities = Some(ModelProviderCapabilities {
                remote_compaction: Some(RemoteCompactionSupport::Unsupported),
                ..Default::default()
            });
            config.model_auto_compact_token_limit = Some(100_000);
            config.model_post_turn_compact_threshold_percent = 0;
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    test.submit_turn("save progress").await?;
    test.submit_turn("stop").await?;
    assert_eq!(initial.requests().len(), 2);
    assert!(fallback.requests().is_empty());
    let routes: Vec<serde_json::Value> =
        fs::read_to_string(test.codex_home_path().join("routing.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
    assert!(routes.iter().all(|row| row["quota_recovery"].is_null()));
    Ok(())
}

#[derive(Clone, Copy)]
enum CompactorQuota {
    LocalPreviousModel,
    RemotePreviousQuotaFallbackSucceeds,
    RemotePreviousQuotaFallbackFails,
    RemoteCurrentQuota,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_advances_accepted_policy_from_pre_turn_compaction_to_sampling() -> Result<()>
{
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let first_hop = responses::start_mock_server().await;
    let second_hop = responses::start_mock_server().await;
    let initial = responses::mount_response_sequence(
        &source,
        vec![
            responses::sse_response(responses::sse(vec![
                responses::ev_assistant_message("first", "saved progress"),
                responses::ev_completed_with_tokens("before", 120_000),
            ])),
            ResponseTemplate::new(/*status*/ 429)
                .insert_header("retry-after-ms", "1")
                .set_body_json(json!({"error": {"code": "rate_limit_exceeded"}})),
        ],
    )
    .await;
    let retried = responses::mount_response_sequence(
        &first_hop,
        vec![
            responses::sse_response(responses::sse(vec![
                responses::ev_assistant_message("summary", "portable progress summary"),
                responses::ev_completed_with_tokens("compacted", 100),
            ])),
            denial(),
        ],
    )
    .await;
    let finished =
        responses::mount_sse_once(&second_hop, responses::sse_completed("finished")).await;
    let provider = |server: &wiremock::MockServer| {
        let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
        provider.base_url = Some(format!("{}/v1", server.uri()));
        provider.supports_websockets = false;
        provider.request_max_retries = Some(0);
        provider.stream_max_retries = Some(0);
        provider.capabilities = Some(ModelProviderCapabilities {
            remote_compaction: Some(RemoteCompactionSupport::Unsupported),
            ..Default::default()
        });
        provider
    };
    let first_provider = provider(&first_hop);
    let second_provider = provider(&second_hop);
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_pre_build_hook(|home| {
            install_hooks(home, /*opt_in*/ true, /*gated*/ false);
            let path = home.join("route.py");
            let script = fs::read_to_string(&path).expect("read quota fixture");
            fs::write(path, script.replace(
                "'modelProvider': 'destination-test'",
                "'modelProvider': 'destination-test' if len(p['quota_recovery']) == 1 else 'last-destination-test'",
            )).expect("write multi-hop quota fixture");
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config.features.enable(Feature::StepModelSwitching).expect("enable model switching");
            config.features.disable(Feature::AsyncCompaction);
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_provider.capabilities = Some(ModelProviderCapabilities {
                remote_compaction: Some(RemoteCompactionSupport::Unsupported),
                ..Default::default()
            });
            config.model_auto_compact_token_limit = Some(100_000);
            config.model_post_turn_compact_threshold_percent = 0;
            config.model_providers.insert("destination-test".into(), first_provider);
            config.model_providers.insert("last-destination-test".into(), second_provider);
        })
        .build_with_auto_env(&source)
        .await?;
    test.submit_turn("save progress").await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "finish the saved work".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(initial.requests().len(), 2);
    let requests = retried.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].body_contains_text("finish the saved work"));
    assert!(requests[1].body_contains_text("finish the saved work"));
    assert!(
        finished
            .single_request()
            .body_contains_text("finish the saved work")
    );
    let path = test.codex_home_path().join("routing.jsonl");
    let rows: Vec<serde_json::Value> = fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let accepted = rows
        .iter()
        .find(|row| row["prompt"] == "finish the saved work")
        .expect("accepted input");
    let recoveries: Vec<_> = rows
        .iter()
        .filter(|row| row["quota_recovery"].is_array())
        .collect();
    assert_eq!(recoveries.len(), 2);
    assert_eq!(
        recoveries[0]["quota_recovery_policy_id"],
        accepted["routing_invocation_id"]
    );
    assert_eq!(
        recoveries[1]["quota_recovery_policy_id"],
        recoveries[0]["routing_invocation_id"]
    );
    assert_eq!(
        recoveries[1]["quota_recovery_active_reasoning_effort"],
        "high"
    );
    assert_eq!(recoveries[1]["model_provider"], "destination-test");
    assert_eq!(recoveries[0]["quota_recovery"][0]["cause"], "rate_limit");
    assert_eq!(
        recoveries[1]["quota_recovery"][0],
        recoveries[0]["quota_recovery"][0]
    );
    assert_eq!(
        recoveries[1]["quota_recovery"][1]["model_provider"],
        "destination-test"
    );
    assert!(recoveries[1]["quota_recovery"][1]["cause"].is_null());
    Ok(())
}

#[test_case::test_case(CompactorQuota::LocalPreviousModel; "local previous model reaches quota")]
#[test_case::test_case(CompactorQuota::RemotePreviousQuotaFallbackSucceeds; "remote previous quota preserves successful current model retry")]
#[test_case::test_case(CompactorQuota::RemotePreviousQuotaFallbackFails; "remote previous quota survives ordinary current model failure")]
#[test_case::test_case(CompactorQuota::RemoteCurrentQuota; "remote current model quota after previous model fails")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_previous_compactor_reports_active_policy_model(
    quota: CompactorQuota,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let previous_model = "gpt-5.4";
    let current_model = "gpt-5.2";
    let mut source_responses = vec![responses::sse_response(responses::sse(vec![
        responses::ev_assistant_message("first", "saved progress"),
        responses::ev_completed_with_tokens("before", 500),
    ]))];
    let mut expected_source_models = vec![previous_model, previous_model];
    let ordinary_error = || {
        ResponseTemplate::new(/*status*/ 404).set_body_json(json!({
            "error": {"type": "invalid_request_error", "param": "model", "message": "Model unavailable"}
        }))
    };
    let exhausted_model = match quota {
        CompactorQuota::LocalPreviousModel => {
            source_responses.push(denial());
            Some(previous_model)
        }
        CompactorQuota::RemotePreviousQuotaFallbackSucceeds => {
            source_responses.extend([
                denial(),
                responses::sse_response(responses::sse(vec![
                    json!({"type": "response.output_item.done", "item": {"type": "compaction", "encrypted_content": "saved-progress"}}),
                    responses::ev_completed_with_tokens("compact", 100),
                ])),
                responses::sse_response(responses::sse_completed("finished")),
            ]);
            expected_source_models.extend([current_model, current_model]);
            None
        }
        CompactorQuota::RemotePreviousQuotaFallbackFails => {
            source_responses.extend([denial(), ordinary_error()]);
            expected_source_models.push(current_model);
            Some(previous_model)
        }
        CompactorQuota::RemoteCurrentQuota => {
            source_responses.extend([ordinary_error(), denial()]);
            expected_source_models.push(current_model);
            Some(current_model)
        }
    };
    let initial = responses::mount_response_sequence(&source, source_responses).await;
    let fallback = if exhausted_model.is_some() {
        Some(
            responses::mount_response_sequence(
                &destination,
                vec![
                    responses::sse_response(responses::sse(vec![
                        responses::ev_assistant_message("summary", "saved progress summarized"),
                        responses::ev_completed_with_tokens("compact", 100),
                    ])),
                    responses::sse_response(responses::sse_completed("finished")),
                ],
            )
            .await,
        )
    } else {
        None
    };
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    let remote = !matches!(quota, CompactorQuota::LocalPreviousModel);
    let test = test_codex()
        .with_model_info_override(previous_model, |info| {
            info.comp_hash = Some("previous".into())
        })
        .with_model_info_override(current_model, |info| {
            info.comp_hash = Some("current".into())
        })
        .with_model(previous_model)
        .with_pre_build_hook(|home| install_hooks(home, /*opt_in*/ true, /*gated*/ false))
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("enable quota recovery fixture");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.features.disable(Feature::AsyncCompaction);
            config.model_provider.capabilities = Some(ModelProviderCapabilities {
                remote_compaction: Some(if remote {
                    RemoteCompactionSupport::V2
                } else {
                    RemoteCompactionSupport::Unsupported
                }),
                ..Default::default()
            });
            config.model_post_turn_compact_threshold_percent = 0;
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    test.submit_turn("Save progress").await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Continue on the next model".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(
                codex_protocol::protocol::ThreadSettingsOverrides {
                    model: Some(current_model.into()),
                    ..Default::default()
                },
            ),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = initial.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["model"]
                .as_str()
                .expect("request model")
                .to_owned())
            .collect::<Vec<_>>(),
        expected_source_models
    );
    assert_eq!(
        requests[1].inputs_of_type("compaction_trigger").len(),
        usize::from(remote)
    );
    if remote {
        assert_eq!(requests[2].inputs_of_type("compaction_trigger").len(), 1);
    }
    let rows: Vec<serde_json::Value> =
        fs::read_to_string(test.codex_home_path().join("routing.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
    let recovery = rows
        .iter()
        .filter(|row| row["quota_recovery"].is_array())
        .collect::<Vec<_>>();
    if let Some(exhausted_model) = exhausted_model {
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0]["model"], exhausted_model);
        assert_eq!(recovery[0]["quota_recovery_active_model"], current_model);
        assert_eq!(
            recovery[0]["quota_recovery"],
            json!([{ "model_provider": "openai", "model": exhausted_model }])
        );
        assert_eq!(
            fallback
                .expect("recovery destination mock")
                .requests()
                .iter()
                .map(|request| request.body_json()["model"]
                    .as_str()
                    .expect("recovery model")
                    .to_owned())
                .collect::<Vec<_>>(),
            ["gpt-5.5", "gpt-5.5"]
        );
    } else {
        assert!(recovery.is_empty());
        assert!(
            destination
                .received_requests()
                .await
                .expect("request capture")
                .is_empty()
        );
        assert!(requests[3].body_contains_text("saved-progress"));
    }
    Ok(())
}

#[test_case::test_case(false, false, false; "pre turn continues")]
#[test_case::test_case(true, false, false; "mid turn preserves effect")]
#[test_case::test_case(false, true, false; "pre turn stops at exhausted destination")]
#[test_case::test_case(false, false, true; "remote pre turn continues")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_during_foreground_compaction(
    mid_turn: bool,
    exhausted: bool,
    remote: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let first = if mid_turn {
        responses::ev_function_call(
            "effect",
            "exec_command",
            &json!({"cmd":"printf x >> effect.txt; printf completed-once"}).to_string(),
        )
    } else {
        responses::ev_assistant_message("first", "saved progress")
    };
    let initial = responses::mount_response_sequence(
        &source,
        vec![
            responses::sse_response(responses::sse(vec![
                first,
                responses::ev_completed_with_tokens("before", 120_000),
            ])),
            denial(),
        ],
    )
    .await;
    let fallback = responses::mount_response_sequence(
        &destination,
        if exhausted {
            vec![denial()]
        } else {
            vec![
                responses::sse_response(responses::sse(vec![
                    responses::ev_assistant_message(
                        "summary",
                        "The effect completed once; finish without repeating it.",
                    ),
                    responses::ev_completed_with_tokens("compact", 100),
                ])),
                responses::sse_response(responses::sse(vec![
                    responses::ev_assistant_message("final", "finished"),
                    responses::ev_completed("after"),
                ])),
            ]
        },
    )
    .await;
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    provider.request_max_retries = Some(0);
    provider.stream_max_retries = Some(0);
    provider.capabilities = Some(ModelProviderCapabilities {
        remote_compaction: Some(RemoteCompactionSupport::Unsupported),
        ..Default::default()
    });
    let test = test_codex().with_model("gpt-5.5")
        .with_pre_build_hook(|home| {
            install_hooks(home, /*opt_in*/ true, /*gated*/ false);
            fs::write(home.join("count-compact.py"), format!("from pathlib import Path\np=Path({:?})\np.write_text(p.read_text()+'x' if p.exists() else 'x')\n", home.join("compact-count").to_string_lossy())).expect("write compaction hook");
            let path = home.join("hooks.json");
            let mut hooks:serde_json::Value=serde_json::from_slice(&fs::read(&path).expect("read compaction hooks")).expect("parse compaction hooks");
            hooks["hooks"]["PreCompact"]=json!([{"hooks":[{"type":"command","command":format!("python3 {}", home.join("count-compact.py").display())}]}]);
            fs::write(path, hooks.to_string()).expect("write compaction hook configuration");
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config.features.enable(Feature::StepModelSwitching).expect("enable quota recovery fixture");
            config.model_provider.request_max_retries=Some(0);
            config.model_provider.stream_max_retries=Some(0);
            config.model_provider.capabilities=Some(ModelProviderCapabilities {
                remote_compaction:Some(if remote { RemoteCompactionSupport::V2 } else { RemoteCompactionSupport::Unsupported }),
                ..Default::default()
            });
            config.model_auto_compact_token_limit=Some(100_000);
            config.model_post_turn_compact_threshold_percent=0;
            config.model_providers.insert("destination-test".into(),provider);
        }).build_with_auto_env(&source).await?;
    test.submit_turn("Perform the effect once").await?;
    if !mid_turn {
        test.submit_turn("Continue from saved progress").await?;
    }
    assert_eq!(initial.requests().len(), 2);
    assert_eq!(fallback.requests().len(), if exhausted { 1 } else { 2 });
    assert_eq!(
        fs::read_to_string(test.codex_home_path().join("compact-count"))?,
        "x"
    );
    assert_eq!(
        fs::read_to_string(test.codex_home_path().join("unrelated-count"))?,
        if mid_turn { "x" } else { "xx" }
    );
    let routes: Vec<serde_json::Value> =
        fs::read_to_string(test.codex_home_path().join("routing.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
    let recovery: Vec<_> = routes
        .iter()
        .filter(|row| row["quota_recovery"].is_array())
        .collect();
    assert_eq!(recovery.len(), if exhausted { 2 } else { 1 });
    assert!(
        recovery
            .iter()
            .all(|row| row["turn_id"] == recovery[0]["turn_id"])
    );
    assert_eq!(recovery[0]["model"], "gpt-5.5");
    if mid_turn {
        assert_eq!(fs::read_to_string(test.cwd_path().join("effect.txt"))?, "x");
        assert!(
            fallback.requests()[0]
                .function_call_output_text("effect")
                .expect("saved completed effect")
                .contains("completed-once")
        );
    } else {
        assert!(
            !fallback.requests()[0]
                .body_json()
                .to_string()
                .contains("Continue from saved progress")
        );
        if !exhausted {
            assert!(
                fallback.requests()[1]
                    .body_json()
                    .to_string()
                    .contains("Continue from saved progress")
            );
        }
    }
    Ok(())
}

#[test_case::test_case(true, false, false; "continues once with settled tool output")]
#[test_case::test_case(true, false, true; "drains tools after quota in the same stream")]
#[test_case::test_case(false, false, false; "does not replay unregistered hooks")]
#[test_case::test_case(true, true, false; "does not retry exhausted destination")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_preserves_tools_and_bounds_routes(
    opt_in: bool,
    destination_exhausted: bool,
    quota_during_stream: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let args = json!({"cmd": "printf x >> effect.txt; printf effect-recorded"});
    let mut events = vec![
        responses::ev_response_created("tool-response"),
        responses::ev_function_call("effect", "exec_command", &args.to_string()),
    ];
    let source_responses = if quota_during_stream {
        events.push(json!({"type": "response.failed", "response": {
            "error": {"code": "insufficient_quota", "message": "quota exhausted"}
        }}));
        vec![responses::sse_response(responses::sse(events))]
    } else {
        events.push(responses::ev_completed("tool-response"));
        vec![responses::sse_response(responses::sse(events)), denial()]
    };
    let initial = responses::mount_response_sequence(&source, source_responses).await;
    let fallback = if opt_in {
        Some(
            responses::mount_response_sequence(
                &destination,
                vec![if destination_exhausted {
                    denial()
                } else {
                    responses::sse_response(responses::sse(vec![
                        responses::ev_response_created("fallback-response"),
                        responses::ev_assistant_message("answer", "finished"),
                        responses::ev_completed("fallback-response"),
                    ]))
                }],
            )
            .await,
        )
    } else {
        None
    };
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    provider.request_max_retries = Some(0);
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_pre_build_hook(move |home| install_hooks(home, opt_in, /*gated*/ false))
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("quota recovery test fixture");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_post_turn_compact_threshold_percent = 0;
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    test.submit_turn("Perform the effect, then finish").await?;
    assert_eq!(fs::read_to_string(test.cwd_path().join("effect.txt"))?, "x");
    assert_eq!(
        fs::read_to_string(test.codex_home_path().join("unrelated-count"))?,
        "x"
    );
    assert_eq!(
        initial.requests().len(),
        if quota_during_stream { 1 } else { 2 }
    );
    assert_eq!(
        destination
            .received_requests()
            .await
            .expect("quota recovery test fixture")
            .len(),
        usize::from(opt_in)
    );
    let routes = fs::read_to_string(test.codex_home_path().join("routing.jsonl"))?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        routes.len(),
        if opt_in {
            if destination_exhausted { 3 } else { 2 }
        } else {
            1
        }
    );
    assert!(
        routes
            .iter()
            .all(|row| row["turn_id"] == routes[0]["turn_id"])
    );
    if opt_in {
        let request = fallback
            .expect("quota recovery test fixture")
            .single_request();
        assert!(
            request
                .function_call_output_text("effect")
                .expect("quota recovery test fixture")
                .contains("effect-recorded")
        );
        assert_eq!(request.body_json()["reasoning"]["effort"], "high");
        assert_eq!(
            request
                .input()
                .iter()
                .filter(|item| item["role"] == "user"
                    && item.to_string().contains("Perform the effect, then finish"))
                .count(),
            1
        );
    }
    Ok(())
}

#[test_case::test_case(true, true; "stream throttle clears on same deployment")]
#[test_case::test_case(false, true; "http throttle clears on same deployment")]
#[test_case::test_case(true, false; "stream throttle continues on replacement")]
#[test_case::test_case(false, false; "http throttle continues on replacement")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_after_deployment_throttle(
    streamed: bool,
    source_recovers: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let args = json!({"cmd": "printf x >> effect.txt; printf recorded"});
    let throttled = if streamed {
        responses::sse_response(responses::sse(vec![json!({
            "type": "response.failed", "response": {"error": {
                "code":"rate_limit_exceeded", "headers":{"retry-after-ms":"1"}
            }}
        })]))
    } else {
        ResponseTemplate::new(429).insert_header("retry-after-ms", "1")
            .set_body_json(json!({"error":{"code":"rate_limit_exceeded","message":"Request rate limit exceeded."}}))
    };
    let finished = responses::sse_response(responses::sse(vec![
        responses::ev_response_created("done"),
        responses::ev_assistant_message("answer", "finished"),
        responses::ev_completed("done"),
    ]));
    let same_provider = streamed && !source_recovers;
    let mut reasoning =
        responses::ev_reasoning_item("encitem_origin_reasoning", &["saved reasoning"], &[]);
    reasoning["item"]["encrypted_content"] = json!("opaque-source-state");
    let mut source_replies = vec![
        responses::sse_response(responses::sse(vec![
            responses::ev_response_created("original"),
            reasoning,
            responses::ev_function_call("effect", "exec_command", &args.to_string()),
            responses::ev_completed("original"),
        ])),
        throttled.clone(),
        if source_recovers {
            finished.clone()
        } else {
            throttled
        },
    ];
    if same_provider {
        source_replies.push(finished.clone());
    }
    let initial = responses::mount_response_sequence(&source, source_replies).await;
    let replacement = if source_recovers || same_provider {
        None
    } else {
        Some(responses::mount_response_sequence(&destination, vec![finished]).await)
    };
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    provider.request_max_retries = Some(0);
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_pre_build_hook(move |home| {
            install_hooks(home, /*opt_in*/ true, /*gated*/ false);
            if same_provider {
                let path = home.join("route.py");
                let script = fs::read_to_string(&path).unwrap().replace(
                    "'model': 'gpt-5.5', 'modelProvider': 'destination-test'",
                    "'model': 'gpt-5.4', 'modelProvider': p['model_provider']",
                );
                fs::write(path, script).unwrap();
            }
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("step model switching");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(1);
            config.model_post_turn_compact_threshold_percent = 0;
            if same_provider {
                config.model_providers.insert(
                    config.model_provider_id.clone(),
                    config.model_provider.clone(),
                );
            }
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    test.submit_turn("Perform the effect, then finish").await?;
    assert_eq!(fs::read_to_string(test.cwd_path().join("effect.txt"))?, "x");
    let requests = initial.requests();
    assert_eq!(requests.len(), if same_provider { 4 } else { 3 });
    let final_request = replacement
        .map(|mock| mock.single_request())
        .unwrap_or_else(|| requests.last().unwrap().clone());
    if same_provider {
        assert!(
            requests[2]
                .body_json()
                .to_string()
                .contains("opaque-source-state")
        );
        assert_eq!(final_request.body_json()["model"], "gpt-5.4");
        assert!(
            !final_request
                .body_json()
                .to_string()
                .contains("opaque-source-state")
        );
    }
    assert!(
        final_request
            .function_call_output_text("effect")
            .unwrap()
            .contains("recorded")
    );
    let calls = fs::read_to_string(test.codex_home_path().join("routing.jsonl"))?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(calls.len(), if source_recovers { 1 } else { 2 });
    if !source_recovers {
        assert_eq!(calls[1]["quota_recovery"][0]["cause"], "rate_limit");
        assert_eq!(calls[0]["turn_id"], calls[1]["turn_id"]);
    }
    assert_eq!(
        destination.received_requests().await.unwrap().len(),
        usize::from(!source_recovers && !same_provider)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_ignores_handlers_from_stopped_steer() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    responses::mount_response_sequence(
        &source,
        vec![
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created("tool-response"),
                responses::ev_function_call("held-call", "hold", "{}"),
                responses::ev_completed("tool-response"),
            ])),
            denial(),
        ],
    )
    .await;
    let fallback = responses::mount_sse_once(
        &destination,
        responses::sse(vec![
            responses::ev_response_created("fallback"),
            responses::ev_assistant_message("answer", "finished"),
            responses::ev_completed("fallback"),
        ]),
    )
    .await;

    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    provider.request_max_retries = Some(0);
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_pre_build_hook(|home| {
            let script_path = home.join("steer_route.py");
            fs::write(
                &script_path,
                r#"import json, sys
from pathlib import Path

handler = sys.argv[1]
p = json.load(sys.stdin)
if handler == "accepted":
    with Path(__file__).with_name("steer-routes.jsonl").open("a") as log:
        log.write(json.dumps(p) + "\n")
if p.get("quota_recovery"):
    with Path(__file__).with_name("recovery-handlers").open("a") as log:
        log.write(handler + "\n")
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit",
        "model": "gpt-5.5", "modelProvider": "destination-test", "requireAppliedRoute": True}}))
elif handler == "accepted" and p["prompt"] == "rejected":
    print(json.dumps({"continue": False, "stopReason": "stop this steer"}))
elif p["prompt"] == handler:
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "recoverOnQuota": True}}))
"#,
            )
            .expect("write hook fixture");
            let script_path = script_path.to_string_lossy();
            let script = shlex::try_quote(&script_path).expect("quote hook fixture path");
            fs::write(
                home.join("hooks.json"),
                json!({"hooks": {"UserPromptSubmit": [{"hooks": [
                    {"type": "command", "command": format!("python3 {script} accepted")},
                    {"type": "command", "command": format!("python3 {script} rejected")}
                ]}]}})
                .to_string(),
            )
            .expect("configure steer hooks");
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config.features.disable(Feature::InstantInterrupt);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("enable model switching");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_post_turn_compact_threshold_percent = 0;
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "hold".into(),
                description: "Wait until both steers are queued.".into(),
                input_schema: json!({"type": "object", "properties": {}}),
                defer_loading: false,
            })],
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?
        .thread;
    let input = |text: &str| {
        TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.into(),
            text_elements: Vec::new(),
        }])
    };
    thread.start_or_steer_turn(input("start the turn")).await?;
    let EventMsg::DynamicToolCallRequest(call) = wait_for_event(&thread, |event| {
        matches!(event, EventMsg::DynamicToolCallRequest(request) if request.call_id == "held-call")
    })
    .await
    else {
        unreachable!("expected the held tool call");
    };

    for prompt in ["accepted", "rejected"] {
        assert!(matches!(
            thread.start_or_steer_turn(input(prompt)).await?,
            TurnInputSubmission::Steered { turn_id, .. } if turn_id == call.turn_id
        ));
    }
    thread
        .submit(Op::DynamicToolResponse {
            id: call.call_id,
            response: DynamicToolResponse {
                content_items: Vec::new(),
                success: true,
            },
        })
        .await?;
    wait_for_successful_turn(&thread).await;

    let steers = fallback
        .single_request()
        .message_input_texts("user")
        .into_iter()
        .filter(|text| matches!(text.as_str(), "accepted" | "rejected"))
        .collect::<Vec<_>>();
    assert_eq!(steers, ["accepted"]);
    assert_eq!(
        fs::read_to_string(test.codex_home_path().join("recovery-handlers"))?,
        "accepted\n"
    );
    let rows = fs::read_to_string(test.codex_home_path().join("steer-routes.jsonl"))?;
    let rows: Vec<serde_json::Value> = rows
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let accepted = rows
        .iter()
        .find(|row| row["prompt"] == "accepted")
        .expect("accepted steer");
    let rejected = rows
        .iter()
        .find(|row| row["prompt"] == "rejected")
        .expect("rejected steer");
    let recovery = rows
        .iter()
        .find(|row| row["quota_recovery"].is_array())
        .expect("recovery hook");
    assert_eq!(accepted["model"], rejected["model"]);
    assert_eq!(
        recovery["quota_recovery_policy_id"],
        accepted["routing_invocation_id"]
    );
    assert_ne!(
        recovery["quota_recovery_policy_id"],
        rejected["routing_invocation_id"]
    );
    assert_ne!(
        recovery["routing_invocation_id"],
        accepted["routing_invocation_id"]
    );
    Ok(())
}

#[test_case::test_case(false, false; "cancellation")]
#[test_case::test_case(true, false; "concurrent settings update")]
#[test_case::test_case(false, true; "pre compact cancellation")]
#[test_case::test_case(true, true; "pre compact concurrent settings update")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_cancellation_prevents_destination_request(
    change_settings: bool,
    compact: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let mut replies = Vec::new();
    if compact {
        replies.push(responses::sse_response(responses::sse(vec![
            responses::ev_assistant_message("first", "saved progress"),
            responses::ev_completed_with_tokens("before", 120_000),
        ])));
    }
    replies.push(denial());
    responses::mount_response_sequence(&source, replies).await;
    let destination = responses::start_mock_server().await;
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_pre_build_hook(|home| install_hooks(home, /*opt_in*/ true, /*gated*/ true))
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("quota recovery test fixture");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_auto_compact_token_limit = Some(100_000);
            config.model_auto_compact_token_limit_scope =
                codex_protocol::config_types::AutoCompactTokenLimitScope::Total;
            config.model_post_turn_compact_threshold_percent = 0;
            config.model_provider.capabilities = Some(ModelProviderCapabilities {
                remote_compaction: Some(RemoteCompactionSupport::Unsupported),
                ..Default::default()
            });
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    if compact {
        test.submit_turn("Store progress").await?;
    }
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Start the task".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    fs_wait::wait_for_path_exists(
        test.codex_home_path().join("recovery-started"),
        std::time::Duration::from_secs(10),
    )
    .await?;
    if change_settings {
        let routes = fs::read_to_string(test.codex_home_path().join("routing.jsonl"))?;
        let row: serde_json::Value =
            serde_json::from_str(routes.lines().last().expect("quota recovery test fixture"))?;
        let (reply, outcome) = tokio::sync::oneshot::channel();
        test.codex
            .submit(Op::TurnSettings {
                turn_id: row["turn_id"]
                    .as_str()
                    .expect("quota recovery test fixture")
                    .into(),
                update: codex_protocol::protocol::TurnSettingsUpdate {
                    effort: Some(Some(codex_protocol::openai_models::ReasoningEffort::Low)),
                    ..Default::default()
                },
                reply,
            })
            .await?;
        assert_eq!(
            outcome.await?,
            codex_protocol::protocol::TurnSettingsUpdateOutcome::Applied
        );
        fs::write(test.codex_home_path().join("release"), "release")?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    } else {
        test.codex.submit(Op::Interrupt).await?;
        let aborted = wait_for_event(&test.codex, |event| {
            assert!(
                !matches!(event, EventMsg::Error(_)),
                "cancellation must not be reported as a quota error: {event:?}"
            );
            matches!(event, EventMsg::TurnAborted(_))
        })
        .await;
        let EventMsg::TurnAborted(aborted) = aborted else {
            unreachable!()
        };
        assert_eq!(
            aborted.reason,
            codex_protocol::protocol::TurnAbortReason::Interrupted
        );
        assert!(aborted.error.is_none());
    }
    assert!(
        destination
            .received_requests()
            .await
            .expect("quota recovery test fixture")
            .is_empty()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_mid_compaction_cancellation_preserves_completed_effect() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    responses::mount_response_sequence(
        &source,
        vec![
            responses::sse_response(responses::sse(vec![
                responses::ev_function_call(
                    "effect",
                    "exec_command",
                    &json!({"cmd":"printf x >> effect.txt; printf completed-once"}).to_string(),
                ),
                responses::ev_completed_with_tokens("before", 120_000),
            ])),
            denial(),
        ],
    )
    .await;
    let destination = responses::start_mock_server().await;
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_pre_build_hook(|home| install_hooks(home, /*opt_in*/ true, /*gated*/ true))
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("enable recovery");
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_auto_compact_token_limit = Some(100_000);
            config.model_post_turn_compact_threshold_percent = 0;
            config.model_provider.capabilities = Some(ModelProviderCapabilities {
                remote_compaction: Some(RemoteCompactionSupport::Unsupported),
                ..Default::default()
            });
            config
                .model_providers
                .insert("destination-test".into(), provider);
        })
        .build_with_auto_env(&source)
        .await?;
    let (sandbox_policy, permission_profile) =
        core_test_support::test_codex::turn_permission_fields(
            codex_protocol::models::PermissionProfile::Disabled,
            test.config.cwd.as_path(),
        );
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Perform the effect once".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(
                codex_protocol::protocol::ThreadSettingsOverrides {
                    approval_policy: Some(codex_protocol::protocol::AskForApproval::Never),
                    sandbox_policy: Some(sandbox_policy),
                    permission_profile,
                    ..Default::default()
                },
            ),
        )
        .await?;
    fs_wait::wait_for_path_exists(
        test.codex_home_path().join("recovery-started"),
        std::time::Duration::from_secs(10),
    )
    .await?;
    assert_eq!(fs::read_to_string(test.cwd_path().join("effect.txt"))?, "x");
    test.codex.submit(Op::Interrupt).await?;
    let aborted = wait_for_event(&test.codex, |event| {
        assert!(
            !matches!(event, EventMsg::Error(_)),
            "cancellation must not be reported as a quota error: {event:?}"
        );
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    let EventMsg::TurnAborted(aborted) = aborted else {
        unreachable!()
    };
    assert_eq!(
        aborted.reason,
        codex_protocol::protocol::TurnAbortReason::Interrupted
    );
    assert!(aborted.error.is_none());
    assert_eq!(fs::read_to_string(test.cwd_path().join("effect.txt"))?, "x");
    assert!(
        destination
            .received_requests()
            .await
            .expect("recorded destination requests")
            .is_empty()
    );
    Ok(())
}

/// A portable turn may legitimately hit a tighter image cap on its quota fallback.
/// The fallback gets one guarded image-recovery attempt; protected input is never
/// stripped merely to make that attempt or the provider switch succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_recovery_tighter_image_cap_preserves_completed_effects() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    let args = json!({"cmd": "printf x >> effect.txt; printf effect-recorded"});
    let source_requests = responses::mount_response_sequence(
        &source,
        vec![
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created("image-tool"),
                responses::ev_function_call("effect", "exec_command", &args.to_string()),
                responses::ev_completed("image-tool"),
            ])),
            denial(),
        ],
    )
    .await;
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", destination.uri()));
    provider.supports_websockets = false;
    provider.capabilities = Some(ModelProviderCapabilities {
        max_input_images: Some(1),
        remote_compaction: Some(RemoteCompactionSupport::Unsupported),
        ..Default::default()
    });
    let test = test_codex().with_model("gpt-5.5")
        .with_pre_build_hook(|home| {
            install_hooks(home, /*opt_in*/ true, /*gated*/ false);
            fs::write(home.join("compact-count.py"), format!(
                "from pathlib import Path\np=Path({:?})\np.write_text(p.read_text()+'x' if p.exists() else 'x')\n",
                home.join("compact-count").to_string_lossy(),
            )).expect("write compaction receipt hook");
            let path=home.join("hooks.json");
            let mut hooks:serde_json::Value=serde_json::from_slice(&fs::read(&path).expect("read hooks")).expect("parse hooks");
            hooks["hooks"]["PreCompact"]=json!([{"hooks":[{"type":"command",
                "command":format!("python3 {}",home.join("compact-count.py").display())}]}]);
            fs::write(path,hooks.to_string()).expect("write compaction hook");
        })
        .with_config(move |config| {
            trust_discovered_hooks(config);
            config.features.enable(Feature::StepModelSwitching).expect("enable routing");
            config.model_provider.request_max_retries=Some(0);
            config.model_provider.stream_max_retries=Some(0);
            config.model_post_turn_compact_threshold_percent=0;
            config.model_providers.insert("destination-test".into(),provider);
        }).build_with_auto_env(&source).await?;
    let image_path = test.cwd_path().join("quota-image.png");
    image::ImageBuffer::from_pixel(2, 2, image::Rgba([12_u8, 34, 56, 255])).save(&image_path)?;
    let mut input = vec![UserInput::Text {
        text: "Perform effect with both images".into(),
        text_elements: Vec::new(),
    }];
    input.extend((0..2).map(|_| UserInput::LocalImage {
        path: image_path.clone(),
        detail: None,
    }));
    let (sandbox_policy, permission_profile) =
        core_test_support::test_codex::turn_permission_fields(
            codex_protocol::models::PermissionProfile::Disabled,
            test.config.cwd.as_path(),
        );
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(input).with_thread_settings(
            codex_protocol::protocol::ThreadSettingsOverrides {
                approval_policy: Some(codex_protocol::protocol::AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(codex_protocol::config_types::CollaborationMode {
                    mode: codex_protocol::config_types::ModeKind::Default,
                    settings: codex_protocol::config_types::Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            },
        ))
        .await?;
    let completed = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let EventMsg::TurnComplete(completed) = completed else {
        unreachable!()
    };
    let error = completed.error.expect("tighter image cap must fail closed");
    assert!(
        error.message.contains("2 image inputs") && error.message.contains("limit of 1"),
        "unexpected terminal error: {error:?}"
    );
    assert_eq!(
        error.codex_error_info,
        Some(codex_protocol::protocol::CodexErrorInfo::BadRequest)
    );
    test.codex.ensure_rollout_materialized().await;
    let history = test.codex.load_history(/*include_archived*/ false).await?;
    assert!(history.items.iter().any(|item| matches!(item,
        codex_history::RolloutItem::ResponseItem(envelope) if matches!(&envelope.item,
            codex_protocol::models::ResponseItem::FunctionCallOutput { call_id: Some(call), output, .. }
                if call == "effect" && serde_json::to_string(output).expect("tool result JSON").contains("effect-recorded")))));
    let routes = fs::read_to_string(test.codex_home_path().join("routing.jsonl"))?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[1]["turn_id"], routes[0]["turn_id"]);
    assert_eq!(
        routes[1]["quota_recovery"]
            .as_array()
            .expect("recovery attempts")
            .len(),
        1
    );
    assert_eq!(fs::read_to_string(test.cwd_path().join("effect.txt"))?, "x");
    assert_eq!(
        fs::read_to_string(test.codex_home_path().join("compact-count"))?,
        "x"
    );
    assert_eq!(source_requests.requests().len(), 2);
    assert!(
        source_requests.requests()[1]
            .function_call_output_text("effect")
            .expect("recorded tool result")
            .contains("effect-recorded")
    );
    assert_eq!(
        source_requests.requests()[1]
            .message_input_image_urls("user")
            .len(),
        2
    );
    assert!(
        destination
            .received_requests()
            .await
            .expect("destination receipts")
            .is_empty()
    );
    assert_eq!(
        fs::read_to_string(test.codex_home_path().join("unrelated-count"))?,
        "x"
    );
    Ok(())
}
