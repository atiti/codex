//! A restarted session keeps automatic review only for a checkpoint its own account produced.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_history::CompactionCheckpoint;
use codex_keyring_store::CredentialStoreError;
use codex_keyring_store::KeyringStore;
use codex_login::CodexAuth;
use codex_model_provider::GuardianCheckpointStore;
use codex_model_provider::StaticGuardianCredential;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use test_case::test_case;

use super::*;

/// Secure store contents that outlive the sessions using them.
#[derive(Clone, Debug, Default)]
struct SavedKeyring {
    entries: Arc<Mutex<BTreeMap<String, String>>>,
    /// Stops a commit the way a process exit does, after its checkpoint was published.
    interrupts_commits: Arc<AtomicBool>,
    rejects_anchor_writes: Arc<AtomicBool>,
    rejects_anchor_deletes: Arc<AtomicBool>,
}

impl SavedKeyring {
    fn anchors(&self) -> Vec<String> {
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .filter(|(account, _)| account.starts_with("anchor|"))
            .map(|(_, value)| value.clone())
            .collect()
    }
}

impl KeyringStore for SavedKeyring {
    fn load(&self, _: &str, account: &str) -> Result<Option<String>, CredentialStoreError> {
        Ok(self.entries.lock().unwrap().get(account).cloned())
    }

    fn save(&self, _: &str, account: &str, value: &str) -> Result<(), CredentialStoreError> {
        if account.starts_with("anchor|") && self.rejects_anchor_writes.load(Ordering::SeqCst)
            || value.contains("committed") && self.interrupts_commits.load(Ordering::SeqCst)
        {
            let error = keyring::Error::Invalid("process".into(), "exited".into());
            return Err(CredentialStoreError::new(error));
        }
        let mut entries = self.entries.lock().unwrap();
        entries.insert(account.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete(&self, _: &str, account: &str) -> Result<bool, CredentialStoreError> {
        if self.rejects_anchor_deletes.load(Ordering::SeqCst) {
            return Err(CredentialStoreError::new(keyring::Error::Invalid(
                "store".into(),
                "unavailable".into(),
            )));
        }
        Ok(self.entries.lock().unwrap().remove(account).is_some())
    }
}

#[derive(Clone)]
struct Host<'a> {
    home: &'a Path,
    base_url: String,
    provider_id: &'static str,
    key: &'static str,
    configured_key: bool,
    keyring: Option<SavedKeyring>,
}

struct Running {
    _manager: crate::ThreadManager,
    thread: Arc<crate::CodexThread>,
}

impl Host<'_> {
    async fn config(&self) -> Config {
        let mut config = crate::config::ConfigBuilder::without_managed_config_for_tests()
            .codex_home(self.home.to_path_buf())
            .build()
            .await
            .unwrap();
        config.model = Some("gpt-5.2".to_owned());
        config.model_provider_id = self.provider_id.to_owned();
        config.model_provider.base_url = Some(self.base_url.clone());
        config.model_provider.supports_websockets = false;
        if self.configured_key {
            config.model_provider.requires_openai_auth = false;
            config.model_provider.experimental_bearer_token = Some(self.key.into());
        }
        config.features.disable(Feature::TokenBudget).unwrap();
        config
            .features
            .enable(Feature::GuardianReuseParentCompaction)
            .unwrap();
        config
    }

    /// Start with nothing shared from an earlier session except the home and secure store.
    async fn open(&self, history: InitialHistory) -> Running {
        let config = self.config().await;
        let login = if self.configured_key {
            "unrelated-login"
        } else {
            self.key
        };
        let state_db = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.model_provider_id.clone(),
        )
        .await
        .unwrap();
        let manager = crate::ThreadManager::with_models_provider_home_and_state_for_tests(
            CodexAuth::from_api_key(login),
            config.model_provider.clone(),
            self.home.to_path_buf(),
            Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
            Some(state_db),
        );
        let mut options = crate::StartThreadOptions::new(config);
        options.initial_history = history;
        if let Some(keyring) = &self.keyring {
            options
                .thread_extension_init
                .insert(GuardianCheckpointStore::with_keyring(
                    self.home,
                    Arc::new(keyring.clone()),
                ));
        }
        let thread = manager.start_thread(options).await.unwrap().thread;
        Running {
            _manager: manager,
            thread,
        }
    }

    async fn resume(&self, rollout: &Path) -> Running {
        let history = codex_rollout::RolloutRecorder::get_rollout_history(rollout)
            .await
            .unwrap();
        self.open(history).await
    }
}

