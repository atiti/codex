use codex_keyring_store::CredentialStoreError;
use codex_keyring_store::tests::MockKeyringStore;
use codex_login::CodexAuth;
use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;
use crate::create_model_provider;
use crate::request_auth_owner;

const THREAD: &str = "thread-a";

fn managed_info() -> ModelProviderInfo {
    ModelProviderInfo::create_openai_provider(/*base_url*/ None)
}

fn managed(provider_id: &str, info: ModelProviderInfo, key: &str) -> CheckpointProducer {
    let manager = codex_login::test_support::auth_manager_from_optional_auth(Some(
        CodexAuth::from_api_key(key),
    ));
    let provider = create_model_provider(info, Some(manager));
    let owner = request_auth_owner(provider.as_ref()).unwrap();
    let api =
        crate::resolve_api_provider(provider.info(), Some(&CodexAuth::from_api_key(key))).unwrap();
    let destination = CheckpointDestination::from_resolved(&api);
    CheckpointProducer::managed(provider_id, provider.as_ref(), &owner, &destination).unwrap()
}

fn configured_info(key: &str) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "Azure".into(),
        base_url: Some("https://azure.example.invalid/openai/v1".into()),
        experimental_bearer_token: Some(key.into()),
        ..Default::default()
    }
}

fn configured(info: ModelProviderInfo) -> CheckpointProducer {
    let provider = create_model_provider(info, /*auth_manager*/ None);
    let credential = StaticGuardianCredential::capture(provider.as_ref()).unwrap();
    let api = crate::resolve_api_provider(provider.info(), /*auth*/ None).unwrap();
    let destination = CheckpointDestination::from_resolved(&api);
    CheckpointProducer::configured_key("azure", provider.as_ref(), &credential, &destination)
        .unwrap()
}

fn account(key: &str) -> CheckpointProducer {
    managed("openai", managed_info(), key)
}

fn claim(content: &str) -> CheckpointClaim {
    claim_in(THREAD, content)
}

fn claim_in(thread_id: &str, content: &str) -> CheckpointClaim {
    CheckpointClaim::new(
        thread_id.to_owned(),
        b"generation-1",
        &serde_json::to_vec(&json!({"replacement_history": [content], "window_id": "window-1"}))
            .unwrap(),
    )
}

/// A store built this way has no memory of another, as after a restart.
fn restarted(home: &Path, keyring: &MockKeyringStore) -> GuardianCheckpointStore {
    GuardianCheckpointStore::with_keyring(home, Arc::new(keyring.clone()))
}

async fn record(
    store: &GuardianCheckpointStore,
    claim: &CheckpointClaim,
    producer: CheckpointProducer,
) {
    let pending = store.begin(claim, producer).await.unwrap();
    assert!(store.commit(pending, claim).await);
}

fn anchor_account(store: &GuardianCheckpointStore) -> String {
    store.store.as_ref().unwrap().anchor_account(THREAD)
}

fn key_account(store: &GuardianCheckpointStore) -> String {
    store.store.as_ref().unwrap().key_account()
}

#[tokio::test]
async fn only_the_same_account_and_destination_verify_after_a_restart() {
    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    record(
        &restarted(home.path(), &keyring),
        &claim("opaque"),
        account("key-a"),
    )
    .await;
    let store = restarted(home.path(), &keyring);

    assert!(store.verify(&claim("opaque"), account("key-a")).await);
    assert!(!store.verify(&claim("opaque"), account("key-b")).await);
    assert!(
        !store
            .verify(
                &claim("opaque"),
                managed("other-profile", managed_info(), "key-a")
            )
            .await
    );
    let moved =
        ModelProviderInfo::create_openai_provider(Some("https://other.example.invalid/v1".into()));
    assert!(
        !store
            .verify(&claim("opaque"), managed("openai", moved, "key-a"))
            .await
    );
}

