use super::*;
use codex_login::CodexAuth;
use codex_protocol::config_types::ModelProviderAuthInfo;
use core_test_support::responses;
use core_test_support::test_codex::test_codex;
use futures::StreamExt;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn housekeeper_uses_the_current_command_credential_for_each_batch() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let commands = tempfile::tempdir()?;
    let token_path = commands.path().join("token.txt");
    std::fs::write(&token_path, "initial-command-token")?;
    let cwd = commands.path().to_path_buf().try_into()?;
    let test = test_codex()
        .with_auth(CodexAuth::from_api_key("ambient-login"))
        .with_config(move |config| {
            config.model_provider.requires_openai_auth = false;
            config.model_provider.auth = Some(ModelProviderAuthInfo {
                command: if cfg!(windows) { "cmd.exe" } else { "cat" }.into(),
                args: if cfg!(windows) {
                    vec!["/D", "/C", "type", "token.txt"]
                } else {
                    vec!["token.txt"]
                }
                .into_iter()
                .map(Into::into)
                .collect(),
                timeout_ms: std::num::NonZeroU64::new(/*n*/ 5_000).unwrap(),
                refresh_interval_ms: 0,
                cwd,
            });
        })
        .build_with_auto_env(&server)
        .await?;
    let mut transport = Transport::new(&test.codex, &test.config, "guardian-test".into())?;
    let credentials = transport.provider.auth_manager().unwrap();
    assert!(transport.owner.is_none());

    let conversation = ThreadId::new();
    for (response_id, token) in [
        ("first", "initial-command-token"),
        ("second", "renewed-command-token"),
    ] {
        if response_id == "second" {
            std::fs::write(&token_path, token)?;
            credentials.refresh_token_from_authority().await?;
        }
        let mock = responses::mount_sse_once(
            &server,
            responses::sse(vec![responses::ev_completed(response_id)]),
        )
        .await;
        let batch = transport.start_batch();
        let mut pending = transport
            .stream(
                &test.codex,
                conversation,
                &batch,
                ResponsesApiRequest {
                    model: "gpt-5.6-luna".into(),
                    stream: true,
                    service_tier: None,
                    input: Vec::new(),
                    tools: None,
                    tool_choice: "none".into(),
                    parallel_tool_calls: false,
                    reasoning: None,
                    store: false,
                    stream_options: None,
                    include: Vec::new(),
                    prompt_cache_key: None,
                    prompt_cache_options: None,
                    text: None,
                    client_metadata: None,
                    access_programs: None,
                    request_country: Default::default(),
                },
                /*responses_lite*/ false,
            )
            .await?;
        while let Some(event) = pending.stream.next().await {
            event?;
        }
        assert_eq!(
            mock.single_request().header("authorization"),
            Some(format!("Bearer {token}"))
        );
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
