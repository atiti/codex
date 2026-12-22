//! Captures action-time parent context and starts or recovers its Guardian reviewer.
//! Checkpoint recovery allows one fresh attempt under the original review deadline.
//! Both attempts share captured context and use separate recovery flags.
//! Completed assessments are revalidated before checkpoint publication and failed-review capture.
//! Checkpoints are captured before final authorization validation and published without yielding.
//! Recorded reviewer items and interruptions are forwarded to the parent's raw-event subscription.

use crate::guardian_review::ReviewRetrieval;
use codex_guardian_reviewer::ReviewDeadline;
use std::sync::atomic::AtomicBool;

use super::*;
use crate::context_manager::CompactionCheckpointAccount;
use crate::context_manager::CompactionCredential;
use crate::guardian::input_budget::CheckpointRecovery;
use crate::guardian::reviewer_profiles::ReviewerIdentity;
use crate::guardian::reviewer_profiles::has_opaque_parent_checkpoint;
use crate::session::SkipExecutorCapabilityDiscovery;
use codex_features::Feature;
use codex_guardian_reviewer::ReviewerPool;
use codex_guardian_reviewer::ReviewerRequest;
use codex_guardian_reviewer::ReviewerSelection;
use codex_history::RolloutItem;
use codex_protocol::protocol::TurnEnvironmentSelection;

/// These sources can change accounts independently of the Codex auth manager.
pub(in crate::guardian) fn uses_unverifiable_credentials(info: &ModelProviderInfo) -> bool {
    info.gateway_oauth.is_some()
        || info.has_command_auth()
        || info.aws.is_some()
        || info.is_amazon_bedrock()
        || info.is_gcp()
}

#[derive(Debug, thiserror::Error)]
#[error("Guardian cannot verify the account that produced the opaque parent checkpoint")]
struct ParentCheckpointOwnerUnavailable;

fn is_opaque_checkpoint(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Compaction {
            encrypted_content, ..
        }
        | ResponseItem::ContextCompaction {
            encrypted_content: Some(encrypted_content),
            ..
        } => !encrypted_content.is_empty(),
        _ => false,
    }
}

fn loaded_opaque_checkpoints(history: &InitialHistory) -> impl Iterator<Item = &ResponseItem> {
    history.get_rollout_items().iter().flat_map(|item| {
        let entries = match item {
            RolloutItem::ResponseItem(entry) => std::slice::from_ref(entry),
            RolloutItem::Compacted(compacted) => {
                compacted.replacement_history.as_deref().unwrap_or_default()
            }
            _ => &[],
        };
        entries
            .iter()
            .map(|entry| &entry.item)
            .filter(|item| is_opaque_checkpoint(item))
    })
}

