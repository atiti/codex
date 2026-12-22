use super::*;
use crate::agents_md_manager::AgentsMdManager;
use crate::context::ContextualUserFragment;
use crate::context_manager::ContextManager;
use crate::guardian_review::ReviewRetrieval;
use crate::session::Submission;
use crate::session::submission::SubmissionOp;
use codex_guardian_reviewer::GuardianReviewResponse;
use codex_guardian_reviewer::ReviewerRequest;
use codex_guardian_reviewer::guardian_output_contract_prompt;
use codex_history::CodexHarnessMetadata;
use codex_history::InitialHistory;
use codex_history::ResponseItemEnvelope;
use codex_history::ResumedHistory;
use codex_models_manager::model_info::model_info_from_slug;
use codex_prompts::GuardianPolicyInstructions;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::TranscriptFormat;
use codex_protocol::openai_models::AutoReviewMessages;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol_test_support::ContentItemTestExt;
use pretty_assertions::assert_eq;

#[path = "review_session_restart_tests.rs"]
mod restart;

#[tokio::test]
async fn parent_routing_affinity_requires_the_same_current_account() {
    let mut params = test_review_params().await;
    let primary = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("primary"),
    ));
    let other = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("other"),
    ));
    let owner = primary.auth_owner();
    let mut key = GuardianReviewSessionReuseKey::from_spawn_config(
        &params.spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );
    key.model_provider_id = params.parent_context.model_provider_id().to_owned();
    key.reviewer_owner = Some(owner.clone());
    params.parent_context.model_provider_owner = Some(owner);
    assert!(key.shares_parent_provider_owner(&params.parent_context));

    key.reviewer_owner = Some(other.auth_owner());
    assert!(!key.shares_parent_provider_owner(&params.parent_context));
    key.reviewer_owner = None;
    assert!(!key.shares_parent_provider_owner(&params.parent_context));
    key.reviewer_owner = params.parent_context.model_provider_owner.clone();
    key.model_provider_id = "other-provider".to_owned();
    assert!(!key.shares_parent_provider_owner(&params.parent_context));
    key.model_provider_id = params.parent_context.model_provider_id().to_owned();
    primary
        .logout()
        .await
        .expect("logout advances owner generation");
    assert!(!key.shares_parent_provider_owner(&params.parent_context));
}

#[test_case::test_case(false, true; "same provider with no account provenance")]
#[test_case::test_case(true, true; "switched provider with no account provenance")]
#[test_case::test_case(false, false; "unattributed legacy checkpoint")]
#[tokio::test]
async fn guardian_rejects_opaque_parent_checkpoints_without_account_provenance(
    different_provider: bool,
    has_provider_provenance: bool,
) {
    let mut params = test_review_params().await;
    params
        .spawn_config
        .features
        .enable(Feature::GuardianReuseParentCompaction)
        .unwrap();
    let issuer = params.parent_context.model_provider_id().to_owned();
    if different_provider {
        params.spawn_config.model_provider_id = "other-reviewer".to_owned();
    }
    params
        .parent_history
        .replace_annotated(vec![ResponseItemEnvelope {
            item: serde_json::from_value(serde_json::json!({
                "type": "compaction", "id": "cmp-owner", "encrypted_content": "opaque evidence"
            }))
            .unwrap(),
            metadata: has_provider_provenance.then_some(CodexHarnessMetadata {
                model_provider_id: Some(issuer),
                ..Default::default()
            }),
        }]);
    let error = setup::prepare_review(params)
        .await
        .err()
        .expect("no reviewer may load that checkpoint");
    assert_eq!(
        setup::reviewer_unavailability_reason(&error),
        Some("the account that produced the opaque parent checkpoint could not be verified")
    );
}

#[derive(Clone, Copy)]
enum CheckpointReviewRoute {
    Unchanged,
    ChangedAccount,
    ChangedProvider,
    Unattributed,
    RecompactedUnattributed,
    ManagedProject,
    StaticUnchanged,
    StaticChanged,
}

