//! Restart-safe proof of which account produced a thread's latest opaque checkpoint.
//!
//! The platform secure store holds one random key per installation and one small anchor per
//! thread. An anchor is a keyed digest over the exact saved checkpoint, its thread and context
//! window, the provider destination, and the producing credential. Verification recomputes that
//! digest from the saved checkpoint and the account in use now, so an anchor never names an
//! account and never supplies one. Anything missing, stale, copied, altered or unreadable leaves
//! the checkpoint unattributed.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_keyring_store::DefaultKeyringStore;
use codex_keyring_store::KeyringStore;
use codex_login::AuthOwner;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::ThreadId;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::ModelProvider;
use crate::StaticGuardianCredential;
use crate::provider_uses_first_party_auth_path;
use crate::static_guardian_credential::push_field;

const SERVICE: &str = "Codex Guardian Checkpoints";
const VERSION: u8 = 2;
const TEST_STORE_ENV_VAR: &str = "CODEX_TEST_GUARDIAN_CHECKPOINT_STORE";
/// A locked store can wait for the user. Compaction and resume must not.
const STORE_TIMEOUT: Duration = Duration::from_secs(5);
/// Transport tuning that selects neither a destination nor an account.
const TRANSPORT_FIELDS: [&str; 5] = [
    "request_max_retries",
    "stream_max_retries",
    "stream_idle_timeout_ms",
    "websocket_connect_timeout_ms",
    "supports_websockets",
];

/// The effective destination of a Responses request after provider routing.
#[derive(Clone, PartialEq, Eq)]
pub struct CheckpointDestination(Vec<u8>);

impl std::fmt::Debug for CheckpointDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckpointDestination")
            .finish_non_exhaustive()
    }
}

impl CheckpointDestination {
    pub fn from_resolved(provider: &codex_api::Provider) -> Self {
        let mut material = Vec::new();
        push_field(
            &mut material,
            provider.base_url.trim_end_matches('/').as_bytes(),
        );
        push_field(
            &mut material,
            provider
                .headers
                .get(crate::ACCOUNT_ROUTING_HEADER)
                .map_or(&[], http::HeaderValue::as_bytes),
        );
        let mut query: Vec<_> = provider.query_params.iter().flatten().collect();
        query.sort_unstable();
        for (name, value) in query {
            push_field(&mut material, name.as_bytes());
            push_field(&mut material, value.as_bytes());
        }
        Self(material)
    }
}

/// The provider destination and credential that produced a checkpoint. It can contain a key.
#[derive(Clone)]
pub struct CheckpointProducer(Vec<u8>);

impl std::fmt::Debug for CheckpointProducer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckpointProducer").finish_non_exhaustive()
    }
}

impl CheckpointProducer {
    /// Identify a managed login. Runtime, delegated and external credentials do not qualify.
    pub fn managed(
        provider_id: &str,
        provider: &dyn ModelProvider,
        owner: &AuthOwner,
        resolved: &CheckpointDestination,
    ) -> Option<Self> {
        let info = provider.info();
        if provider.runtime_auth().is_some()
            || !provider_uses_first_party_auth_path(info)
            || info.gateway_oauth.is_some()
        {
            return None;
        }
        let mut material = destination(provider_id, info)?;
        push_field(&mut material, &resolved.0);
        push_field(&mut material, b"managed");
        for field in owner.durable_identity()?.fields() {
            push_field(&mut material, field);
        }
        Some(Self(material))
    }

    /// Identify a key configured directly on the provider. Rotating it changes the identity.
    pub fn configured_key(
        provider_id: &str,
        provider: &dyn ModelProvider,
        credential: &StaticGuardianCredential,
        resolved: &CheckpointDestination,
    ) -> Option<Self> {
        let mut material = destination(provider_id, provider.info())?;
        push_field(&mut material, &resolved.0);
        push_field(&mut material, b"configured-key");
        push_field(&mut material, &credential.durable_material(provider)?);
        Some(Self(material))
    }
}

/// One exact saved checkpoint in one thread.
#[derive(Clone)]
pub struct CheckpointClaim {
    thread_id: String,
    content: Vec<u8>,
}