impl GuardianReviewSessionReuseKey {
    fn compaction_credential(&self) -> Option<CompactionCredential> {
        self.reviewer_owner
            .clone()
            .map(CompactionCredential::Managed)
            .or_else(|| {
                self.reviewer_static_credential
                    .clone()
                    .map(CompactionCredential::Static)
            })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Guardian cannot verify the issuing static provider credentials")]
pub(in crate::guardian) struct StaticGuardianReviewUnavailable;

pub(in crate::guardian) const BRIDGE_BINDING_UNAVAILABLE_REASON: &str =
    "the configured Claude bridge could not verify the reviewer account";

pub(in crate::guardian) fn reviewer_unavailability_reason(
    error: &anyhow::Error,
) -> Option<&'static str> {
    if error.is::<ParentCheckpointOwnerUnavailable>() {
        Some("the account that produced the opaque parent checkpoint could not be verified")
    } else if error.is::<StaticGuardianReviewUnavailable>() {
        Some("the issuing static provider credentials could not be verified")
    } else if error.is::<crate::guardian::GuardianBridgeReviewUnavailable>() {
        Some(BRIDGE_BINDING_UNAVAILABLE_REASON)
    } else {
        None
    }
}

#[derive(Clone)]
pub struct PreparedGuardianContext {
    parent: Arc<Session>,
    context: GuardianReviewContext,
    config: Config,
    inference: Option<Arc<crate::guardian::GuardianInferenceContext>>,
    auth_manager: Arc<codex_login::AuthManager>,
    context_policy: ReviewContextPolicy,
    key: GuardianReviewSessionReuseKey,
    parent_compaction: Option<codex_history::ResponseItemEnvelope>,
    parent_checkpoint_account: Option<CompactionCheckpointAccount>,
    reviewer_selection: ReviewerSelection,
    pub history_reset: CancellationToken,
}

impl PreparedGuardianContext {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::guardian) async fn prepare(
        parent: Arc<Session>,
        mut context: GuardianReviewContext,
        config: Config,
        history: &ContextManager,
        node_repl_policy: &GuardianNodeReplPolicy,
        uses_root_evidence: bool,
        reviewer: Option<&ReviewerIdentity>,
        routed_auth_manager: Option<Arc<codex_login::AuthManager>>,
        reviewer_owner: Option<codex_login::AuthOwner>,
        reviewer_static_credential: Option<codex_model_provider::StaticGuardianCredential>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            context.model_provider_owner_is_current(),
            "issuing provider credential owner changed before reviewer preparation"
        );
        let parent_auth_manager = &parent.services.auth_manager;
        let auth_manager = routed_auth_manager.unwrap_or_else(|| Arc::clone(parent_auth_manager));
        let inference = crate::guardian::GuardianInferenceContext::for_config(
            &context.turn().config,
            &parent.services.thread_extension_data,
        )?;
        anyhow::ensure!(
            reviewer_owner
                .as_ref()
                .is_none_or(codex_login::AuthOwner::is_current),
            "reviewer credential owner changed before preparation"
        );
        let bridge_binding = context.bridge_review_binding(
            parent.thread_id,
            &config.model_provider_id,
            &config.model_provider,
        )?;
        let external_actor_bridge_binding = if bridge_binding.is_none() {
            context.actor_bridge_binding(parent.thread_id)?
        } else {
            None
        };
        let (reset_version, history_reset) = parent.history_reset().await;
        // Preparation may have raced with a history reset before capturing the reviewer context.
        if reset_version != history.reset_version {
            history_reset.cancel();
        }
        let context_mode =
            GuardianContextMode::from_history(history.conversation_history_snapshot().as_ref());
        let context_policy = ReviewContextPolicy::for_context(context_mode, &config.features);
        let root_review_version = if uses_root_evidence {
            context_policy::root_review_version(context_policy, &parent).await?
        } else {
            None
        };
        let parent_compaction = context_policy.parent_compaction(history.annotated_items())?;
        anyhow::ensure!(
            reviewer.is_none_or(|reviewer| reviewer.is_current(context.turn())),
            "reviewer provider or account changed during preparation"
        );
        let mut instructions = parent.inherited_instructions().await;
        context.capture_project_instructions(&parent).await;
        instructions.project_snapshot = context.project_instructions.clone();
        let mut key = GuardianReviewSessionReuseKey::from_spawn_config(
            &config,
            instructions,
            history.history_version(),
            context_mode,
        )
        .with_environments(context.environments())
        .with_node_repl_policy_eligibility(context.model_info.computer_use_review_required())
        .with_node_repl_policy(node_repl_policy);
        key.root_evidence = context.root_evidence.clone();
        key.root_review_version = root_review_version;
        key.parent_reset_version = history.reset_version;
        key.issuer_provider_id = Some(context.model_provider_id().to_owned());
        key.issuer_owner = context.model_provider_owner.clone();
        key.issuer_static_credential = context.static_guardian_credential().cloned();
        key.reviewer_owner = reviewer_owner;
        key.reviewer_static_credential = reviewer_static_credential;
        key.bridge_binding = bridge_binding;
        key.external_actor_bridge_binding = external_actor_bridge_binding;
        let parent_checkpoint_account = if let Some(checkpoint) = &parent_compaction {
            let credential = key.compaction_credential();
            let verified = key.shares_parent_provider_owner(&context)
                && credential.as_ref().is_some_and(|credential| {
                    history
                        .compaction_checkpoint_account
                        .as_ref()
                        .is_some_and(|proof| {
                            proof.recognizes(
                                &checkpoint.item,
                                context.model_provider_id(),
                                context.model_provider(),
                                credential,
                            ) && inference.as_ref().is_none_or(|selected| {
                                selected.provider.info() == proof.provider.info()
                            })
                        })
                });
            if !verified {
                return Err(ParentCheckpointOwnerUnavailable.into());
            }
            history.compaction_checkpoint_account.clone()
        } else {
            None
        };
        // A different provider or account needs portable evidence. Discarding an opaque
        // checkpoint can also discard the only copy of a restriction or authorization.
        let requires_account_bound_evidence = context.encrypted_mcp_call.is_some()
            || reviewer.is_some_and(|reviewer| reviewer.fallback)
                && has_opaque_parent_checkpoint(history);
        anyhow::ensure!(
            !requires_account_bound_evidence || key.shares_parent_provider_owner(&context),
            "Guardian review needs portable parent evidence after a provider or account change"
        );
        let reviewer_provider = inference
            .as_ref()
            .map_or_else(|| context.model_provider(), |selected| &selected.provider);
        // A local route with no credential has no account that could change between reviews.
        let unverified_reviewer = key.reviewer_owner.is_none()
            && key.reviewer_static_credential.is_none()
            && !codex_model_provider::is_credential_free_loopback_route(reviewer_provider.as_ref());
        let unverified_issuer = key.issuer_owner.is_none()
            && key.issuer_static_credential.is_none()
            && !codex_model_provider::is_credential_free_loopback_route(
                context.model_provider().as_ref(),
            );
        if unverified_issuer || unverified_reviewer {
            static NEXT_UNVERIFIED_REVIEW: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            key.unverified_owner_nonce =
                Some(NEXT_UNVERIFIED_REVIEW.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        }
        anyhow::ensure!(
            context.model_provider_owner_is_current()
                && key
                    .reviewer_owner
                    .as_ref()
                    .is_none_or(|owner| owner.is_current()),
            "reviewer credential owner changed during preparation"
        );
        if key
            .reviewer_static_credential
            .as_ref()
            .is_some_and(|credential| {
                let provider = inference
                    .as_ref()
                    .map_or_else(|| context.model_provider(), |selected| &selected.provider);
                !credential.is_current(provider.as_ref())
            })
        {
            return Err(StaticGuardianReviewUnavailable.into());
        }
        key.encrypted_namespace = context
            .encrypted_mcp_call
            .as_ref()
            .map(|call| (call.connector_id.clone(), Arc::clone(&call.declaration)));
        Ok(Self {
            parent,
            context,
            config,
            inference,
            auth_manager,
            context_policy,
            key,
            parent_compaction,
            parent_checkpoint_account,
            reviewer_selection: ReviewerSelection::ReuseIfAvailable,
            history_reset,
        })
    }
}