#[test_case::test_case(CheckpointReviewRoute::Unchanged; "same live provider and account")]
#[test_case::test_case(CheckpointReviewRoute::ChangedAccount; "account changed after transport")]
#[test_case::test_case(CheckpointReviewRoute::ChangedProvider; "provider changed after transport")]
#[test_case::test_case(CheckpointReviewRoute::Unattributed; "serialized history has no live account proof")]
#[test_case::test_case(CheckpointReviewRoute::RecompactedUnattributed; "same account cannot attest a replayed checkpoint by recompacting")]
#[test_case::test_case(CheckpointReviewRoute::ManagedProject; "active project selector cannot produce managed proof")]
#[test_case::test_case(CheckpointReviewRoute::StaticUnchanged; "same explicit bearer credential")]
#[test_case::test_case(CheckpointReviewRoute::StaticChanged; "different explicit bearer credential")]
#[tokio::test]
async fn guardian_verifies_the_account_of_a_live_compaction(
    route: CheckpointReviewRoute,
) -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let bridge = core_test_support::responses::start_mock_server().await;
    let base_url = format!("{}/v1", bridge.uri());
    let static_auth = matches!(
        route,
        CheckpointReviewRoute::StaticUnchanged | CheckpointReviewRoute::StaticChanged
    );
    let home = tempfile::tempdir()?;
    let (parent, turn, _events) =
        crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
            codex_login::CodexAuth::from_api_key("checkpoint-producing-account"),
            Vec::new(),
            home.path(),
            |config| {
                config.model = Some("gpt-5.2".to_owned());
                config.model_provider.base_url = Some(base_url);
                config.model_provider.supports_websockets = false;
                if static_auth {
                    config.model_provider.requires_openai_auth = false;
                    config.model_provider.experimental_bearer_token =
                        Some("synthetic-static-checkpoint-owner".into());
                }
                if matches!(route, CheckpointReviewRoute::ManagedProject) {
                    config
                        .model_provider
                        .http_headers
                        .get_or_insert_with(Default::default)
                        .insert(
                            codex_client::OPENAI_PROJECT_HEADER.into(),
                            "project-a".into(),
                        );
                }
                config.features.disable(Feature::TokenBudget).unwrap();
                config
                    .features
                    .enable(Feature::GuardianReuseParentCompaction)
                    .unwrap();
            },
        )
        .await;
    let messages = serde_json::from_value(serde_json::json!({
        "type": "message",
        "role": "user",
        "content": [{"type":"input_text","text":"Never alter the approval policy."}]
    }))?;
    parent
        .record_conversation_items(&turn, turn.model_info(), &[messages])
        .await;
    let requests = core_test_support::responses::mount_sse_once(
        &bridge,
        core_test_support::responses::sse(vec![
            serde_json::json!({"type":"response.output_item.done", "item": {
                "type":"compaction", "id":"cmp-verified", "encrypted_content":"opaque parent evidence"
            }}),
            core_test_support::responses::ev_completed("resp-compacted"),
        ]),
    ).await;
    let step = parent
        .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
        .await?;
    crate::compact_remote_v2::run_remote_compact_task(
        Arc::clone(&parent),
        Arc::clone(&step),
        Arc::new(crate::context::world_state::WorldState::default()),
    )
    .await?;
    let request = requests.single_request();
    let expected_key = if static_auth {
        "Bearer synthetic-static-checkpoint-owner"
    } else {
        "Bearer checkpoint-producing-account"
    };
    assert_eq!(
        request.header("authorization").as_deref(),
        Some(expected_key)
    );
    let mut params = test_review_params().await;
    params.spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(turn.config.as_ref())?,
        /*live_network_config*/ None,
        &turn.model_info().slug,
        turn.reasoning_effort().cloned(),
        turn.reasoning_summary(),
        turn.personality(),
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )?;
    params.parent_context = GuardianReviewContext::from(Arc::clone(&turn));
    params.parent_history = parent.clone_history().await;
    if matches!(route, CheckpointReviewRoute::ManagedProject) {
        assert_eq!(
            request
                .header(codex_client::OPENAI_PROJECT_HEADER)
                .as_deref(),
            Some("project-a")
        );
        assert!(
            params
                .parent_history
                .compaction_checkpoint_account
                .is_none()
        );
        params.reviewer_owner = params.parent_context.model_provider_owner.clone();
        params.parent_session = parent;
        let error = setup::prepare_review(params)
            .await
            .err()
            .expect("a project-scoped checkpoint has no verified managed producer");
        assert_eq!(
            setup::reviewer_unavailability_reason(&error),
            Some("the account that produced the opaque parent checkpoint could not be verified")
        );
        return Ok(());
    }
    let proof = params
        .parent_history
        .compaction_checkpoint_account
        .as_ref()
        .expect("successful Responses compaction must install its transport producer");
    assert!(proof.credential.is_current(&proof.provider));
    if static_auth {
        let crate::context_manager::CompactionCredential::Static(_) = &proof.credential else {
            panic!("static compaction must retain the actual transport credential");
        };
        let mut review_step = step.as_ref().clone();
        if matches!(route, CheckpointReviewRoute::StaticChanged) {
            let mut provider = review_step.model_provider.info().clone();
            provider.experimental_bearer_token =
                Some("new-synthetic-static-checkpoint-owner".into());
            params.spawn_config.model_provider = provider.clone();
            review_step.model_provider =
                codex_model_provider::create_model_provider(provider, None);
        }
        review_step.static_guardian_credential =
            codex_model_provider::StaticGuardianCredential::capture(
                review_step.model_provider.as_ref(),
            );
        params.reviewer_static_credential = review_step.static_guardian_credential.clone();
        params.reviewer_owner = None;
        params.parent_context = GuardianReviewContext::from(&Arc::new(review_step));
    } else {
        let crate::context_manager::CompactionCredential::Managed(owner) = &proof.credential else {
            panic!("managed compaction must retain its actual AuthOwner");
        };
        params.reviewer_owner = Some(owner.clone());
    }
    params.parent_session = parent;
    let mut resumed_thread = None;
    match route {
        CheckpointReviewRoute::Unchanged
        | CheckpointReviewRoute::ManagedProject
        | CheckpointReviewRoute::StaticUnchanged
        | CheckpointReviewRoute::StaticChanged => {}
        CheckpointReviewRoute::ChangedAccount => {
            let manager = &params.parent_session.services.auth_manager;
            let producing_owner = manager.auth_owner();
            codex_login::login_with_api_key(
                home.path(),
                "replacement-checkpoint-account",
                codex_login::AuthCredentialsStoreMode::File,
                codex_login::AuthKeyringBackendKind::default(),
            )?;
            // `reload` compares API keys by auth mode only, so its return value
            // cannot show an account change. The captured owner does.
            manager.reload().await;
            assert!(!producing_owner.is_current());
            params.parent_context = GuardianReviewContext::from(Arc::clone(&turn));
            params.reviewer_owner = params.parent_context.model_provider_owner.clone();
            assert_eq!(params.reviewer_owner, Some(manager.auth_owner()));
        }
        CheckpointReviewRoute::ChangedProvider => {
            params.spawn_config.model_provider_id = "another-reviewer".to_owned();
        }
        CheckpointReviewRoute::Unattributed => {
            let history = params.parent_history.annotated_items().to_vec();
            params.parent_history.replace_annotated(history);
        }
        CheckpointReviewRoute::RecompactedUnattributed => {
            let parent = &params.parent_session;
            let history = serde_json::from_slice::<Vec<RolloutItem>>(&serde_json::to_vec(
                &parent.guardian_fork_history().await,
            )?)?;
            let mut config = turn.config.as_ref().clone();
            config.ephemeral = true;
            let manager = crate::ThreadManager::new(
                &config,
                crate::build_startup_models(
                    &config,
                    Arc::clone(&parent.services.auth_manager),
                    parent.installation_id.clone(),
                    crate::test_support::fixed_model_catalog(Arc::clone(
                        &parent.services.models_manager,
                    )),
                ),
                crate::CodexAppsToolsCache::default(),
                codex_protocol::protocol::SessionSource::Exec,
                parent.services.turn_environments.environment_manager(),
                codex_extension_api::empty_extension_registry(),
                Arc::new(codex_home::CodexHomeUserInstructionsProvider::new(
                    config.codex_home.clone(),
                )),
                /*analytics_events_client*/ None,
                crate::passthrough_image_store(),
                Arc::clone(&parent.services.thread_store),
                /*agent_graph_store*/ None,
                /*attestation_provider*/ None,
                /*external_time_provider*/ None,
            );
            let mut options = crate::StartThreadOptions::new(config);
            options.initial_history = InitialHistory::Resumed(ResumedHistory {
                history_revision: None,
                conversation_id: parent.thread_id,
                history: Arc::new(history),
                rollout_path: None,
            });
            let thread = manager.start_thread(options).await?.thread;
            let resumed = &thread.session;
            let replayed = resumed.clone_history().await;
            assert!(replayed.compaction_checkpoint_account.is_none());
            assert_eq!(
                replayed.annotated_items().iter().find_map(|envelope| {
                    if matches!(envelope.item, ResponseItem::Compaction { .. }) {
                        envelope.metadata.as_ref()?.model_provider_id.as_deref()
                    } else {
                        None
                    }
                }),
                Some(step.model_provider_id.as_str()),
                "replay must preserve the compaction provider attribution"
            );
            let resumed_turn = resumed.new_default_turn().await;
            let resumed_step = resumed
                .capture_step_context(Arc::clone(&resumed_turn), &CancellationToken::new())
                .await?;
            params.parent_context = GuardianReviewContext::from(resumed_turn);
            assert_eq!(
                params.parent_context.model_provider_owner, params.reviewer_owner,
                "replay and recompaction use the original account"
            );
            let requests = core_test_support::responses::mount_sse_once(
                &bridge,
                core_test_support::responses::sse(vec![
                    serde_json::json!({"type":"response.output_item.done", "item": {
                        "type":"compaction", "id":"cmp-replayed", "encrypted_content":"recompacted opaque evidence"
                    }}),
                    core_test_support::responses::ev_completed("resp-recompacted"),
                ]),
            )
            .await;
            crate::compact_remote_v2::run_remote_compact_task(
                Arc::clone(resumed),
                resumed_step,
                Arc::new(crate::context::world_state::WorldState::default()),
            )
            .await?;
            assert_eq!(requests.requests().len(), 1);
            assert_eq!(
                requests.single_request().inputs_of_type("compaction")[0]["encrypted_content"],
                "opaque parent evidence"
            );
            params.parent_history = resumed.clone_history().await;
            assert!(
                params
                    .parent_history
                    .compaction_checkpoint_account
                    .is_none(),
                "recompaction must not infer ownership of its opaque ancestor"
            );
            params.parent_session = Arc::clone(resumed);
            resumed_thread = Some((manager, thread));
        }
    }
    let prepared = setup::prepare_review(params).await;
    if let Some((_manager, thread)) = resumed_thread {
        thread.shutdown_and_wait().await?;
    }
    if matches!(
        route,
        CheckpointReviewRoute::Unchanged | CheckpointReviewRoute::StaticUnchanged
    ) {
        let prepared = prepared?;
        let (options, _) = prepared
            .setup()
            .thread_options(GuardianReviewSessionKind::TrunkNew, None)
            .await?;
        if matches!(route, CheckpointReviewRoute::Unchanged) {
            let binding = options
                .thread_extension_init
                .get::<crate::client::RequiredModelAuthOwner>()
                .expect("a reviewer that replays managed evidence must pin its transport");
            assert!(binding.replays_opaque_checkpoint);
        }
        assert!(
            options
                .initial_history
                .get_rollout_items()
                .iter()
                .any(|item| matches!(
                    item,
                    RolloutItem::ResponseItem(envelope) if matches!(
                        &envelope.item, ResponseItem::Compaction { encrypted_content, .. }
                            if encrypted_content == "opaque parent evidence"
                    )
                ))
        );
    } else {
        let error = prepared
            .err()
            .expect("unverified producer must not start a review");
        assert_eq!(
            setup::reviewer_unavailability_reason(&error),
            Some("the account that produced the opaque parent checkpoint could not be verified")
        );
    }
    Ok(())
}