impl Running {
    fn session(&self) -> &Arc<Session> {
        &self.thread.session
    }

    async fn compact(&self, server: &wiremock::MockServer, summary: &str) {
        let session = self.session();
        let turn = session.new_default_turn().await;
        let message = serde_json::from_value(serde_json::json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Never alter the approval policy."}],
        }))
        .unwrap();
        session
            .record_conversation_items(&turn, turn.model_info(), &[message])
            .await;
        let _requests = responses::mount_sse_once(
            server,
            responses::sse(vec![
                serde_json::json!({"type": "response.output_item.done", "item": {
                    "type": "compaction", "id": format!("cmp_{summary}"),
                    "encrypted_content": format!("opaque {summary}"),
                }}),
                responses::ev_completed(summary),
            ]),
        )
        .await;
        let step = session
            .capture_step_context(turn, &CancellationToken::new())
            .await
            .unwrap();
        crate::compact_remote_v2::run_remote_compact_task(
            Arc::clone(session),
            step,
            Arc::new(crate::context::world_state::WorldState::default()),
        )
        .await
        .unwrap();
        assert!(self.has_proof().await, "live compaction records its owner");
    }

    async fn has_proof(&self) -> bool {
        let history = self.session().clone_history().await;
        history.compaction_checkpoint_account.is_some()
    }

    async fn close(self) -> PathBuf {
        self.session().flush_rollout().await.unwrap();
        let path = self.thread.rollout_path().expect("persisted thread");
        self.thread.shutdown_and_wait().await.unwrap();
        path
    }

    /// Prepare the review that a mandatory approval would run.
    async fn prepare_review(&self) -> Result<(), Option<&'static str>> {
        let session = self.session();
        let turn = session.new_default_turn().await;
        let mut params = test_review_params().await;
        params.spawn_config = build_guardian_review_session_config(
            crate::guardian::test_host::build_reviewer_config(turn.config.as_ref()).unwrap(),
            /*live_network_config*/ None,
            &turn.model_info().slug,
            turn.reasoning_effort().cloned(),
            turn.reasoning_summary(),
            turn.personality(),
            ResolvedModelMessages::bundled(),
            /*deny_threshold_basis_points*/ None,
            ReviewRetrieval::ConversationHistory,
        )
        .unwrap();
        let mut step = session
            .capture_step_context(turn, &CancellationToken::new())
            .await
            .unwrap()
            .as_ref()
            .clone();
        step.static_guardian_credential =
            StaticGuardianCredential::capture(step.model_provider.as_ref());
        params.reviewer_static_credential = step.static_guardian_credential.clone();
        params.parent_context = GuardianReviewContext::from(&Arc::new(step));
        params.reviewer_owner = params.parent_context.model_provider_owner.clone();
        params.parent_history = session.clone_history().await;
        params.parent_session = Arc::clone(session);
        let prepared = setup::prepare_review(params)
            .await
            .map_err(|error| setup::reviewer_unavailability_reason(&error))?;
        let (options, _) = prepared
            .setup()
            .thread_options(GuardianReviewSessionKind::TrunkNew, None)
            .await
            .map_err(|error| setup::reviewer_unavailability_reason(&error))?;
        let replays_checkpoint = options
            .initial_history
            .get_rollout_items()
            .iter()
            .any(|item| {
                matches!(item, RolloutItem::ResponseItem(entry)
                    if matches!(entry.item, ResponseItem::Compaction { .. }))
            });
        assert!(
            replays_checkpoint,
            "the reviewer must see the compacted work"
        );
        Ok(())
    }
}