#[cfg(test)]
mod account_owner_tests {
    #[tokio::test]
    async fn parent_manager_account_change_invalidates_cached_reviewer_owner() {
        let manager = codex_login::test_support::auth_manager_from_optional_auth(Some(
            codex_login::CodexAuth::from_api_key("first-account"),
        ));
        let original = manager.auth_owner();
        assert_eq!(original, manager.auth_owner());
        manager.logout().await.expect("logout should advance owner");
        let changed = manager.auth_owner();
        assert!(!original.is_current());
        assert_ne!(original, changed);
    }
}

impl PreparedGuardianContext {
    /// Compares reviewer settings and the parent's history-reset version.
    /// Callers separately decide whether changes to parent history or the root's
    /// authorization and review-context revisions allow reuse.
    pub fn matches_session_configuration(&self, previous: &GuardianReviewSession) -> bool {
        let mut key = self.key.clone();
        key.root_review_version = previous.reuse_key.root_review_version;
        key.parent_history_version = previous.reuse_key.parent_history_version;
        key == previous.reuse_key
    }

    pub fn reuse_key(
        &self,
        previous: Option<&GuardianReviewSession>,
    ) -> GuardianReviewSessionReuseKey {
        let mut key = self.key.clone();
        if self.context_policy != ReviewContextPolicy::ThreadOwned
            && self.parent_compaction.is_none()
            && let Some(previous) = previous
        {
            // Without a decryptable summary, the existing reviewer may hold the
            // only remaining authorization or restriction from parent history.
            key.parent_history_version = previous.reuse_key.parent_history_version;
        }
        key
    }