#[tokio::test]
async fn committed_guardian_snapshot_keeps_its_checkpoint_account_in_forks_and_rollback()
-> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (parent, turn, _events) =
        crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
            codex_login::CodexAuth::from_api_key("checkpoint-owner"),
            Vec::new(),
            home.path(),
            |_| {},
        )
        .await;
    let mut params = test_review_params().await;
    params.spawn_config.model_provider_id = turn.model_provider_id().to_owned();
    params.spawn_config.model_provider = turn.model_provider().info().clone();
    params.reviewer_owner =
        codex_model_provider::request_auth_owner(turn.model_provider().as_ref());
    let owner = params
        .reviewer_owner
        .clone()
        .expect("managed reviewer owner");
    params.parent_context = GuardianReviewContext::from(Arc::clone(&turn));
    params.parent_history = parent.clone_history().await;
    params.parent_session = Arc::clone(&parent);
    let prepared = setup::prepare_review(params).await?;

    let checkpoint = serde_json::from_value(serde_json::json!({
        "type": "compaction", "id": "cmp-reviewer", "encrypted_content": "committed review evidence"
    }))?;
    parent
        .record_conversation_items(&turn, turn.model_info(), &[checkpoint])
        .await;
    let mut fork = parent.guardian_fork_history_with_account().await;
    let items = fork.items.clone();
    let RolloutItem::Compacted(compacted) = &mut fork.items[0] else {
        panic!("reviewer snapshot must contain replacement history");
    };
    let saved_items = compacted
        .replacement_history
        .as_mut()
        .expect("replacement history");
    let saved_item = saved_items.last().expect("opaque checkpoint").clone();
    let proof = crate::context_manager::CompactionCheckpointAccount {
        item: Arc::new(saved_item.item.clone()),
        provider_id: turn.model_provider_id().to_owned(),
        provider: turn.model_provider(),
        credential: crate::context_manager::CompactionCredential::Managed(owner.clone()),
        destination: codex_model_provider::CheckpointDestination::from_resolved(
            &turn.model_provider().api_provider().await?,
        ),
    };
    saved_items.push(saved_item);

    let (mut committed, _) = GuardianReviewState::for_session(
        GuardianReviewSessionKind::TrunkNew,
        /*snapshot*/ None,
        codex_guardian_reviewer::ReviewerSelection::ReuseIfAvailable,
        /*parent_compaction*/ None,
    );
    committed.commit_snapshot(
        items,
        fork.history_version,
        /*checkpoint_recovery*/ None,
    );
    let verified = GuardianReviewForkSnapshot {
        conversation: committed.conversation.snapshot().unwrap().clone(),
        checkpoint_account: Some(proof.clone()),
    };
    committed.commit_snapshot(
        fork.items,
        fork.history_version,
        /*checkpoint_recovery*/ None,
    );
    let multiple_checkpoints = GuardianReviewForkSnapshot {
        conversation: committed.conversation.snapshot().unwrap().clone(),
        checkpoint_account: Some(proof),
    };
    let other = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("different-checkpoint-owner"),
    ));
    let wrong_owner = crate::context_manager::CompactionCredential::Managed(other.auth_owner());
    let mut wrong_proof = verified.clone();
    wrong_proof.checkpoint_account.as_mut().unwrap().credential = wrong_owner;
    let mut missing_proof = verified.clone();
    missing_proof.checkpoint_account = None;

    for kind in [
        GuardianReviewSessionKind::EphemeralForked,
        GuardianReviewSessionKind::TrunkNew,
    ] {
        let (options, _) = prepared
            .setup()
            .thread_options(kind, Some(verified.clone()))
            .await?;
        let binding = options
            .thread_extension_init
            .get::<crate::client::RequiredModelAuthOwner>()
            .expect("verified snapshot must retain its account binding");
        assert_eq!(binding.owner, owner);
        assert!(binding.replays_opaque_checkpoint);

        for snapshot in [&wrong_proof, &missing_proof, &multiple_checkpoints] {
            let error = prepared
                .setup()
                .thread_options(kind, Some(snapshot.clone()))
                .await
                .err()
                .expect("an unverified snapshot must not load");
            assert_eq!(
                setup::reviewer_unavailability_reason(&error),
                Some(
                    "the account that produced the opaque parent checkpoint could not be verified"
                )
            );
        }
    }

    let attached = GuardianReviewHistoryFork {
        history: verified.conversation.history().initial_history.clone(),
        checkpoint_account: verified.checkpoint_account,
    };
    let setup = prepared.setup();
    let (options, _) = setup.attached_thread_options(
        GuardianReviewSessionKind::EphemeralForked,
        Some(attached.clone()),
    )?;
    let binding = options
        .thread_extension_init
        .get::<crate::client::RequiredModelAuthOwner>()
        .expect("an attached reviewer must pin its inherited checkpoint account");
    assert_eq!(binding.owner, owner);
    assert!(binding.replays_opaque_checkpoint);
    let error = setup
        .attached_thread_options(
            GuardianReviewSessionKind::EphemeralForked,
            Some(GuardianReviewHistoryFork {
                checkpoint_account: None,
                ..attached
            }),
        )
        .err()
        .expect("an attached reviewer must not load a checkpoint without proof");
    assert_eq!(
        setup::reviewer_unavailability_reason(&error),
        Some("the account that produced the opaque parent checkpoint could not be verified")
    );
    Ok(())
}

#[tokio::test]
async fn reviewer_preparation_rejects_an_owner_retired_after_route_selection() {
    let mut params = test_review_params().await;
    let reviewer_auth = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("separate-reviewer-account"),
    ));
    params.reviewer_owner = Some(reviewer_auth.auth_owner());
    reviewer_auth.logout().await.unwrap();
    let error = setup::prepare_review(params)
        .await
        .err()
        .expect("a reviewer must not recapture a changed account");
    assert_eq!(
        error.to_string(),
        "reviewer credential owner changed before preparation"
    );
}

#[tokio::test]
async fn reviewer_account_change_after_inference_discards_verdict_and_checkpoint() {
    let mut params = test_review_params().await;
    params
        .spawn_config
        .features
        .disable(Feature::TokenBudget)
        .unwrap();
    let prepared = setup::prepare_review(params).await.unwrap();
    let (mut reviewer, tx_event, rx_sub) = test_review_session().await;
    let reviewer_auth = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("separate-reviewer-account"),
    ));
    let captured_owner = reviewer_auth.auth_owner();
    reviewer.reuse_key = prepared.context(None);
    reviewer.reuse_key.reviewer_owner = Some(captured_owner.clone());
    let result = prepared.run(&reviewer, GuardianReviewSessionKind::TrunkNew);
    tokio::pin!(result);
    let submission = tokio::select! {
        _ = &mut result => panic!("review completed before submitting a request"),
        request = rx_sub.recv() => request.unwrap(),
    };
    let SubmissionOp::TurnInput { reply, .. } = submission.op else {
        panic!("expected a review turn");
    };
    let turn_id = submission.id;
    let state = reviewer.state.lock().await;
    reply
        .send(Ok(TurnInputSubmission::Started {
            root_turn_id: turn_id.clone(),
            turn_id: turn_id.clone(),
        }))
        .unwrap();
    tx_event.send(turn_complete_event(
        &turn_id,
        Some(r#"{"risk_level":"low","user_authorization":"high","outcome":"allow","rationale":"test approval"}"#),
        /*time_to_first_token_ms*/ None,
    )).await.unwrap();
    let store = &reviewer.session.services.thread_extension_data;
    tokio::select! {
        _ = &mut result => panic!("review completed before checkpoint capture was released"),
        status = tokio::time::timeout(Duration::from_secs(5), async {
            while store.get::<super::super::PendingReviewRouting>().is_some() {
                tokio::task::yield_now().await;
            }
        }) => status.unwrap(),
    }
    assert!(captured_owner.is_current());
    reviewer_auth.logout().await.unwrap();
    drop(state);
    let result = result.await;
    assert!(matches!(
        result.outcome,
        GuardianReviewSessionOutcome::Aborted
    ));
    assert_eq!(result.disposition, SessionDisposition::Discard);
    assert_eq!(
        reviewer
            .state
            .lock()
            .await
            .conversation
            .completed_review_count(),
        0
    );
}