impl CheckpointClaim {
    /// `checkpoint` is the complete saved record, including its context window lineage.
    pub fn new(thread_id: String, generation: &[u8], checkpoint: &[u8]) -> Self {
        let mut content = Vec::new();
        push_field(&mut content, generation);
        push_field(&mut content, checkpoint);
        Self { thread_id, content }
    }
}

/// An anchor written before its checkpoint was published.
#[must_use]
pub struct PendingCheckpoint {
    claim_thread_id: String,
    producer: CheckpointProducer,
    anchor: Anchor,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum AnchorState {
    Pending,
    Committed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Anchor {
    version: u8,
    state: AnchorState,
    tag: String,
}

#[derive(Debug)]
struct StoreUnavailable;

type StoreResult<T> = Result<T, StoreUnavailable>;

struct SecureStore {
    keyring: Arc<dyn KeyringStore>,
    /// Separates installations that share one operating system account.
    home: String,
}

/// Records and verifies checkpoint producers through the platform secure store.
#[derive(Clone)]
pub struct GuardianCheckpointStore {
    codex_home: PathBuf,
    store: Option<Arc<SecureStore>>,
    /// Serializes this process's read and write pairs for one thread.
    access: Arc<tokio::sync::Mutex<()>>,
    /// Set after a timeout so one locked store cannot delay every later compaction.
    unavailable: Arc<AtomicBool>,
}

impl GuardianCheckpointStore {
    /// Use the operating system's secure store. Debug builds never touch it, which keeps test
    /// runs out of the developer's keychain. Their checkpoints stay unattributed after restart
    /// unless a test names a directory to use instead. Release builds ignore that variable.
    pub fn platform(codex_home: &Path) -> Self {
        if cfg!(debug_assertions) {
            match std::env::var_os(TEST_STORE_ENV_VAR) {
                Some(directory) => Self::with_keyring(
                    codex_home,
                    Arc::new(codex_keyring_store::tests::FileKeyringStore::new(
                        directory.into(),
                    )),
                ),
                None => Self::from_store(codex_home.to_path_buf(), /*store*/ None),
            }
        } else {
            Self::with_keyring(codex_home, Arc::new(DefaultKeyringStore))
        }
    }

    pub fn has_backend(&self) -> bool {
        self.store.is_some()
    }

    /// The local publication generation is separate from the restorable rollout and is
    /// authenticated by the secure-store anchor. Its absence always prevents verification.
    pub fn generation_path(&self, thread_id: ThreadId) -> PathBuf {
        self.codex_home
            .join("guardian-checkpoint-generations")
            .join(thread_id.to_string())
    }

    pub fn with_keyring(codex_home: &Path, keyring: Arc<dyn KeyringStore>) -> Self {
        let home = codex_home
            .canonicalize()
            .unwrap_or_else(|_| codex_home.to_path_buf());
        let digest = blake3::hash(home.to_string_lossy().as_bytes()).to_hex();
        Self::from_store(
            home,
            Some(Arc::new(SecureStore {
                keyring,
                home: digest.chars().take(32).collect(),
            })),
        )
    }

    fn from_store(codex_home: PathBuf, store: Option<Arc<SecureStore>>) -> Self {
        Self {
            codex_home,
            store,
            access: Arc::default(),
            unavailable: Arc::default(),
        }
    }

    /// Record a checkpoint that is about to be published. It replaces the thread's anchor, so
    /// an earlier checkpoint is no longer attributable once this returns.
    pub async fn begin(
        &self,
        claim: &CheckpointClaim,
        producer: CheckpointProducer,
    ) -> Option<PendingCheckpoint> {
        let _access = self.access.lock().await;
        let claim = claim.clone();
        self.run(move |store| {
            let key = store.load_or_create_key()?;
            let anchor = Anchor::new(&key, AnchorState::Pending, &claim, &producer);
            store.save_anchor(&claim.thread_id, &anchor)?;
            Ok(PendingCheckpoint {
                claim_thread_id: claim.thread_id,
                producer,
                anchor,
            })
        })
        .await
    }

    /// Mark the anchor committed if `saved`, read back from durable history, is the checkpoint
    /// that was announced and no other writer has replaced the anchor.
    pub async fn commit(&self, pending: PendingCheckpoint, saved: &CheckpointClaim) -> bool {
        if pending.claim_thread_id != saved.thread_id {
            return false;
        }
        let _access = self.access.lock().await;
        let saved = saved.clone();
        self.run(move |store| {
            let Some(key) = store.load_key()? else {
                return Ok(false);
            };
            if store.load_anchor(&saved.thread_id)?.as_ref() != Some(&pending.anchor)
                || !pending.anchor.matches(&key, &saved, &pending.producer)
            {
                return Ok(false);
            }
            let committed = Anchor::new(&key, AnchorState::Committed, &saved, &pending.producer);
            store.save_anchor(&saved.thread_id, &committed)?;
            Ok(true)
        })
        .await
        .unwrap_or(false)
    }

    /// Whether the account and destination in `producer` made exactly this saved checkpoint.
    /// An interrupted commit is completed once the saved checkpoint has been matched.
    pub async fn verify(&self, saved: &CheckpointClaim, producer: CheckpointProducer) -> bool {
        let _access = self.access.lock().await;
        let saved = saved.clone();
        self.run(move |store| {
            let (Some(key), Some(anchor)) =
                (store.load_key()?, store.load_anchor(&saved.thread_id)?)
            else {
                return Ok(false);
            };
            if !anchor.matches(&key, &saved, &producer) {
                return Ok(false);
            }
            if anchor.state == AnchorState::Pending {
                let committed = Anchor::new(&key, AnchorState::Committed, &saved, &producer);
                store.save_anchor(&saved.thread_id, &committed)?;
            }
            Ok(true)
        })
        .await
        .unwrap_or(false)
    }

    /// Retire the secure anchor if the rollout writer could not advance its generation.
    /// An unavailable store or uncertain deletion must not authorize publication.
    pub async fn invalidate_anchor(&self, thread_id: ThreadId) -> bool {
        let _access = self.access.lock().await;
        self.run(move |store| {
            let account = store.anchor_account(&thread_id.to_string());
            store
                .keyring
                .delete(SERVICE, &account)
                .map_err(|_| StoreUnavailable)?;
            Ok(store.load(&account)?.is_none())
        })
        .await
        .unwrap_or(false)
    }

    /// Drop the generations and anchors of deleted threads.
    pub async fn forget(&self, thread_ids: Vec<String>) {
        let _access = self.access.lock().await;
        for thread_id in &thread_ids {
            if let Ok(id) = ThreadId::from_string(thread_id)
                && let Err(error) = tokio::fs::remove_file(self.generation_path(id)).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "could not remove Guardian checkpoint generation");
            }
        }
        self.run(move |store| {
            for thread_id in thread_ids {
                store
                    .keyring
                    .delete(SERVICE, &store.anchor_account(&thread_id))
                    .map_err(|_| StoreUnavailable)?;
            }
            Ok(())
        })
        .await;
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&SecureStore) -> StoreResult<T> + Send + 'static,
    ) -> Option<T> {
        let store = Arc::clone(self.store.as_ref()?);
        if self.unavailable.load(Ordering::Relaxed) {
            return None;
        }
        let work = tokio::task::spawn_blocking(move || operation(&store));
        match tokio::time::timeout(STORE_TIMEOUT, work).await {
            Ok(Ok(Ok(value))) => Some(value),
            Ok(_) => {
                tracing::warn!("secure store unavailable for Guardian checkpoint proof");
                None
            }
            Err(_) => {
                self.unavailable.store(true, Ordering::Relaxed);
                tracing::warn!("secure store timed out for Guardian checkpoint proof");
                None
            }
        }
    }
}