    /// Moves fork history into startup options; only reusable reviewers retain a rollback checkpoint.
    /// Guardian selects the agent's identity and lifecycle.
    pub async fn thread_options(
        &self,
        kind: GuardianReviewSessionKind,
        snapshot: Option<GuardianReviewForkSnapshot>,
    ) -> anyhow::Result<(crate::StartThreadOptions, GuardianReviewState)> {
        let (snapshot, snapshot_account) = snapshot.map_or((None, None), |snapshot| {
            (Some(snapshot.conversation), snapshot.checkpoint_account)
        });
        let (state, initial_history) = GuardianReviewState::for_session(
            kind,
            snapshot,
            self.reviewer_selection,
            self.parent_compaction.as_ref(),
        );
        self.options_for_history(state, initial_history, snapshot_account)
    }

    /// Attached reviewers use their own evidence source and can fork their live model window.
    /// The fork's transport binding must be determined before handing history to ThreadManager.
    pub fn attached_thread_options(
        &self,
        kind: GuardianReviewSessionKind,
        history: Option<GuardianReviewHistoryFork>,
    ) -> anyhow::Result<(crate::StartThreadOptions, GuardianReviewState)> {
        let (history, account) = history.map_or((None, None), |fork| {
            (Some(fork.history), fork.checkpoint_account)
        });
        let (state, _) = GuardianReviewState::for_session(
            kind,
            /*snapshot*/ None,
            self.reviewer_selection,
            /*parent_compaction*/ None,
        );
        self.options_for_history(state, history, account)
    }