#[tokio::test]
async fn run_review_preserves_evidence_during_parent_compaction() {
    const EVIDENCE: &str = "The inspected repository is public.";
    let (parent, turn, _events) =
        crate::session::tests::make_session_and_context_with_auth_and_config_and_rx(
            codex_login::CodexAuth::from_api_key("Test API Key"),
            Vec::new(),
            |config| {
                config.features.disable(Feature::TokenBudget).unwrap();
            },
        )
        .await;
    let mut params = test_review_params().await;
    params.spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(turn.config.as_ref())
            .expect("reviewer config"),
        /*live_network_config*/ None,
        &params.review_model.model,
        params.review_model.reasoning_effort.clone(),
        params.parent_context.reasoning_summary,
        params.parent_context.personality,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )
    .unwrap();
    params.parent_session = Arc::clone(&parent);
    let parent_uri = "wss://review-snapshot.chatgpt.com/backend-api/codex/responses"
        .parse()
        .unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::SET_COOKIE,
        http::HeaderValue::from_static("__oailb=original-parent; Path=/; Secure; Max-Age=3600"),
    );
    turn.extension_data.insert(super::super::ParentResponse {
        id: "original-response".to_owned(),
        routing_affinity: codex_http_client::ChatGptRoutingAffinity::from_response(
            &parent_uri,
            &headers,
        ),
    });
    params.parent_context = GuardianReviewContext::from(Arc::clone(&turn));
    params.reviewer_owner = params.parent_context.model_provider_owner.clone();
    let evidence: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "function_call_output", "call_id": "prior-inspection", "output": EVIDENCE
    }))
    .unwrap();
    parent
        .record_conversation_items(&turn, turn.model_info(), &[evidence])
        .await;
    params.parent_history = parent.clone_history().await;

    // An idle, prewarmed reviewer is a normal manager state.
    let (mut reviewer, tx_event, rx_sub) = test_review_session().await;
    reviewer.reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &params.spawn_config,
        parent.inherited_instructions().await,
        params.parent_history.history_version(),
        GuardianContextMode::ThreadOwned,
    )
    .with_environments(params.parent_context.environments())
    .with_node_repl_policy_eligibility(
        params
            .parent_context
            .turn()
            .model_info()
            .node_repl_auto_review_required,
    )
    .with_node_repl_policy(&params.node_repl_policy);
    reviewer.reuse_key.reviewer_owner = params.parent_context.model_provider_owner.clone();
    let reviewer_session = Arc::clone(&reviewer.session);
    let manager = prewarm_test_session(&params, reviewer).await;
    // Capture the review context, then compact the parent before the reviewer builds its prompt.
    let prepared = setup::prepare_review(params).await.unwrap();
    turn.extension_data.insert(super::super::ParentResponse {
        id: "later-response".to_owned(),
        routing_affinity: None,
    });
    let checkpoint: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "compaction", "id": "cmp_new", "encrypted_content": "new-checkpoint"
    }))
    .unwrap();
    let (window_number, window_ids) = parent.advance_auto_compact_window().await;
    parent
        .replace_compacted_history(
            vec![checkpoint.into()],
            turn.to_turn_context_item(),
            crate::context::world_state::WorldStateSnapshot::default(),
            /*rejected_audio_file_ids*/ Default::default(),
            crate::compact::CompactedHistoryMetadata {
                checkpoint_account: None,
                input_goal_ids: Default::default(),
                message: String::new(),
                window_number,
                window_ids,
                compaction_response_id: None,
                compaction_model_hash: Some("matching".to_owned()),
                reviewer_compaction_hash: Some("matching".to_owned()),
                model_provider_id: turn.model_provider_id(),
            },
        )
        .await;
    let ((outcome, _), submitted_text) = tokio::join!(manager.review(prepared), async {
        let submission = rx_sub.recv().await.unwrap();
        let pending = reviewer_session
            .services
            .thread_extension_data
            .get::<super::super::PendingReviewRouting>()
            .unwrap();
        let parent = pending.0.as_ref().unwrap();
        assert_eq!(parent.id, "original-response");
        assert_eq!(
            parent
                .routing_affinity
                .as_ref()
                .unwrap()
                .cookie_header(&parent_uri),
            Some(http::HeaderValue::from_static("__oailb=original-parent"))
        );
        let id = submission.id;
        let SubmissionOp::TurnInput { request, reply, .. } = submission.op else {
            panic!("expected reviewer prompt");
        };
        let codex_protocol::turn_input::TurnInput::UserInput { content, .. } = request.input else {
            panic!("expected user input");
        };
        let text = serde_json::to_string(&content).unwrap();
        reply
            .send(Ok(TurnInputSubmission::Started {
                root_turn_id: id.clone(),
                turn_id: id.clone(),
            }))
            .unwrap();
        tx_event
            .send(turn_complete_event(
                &id,
                Some("review finished"),
                /*time_to_first_token_ms*/ None,
            ))
            .await
            .unwrap();
        text
    });
    assert!(
        reviewer_session
            .services
            .thread_extension_data
            .get::<super::super::PendingReviewRouting>()
            .is_none()
    );
    assert!(!submitted_text.contains("__oailb"));
    assert!(matches!(
        outcome,
        GuardianReviewSessionOutcome::Completed(Ok(_))
    ));
    assert!(
        submitted_text.contains(EVIDENCE),
        "review must retain evidence from before the concurrent compaction: {submitted_text}"
    );
}

async fn test_review_session() -> (
    GuardianReviewSession,
    async_channel::Sender<Event>,
    async_channel::Receiver<Box<Submission>>,
) {
    let (session, _turn, _rx) = crate::session::tests::make_session_and_context_with_rx().await;
    let (tx_sub, rx_sub) = async_channel::bounded(4);
    let (tx_event, rx_event) = async_channel::unbounded();
    let (_agent_status_tx, agent_status) = tokio::sync::watch::channel(AgentStatus::PendingInit);
    let reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        session.get_config().await.as_ref(),
        session.inherited_instructions().await,
        session.clone_history().await.history_version(),
        GuardianContextMode::Legacy,
    );

    (
        GuardianReviewSession {
            session,
            io: SessionIo {
                tx_sub,
                rx_event,
                agent_status,
                session_loop_termination: crate::session::completed_session_loop_termination(),
            },
            cancel_token: CancellationToken::new(),
            reuse_key,
            state: Mutex::new(GuardianReviewState {
                conversation: ConversationState::default(),
                fresh_parent_checkpoint: false,
                transcript_history_version: 0,
                transcript_source: None,
                last_admitted_node_repl_response_sequence: 0,
                pending_node_repl_evidence_admission: None,
            }),
            committed_checkpoint_account: Default::default(),
        },
        tx_event,
        rx_sub,
    )
}

