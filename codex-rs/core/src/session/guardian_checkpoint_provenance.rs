//! Carries verified checkpoint ownership across a process restart.
//!
//! Live sessions keep proof in memory. This module anchors that same proof in the platform
//! secure store before a checkpoint is published, and restores it on resume only when the saved
//! checkpoint and the account in use now reproduce the anchor. Failure never blocks compaction
//! or resume. It leaves the checkpoint unattributed, so mandatory Guardian review stays closed.

use std::sync::Arc;

use codex_features::Feature;
use codex_history::CompactedItem;
use codex_history::CompactionCheckpoint;
use codex_history::RolloutItem;
use codex_model_provider::CheckpointClaim;
use codex_model_provider::CheckpointProducer;
use codex_model_provider::GuardianCheckpointStore;
use codex_model_provider::PendingCheckpoint;
use codex_model_provider::StaticGuardianCredential;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_model_provider::request_auth_owner;
use codex_protocol::ThreadId;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::ThreadStoreError;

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
                CheckpointProducer::managed(&self.provider_id, provider, owner)
            }
            CompactionCredential::Static(credential) => {
                CheckpointProducer::configured_key(&self.provider_id, provider, credential)
            }
        }
    }
}

/// The whole record is bound, so retained instructions and window lineage are covered too.
fn claim(thread_id: ThreadId, saved: &CompactedItem) -> Option<CheckpointClaim> {
    let checkpoint = serde_json::to_value(saved).ok()?;
    Some(CheckpointClaim::new(thread_id.to_string(), &checkpoint))
}

/// Describe a record as it will read back, since optional fields can normalize when saved.
fn claim_before_saving(thread_id: ThreadId, record: &CompactedItem) -> Option<CheckpointClaim> {
    let saved = serde_json::from_str(&serde_json::to_string(record).ok()?).ok()?;
    claim(thread_id, &saved)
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

    /// Call before publishing `record`, so a crash cannot leave a published checkpoint that an
    /// older anchor appears to describe.
    pub(super) async fn announce_guardian_checkpoint(
        &self,
        record: &CompactedItem,
        proof: Option<CompactionCheckpointAccount>,
    ) -> Option<PendingCheckpoint> {
        if self.live_thread().is_none() || !self.enabled(Feature::GuardianApproval) {
            return None;
        }
        let producer = proof?.durable_producer()?;
        let claim = claim_before_saving(self.thread_id, record)?;
        self.guardian_checkpoint_store()
            .await
            .begin(&claim, producer)
            .await
    }

    /// Commit after reading the checkpoint back from durable history. An interrupted commit is
    /// completed on resume, so this does not hold the turn.
    pub(super) async fn confirm_guardian_checkpoint(&self, pending: PendingCheckpoint) {
        let store = self.guardian_checkpoint_store().await;
        let thread_store = Arc::clone(&self.services.thread_store);
        let thread_id = self.thread_id;
        self.services.runtime_handle.spawn(async move {
            let saved = async {
                thread_store.flush_thread(thread_id).await.ok()?;
                let params = LoadThreadHistoryParams {
                    thread_id,
                    include_archived: true,
                };
                // The newest context suffices and is the only reader for paginated threads.
                let items = match thread_store.load_latest_model_context(params.clone()).await {
                    Ok(context) => context.items,
                    Err(ThreadStoreError::Unsupported { .. }) => {
                        thread_store.load_history(params).await.ok()?.items
                    }
                    Err(_) => return None,
                };
                claim(thread_id, latest_checkpoint(&items)?)
            }
            .await;
            let committed = match saved {
                Some(saved) => store.commit(pending, &saved).await,
                None => false,
            };
            if !committed {
                tracing::debug!("Guardian checkpoint proof was not confirmed");
            }
        });
    }

    /// Restore proof for this thread's own latest checkpoint. Forks never call this.
    pub(super) async fn restore_durable_guardian_checkpoint(
        &self,
        turn_context: &TurnContext,
        items: &[RolloutItem],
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
        let provider = turn_context.model_provider();
        let credential = if provider_uses_first_party_auth_path(provider.info()) {
            request_auth_owner(provider.as_ref()).map(CompactionCredential::Managed)
        } else {
            StaticGuardianCredential::capture(provider.as_ref()).map(CompactionCredential::Static)
        };
        let Some(credential) = credential else {
            return;
        };
        let proof = CompactionCheckpointAccount {
            item: Arc::new(checkpoint.item.clone()),
            provider_id: turn_context.model_provider_id(),
            provider,
            credential,
        };
        let (Some(producer), Some(claim)) =
            (proof.durable_producer(), claim(self.thread_id, record))
        else {
            return;
        };
        if self
            .guardian_checkpoint_store()
            .await
            .verify(&claim, producer)
            .await
        {
            // This rechecks the account and that replay kept this exact checkpoint.
            self.restore_guardian_checkpoint_account(proof).await;
        }
    }
}