    fn options_for_history(
        &self,
        state: GuardianReviewState,
        initial_history: Option<InitialHistory>,
        snapshot_account: Option<CompactionCheckpointAccount>,
    ) -> anyhow::Result<(crate::StartThreadOptions, GuardianReviewState)> {
        let mut config = self.config.clone();
        if self.inference.is_none() {
            config.model_provider.supports_websockets &= self
                .parent
                .services
                .model_client
                .responses_websocket_enabled();
        }
        let mut options = crate::StartThreadOptions {
            request_country: self.context.request_country.clone(),
            prompt_cache_key: self.parent.services.model_client.prompt_cache_key_policy(),
            history_mode: Some(codex_protocol::protocol::ThreadHistoryMode::Paginated),
            internal_parent: Some(crate::thread_manager::InternalSessionParent {
                thread_id: self.parent.thread_id(),
                auth_manager: Arc::clone(&self.auth_manager),
                agent_control: crate::agent::control::AgentControlInit::Provided {
                    control: Arc::clone(&self.parent.services.agent_control),
                    runtime: self.parent.services.local_agent_runtime.clone(),
                },
                originator: self.context.turn().originator.clone(),
                // Review the same applied instructions captured by the reuse key.
                // A live provider could advance independently while reviewing this action.
                inherited_instructions: Some(SessionInstructions {
                    user: self.key.user_instructions.clone(),
                    thread: self.key.thread_instructions.clone(),
                    project_snapshot: self.key.project_instructions.clone(),
                    ..Default::default()
                }),
            }),
            initial_history: initial_history.unwrap_or(InitialHistory::New),
            environments: Some(
                self.context
                    .environments()
                    .to_selections()
                    .into_iter()
                    .map(TurnEnvironmentSelection::into_request)
                    .collect(),
            ),
            inherited_environments: Some(self.context.environments().clone()),
            client_mcp_extensions: self.parent.services.client_mcp_extensions.clone(),
            ..crate::StartThreadOptions::new(config)
        };
        // Guardian reviewer tools are registered explicitly and use no executor inventory.
        options
            .thread_extension_init
            .insert(SkipExecutorCapabilityDiscovery);
        if self
            .context
            .turn()
            .config
            .guardian_quotes_subagent_replies(&self.config.model_provider_id)
        {
            options
                .thread_extension_init
                .insert(crate::client::QuoteGuardianReplies);
        }
        if let Some(binding) = &self.key.bridge_binding {
            options.thread_extension_init.insert(binding.clone());
        }
        if let Some(binding) = &self.key.external_actor_bridge_binding {
            let actor = self.context.model_provider();
            options
                .thread_extension_init
                .insert(crate::client::ExternalGuardianActorBridge::new(
                    binding.clone(),
                    Arc::clone(actor),
                    self.context
                        .turn()
                        .config
                        .http_client_factory_for_provider(actor.info()),
                ));
        }
        if let Some(credential) = &self.key.reviewer_static_credential {
            options
                .thread_extension_init
                .insert(crate::client::RequiredStaticGuardianCredential(
                    credential.clone(),
                ));
        }
        let checkpoint_account = {
            let mut opaque_checkpoints = loaded_opaque_checkpoints(&options.initial_history);
            if let Some(checkpoint) = opaque_checkpoints.next() {
                let mut proof = if state.fresh_parent_checkpoint {
                    self.parent_checkpoint_account.clone()
                } else {
                    snapshot_account
                }
                .ok_or(ParentCheckpointOwnerUnavailable)?;
                let provider = self.inference.as_ref().map_or_else(
                    || {
                        codex_model_provider::create_model_provider(
                            options.config.model_provider.clone(),
                            Some(Arc::clone(&self.auth_manager)),
                        )
                    },
                    |inference| Arc::clone(&inference.provider),
                );
                let mut issuing_info = proof.provider.info().clone();
                // Reviewers use their own retry policy and can disable WebSockets.
                // These transport settings do not select a destination or account.
                issuing_info.supports_websockets = provider.info().supports_websockets;
                issuing_info.request_max_retries = provider.info().request_max_retries;
                issuing_info.stream_max_retries = provider.info().stream_max_retries;
                if opaque_checkpoints.next().is_some()
                    || checkpoint != proof.item.as_ref()
                    || options.config.model_provider_id != proof.provider_id
                    || &issuing_info != provider.info()
                    || self.key.compaction_credential().as_ref() != Some(&proof.credential)
                    || !proof.credential.is_current(&provider)
                {
                    return Err(ParentCheckpointOwnerUnavailable.into());
                }
                proof.provider = provider;
                Some(proof)
            } else {
                None
            }
        };
        if let Some(owner) = &self.key.reviewer_owner {
            options
                .thread_extension_init
                .insert(crate::client::RequiredModelAuthOwner {
                    owner: owner.clone(),
                    replays_opaque_checkpoint: checkpoint_account.is_some(),
                });
        }
        if let Some(proof) = checkpoint_account {
            options
                .thread_extension_init
                .insert(proof.destination.clone());
            options.thread_extension_init.insert(proof);
        }
        if let Some(inference) = &self.inference {
            options
                .thread_extension_init
                .insert(crate::guardian::GuardianReviewerInference(Arc::clone(
                    inference,
                )));
        }
        Ok((options, state))
    }

    /// Binds context bookkeeping to an agent that Guardian has already started.
    pub async fn bind_thread(
        &self,
        thread: &crate::CodexThread,
        context: GuardianReviewSessionReuseKey,
        mut state: GuardianReviewState,
        cancellation: CancellationToken,
    ) -> GuardianReviewSession {
        let session = Arc::clone(&thread.session);
        let extensions = &session.services.thread_extension_data;
        let checkpoint_account = extensions.remove::<CompactionCheckpointAccount>();
        if let Some(proof) = &checkpoint_account {
            session
                .restore_guardian_checkpoint_account(proof.as_ref().clone())
                .await;
        }
        // Compaction can replay encrypted history between verdicts on this reviewer.
        if let Some((_, declaration)) = &context.encrypted_namespace {
            extensions.insert_arc(Arc::clone(declaration));
        }
        if extensions
            .get::<crate::guardian_review::ShadowReviewSession>()
            .is_none()
        {
            extensions.get_or_init(|| {
                crate::guardian_review::GuardianParent(Arc::downgrade(&self.parent))
            });
            if self.parent.enabled(Feature::GuardianRecordedItems) {
                session
                    .parent_observer_event_tx
                    .get_or_init(|| self.parent.get_tx_event());
            }
        }
        let io = SessionIo {
            tx_sub: thread.io.tx_sub.clone(),
            rx_event: thread.io.rx_event.clone(),
            agent_status: thread.io.agent_status.clone(),
            session_loop_termination: thread.io.session_loop_termination.clone(),
        };
        let inherited = session.inherited_instructions().await;
        {
            let history = session.clone_history().await;
            state.transcript_history_version = history.history_version();
            state.fresh_parent_checkpoint &= self
                .parent_compaction
                .as_ref()
                .zip(codex_history::CompactionCheckpoint::latest(
                    history.annotated_items(),
                ))
                .is_some_and(|(parent, loaded)| &parent.item == loaded.item);
        }
        let context = GuardianReviewSessionReuseKey {
            user_instructions: inherited.user,
            thread_instructions: inherited.thread,
            ..context
        };
        crate::session::emit_subagent_session_started(
            &self.parent.services.analytics_events_client,
            self.parent.app_server_client_metadata().await,
            session.session_id(),
            session.thread_id(),
            Some(self.parent.thread_id()),
            session.thread_config_snapshot().await,
            SubAgentSource::Other(GUARDIAN_REVIEWER_NAME.to_owned()),
            /*resumed_created_at*/ None,
        );
        GuardianReviewSession {
            session,
            io,
            cancel_token: cancellation,
            reuse_key: context,
            state: Mutex::new(state),
            committed_checkpoint_account: std::sync::Mutex::new(
                checkpoint_account.as_deref().cloned(),
            ),
        }
    }
}