impl SecureStore {
    fn key_account(&self) -> String {
        format!("installation-key-v{VERSION}|{}", self.home)
    }

    fn anchor_account(&self, thread_id: &str) -> String {
        format!("anchor|{}|{thread_id}", self.home)
    }

    fn load(&self, account: &str) -> StoreResult<Option<String>> {
        // Store errors can carry payload, so callers only learn that it failed.
        self.keyring
            .load(SERVICE, account)
            .map_err(|_| StoreUnavailable)
    }

    fn save(&self, account: &str, value: &str) -> StoreResult<()> {
        self.keyring
            .save(SERVICE, account, value)
            .map_err(|_| StoreUnavailable)
    }

    /// An unreadable key is an error. Replacing it would hide the damage.
    fn load_key(&self) -> StoreResult<Option<[u8; 32]>> {
        self.load(&self.key_account())?
            .map(|saved| {
                blake3::Hash::from_hex(saved)
                    .map(|key| *key.as_bytes())
                    .map_err(|_| StoreUnavailable)
            })
            .transpose()
    }

    fn load_or_create_key(&self) -> StoreResult<[u8; 32]> {
        if let Some(key) = self.load_key()? {
            return Ok(key);
        }
        let key = blake3::Hash::from_bytes(rand::random());
        self.save(&self.key_account(), key.to_hex().as_str())?;
        // Another process may have created the key first. Use whichever one was kept.
        self.load_key()?.ok_or(StoreUnavailable)
    }