#[tokio::test]
async fn transport_tuning_and_upgrades_keep_the_same_destination() {
    let home = tempfile::tempdir().unwrap();
    let store = restarted(home.path(), &MockKeyringStore::default());
    record(&store, &claim("opaque"), account("key-a")).await;

    let mut info = managed_info();
    info.supports_websockets = false;
    info.stream_max_retries = Some(1);
    info.http_headers
        .as_mut()
        .unwrap()
        .insert("version".into(), "999.0.0".into());
    assert!(
        store
            .verify(&claim("opaque"), managed("openai", info.clone(), "key-a"))
            .await
    );
    info.http_headers
        .as_mut()
        .unwrap()
        .insert("x-team".into(), "other".into());
    assert!(
        !store
            .verify(&claim("opaque"), managed("openai", info, "key-a"))
            .await
    );
}

#[tokio::test]
async fn rotating_a_configured_key_drops_the_proof() {
    let home = tempfile::tempdir().unwrap();
    let store = restarted(home.path(), &MockKeyringStore::default());
    record(&store, &claim("opaque"), configured(configured_info("one"))).await;

    let same = configured(configured_info("one"));
    assert!(store.verify(&claim("opaque"), same).await);
    let rotated = configured(configured_info("two"));
    assert!(!store.verify(&claim("opaque"), rotated).await);
    // The same key reached through a login is a different producer.
    assert!(!store.verify(&claim("opaque"), account("one")).await);
}

#[tokio::test]
async fn copied_altered_and_rolled_back_checkpoints_do_not_verify() {
    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    let store = restarted(home.path(), &keyring);
    record(&store, &claim("first"), account("key-a")).await;
    record(&store, &claim("second"), account("key-a")).await;

    assert!(store.verify(&claim("second"), account("key-a")).await);
    for (saved, reason) in [
        (claim("first"), "rolled back"),
        (claim("sec0nd"), "altered"),
        (claim_in("thread-b", "second"), "copied to another thread"),
        (
            CheckpointClaim::new(
                THREAD.to_owned(),
                b"generation-1",
                br#"{"replacement_history":["second"],"window_id":"window-2"}"#,
            ),
            "moved to another window",
        ),
    ] {
        assert!(!store.verify(&saved, account("key-a")).await, "{reason}");
    }
    let other_home = tempfile::tempdir().unwrap();
    assert!(
        !restarted(other_home.path(), &keyring)
            .verify(&claim("second"), account("key-a"))
            .await,
        "copied to another installation"
    );
}

#[tokio::test]
async fn copied_anchor_does_not_verify_for_its_new_thread() {
    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    let store = restarted(home.path(), &keyring);
    record(&store, &claim("opaque"), account("key-a")).await;
    let anchor = keyring.saved_value(&anchor_account(&store)).unwrap();
    let target = store.store.as_ref().unwrap().anchor_account("thread-b");
    keyring.save(SERVICE, &target, &anchor).unwrap();
    assert!(
        !store
            .verify(&claim_in("thread-b", "opaque"), account("key-a"))
            .await
    );
}

#[tokio::test]
async fn a_crash_before_commit_recovers_only_the_announced_checkpoint() {
    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    let store = restarted(home.path(), &keyring);
    record(&store, &claim("first"), account("key-a")).await;
    // The process stops after this returns.
    assert!(
        store
            .begin(&claim("second"), account("key-a"))
            .await
            .is_some()
    );
    let store = restarted(home.path(), &keyring);
    // The new checkpoint was never saved, or it was lost. Neither can be told apart, so the
    // older checkpoint is not attributed.
    assert!(!store.verify(&claim("first"), account("key-a")).await);
    assert!(!store.verify(&claim("second"), account("key-b")).await);
    assert!(
        keyring
            .saved_value(&anchor_account(&store))
            .unwrap()
            .contains("pending")
    );

    assert!(store.verify(&claim("second"), account("key-a")).await);
    assert!(
        keyring
            .saved_value(&anchor_account(&store))
            .unwrap()
            .contains("committed")
    );
}