#[derive(Clone)]
pub(in crate::guardian) struct PreparedReview {
    context: Arc<PreparedGuardianContext>,
    params: Arc<GuardianReviewSessionParams>,
    recovery_requested: Arc<AtomicBool>,
}

impl ReviewerRequest for PreparedReview {
    type Session = GuardianReviewSession;

    fn setup(&self) -> Arc<PreparedGuardianContext> {
        Arc::clone(&self.context)
    }
    fn context(&self, previous: Option<&GuardianReviewSession>) -> GuardianReviewSessionReuseKey {
        self.context.reuse_key(previous)
    }
    fn requires_fresh_session(&self) -> bool {
        self.context.reviewer_selection == ReviewerSelection::FreshParentCheckpoint
    }
    fn deadline(&self) -> ReviewDeadline {
        self.params.deadline
    }
    fn cancellation(&self) -> Option<&CancellationToken> {
        self.params.external_cancel.as_ref()
    }

    async fn run(
        &self,
        session: &GuardianReviewSession,
        kind: GuardianReviewSessionKind,
    ) -> ReviewSessionResult {
        // A prewarmed session can already be fresh on the initial attempt. Consume
        // this before running: even a failed review can leave new input in history.
        let fresh_parent_checkpoint =
            std::mem::take(&mut session.state.lock().await.fresh_parent_checkpoint);
        if self.context.parent_compaction.is_some() {
            session
                .session
                .services
                .thread_extension_data
                .insert(CheckpointRecovery {
                    requested: Arc::clone(&self.recovery_requested),
                    history_version: session.session.clone_history().await.history_version(),
                    fresh_parent_checkpoint,
                });
        } else {
            session
                .session
                .services
                .thread_extension_data
                .remove::<CheckpointRecovery>();
        }
        let mut result = Box::pin(run_review_on_session(
            session,
            &self.params,
            kind,
            self.params.deadline,
        ))
        .await;
        let recovery_requested = self.recovery_requested.load(Ordering::Acquire);
        if recovery_requested {
            result.disposition = SessionDisposition::Discard;
        }
        let checkpoint = if result.disposition == SessionDisposition::Reusable
            && matches!(result.outcome, GuardianReviewSessionOutcome::Completed(_))
            && !matches!(kind, GuardianReviewSessionKind::EphemeralForked)
        {
            let history = session.session.guardian_fork_history_with_account().await;
            Some((history, session.state.lock().await))
        } else {
            None
        };
        // Capture the checkpoint and acquire its lock before final validation so new
        // guidance during capture can invalidate the verdict before publication.
        let has_assessment = matches!(
            &result.outcome,
            GuardianReviewSessionOutcome::Completed(Ok(Some(response))) if response.assessment().is_ok()
        );
        if has_assessment
            && session.has_bridge_review_binding()
            && self.params.authorization.is_none()
        {
            result.outcome = GuardianReviewSessionOutcome::ReviewerUnavailable {
                reason: "the review has no authorization snapshot to validate",
            };
            result.disposition = SessionDisposition::Discard;
            return result;
        }
        let fence = if has_assessment {
            match crate::guardian::review::ReviewEvidenceFence::capture(
                &self.params.parent_session,
                self.params
                    .authorization
                    .as_ref()
                    .is_some_and(|authorization| authorization.needs_root()),
                session.has_bridge_review_binding(),
            )
            .await
            {
                Ok(fence) => Some(fence),
                Err(outcome) => {
                    result.outcome = outcome;
                    result.disposition = SessionDisposition::Discard;
                    return result;
                }
            }
        } else {
            None
        };
        let invalidation = if has_assessment && let Some(authorization) = &self.params.authorization
        {
            authorization
                .invalidation(
                    &self.params.parent_session,
                    &self.params.parent_context,
                    self.params.external_cancel.as_ref(),
                )
                .await
        } else {
            None
        };
        if !session.review_accounts_are_current(&self.params.parent_context) {
            result.outcome = GuardianReviewSessionOutcome::Aborted;
            result.disposition = SessionDisposition::Discard;
            return result;
        }
        let recovered_denial = invalidation.as_ref().is_some_and(|invalidation| {
            matches!(invalidation.outcome, GuardianReviewSessionOutcome::TimedOut)
                && result.outcome.is_recovered_denial()
        });
        if let Some(invalidation) = invalidation
            && !recovered_denial
        {
            let outcome = invalidation.outcome;
            result.analytics.context_changed |= invalidation.context_changed;
            result.disposition =
                if matches!(outcome, GuardianReviewSessionOutcome::StaleAuthorization)
                    && result.disposition == SessionDisposition::Reusable
                {
                    SessionDisposition::Rollback
                } else {
                    SessionDisposition::Discard
                };
            result.outcome = outcome;
            return result;
        }
        if !recovered_denial
            && (self.context.reviewer_selection == ReviewerSelection::FreshParentCheckpoint
                || !recovery_requested)
        {
            session
                .record_failed_review(
                    &self.params.parent_session,
                    &self.params.parent_context,
                    &self.params.request,
                    &self.params.review_model.model,
                    codex_guardian_reviewer::ReviewFeedbackSettings {
                        enabled: self.params.spawn_config.feedback_enabled,
                        ephemeral: self.params.spawn_config.ephemeral,
                    },
                    &result.outcome,
                )
                .await;
        }
        let cancellation = self.params.external_cancel.as_ref();
        let verification = if let Some(fence) = &fence {
            session
                .verify_review_evidence(fence, self.params.deadline, cancellation)
                .await
        } else {
            Ok(())
        };
        // No await follows these checks before the verdict and checkpoint are accepted.
        if !session.review_accounts_are_current(&self.params.parent_context)
            || self.context.history_reset.is_cancelled()
            || cancellation.is_some_and(CancellationToken::is_cancelled)
        {
            result.outcome = GuardianReviewSessionOutcome::Aborted;
            result.disposition = SessionDisposition::Discard;
            return result;
        }
        if fence.as_ref().is_some_and(|fence| !fence.is_current()) {
            result.outcome = GuardianReviewSessionOutcome::StaleAuthorization;
            result.disposition = SessionDisposition::Discard;
            result.analytics.context_changed = true;
            return result;
        }
        if let Err(outcome) = verification {
            result.outcome = outcome;
            result.disposition = SessionDisposition::Discard;
            return result;
        }
        result.analytics.verdict_validated_at = has_assessment.then(std::time::Instant::now);
        if let Some(fence) = fence
            && let Some(authorization) = &self.params.authorization
        {
            let _ = authorization
                .approval_boundary
                .set(session.approval_boundary(fence));
        }
        if !recovered_denial
            && let Some((history, mut state)) = checkpoint
            && let Ok(mut proof) = session.committed_checkpoint_account.lock()
        {
            state.commit_snapshot(
                history.items,
                history.history_version,
                session
                    .session
                    .services
                    .thread_extension_data
                    .get::<CheckpointRecovery>()
                    .as_deref(),
            );
            *proof = history.checkpoint_account;
        }
        result
    }
}