fn turn_complete_event(
    turn_id: &str,
    last_agent_message: Option<&str>,
    time_to_first_token_ms: Option<i64>,
) -> Event {
    Event {
        id: turn_id.to_string(),
        msg: EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id: turn_id.to_string(),
            client_turn_id: None,
            started_at: None,
            last_agent_message: last_agent_message.map(str::to_string),
            error: None,
            completed_at: None,
            duration_ms: None,
            time_to_first_token_ms,
        }),
    }
}

fn turn_aborted_event(turn_id: &str) -> Event {
    Event {
        id: turn_id.to_string(),
        msg: EventMsg::TurnAborted(TurnAbortedEvent {
            root_turn_id: None,
            turn_id: Some(turn_id.to_string()),
            client_turn_id: None,
            started_at: None,
            reason: TurnAbortReason::Interrupted,
            error: None,
            completed_at: None,
            duration_ms: None,
        }),
    }
}

async fn test_review_params() -> GuardianReviewSessionParams {
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let model = turn.model_info().slug.clone();
    let reasoning_effort = turn.reasoning_effort().cloned();
    let reasoning_summary = turn.reasoning_summary();
    let personality = turn.personality();
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(turn.config.as_ref())
            .expect("reviewer config"),
        /*live_network_config*/ None,
        model.as_str(),
        reasoning_effort.clone(),
        reasoning_summary,
        personality,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )
    .expect("guardian config");

    GuardianReviewSessionParams {
        reviewer_owner: codex_model_provider::request_auth_owner(turn.model_provider().as_ref()),
        reviewer_static_credential: None,
        routed_auth_manager: None,
        reviewer: None,
        authorization: None,
        parent_history: session.clone_history().await,
        parent_session: Arc::new(session),
        parent_context: GuardianReviewContext::from(Arc::new(turn)),
        spawn_config,
        node_repl_policy: GuardianNodeReplPolicy::from_messages(ResolvedModelMessages::bundled()),
        category: GuardianScope::Shell,
        request: GuardianApprovalRequest::ExecCommand {
            id: "shell-1".to_string(),
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
            command: vec!["git".to_string(), "status".to_string()],
            cwd: cwd.clone().into(),
            guardian_cwd: codex_utils_path_uri::LegacyAppPathString::from_abs_path(&cwd),
            sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: Some("Inspect repo state.".to_string()),
            tty: false,
        },
        reasons: ApprovalRequestReasons::default(),
        deny_threshold_basis_points: None,
        review_model: ReviewModel {
            model,
            reasoning_effort,
            default_review_model_id: "codex-auto-review".to_string(),
            catalog_contains_auto_review: true,
            model_overridden: false,
            model_override: None,
        },
        external_cancel: None,
        deadline: codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(30),
        ),
    }
}

#[tokio::test]
async fn spawned_guardian_reuse_key_matches_inherited_instructions() {
    struct SharedProvider;
    impl codex_extension_api::ThreadInstructionsProvider for SharedProvider {
        fn share_with_subagents(&self) -> bool {
            true
        }

        fn load_thread_instructions(&self) -> codex_extension_api::LoadInstructionsFuture<'_> {
            panic!("isolated reviewers must not load the parent's provider")
        }
    }

    let mut params = test_review_params().await;
    let latest = Some(Instructions {
        text: "latest thread instructions".to_string(),
        source: None,
    });
    let latest_global = Some(Instructions {
        text: "latest global instructions".to_string(),
        source: None,
    });
    let parent = Arc::get_mut(&mut params.parent_session).expect("unshared parent session");
    parent.services.agents_md_manager = Arc::new(AgentsMdManager::new(SessionInstructions {
        user: latest_global.clone(),
        thread: latest.clone(),
        thread_provider: Some(Arc::new(SharedProvider)),
        ..Default::default()
    }));
    // Reproduce an update between reuse-key capture and reviewer creation.
    let stale_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &params.spawn_config,
        SessionInstructions {
            thread: Some(Instructions {
                text: "previous thread instructions".to_string(),
                source: None,
            }),
            ..Default::default()
        },
        /*parent_history_version*/ 0,
        GuardianContextMode::ThreadOwned,
    );
    let expected_key = GuardianReviewSessionReuseKey {
        user_instructions: latest_global,
        thread_instructions: latest.clone(),
        ..stale_key.clone()
    };
    let manager = params
        .parent_session
        .guardian_review_session()
        .expect("Guardian pool installed");
    let prepared = setup::prepare_review(params).await.expect("prepare review");
    manager
        .prewarm(prepared.setup(), stale_key)
        .await
        .expect("spawn reviewer after instruction update");
    let review = manager.trunk().await.expect("prewarmed reviewer");

    assert_eq!(review.reuse_key, expected_key);
    let inherited = review.session.inherited_instructions().await;
    assert_eq!(inherited.thread, latest);
    assert!(inherited.thread_provider.is_none());
    manager.shutdown().await;
}

#[tokio::test]
async fn guardian_review_session_config_change_invalidates_cached_session() {
    let parent_config = crate::config::test_config().await;
    let cached_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )
    .expect("cached guardian config");
    let cached_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &cached_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    let mut changed_parent_config = parent_config;
    changed_parent_config.model_provider.base_url =
        Some("https://guardian.example.invalid/v1".to_string());
    let next_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&changed_parent_config)
            .expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )
    .expect("next guardian config");
    let next_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &next_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    assert_eq!(
        cached_reuse_key.cwd,
        PathUri::from_abs_path(&cached_spawn_config.cwd)
    );
    assert_ne!(cached_reuse_key, next_reuse_key);
    let primary = codex_login::test_support::auth_manager_from_optional_auth(None);
    let fallback = codex_login::test_support::auth_manager_from_optional_auth(None);
    assert_ne!(
        GuardianReviewSessionReuseKey {
            reviewer_owner: Some(primary.auth_owner()),
            ..cached_reuse_key.clone()
        },
        GuardianReviewSessionReuseKey {
            reviewer_owner: Some(fallback.auth_owner()),
            ..cached_reuse_key.clone()
        },
        "switching credential sources must invalidate cached reviewer history",
    );
    assert_eq!(
        cached_reuse_key,
        GuardianReviewSessionReuseKey::from_spawn_config(
            &cached_spawn_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 0,
            GuardianContextMode::Legacy,
        )
    );

    assert_ne!(
        cached_reuse_key,
        GuardianReviewSessionReuseKey::from_spawn_config(
            &cached_spawn_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 1,
            GuardianContextMode::Legacy,
        )
    );
    assert_ne!(
        cached_reuse_key.clone(),
        GuardianReviewSessionReuseKey {
            thread_instructions: Some(Instructions {
                text: "updated thread instructions".to_string(),
                source: None,
            }),
            ..cached_reuse_key.clone()
        },
        "changing thread instructions must invalidate reviewer history"
    );
    assert_ne!(
        cached_reuse_key
            .clone()
            .with_node_repl_policy_eligibility(/*required*/ false),
        cached_reuse_key
            .clone()
            .with_node_repl_policy_eligibility(/*required*/ true),
        "switching parent-model Node REPL eligibility must invalidate reviewer history"
    );
    let mut model = model_info_from_slug("active-model");
    model.model_messages = Some(
        serde_json::from_value(serde_json::json!({
            "auto_review": { "node_repl_policy": "Catalog REPL policy." }
        }))
        .expect("catalog model messages"),
    );
    assert_ne!(
        cached_reuse_key
            .clone()
            .with_node_repl_policy(&GuardianNodeReplPolicy::from_messages(
                ResolvedModelMessages::bundled()
            ),),
        cached_reuse_key.with_node_repl_policy(&GuardianNodeReplPolicy::from_messages(
            ResolvedModelMessages::from_model(&model)
        ),),
        "changing the effective Node REPL policy must invalidate reviewer history"
    );

    let mut compaction_disabled_config = cached_spawn_config;
    compaction_disabled_config
        .features
        .disable(Feature::GuardianReuseParentCompaction)
        .expect("Guardian parent-compaction reuse should be configurable");
    assert_eq!(
        GuardianReviewSessionReuseKey::from_spawn_config(
            &compaction_disabled_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 0,
            GuardianContextMode::Legacy,
        ),
        GuardianReviewSessionReuseKey::from_spawn_config(
            &compaction_disabled_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 1,
            GuardianContextMode::Legacy,
        )
    );
}