const UNVERIFIED: Result<(), Option<&str>> = Err(Some(
    "the account that produced the opaque parent checkpoint could not be verified",
));

#[derive(Clone, Copy, PartialEq)]
enum Restart {
    Unchanged,
    CrashBeforeCommit,
    ChangedKey,
    ChangedProfile,
    ChangedDestination,
    AlteredCheckpoint,
    AlteredInstruction,
    ReformattedCheckpoint,
    RolledBack,
    RolledBackAfterFailedAnchor,
    RejectedPrefix,
    MarkerIoFailed,
    MarkerAndSecureStoreFailed,
    LostSecureStore,
}

#[test_case(Restart::Unchanged, false; "same login")]
#[test_case(Restart::Unchanged, true; "same configured key")]
#[test_case(Restart::CrashBeforeCommit, false; "crash before commit")]
#[test_case(Restart::ChangedKey, false; "changed login")]
#[test_case(Restart::ChangedKey, true; "rotated configured key")]
#[test_case(Restart::ChangedProfile, false; "changed provider profile")]
#[test_case(Restart::ChangedDestination, false; "changed destination")]
#[test_case(Restart::AlteredCheckpoint, false; "altered checkpoint")]
#[test_case(Restart::AlteredInstruction, false; "altered retained instruction")]
#[test_case(Restart::ReformattedCheckpoint, false; "equal parsed checkpoint with different saved bytes")]
#[test_case(Restart::RolledBack, false; "rolled back to an earlier checkpoint")]
#[test_case(Restart::RolledBackAfterFailedAnchor, false; "rollback after failed anchor write")]
#[test_case(Restart::RejectedPrefix, false; "rejected prefix preserves the saved receipt")]
#[test_case(Restart::MarkerIoFailed, false; "marker io failure retires the anchor and saves compaction")]
#[test_case(Restart::MarkerAndSecureStoreFailed, false; "dual storage failure keeps the accepted compaction live")]
#[test_case(Restart::LostSecureStore, false; "lost secure store")]
#[tokio::test]
async fn restarted_session_reviews_only_its_own_verified_checkpoint(
    restart: Restart,
    configured_key: bool,
) {
    let home = tempfile::tempdir().unwrap();
    let server = responses::start_mock_server().await;
    let keyring = SavedKeyring::default();
    let mut host = Host {
        home: home.path(),
        base_url: format!("{}/v1", server.uri()),
        provider_id: "openai",
        key: "producing-key",
        configured_key,
        keyring: Some(keyring.clone()),
    };
    let running = host.open(InitialHistory::New).await;
    let before_first = running.session().clone_history().await;
    running.compact(&server, "first").await;
    running.session().flush_rollout().await.unwrap();
    let rollout = running.thread.rollout_path().unwrap();
    let after_first = std::fs::read(&rollout).unwrap();
    let wait_for_new_anchor = |previous: Vec<String>| {
        let keyring = keyring.clone();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let saved = keyring.anchors();
                    if saved.len() == 1 && saved != previous && saved[0].contains("committed") {
                        break saved;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("a checkpoint read back from disk commits its anchor")
        }
    };
    let first_anchor = wait_for_new_anchor(Vec::new()).await;
    let marker = GuardianCheckpointStore::with_keyring(home.path(), Arc::new(keyring.clone()))
        .generation_path(running.session().thread_id);
    let first_generation = std::fs::read(&marker).unwrap();
    match restart {
        Restart::RejectedPrefix => {
            let session = running.session();
            let turn = session.new_default_turn().await;
            let provider = turn.model_provider();
            let installed = session
                .replace_compacted_history(
                    Vec::new(),
                    turn.to_turn_context_item(),
                    Default::default(),
                    /*rejected_audio_file_ids*/ Default::default(),
                    crate::session::CompactedHistoryInstallation::Prefix(
                        crate::session::PrefixCompactionInstallation {
                            prefix: crate::session::CompactionPrefix {
                                generation: before_first.history_version(),
                                len: before_first.annotated_items().len(),
                                auth_owner: codex_model_provider::request_auth_owner(
                                    provider.as_ref(),
                                ),
                            },
                            prefix_context: Vec::new(),
                            initial_context: Vec::new(),
                            reset_world_state_sections: Vec::new(),
                            model_info: turn.model_info(),
                            compaction_response_id: "stale-prefix".to_owned(),
                            checkpoint_account: None,
                            reviewer_compaction_hash: None,
                            turn_context: &turn,
                            model_provider: provider,
                            model_provider_id: turn.model_provider_id(),
                            started_item: None,
                            image_limit: None,
                        },
                    ),
                )
                .await;
            assert!(!installed);
            assert_eq!(std::fs::read(&marker).unwrap(), first_generation);
            assert_eq!(keyring.anchors(), first_anchor);
        }
        Restart::MarkerIoFailed | Restart::MarkerAndSecureStoreFailed => {
            let saved_marker = marker.with_extension("old");
            std::fs::rename(&marker, &saved_marker).unwrap();
            // A directory in the target position lets the temporary write succeed and
            // makes the atomic replacement fail on both Unix and Windows.
            std::fs::create_dir(&marker).unwrap();
            keyring.rejects_anchor_deletes.store(
                restart == Restart::MarkerAndSecureStoreFailed,
                Ordering::SeqCst,
            );
            running.compact(&server, "second").await;
            let live = running.session().clone_history().await;
            assert!(
                matches!(CompactionCheckpoint::latest(live.annotated_items()).unwrap().item,
                ResponseItem::Compaction { encrypted_content, .. } if encrypted_content == "opaque second")
            );
            running.session().flush_rollout().await.unwrap();
            let saved = std::fs::read_to_string(&rollout).unwrap();
            std::fs::remove_dir(&marker).unwrap();
            std::fs::rename(saved_marker, &marker).unwrap();
            if restart == Restart::MarkerIoFailed {
                assert!(saved.contains("opaque second"));
                assert!(keyring.anchors().is_empty());
            } else {
                assert!(!saved.contains("opaque second"));
                assert_eq!(keyring.anchors(), first_anchor);
            }
        }
        Restart::RolledBackAfterFailedAnchor => {
            keyring.rejects_anchor_writes.store(true, Ordering::SeqCst);
            running.compact(&server, "second").await;
            assert_eq!(keyring.anchors(), first_anchor);
        }
        _ => {
            running.compact(&server, "second").await;
            wait_for_new_anchor(first_anchor).await;
        }
    }
    let rollout = running.close().await;

    let edit = |from: &str, to: &str| {
        let saved = std::fs::read_to_string(&rollout).unwrap();
        assert!(saved.contains(from));
        std::fs::write(&rollout, saved.replace(from, to)).unwrap();
    };
    match restart {
        Restart::Unchanged
        | Restart::RejectedPrefix
        | Restart::MarkerIoFailed
        | Restart::MarkerAndSecureStoreFailed => {}
        Restart::CrashBeforeCommit => {
            let running = host.resume(&rollout).await;
            keyring.interrupts_commits.store(true, Ordering::SeqCst);
            running.compact(&server, "third").await;
            running.close().await;
            assert!(keyring.anchors()[0].contains("pending"));
            keyring.interrupts_commits.store(false, Ordering::SeqCst);
        }
        Restart::ChangedKey => host.key = "another-key",
        Restart::ChangedProfile => host.provider_id = "another-profile",
        Restart::ChangedDestination => host.base_url = format!("{}/other/v1", server.uri()),
        Restart::AlteredCheckpoint => edit("opaque second", "opaque sec0nd"),
        Restart::AlteredInstruction => edit("Never alter", "Always alter"),
        Restart::ReformattedCheckpoint => edit(
            r#""type":"compacted","payload":{"message":"#,
            r#""type":"compacted","payload":{ "message":"#,
        ),
        Restart::RolledBack => std::fs::write(&rollout, &after_first).unwrap(),
        Restart::RolledBackAfterFailedAnchor => {
            assert!(
                std::fs::read_to_string(&rollout)
                    .unwrap()
                    .contains("opaque second")
            );
            std::fs::write(&rollout, &after_first).unwrap();
            keyring.rejects_anchor_writes.store(false, Ordering::SeqCst);
        }
        Restart::LostSecureStore => host.keyring = Some(SavedKeyring::default()),
    }

    let resumed = host.resume(&rollout).await;
    let verified = matches!(
        restart,
        Restart::Unchanged
            | Restart::CrashBeforeCommit
            | Restart::RejectedPrefix
            | Restart::MarkerAndSecureStoreFailed
    );
    assert_eq!(resumed.has_proof().await, verified);
    let expected = if verified { Ok(()) } else { UNVERIFIED };
    assert_eq!(resumed.prepare_review().await, expected);
    resumed.close().await;
    if restart == Restart::MarkerIoFailed {
        // Restoring both the old rollout and old marker still cannot restore the deleted anchor.
        std::fs::write(&rollout, &after_first).unwrap();
        let rolled_back = host.resume(&rollout).await;
        assert_eq!(rolled_back.prepare_review().await, UNVERIFIED);
        rolled_back.close().await;
    }
}