    fn load_anchor(&self, thread_id: &str) -> StoreResult<Option<Anchor>> {
        self.load(&self.anchor_account(thread_id))?
            .map(|saved| serde_json::from_str(&saved).map_err(|_| StoreUnavailable))
            .transpose()
    }

    fn save_anchor(&self, thread_id: &str, anchor: &Anchor) -> StoreResult<()> {
        let value = serde_json::to_string(anchor).map_err(|_| StoreUnavailable)?;
        self.save(&self.anchor_account(thread_id), &value)
    }
}

impl Anchor {
    fn new(
        key: &[u8; 32],
        state: AnchorState,
        claim: &CheckpointClaim,
        producer: &CheckpointProducer,
    ) -> Self {
        Self {
            version: VERSION,
            state,
            tag: Self::tag(key, state, claim, producer).to_hex().to_string(),
        }
    }

    fn matches(
        &self,
        key: &[u8; 32],
        claim: &CheckpointClaim,
        producer: &CheckpointProducer,
    ) -> bool {
        // `blake3::Hash` equality takes constant time.
        self.version == VERSION
            && blake3::Hash::from_hex(&self.tag)
                .is_ok_and(|tag| tag == Self::tag(key, self.state, claim, producer))
    }

    fn tag(
        key: &[u8; 32],
        state: AnchorState,
        claim: &CheckpointClaim,
        producer: &CheckpointProducer,
    ) -> blake3::Hash {
        let mut material = Vec::new();
        push_field(&mut material, b"codex guardian checkpoint");
        material.push(VERSION);
        material.push(match state {
            AnchorState::Pending => 0,
            AnchorState::Committed => 1,
        });
        push_field(&mut material, claim.thread_id.as_bytes());
        push_field(&mut material, &claim.content);
        push_field(&mut material, &producer.0);
        blake3::keyed_hash(key, &material)
    }
}

fn destination(provider_id: &str, info: &ModelProviderInfo) -> Option<Vec<u8>> {
    let mut value = serde_json::to_value(info).ok()?;
    let fields = value.as_object_mut()?;
    for name in TRANSPORT_FIELDS {
        fields.remove(name);
    }
    if info.is_openai()
        && let Some(headers) = fields
            .get_mut("http_headers")
            .and_then(Value::as_object_mut)
    {
        // The built-in provider reports the Codex version, which changes on every upgrade.
        headers.remove("version");
    }
    // Unset options must not change the destination when a later version adds one.
    fields.retain(|_, value| !value.is_null() && *value != Value::Bool(false));
    let mut material = Vec::new();
    push_field(&mut material, provider_id.as_bytes());
    push_canonical(&mut material, &value);
    Some(material)
}

/// Encode JSON independently of map order, which varies between processes and builds.
fn push_canonical(material: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Object(fields) => {
            let mut fields = fields.iter().collect::<Vec<_>>();
            fields.sort_unstable_by_key(|(name, _)| *name);
            material.push(b'{');
            material.extend_from_slice(&(fields.len() as u64).to_le_bytes());
            for (name, value) in fields {
                push_field(material, name.as_bytes());
                push_canonical(material, value);
            }
        }
        Value::Array(values) => {
            material.push(b'[');
            material.extend_from_slice(&(values.len() as u64).to_le_bytes());
            for value in values {
                push_canonical(material, value);
            }
        }
        Value::String(value) => {
            material.push(b'"');
            push_field(material, value.as_bytes());
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            material.push(b'=');
            push_field(material, value.to_string().as_bytes());
        }
    }
}

#[cfg(test)]
#[path = "guardian_checkpoint_store_tests.rs"]
mod tests;