#[test_case::test_case(GuardianContextMode::ThreadOwned; "thread owned")]
#[test_case::test_case(GuardianContextMode::Legacy; "legacy checkpoint")]
#[tokio::test]
async fn encrypted_parent_compaction_requires_original_item_id(mode: GuardianContextMode) {
    let (session, _) = crate::session::tests::make_session_and_context().await;
    let features = session.get_config().await.features.clone();

    let policy = ReviewContextPolicy::for_context(mode, &features);
    let item = ResponseItem::Compaction {
        id: Some(codex_protocol::ResponseItemId::from_server(
            "cmp_guardian_parent_summary".to_string(),
        )),
        encrypted_content: "encrypted guardian parent summary".to_string(),
        internal_chat_message_metadata_passthrough: None,
    };

    let mut history = ContextManager::default();
    history.replace_annotated(vec![ResponseItemEnvelope {
        item: item.clone(),
        metadata: Some(CodexHarnessMetadata {
            compaction_model_hash: Some("compatible".to_owned()),
            ..Default::default()
        }),
    }]);
    assert_eq!(
        policy
            .parent_compaction(history.annotated_items())
            .expect("valid checkpoint"),
        Some(item.into())
    );
    // The latest unusable checkpoint must not fall back to the older valid one.
    let mut items = history.annotated_items().to_vec();
    items.push(
        ResponseItem::Compaction {
            id: None,
            encrypted_content: "encrypted guardian parent summary".to_string(),
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    );
    history.replace_annotated(items);
    let result = policy.parent_compaction(history.annotated_items());
    if mode == GuardianContextMode::ThreadOwned {
        assert!(result.is_err());
    } else {
        assert_eq!(result.expect("legacy omission"), None);
    }
}

#[tokio::test]
async fn guardian_review_session_compact_scope_change_invalidates_cached_session() {
    let parent_config = crate::config::test_config().await;
    let cached_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )
    .expect("cached guardian config");
    let cached_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &cached_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    let mut changed_parent_config = parent_config;
    changed_parent_config.model_auto_compact_token_limit_scope =
        AutoCompactTokenLimitScope::BodyAfterPrefix;
    let next_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&changed_parent_config)
            .expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )
    .expect("next guardian config");
    let next_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &next_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    assert_ne!(cached_reuse_key, next_reuse_key);
}

#[test_case::test_case(
    Some("Use the managed Guardian policy."),
    Some("Configured Guardian template:\n{{ tenant_policy_config }}"),
    "Use the catalog Guardian policy.",
    Some("Catalog Guardian template:\n{{ tenant_policy_config }}"),
    "Use the managed Guardian policy.",
    "Configured Guardian template:\n{{ tenant_policy_config }}";
    "configured_policy_and_template"
)]
#[test_case::test_case(
    Some("Use the managed Guardian policy."),
    None,
    "Use the catalog Guardian policy.",
    Some("Catalog Guardian template:\n{{ tenant_policy_config }}"),
    "Use the managed Guardian policy.",
    "Catalog Guardian template:\n{{ tenant_policy_config }}";
    "managed_policy_and_catalog_template"
)]
#[test_case::test_case(
    None,
    None,
    "",
    None,
    "",
    ResolvedModelMessages::bundled().auto_review().policy_template;
    "explicit_empty_catalog_policy"
)]
#[test_case::test_case(
    None,
    None,
    "Use the catalog Guardian policy.",
    Some(""),
    "Use the catalog Guardian policy.",
    "";
    "explicit_empty_catalog_template"
)]
#[tokio::test]
async fn guardian_review_session_config_resolves_policy_and_template(
    managed_policy: Option<&str>,
    configured_template: Option<&str>,
    catalog_policy: &str,
    catalog_template: Option<&str>,
    expected_policy: &str,
    expected_template: &str,
) {
    let mut parent_config = crate::config::test_config().await;
    parent_config.guardian_policy_config = managed_policy.map(str::to_owned);
    parent_config.guardian_policy_template = configured_template.map(str::to_owned);
    let mut model = model_info_from_slug("active-model");
    model.model_messages = Some(ModelMessages {
        auto_review: Some(AutoReviewMessages {
            deny_threshold_basis_points: None,
            policy: Some(catalog_policy.into()),
            policy_template: catalog_template.map(Into::into),
            node_repl_policy: None,
            rejection_instructions: None,
            timeout_instructions: None,
        }),
        ..Default::default()
    });

    let guardian_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::from_model(&model),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
    )
    .expect("guardian config");

    assert_eq!(
        guardian_config.base_instructions,
        Some(
            GuardianPolicyInstructions::new(
                TranscriptFormat::Line,
                expected_policy,
                "",
                expected_template,
                &guardian_output_contract_prompt(/*deny_threshold_basis_points*/ None),
            )
            .render()
            .expect_text()
        )
    );
}

#[tokio::test]
async fn run_review_on_reused_session_waits_for_submitted_turn() {
    let (review_session, tx_event, rx_sub) = test_review_session().await;
    {
        let mut state = review_session.state.lock().await;
        state
            .conversation
            .complete_review(GuardianTranscriptCursor {
                parent_history_version: 0,
                transcript_entry_count: 0,
            });
    }
    let params = test_review_params().await;

    tokio::time::pause();

    let review = tokio::spawn(async move {
        run_review_on_session(
            &review_session,
            &params,
            GuardianReviewSessionKind::TrunkReused,
            codex_guardian_reviewer::ReviewDeadline::At(
                tokio::time::Instant::now() + Duration::from_secs(1),
            ),
        )
        .await
    });
    let submission = rx_sub.recv().await.expect("guardian submission");
    let id = submission.id;
    let SubmissionOp::TurnInput { reply, .. } = submission.op else {
        panic!("expected turn-input submission");
    };
    reply
        .send(Ok(TurnInputSubmission::Started {
            root_turn_id: id.clone(),
            turn_id: id.clone(),
        }))
        .expect("reply to guardian submission");
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    tx_event
        .send(turn_complete_event(id.as_str(), Some("fresh"), Some(42)))
        .await
        .expect("queue submitted turn completion");

    let ReviewSessionResult {
        outcome,
        disposition,
        analytics: analytics_result,
    } = review.await.expect("review task should complete");
    let GuardianReviewSessionOutcome::Completed(Ok(last_agent_message)) = outcome else {
        panic!("expected submitted turn completion");
    };
    assert_eq!(
        last_agent_message.as_ref().map(GuardianReviewResponse::raw),
        Some("fresh")
    );
    assert_eq!(analytics_result.time_to_first_token_ms, Some(42));
    assert_eq!(disposition, SessionDisposition::Reusable);
}