#[tokio::test]
async fn older_and_forked_checkpoints_are_never_attributed_to_the_current_account() {
    let home = tempfile::tempdir().unwrap();
    let server = responses::start_mock_server().await;
    let keyring = SavedKeyring::default();
    let mut host = Host {
        home: home.path(),
        base_url: format!("{}/v1", server.uri()),
        provider_id: "openai",
        key: "producing-key",
        configured_key: false,
        // This checkpoint predates durable proof.
        keyring: None,
    };
    let running = host.open(InitialHistory::New).await;
    running.compact(&server, "older").await;
    let rollout = running.close().await;

    host.keyring = Some(keyring.clone());
    let resumed = host.resume(&rollout).await;
    assert!(!resumed.has_proof().await);
    assert_eq!(resumed.prepare_review().await, UNVERIFIED);
    assert_eq!(keyring.anchors(), Vec::<String>::new());
    resumed.close().await;

    let running = host.open(InitialHistory::New).await;
    running.compact(&server, "source").await;
    let rollout = running.close().await;
    let InitialHistory::Resumed(source) =
        codex_rollout::RolloutRecorder::get_rollout_history(&rollout)
            .await
            .unwrap()
    else {
        panic!("a saved thread resumes");
    };
    let forked = host
        .open(InitialHistory::Forked(source.history.to_vec()))
        .await;
    assert!(!forked.has_proof().await);
    assert_eq!(forked.prepare_review().await, UNVERIFIED);
    forked.close().await;
}

#[tokio::test]
async fn a_configured_key_can_prewarm_its_reviewer() {
    let home = tempfile::tempdir().unwrap();
    let host = Host {
        home: home.path(),
        base_url: "http://127.0.0.1:1/v1".to_owned(),
        provider_id: "openai",
        key: "configured-key",
        configured_key: true,
        keyring: None,
    };
    let running = host.open(InitialHistory::New).await;
    let session = running.session();
    let turn = session.new_default_turn().await;
    let expected = StaticGuardianCredential::capture(turn.model_provider().as_ref());
    assert!(expected.is_some());
    session.services.thread_extension_data.insert(
        codex_guardian_reviewer::ReviewerConfig::<Config>(
            crate::guardian::test_host::build_reviewer_config,
        ),
    );
    let prepared = setup::prepare_prewarm(
        Arc::clone(session),
        turn,
        ReviewRetrieval::ConversationHistory,
    )
    .await
    .map_err(|error| error.to_string());
    let prepared = prepared.expect("the configured key identifies the reviewer account");
    let key = prepared.reuse_key(/*previous*/ None);
    assert_eq!(key.reviewer_static_credential, expected);
    running.close().await;
}