#[tokio::test]
async fn a_checkpoint_that_reads_back_differently_is_never_committed() {
    let home = tempfile::tempdir().unwrap();
    let store = restarted(home.path(), &MockKeyringStore::default());
    let pending = store
        .begin(&claim("announced"), account("key-a"))
        .await
        .unwrap();
    assert!(!store.commit(pending, &claim("written")).await);
    assert!(!store.verify(&claim("written"), account("key-a")).await);
}

#[tokio::test]
async fn a_second_writer_cannot_be_overwritten_by_a_late_commit() {
    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    let (one, two) = (
        restarted(home.path(), &keyring),
        restarted(home.path(), &keyring),
    );
    let late = one.begin(&claim("one"), account("key-a")).await.unwrap();
    let current = two.begin(&claim("two"), account("key-a")).await.unwrap();
    assert!(!one.commit(late, &claim("one")).await);
    assert!(two.commit(current, &claim("two")).await);
    assert!(!one.verify(&claim("one"), account("key-a")).await);
    assert!(one.verify(&claim("two"), account("key-a")).await);
}

#[tokio::test]
async fn store_failures_and_a_lost_key_leave_checkpoints_unattributed() {
    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    let store = restarted(home.path(), &keyring);
    let failure = || keyring::Error::Invalid("store".into(), "locked".into());

    record(&store, &claim("opaque"), account("key-a")).await;
    keyring.set_error(&anchor_account(&store), failure());
    assert!(
        store
            .begin(&claim("next"), account("key-a"))
            .await
            .is_none()
    );
    keyring.set_error(&key_account(&store), failure());
    assert!(!store.verify(&claim("opaque"), account("key-a")).await);
    assert!(
        store.verify(&claim("opaque"), account("key-a")).await,
        "a passing failure must not damage the anchor"
    );

    // A damaged key is reported, never replaced.
    let key = key_account(&store);
    keyring.save(SERVICE, &key, "damaged").unwrap();
    assert!(
        store
            .begin(&claim("next"), account("key-a"))
            .await
            .is_none()
    );
    assert_eq!(keyring.saved_value(&key).as_deref(), Some("damaged"));

    // A new key cannot vouch for anything the old one signed.
    keyring.delete(SERVICE, &key).unwrap();
    assert!(!store.verify(&claim("opaque"), account("key-a")).await);
    let other = claim_in("thread-b", "new");
    record(&store, &other, account("key-a")).await;
    assert!(!store.verify(&claim("opaque"), account("key-a")).await);
}

#[derive(Debug)]
struct LockedKeyring;

impl KeyringStore for LockedKeyring {
    fn load(&self, _: &str, _: &str) -> Result<Option<String>, CredentialStoreError> {
        std::thread::sleep(STORE_TIMEOUT * 2);
        Ok(None)
    }

    fn save(&self, _: &str, _: &str, _: &str) -> Result<(), CredentialStoreError> {
        unreachable!("the key is loaded first")
    }

    fn delete(&self, _: &str, _: &str) -> Result<bool, CredentialStoreError> {
        unreachable!("nothing is deleted")
    }
}

#[test]
fn a_locked_store_delays_only_the_first_request() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let home = tempfile::tempdir().unwrap();
        let store = GuardianCheckpointStore::with_keyring(home.path(), Arc::new(LockedKeyring));
        assert!(!store.verify(&claim("opaque"), account("key-a")).await);
        let started = std::time::Instant::now();
        assert!(
            store
                .begin(&claim("opaque"), account("key-a"))
                .await
                .is_none()
        );
        assert!(started.elapsed() < STORE_TIMEOUT);
    });
    runtime.shutdown_background();
}