pub(crate) async fn run_guardian_review_session(
    pool: Arc<ReviewerPool<GuardianReviewSession>>,
    params: GuardianReviewSessionParams,
) -> (GuardianReviewSessionOutcome, GuardianReviewAnalyticsResult) {
    let context_mode = GuardianContextMode::from_history(
        params
            .parent_history
            .conversation_history_snapshot()
            .as_ref(),
    );
    let (outcome, mut analytics) = match prepare_review(params).await {
        Ok(mut prepared) => {
            let result = pool.review(prepared.clone()).await;
            if prepared.recovery_requested.load(Ordering::Acquire) {
                // One restart only, under the original deadline. An oversized parent
                // checkpoint must fail rather than repeatedly compact and recreate.
                Arc::make_mut(&mut prepared.context).reviewer_selection =
                    ReviewerSelection::FreshParentCheckpoint;
                prepared.recovery_requested = Arc::default();
                let (outcome, mut analytics) = pool.review(prepared).await;
                analytics.context_changed |= result.1.context_changed;
                analytics.reviewed_action_truncated |= result.1.reviewed_action_truncated;
                (outcome, analytics)
            } else {
                result
            }
        }
        Err(error) => (
            match reviewer_unavailability_reason(&error) {
                Some(reason) => GuardianReviewSessionOutcome::ReviewerUnavailable { reason },
                None => GuardianReviewSessionOutcome::PromptBuildFailed(error),
            },
            GuardianReviewAnalyticsResult::without_session(),
        ),
    };
    // Keep the captured mode even when preparation or reviewer startup fails.
    analytics.guardian_context_mode = Some(context_mode.as_str());
    (outcome, analytics)
}