#[tokio::test]
async fn run_review_removes_trunk_when_event_stream_is_broken() {
    let (mut review_session, tx_event, rx_sub) = test_review_session().await;
    let mut params = test_review_params().await;
    let parent = Arc::get_mut(&mut params.parent_session).expect("unshared parent session");
    parent.services.agents_md_manager = Arc::new(AgentsMdManager::new(SessionInstructions {
        user: Some(Instructions {
            text: "parent global instructions".to_string(),
            source: None,
        }),
        thread: Some(Instructions {
            text: "parent thread instructions".to_string(),
            source: None,
        }),
        ..Default::default()
    }));
    review_session.reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &params.spawn_config,
        params.parent_session.inherited_instructions().await,
        params
            .parent_session
            .clone_history()
            .await
            .history_version(),
        GuardianContextMode::Legacy,
    )
    .with_environments(params.parent_context.environments())
    .with_node_repl_policy(&params.node_repl_policy);
    let manager = Arc::new(prewarm_test_session(&params, review_session).await);
    let manager_for_review = Arc::clone(&manager);
    let review =
        tokio::spawn(async move { run_guardian_review_session(manager_for_review, params).await });
    let submission = rx_sub.recv().await.expect("guardian submission");
    let id = submission.id;
    let SubmissionOp::TurnInput { reply, .. } = submission.op else {
        panic!("expected turn-input submission");
    };
    reply
        .send(Ok(TurnInputSubmission::Started {
            root_turn_id: id.clone(),
            turn_id: id,
        }))
        .expect("reply to guardian submission");
    drop(tx_event);

    let (outcome, _) = review.await.expect("review task should complete");

    assert!(matches!(
        outcome,
        GuardianReviewSessionOutcome::Completed(Err(_))
    ));
    assert!(manager.trunk().await.is_none());
}

#[tokio::test]
async fn wait_for_guardian_review_ignores_prior_turn_errors() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(Event {
            id: "prior-turn".to_string(),
            msg: EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: "stale guardian error".to_string(),
                codex_error_info: None,
            }),
        })
        .await
        .expect("queue prior turn error");
    tx_event
        .send(turn_complete_event(
            "current-turn",
            /*last_agent_message*/ None,
            Some(42),
        ))
        .await
        .expect("queue current turn completion");

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    let GuardianReviewSessionOutcome::Completed(Ok(last_agent_message)) = outcome else {
        panic!("expected current turn completion");
    };
    assert!(last_agent_message.is_none());
    assert_eq!(analytics_result.time_to_first_token_ms, Some(42));
    assert_eq!(disposition, SessionDisposition::Reusable);
    assert!(turn_completed);
}

#[tokio::test]
async fn wait_for_guardian_review_preserves_structured_session_error() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(Event {
            id: "current-turn".to_string(),
            msg: EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: "temporary failure".to_string(),
                codex_error_info: Some(CodexErrorInfo::ServerOverloaded),
            }),
        })
        .await
        .expect("queue guardian error");
    tx_event
        .send(turn_complete_event(
            "current-turn",
            /*last_agent_message*/ None,
            Some(42),
        ))
        .await
        .expect("queue current turn completion");

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    let GuardianReviewSessionOutcome::SessionFailed {
        error, error_info, ..
    } = outcome
    else {
        panic!("expected structured session failure");
    };
    assert_eq!(error.to_string(), "temporary failure");
    assert_eq!(error_info, Some(CodexErrorInfo::ServerOverloaded));
    assert_eq!(disposition, SessionDisposition::Reusable);
    assert!(turn_completed);
}

#[test_case::test_case(CodexErrorInfo::ContextWindowExceeded, Some(ExhaustedReviewBudget::Detected), true; "local exhaustion asks the user")]
#[test_case::test_case(CodexErrorInfo::ContextWindowExceeded, None, false; "backend context limit denies")]
#[test_case::test_case(CodexErrorInfo::ContextWindowExceeded, Some(ExhaustedReviewBudget::Compacting), false; "compaction failure denies")]
#[test_case::test_case(CodexErrorInfo::ServerOverloaded, Some(ExhaustedReviewBudget::Detected), false; "unrelated server failure denies")]
fn optional_sync_verdict_falls_back_only_for_local_input_exhaustion(
    error_info: CodexErrorInfo,
    budget: Option<ExhaustedReviewBudget>,
    expect_user_approval: bool,
) {
    let turn = ReviewTurnResult {
        outcome: GuardianReviewSessionOutcome::SessionFailed {
            error: anyhow::anyhow!("review failed"),
            error_info: Some(error_info),
            retry_at: None,
        },
        disposition: SessionDisposition::Reusable,
        turn_completed: true,
    };
    let turn = finish_budgeted_verdict(turn, budget.as_ref());
    let completion = codex_guardian_reviewer::complete_review(
        turn.outcome.into(),
        &model_info_from_slug("active-model"),
        /*require_guardian*/ false,
        /*event*/ None,
        GuardianReviewAnalyticsResult::without_session(),
    );
    match completion.decision {
        None => assert!(expect_user_approval),
        Some(codex_protocol::protocol::ReviewDecision::Denied { .. }) => {
            assert!(!expect_user_approval)
        }
        other => panic!("unexpected review decision: {other:?}"),
    }
    assert_eq!(
        turn.disposition,
        if budget.is_some() {
            SessionDisposition::Discard
        } else {
            SessionDisposition::Reusable
        }
    );
}

#[tokio::test]
async fn wait_for_guardian_review_ignores_prior_turn_aborts() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(turn_aborted_event("prior-turn"))
        .await
        .expect("queue prior turn abort");
    tx_event
        .send(turn_complete_event("current-turn", Some("fresh"), Some(42)))
        .await
        .expect("queue current turn completion");

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    let GuardianReviewSessionOutcome::Completed(Ok(last_agent_message)) = outcome else {
        panic!("expected current turn completion");
    };
    assert_eq!(
        last_agent_message.as_ref().map(GuardianReviewResponse::raw),
        Some("fresh")
    );
    assert_eq!(analytics_result.time_to_first_token_ms, Some(42));
    assert_eq!(disposition, SessionDisposition::Reusable);
    assert!(turn_completed);
}

#[tokio::test]
async fn wait_for_guardian_review_timeout_drains_expected_turn_after_stale_terminal_event() {
    let (review_session, tx_event, rx_sub) = test_review_session().await;
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    let tx_interrupt_event = tx_event.clone();
    let interrupt_response = tokio::spawn(async move {
        let submission = rx_sub.recv().await.expect("interrupt submission");
        assert!(matches!(submission.op.as_protocol(), Some(Op::Interrupt)));
        tx_interrupt_event
            .send(turn_aborted_event("current-turn"))
            .await
            .expect("queue current turn abort");
    });

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_millis(10),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    interrupt_response
        .await
        .expect("interrupt response task should complete");
    assert!(matches!(outcome, GuardianReviewSessionOutcome::TimedOut));
    assert_eq!(disposition, SessionDisposition::Rollback);
    assert!(!turn_completed);
}

#[tokio::test]
async fn wait_for_guardian_review_cancel_drains_expected_turn_after_stale_terminal_event() {
    let (review_session, tx_event, rx_sub) = test_review_session().await;
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    let tx_interrupt_event = tx_event.clone();
    let interrupt_response = tokio::spawn(async move {
        let submission = rx_sub.recv().await.expect("interrupt submission");
        assert!(matches!(submission.op.as_protocol(), Some(Op::Interrupt)));
        tx_interrupt_event
            .send(turn_aborted_event("current-turn"))
            .await
            .expect("queue current turn abort");
    });
    let external_cancel = CancellationToken::new();
    external_cancel.cancel();

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        Some(&external_cancel),
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    interrupt_response
        .await
        .expect("interrupt response task should complete");
    assert!(matches!(outcome, GuardianReviewSessionOutcome::Aborted));
    assert_eq!(disposition, SessionDisposition::Rollback);
    assert!(!turn_completed);
}

#[tokio::test]
async fn interrupt_and_drain_turn_ignores_prior_turn_completion() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    tx_event
        .send(turn_aborted_event("current-turn"))
        .await
        .expect("queue current turn abort");

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(tokio::time::Instant::now()),
        Some(&cancellation),
        &mut GuardianReviewAnalyticsResult::without_session(),
        /*deny_threshold_basis_points*/ None,
    )
    .await;
    assert_eq!(result.disposition, SessionDisposition::Rollback);

    assert!(review_session.io.rx_event.try_recv().is_err());
}

