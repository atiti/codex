//! Carries verified checkpoint ownership across a process restart.
//!
//! Live sessions keep proof in memory. This module anchors that same proof in the platform
//! secure store before a checkpoint is published, and restores it on resume only when the saved
//! checkpoint and the account in use now reproduce the anchor. Failure never blocks compaction
//! or resume. It leaves the checkpoint unattributed, so mandatory Guardian review stays closed.

use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_features::Feature;
use codex_history::CompactedItem;
use codex_history::CompactionCheckpoint;
use codex_history::RolloutItem;
use codex_model_provider::CheckpointClaim;
use codex_model_provider::CheckpointProducer;
use codex_model_provider::GuardianCheckpointStore;
use codex_model_provider::PendingCheckpoint;
use codex_rollout::ReverseJsonlScanner;
use codex_rollout::ScanOutcome;
use serde::Deserialize;
use serde_json::value::RawValue;
use uuid::Uuid;

use super::session::Session;
use super::turn_context::TurnContext;
use crate::context_manager::CompactionCheckpointAccount;
use crate::context_manager::CompactionCredential;

impl CompactionCheckpointAccount {
    fn durable_producer(&self) -> Option<CheckpointProducer> {
        if !self.credential.is_current(&self.provider) {
            return None;
        }
        let provider = self.provider.as_ref();
        match &self.credential {
            CompactionCredential::Managed(owner) => {
                CheckpointProducer::managed(&self.provider_id, provider, owner, &self.destination)
            }
            CompactionCredential::Static(credential) => CheckpointProducer::configured_key(
                &self.provider_id,
                provider,
                credential,
                &self.destination,
            ),
        }
    }
}

/// The generation is kept outside the rollout. A keyring failure can leave the old
/// anchor intact, but publishing another checkpoint must first retire its generation.
pub(super) enum CheckpointPublication {
    Anchored {
        path: PathBuf,
        generation: [u8; 16],
    },
    Unanchored,
    /// Both ways to retire the previous receipt failed. Keep the durable checkpoint intact.
    LiveOnly,
}