pub(in crate::guardian) async fn prepare_review(
    params: GuardianReviewSessionParams,
) -> anyhow::Result<PreparedReview> {
    let context = PreparedGuardianContext::prepare(
        Arc::clone(&params.parent_session),
        params.parent_context.clone(),
        params.spawn_config.clone(),
        &params.parent_history,
        &params.node_repl_policy,
        /*uses_root_evidence*/ true,
        params.reviewer.as_ref(),
        params.routed_auth_manager.clone(),
        params.reviewer_owner.clone(),
        params.reviewer_static_credential.clone(),
    )
    .await?;
    Ok(PreparedReview {
        context: Arc::new(context),
        params: Arc::new(params),
        recovery_requested: Arc::default(),
    })
}

/// Captures the same startup context used by the existing prompt builder.
/// The caller owns scheduling, cancellation, and the reviewer pool.
pub async fn prepare_review_prewarm(
    parent: &crate::CodexThread,
    retrieval: ReviewRetrieval,
) -> anyhow::Result<PreparedGuardianContext> {
    let turn = parent
        .session
        .new_startup_prewarm_turn_with_sub_id(crate::session::INITIAL_SUBMIT_ID.to_owned())
        .await;
    prepare_prewarm(Arc::clone(&parent.session), turn, retrieval).await
}

pub(super) fn prepare_prewarm(
    parent: Arc<Session>,
    turn: Arc<TurnContext>,
    retrieval: ReviewRetrieval,
) -> BoxFuture<'static, anyhow::Result<PreparedGuardianContext>> {
    Box::pin(async move {
        let mut context = GuardianReviewContext::from(turn);
        // Prewarm has no issuing response. Pin the key configured now, as a managed login pins its
        // current owner; a later review with another key gets a different reuse key.
        context.static_guardian_credential =
            codex_model_provider::StaticGuardianCredential::capture(
                context.model_provider().as_ref(),
            );
        let uses_root_evidence = matches!(retrieval, ReviewRetrieval::ConversationHistory);
        let config =
            guardian_review_session_config(&parent, &context, retrieval, /*reviewer*/ None).await?;
        let history = parent.clone_history().await;
        PreparedGuardianContext::prepare(
            Arc::clone(&parent),
            context,
            config.spawn_config,
            &history,
            &config.node_repl_policy,
            uses_root_evidence,
            /*reviewer*/ None,
            config.routed_auth_manager,
            config.reviewer_owner,
            config.reviewer_static_credential,
        )
        .await
    })
}