#[tokio::test]
async fn stored_entries_and_debug_output_reveal_no_account_or_key() {
    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    let store = restarted(home.path(), &keyring);
    let producer = configured(configured_info("synthetic-secret"));
    assert!(!format!("{producer:?}").contains("synthetic-secret"));
    record(&store, &claim("opaque"), producer).await;

    let anchor = keyring.saved_value(&anchor_account(&store)).unwrap();
    let fields: Value = serde_json::from_str(&anchor).unwrap();
    assert_eq!(
        fields.as_object().unwrap().keys().collect::<Vec<_>>().len(),
        3
    );
    assert_eq!(fields["version"], VERSION);
    assert_eq!(fields["state"], "committed");
    assert_eq!(fields["tag"].as_str().unwrap().len(), 64);
}

#[tokio::test]
async fn deleting_a_thread_forgets_its_anchor_and_generation() {
    let home = tempfile::tempdir().unwrap();
    let store = restarted(home.path(), &MockKeyringStore::default());
    let thread_id = ThreadId::new();
    let generation_path = store.generation_path(thread_id);
    std::fs::create_dir_all(generation_path.parent().unwrap()).unwrap();
    std::fs::write(&generation_path, b"generation-1").unwrap();
    let claim = claim_in(&thread_id.to_string(), "opaque");
    record(&store, &claim, account("key-a")).await;
    store
        .forget(vec![ThreadId::new().to_string(), thread_id.to_string()])
        .await;
    assert!(!generation_path.exists());
    assert!(!store.verify(&claim, account("key-a")).await);
}

/// Uses the real secure store of the machine running it, so it only runs on request.
#[tokio::test]
#[ignore = "writes temporary entries to the operating system's secure store"]
async fn platform_secure_store_round_trips() {
    let home = tempfile::tempdir().unwrap();
    let open = || GuardianCheckpointStore::with_keyring(home.path(), Arc::new(DefaultKeyringStore));
    record(&open(), &claim("opaque"), account("key-a")).await;
    assert!(open().verify(&claim("opaque"), account("key-a")).await);
    assert!(!open().verify(&claim("opaque"), account("key-b")).await);
    open().forget(vec![THREAD.to_owned()]).await;
    assert!(!open().verify(&claim("opaque"), account("key-a")).await);
    DefaultKeyringStore
        .delete(SERVICE, &key_account(&open()))
        .unwrap();
}

#[tokio::test]
async fn unchanged_workspace_account_cannot_verify_a_checkpoint_on_another_backend() {
    use codex_login::WorkspaceRouting;

    let home = tempfile::tempdir().unwrap();
    let keyring = MockKeyringStore::default();
    let auth = CodexAuth::from_api_key("issuing-key");
    let manager = codex_login::test_support::auth_manager_from_optional_auth(Some(auth.clone()));
    let provider = create_model_provider(managed_info(), Some(manager));
    let owner = request_auth_owner(provider.as_ref()).unwrap();
    let producer = |origin: &str, override_value: &str| {
        let mut resolved = crate::resolve_api_provider(provider.info(), Some(&auth)).unwrap();
        crate::workspace_routing::apply_workspace_routing(
            &mut resolved,
            WorkspaceRouting {
                chatgpt_account_id: "workspace-account".to_owned(),
                backend_origin: origin.to_owned(),
                account_routing_override: override_value.to_owned(),
            },
        )
        .unwrap();
        CheckpointProducer::managed(
            "openai",
            provider.as_ref(),
            &owner,
            &CheckpointDestination::from_resolved(&resolved),
        )
        .unwrap()
    };
    let backend_a = "https://backend-a.example.invalid";
    let checkpoint = claim("opaque routed checkpoint");
    record(
        &restarted(home.path(), &keyring),
        &checkpoint,
        producer(backend_a, "us"),
    )
    .await;
    let store = restarted(home.path(), &keyring);
    assert!(store.verify(&checkpoint, producer(backend_a, "us")).await);
    assert!(
        !store
            .verify(&checkpoint, producer(backend_a, "us_cr"))
            .await
    );
    assert!(
        !store
            .verify(
                &checkpoint,
                producer("https://backend-b.example.invalid", "us")
            )
            .await
    );
}