// Reuse the existing in-memory reviewer fixture through the production prewarm path.
async fn prewarm_test_session(
    params: &GuardianReviewSessionParams,
    session: GuardianReviewSession,
) -> GuardianReviewSessionManager {
    let key = session.reuse_key.clone();
    let session = Arc::new(Mutex::new(Some(session)));
    let pool = GuardianReviewSessionManager::new(
        Arc::new(codex_guardian_reviewer::ReviewerTasks::default()),
        move |_, _, _, _, _| {
            let session = Arc::clone(&session);
            Box::pin(async move { Ok(session.lock().await.take().expect("one fixture spawn")) })
        },
    );
    params.parent_session.services.thread_extension_data.insert(
        codex_guardian_reviewer::ReviewerConfig::<Config>(
            crate::guardian::test_host::build_reviewer_config,
        ),
    );
    let context = setup::prepare_prewarm(
        Arc::clone(&params.parent_session),
        Arc::clone(params.parent_context.turn()),
        ReviewRetrieval::ConversationHistory,
    )
    .await
    .unwrap();
    pool.prewarm(Arc::new(context), key).await.unwrap();
    pool
}

#[tokio::test]
async fn parent_checkpoint_without_owner_never_starts_review() {
    let mut params = test_review_params().await;
    params.parent_history.replace(vec![
        serde_json::from_value(serde_json::json!({
            "type": "compaction", "id": "cmp-parent", "encrypted_content": "parent checkpoint"
        }))
        .unwrap(),
    ]);
    let pool = Arc::new(GuardianReviewSessionManager::new(
        Arc::new(codex_guardian_reviewer::ReviewerTasks::default()),
        move |_, _, _, _, _| panic!("unverified checkpoint must not spawn a reviewer"),
    ));
    let (outcome, _) = setup::run_guardian_review_session(Arc::clone(&pool), params).await;
    assert!(matches!(
        outcome,
        GuardianReviewSessionOutcome::ReviewerUnavailable { .. }
    ));
    assert!(pool.trunk().await.is_none());
}

#[tokio::test]
async fn compaction_and_review_submissions_share_execution_observer() {
    let (review_session, events, submissions) = test_review_session().await;
    let child_session = Arc::clone(&review_session.session);
    let mut params = test_review_params().await;
    let expected_country = codex_protocol::RequestCountry::UNKNOWN;
    params.parent_context.request_country = expected_country.clone();
    params
        .spawn_config
        .features
        .enable(Feature::TokenBudget)
        .unwrap();
    params.spawn_config.model_auto_compact_token_limit = Some(0);
    params.spawn_config.token_budget = None;
    let turn = Arc::get_mut(&mut params.parent_context.turn).expect("unshared turn fixture");
    turn.configured_token_budget = None;
    turn.use_model_token_budget_defaults = false;
    let execution = codex_direct_tool_timing::ReviewExecution::default();
    execution.observe();
    params.parent_context.review_execution = Some(execution.clone());
    let review = tokio::spawn(async move {
        run_review_on_session(
            &review_session,
            &params,
            GuardianReviewSessionKind::TrunkReused,
            codex_guardian_reviewer::ReviewDeadline::At(
                tokio::time::Instant::now() + Duration::from_secs(30),
            ),
        )
        .await
    });
    let start = std::time::Instant::now();
    for (index, (left, right)) in [(10, 30), (40, 70)].into_iter().enumerate() {
        let submission = tokio::time::timeout(Duration::from_secs(10), submissions.recv())
            .await
            .expect("child submission deadline")
            .expect("child submission");
        if index == 0 {
            assert!(matches!(submission.op.as_protocol(), Some(Op::Compact)));
            assert_eq!(
                child_session.thread_config_snapshot().await.request_country,
                expected_country
            );
        } else {
            let SubmissionOp::TurnInput { reply, .. } = submission.op else {
                panic!("expected review input after compaction");
            };
            reply
                .send(Ok(TurnInputSubmission::Started {
                    root_turn_id: submission.id.clone(),
                    turn_id: submission.id.clone(),
                }))
                .unwrap();
        }
        let pending = child_session
            .services
            .thread_extension_data
            .remove::<crate::turn_timing::review_execution::PendingReviewExecution>();
        let pending = pending.expect("instrumented child");
        assert_eq!(pending.0, execution);
        let child_start = start + Duration::from_millis(left);
        pending.0.started(child_start);
        pending
            .0
            .completed(child_start, start + Duration::from_millis(right));
        events
            .send(turn_complete_event(
                &submission.id,
                Some("complete"),
                /*time_to_first_token_ms*/ None,
            ))
            .await
            .unwrap();
    }
    let result = review.await.unwrap();
    assert!(matches!(
        result.outcome,
        GuardianReviewSessionOutcome::Completed(Ok(_))
    ));
    assert!(
        child_session
            .services
            .thread_extension_data
            .get::<crate::turn_timing::review_execution::PendingReviewExecution>()
            .is_none()
    );
    execution.seal();
    let end = start + Duration::from_millis(100);
    let totals = codex_utils_critical_path::CriticalPath::default()
        .auto_review(start, end, vec![execution])
        .durations(start, end);
    assert_eq!(totals.auto_review, Duration::from_millis(100));
    assert_eq!(totals.auto_review_overhead, Some(Duration::from_millis(50)));
}

#[tokio::test]
async fn guardian_review_reuse_key_tracks_reviewer_and_provider() {
    let mut reviewer_config = crate::config::test_config().await;
    reviewer_config.model = Some("reviewer-a".to_string());
    let key = |config: Config| {
        GuardianReviewSessionReuseKey::from_spawn_config(
            &config,
            SessionInstructions::default(),
            /*parent_history_version*/ 0,
            GuardianContextMode::Legacy,
        )
    };
    let baseline = key(reviewer_config.clone());

    let mut changed_reviewer = reviewer_config.clone();
    changed_reviewer.model = Some("reviewer-b".to_string());
    assert_ne!(baseline, key(changed_reviewer));

    let mut changed_provider = reviewer_config.clone();
    changed_provider.model_provider_id = "other-provider".to_string();
    assert_ne!(baseline, key(changed_provider));

    let mut changed_provider_config = reviewer_config;
    changed_provider_config.model_provider.approval_review_model = Some("reviewer-b".to_string());
    assert_ne!(baseline, key(changed_provider_config));
}

#[tokio::test]
async fn fixed_guardian_reviewer_does_not_reuse_history_across_issuing_accounts() {
    let reviewer = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("fixed-reviewer"),
    ));
    let issuer_a = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("issuer-a"),
    ));
    let issuer_b = codex_login::test_support::auth_manager_from_optional_auth(Some(
        codex_login::CodexAuth::from_api_key("issuer-b"),
    ));
    let params = test_review_params().await;
    let mut keys = Vec::new();
    for issuer in [&issuer_a, &issuer_a, &issuer_b] {
        let mut context = params.parent_context.clone();
        let info = context.model_provider().info().clone();
        context.model_provider =
            codex_model_provider::create_model_provider(info, Some(Arc::clone(issuer)));
        context.model_provider_owner = Some(issuer.auth_owner());
        let prepared = setup::PreparedGuardianContext::prepare(
            Arc::clone(&params.parent_session),
            context,
            params.spawn_config.clone(),
            &params.parent_history,
            &params.node_repl_policy,
            /*uses_root_evidence*/ false,
            /*reviewer*/ None,
            /*routed_auth_manager*/ None,
            Some(reviewer.auth_owner()),
            /*reviewer_static_credential*/ None,
        )
        .await
        .expect("prepare review");
        keys.push(prepared.reuse_key(/*previous*/ None));
    }
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[0], keys[2]);
}