fn write_generation(path: &Path, generation: &[u8; 16]) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("missing generation directory"))?;
    std::fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(generation)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    #[cfg(unix)]
    {
        std::fs::File::open(directory)?.sync_all()?;
        if let Some(home) = directory.parent() {
            std::fs::File::open(home)?.sync_all()?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct SavedRolloutPayload {
    #[serde(rename = "type")]
    kind: String,
    payload: Box<RawValue>,
}

fn read_checkpoint_payload(path: &Path) -> io::Result<Option<Box<RawValue>>> {
    let reader = codex_rollout::open_rollout_seekable_reader(path, || false)?;
    let mut scanner = ReverseJsonlScanner::new(reader)?;
    while let Some(outcome) = scanner.scan_next::<SavedRolloutPayload>()? {
        match outcome {
            ScanOutcome::Parsed(saved) if saved.kind == "compacted" => {
                return Ok(Some(saved.payload));
            }
            ScanOutcome::Parsed(_) => {}
            // Corrupt suffix history cannot establish which checkpoint was last published.
            ScanOutcome::Rejected(error) => return Err(io::Error::other(error)),
        }
    }
    Ok(None)
}

fn latest_checkpoint(items: &[RolloutItem]) -> Option<&CompactedItem> {
    items.iter().rev().find_map(|item| match item {
        RolloutItem::Compacted(compacted) => Some(compacted.as_ref()),
        _ => None,
    })
}

impl Session {
    async fn guardian_checkpoint_store(&self) -> Arc<GuardianCheckpointStore> {
        let codex_home = self.codex_home().await;
        self.services
            .thread_extension_data
            .get_or_init(|| GuardianCheckpointStore::platform(&codex_home))
    }

    /// Only accepted installations retire the prior receipt. The settings persistence lock
    /// serializes this with the append of the replacement checkpoint.
    pub(super) async fn guardian_checkpoint_publication(&self) -> CheckpointPublication {
        let Some(live) = self.live_thread() else {
            return CheckpointPublication::Unanchored;
        };
        if self
            .state
            .lock()
            .await
            .session_configuration
            .trusted_guardian_reviewer
        {
            return CheckpointPublication::Unanchored;
        }
        let store = self.guardian_checkpoint_store().await;
        let reserve = async {
            let marker = store.generation_path(self.thread_id);
            if !(self.enabled(Feature::GuardianApproval) && store.has_backend())
                && !tokio::fs::try_exists(&marker).await?
            {
                return Ok(CheckpointPublication::Unanchored);
            }
            let Some(path) = live.local_rollout_path().await.map_err(io::Error::other)? else {
                return Ok(CheckpointPublication::Unanchored);
            };
            let generation = *Uuid::new_v4().as_bytes();
            tokio::task::spawn_blocking(move || write_generation(&marker, &generation)).await??;
            Ok::<_, io::Error>(CheckpointPublication::Anchored { path, generation })
        };
        match reserve.await {
            Ok(publication) => publication,
            Err(error) => {
                tracing::warn!(%error, "could not retire the previous Guardian checkpoint generation");
                if store.invalidate_anchor(self.thread_id).await {
                    CheckpointPublication::Unanchored
                } else {
                    tracing::warn!(
                        "keeping compaction in memory because the previous Guardian checkpoint receipt could not be retired"
                    );
                    CheckpointPublication::LiveOnly
                }
            }
        }
    }

    pub(super) async fn announce_guardian_checkpoint(
        &self,
        record: &CompactedItem,
        proof: Option<CompactionCheckpointAccount>,
        publication: &CheckpointPublication,
    ) -> Option<PendingCheckpoint> {
        if !self.enabled(Feature::GuardianApproval) {
            return None;
        }
        let CheckpointPublication::Anchored { generation, .. } = publication else {
            return None;
        };
        let producer = proof?.durable_producer()?;
        let payload = serde_json::to_vec(record).ok()?;
        let claim = CheckpointClaim::new(self.thread_id.to_string(), generation, &payload);
        self.guardian_checkpoint_store()
            .await
            .begin(&claim, producer)
            .await
    }

    /// Commit only after matching the pending anchor to the raw payload read from the rollout.
    pub(super) async fn confirm_guardian_checkpoint(
        &self,
        pending: PendingCheckpoint,
        publication: CheckpointPublication,
    ) {
        let CheckpointPublication::Anchored { path, generation } = publication else {
            return;
        };
        let store = self.guardian_checkpoint_store().await;
        let thread_store = Arc::clone(&self.services.thread_store);
        let thread_id = self.thread_id;
        self.services.runtime_handle.spawn(async move {
            let saved = async {
                thread_store.flush_thread(thread_id).await.ok()?;
                let payload = tokio::task::spawn_blocking(move || read_checkpoint_payload(&path))
                    .await
                    .ok()?
                    .ok()??;
                Some(CheckpointClaim::new(
                    thread_id.to_string(),
                    &generation,
                    payload.get().as_bytes(),
                ))
            }
            .await;
            if let Some(saved) = saved
                && !store.commit(pending, &saved).await
            {
                tracing::debug!("Guardian checkpoint proof was not confirmed");
            }
        });
    }

    /// Restore proof for this thread's own latest checkpoint. Forks never call this.
    pub(super) async fn restore_durable_guardian_checkpoint(
        &self,
        turn_context: &TurnContext,
        items: &[RolloutItem],
        rollout_path: Option<PathBuf>,
    ) {
        if !self.enabled(Feature::GuardianApproval) {
            return;
        }
        let Some(record) = latest_checkpoint(items) else {
            return;
        };
        let Some(checkpoint) = record
            .replacement_history
            .as_deref()
            .and_then(CompactionCheckpoint::latest)
            .filter(|checkpoint| checkpoint.is_usable())
        else {
            return;
        };
        let Some(rollout_path) = rollout_path else {
            return;
        };
        let store = self.guardian_checkpoint_store().await;
        let marker = store.generation_path(self.thread_id);
        let Ok(generation) = tokio::fs::read(marker).await else {
            return;
        };
        let Ok(generation) = <[u8; 16]>::try_from(generation) else {
            return;
        };
        let Ok(Ok(Some(payload))) =
            tokio::task::spawn_blocking(move || read_checkpoint_payload(&rollout_path)).await
        else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<serde_json::Value>(payload.get())
            .and_then(serde_json::from_value::<CompactedItem>)
        else {
            return;
        };
        if &saved != record {
            return;
        }
        let provider = turn_context.model_provider();
        let Some((credential, destination)) = self
            .services
            .model_client
            .resolved_checkpoint_transport(&provider)
            .await
        else {
            return;
        };
        let proof = CompactionCheckpointAccount {
            item: Arc::new(checkpoint.item.clone()),
            provider_id: turn_context.model_provider_id(),
            provider,
            credential,
            destination,
        };
        let Some(producer) = proof.durable_producer() else {
            return;
        };
        let claim = CheckpointClaim::new(
            self.thread_id.to_string(),
            &generation,
            payload.get().as_bytes(),
        );
        if store.verify(&claim, producer).await {
            // This rechecks the account and that replay kept this exact checkpoint.
            self.restore_guardian_checkpoint_account(proof).await;
        }
    }
}
