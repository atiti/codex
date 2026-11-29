//! Restricted updates to a running turn's immutable settings snapshots.

use super::environment::ensure_configs_stay_owner_provided;
use super::environment::validate_environment_configs;
use super::session::Session;
use super::session::SessionConfiguration;
use super::step_settings::ResolvedStepSettings;
use super::step_settings::StepSettingsConstraints;
use super::step_settings::StepSettingsUpdate;
use super::turn_context::TurnContext;
use crate::config::Config;
use crate::config::ConstraintResult;
use crate::environment_selection::validate_environment_ids_and_cwds;
use crate::exec_policy::AllowPrefixRules;
use crate::guardian::GuardianReviewerProfiles;
use codex_async_utils::OrCancelExt;
use codex_features::Feature;
use codex_login::AuthManager;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ToolCompatibility;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::GuardianV2ModelConfig;
use codex_protocol::openai_models::GuardianV2TranscriptModelConfig;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Temporary restrictions while approvals and Guardian still read the admitted
/// `TurnContext`. Ordinary live authorization is validated separately. Remove
/// these restrictions as their consumers migrate to captured step settings.
fn check_legacy_turn_safety(
    turn_context: &TurnContext,
    current: &ResolvedStepSettings,
    destination: &ResolvedStepSettings,
    live_config: &Config,
) -> Result<(), String> {
    let stack = &live_config.config_layer_stack;
    let requirements = stack.requirements();
    let required_review = requirements
        .auto_review_required_for_model(destination.selected_collaboration_mode().model());
    let admitted_required_review = turn_context
        .config
        .config_layer_stack
        .requirements()
        .auto_review_required_for_model(&turn_context.model_info().slug);
    let ignored_models = stack
        .requirements_toml()
        .auto_review
        .as_ref()
        .and_then(|review| review.ignore_rules.as_ref());
    let ignores_prefix_rules = |model: &ModelInfo| {
        model.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)
            || ignored_models.is_some_and(|models| models.contains(&model.slug))
    };

    // Approval policy and required-model classification still have consumers
    // using the originating turn. The reviewer is captured separately.
    if destination.constrained_approval_policy() != current.constrained_approval_policy()
        || destination.approval_policy() != turn_context.approval_policy()
    {
        return Err("the destination changes the admitted approval policy".to_string());
    }
    if required_review
        != requirements
            .auto_review_required_for_model(current.selected_collaboration_mode().model())
        || required_review != admitted_required_review
    {
        return Err("the destination changes model-required approval authority".to_string());
    }
    // Command approval continues to use TurnContext::allow_prefix_rules.
    if ignores_prefix_rules(&destination.model_info) != ignores_prefix_rules(&current.model_info)
        || ignores_prefix_rules(&destination.model_info)
            != (turn_context.allow_prefix_rules() == AllowPrefixRules::IgnoreForCyberModel)
    {
        return Err("the destination changes the admitted prefix-rule policy".to_string());
    }

    check_legacy_model_safety(
        turn_context.model_info(),
        &current.model_info,
        &destination.model_info,
        &turn_context.config,
        live_config,
    )
}

/// Model-owned portion of the temporary legacy-turn safety check. Ordinary
/// model metadata may differ so diagnostics can expose unmigrated consumers.
fn check_legacy_model_safety(
    admitted: &CatalogModel,
    current: &CatalogModel,
    destination: &CatalogModel,
    admitted_config: &Config,
    live_config: &Config,
) -> Result<(), String> {
    if admitted.origin == ModelOrigin::Synthetic || current.origin == ModelOrigin::Synthetic {
        return Err("the active model has only fallback metadata".to_string());
    }
    // External providers commonly use deployment names that do not appear in
    // Codex's bundled model catalog. Their fallback metadata is acceptable as
    // long as every model-owned authority checked below remains identical to
    // the admitted turn. The active model still requires trusted metadata.
    let retained_models = [admitted, current];
    // The Guardian reviewer extension still selects its circuit-breaker
    // policy from the admitted model's Cyber classification.
    let destination_is_cyber =
        destination.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER);
    if retained_models.iter().any(|model| {
        (model.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)) != destination_is_cyber
    }) {
        return Err("the destination changes the admitted Guardian rejection policy".to_string());
    }
    // TurnMetadataState pins both node REPL flags. Guardian prompt/evidence
    // construction also reads node_repl_auto_review_required from the turn.
    if retained_models.iter().any(|model| {
        model.computer_use_review_required() != destination.computer_use_review_required()
    }) {
        return Err(
            "the destination changes the admitted node REPL review requirement".to_string(),
        );
    }
    if retained_models
        .iter()
        .any(|model| model.guardian != destination.guardian)
    {
        return Err("the destination changes the admitted Guardian coverage".to_string());
    }
    if retained_models
        .iter()
        .any(|model| model.node_repl_disabled != destination.node_repl_disabled)
    {
        return Err(
            "the destination changes the admitted node REPL availability restriction".to_string(),
        );
    }
    // guardian::review::guardian_review_session_config and Guardian V2 still
    // select the reviewer from the retained parent metadata.
    if retained_models
        .iter()
        .any(|model| model.auto_review_model_override != destination.auto_review_model_override)
    {
        return Err("the destination changes the explicit Guardian reviewer model".to_string());
    }

    if (admitted_config.features.enabled(Feature::GuardianV2) || destination.guardian.is_some())
        && admitted_config.features.enabled(Feature::GuardianApproval)
    {
        // GuardianV2Extension::on_tool_start reads the parent ModelInfo from
        // thread_store. Its classifier settings are independent of the reviewer
        // override. Local overrides may mask differences, but resolving those
        // overrides remains the extension's responsibility.
        let classification_settings =
            |model: &ModelInfo| -> GuardianV2ModelConfig {
                let mut settings = model
                    .model_messages
                    .as_ref()
                    .and_then(|messages| messages.guardian_v2.clone())
                    .unwrap_or_default();
                // The legacy mode is accepted for compatibility but no longer selects behavior.
                settings.async_classifier_mode = None;
                // Missing and empty transcript records supply the same defaults.
                if settings.transcript.as_ref().is_some_and(|transcript| {
                    *transcript == GuardianV2TranscriptModelConfig::default()
                }) {
                    settings.transcript = None;
                }
                settings
            };
        let destination_settings = classification_settings(destination);
        if retained_models
            .iter()
            .any(|model| classification_settings(model) != destination_settings)
        {
            return Err(
                "the destination changes the admitted Guardian V2 classification settings"
                    .to_string(),
            );
        }
    }

    // guardian_review_session_config and Guardian V2 can fall back to parent
    // metadata if their preferred reviewer is unavailable, including after a
    // catalog refresh. V1 uses the admitted config; V2 can use the live config.
    // An unchanged explicit reviewer override prevents both fallback paths.
    if destination.auto_review_model_override.is_none() {
        let destination_model_messages = ResolvedModelMessages::from_model(destination);
        let destination_auto_review = destination_model_messages.auto_review();
        let retained_model_messages =
            retained_models.map(|model| ResolvedModelMessages::from_model(model));
        let retained_auto_review = retained_model_messages
            .each_ref()
            .map(ResolvedModelMessages::auto_review);
        if retained_auto_review.iter().any(|auto_review| {
            auto_review.node_repl_policy != destination_auto_review.node_repl_policy
        }) {
            return Err(
                "the destination changes the Guardian parent-fallback node REPL policy".to_string(),
            );
        }
        for config in [admitted_config, live_config] {
            let destination_policy = config.resolve_guardian_policy(destination_model_messages);
            if retained_model_messages.iter().any(|model_messages| {
                config.resolve_guardian_policy(*model_messages) != destination_policy
            }) {
                return Err(
                    "the destination changes the Guardian parent-fallback policy".to_string(),
                );
            }
        }
        let destination_template = destination_auto_review.policy_template.trim_end();
        if retained_auto_review
            .iter()
            .any(|auto_review| auto_review.policy_template.trim_end() != destination_template)
        {
            return Err(
                "the destination changes the Guardian parent-fallback policy template".to_string(),
            );
        }
    }
    Ok(())
}

async fn resolve_route_credentials<T>(
    resolve: impl Future<Output = Result<T, String>> + Send + 'static,
    recovery_cancellation: Option<&CancellationToken>,
) -> Result<T, TurnSettingsUpdateOutcome>
where
    T: Send + 'static,
{
    let result = if let Some(cancellation) = recovery_cancellation {
        if cancellation.is_cancelled() {
            return Err(TurnSettingsUpdateOutcome::TargetUnavailable);
        }
        // Let an in-flight token refresh finish saving when recovery stops waiting.
        // This task only resolves credentials. Settings publication stays with the caller.
        tokio::spawn(AuthStorageOriginator::current().scope(resolve))
            .or_cancel(cancellation)
            .await
            .map_err(|_| TurnSettingsUpdateOutcome::TargetUnavailable)?
            .map_err(|_| TurnSettingsUpdateOutcome::Rejected {
                reason: "quota recovery credential resolution task failed".into(),
            })?
    } else {
        resolve.await
    };
    result.map_err(|reason| TurnSettingsUpdateOutcome::Rejected { reason })
}

impl Session {
    /// Publishes settings to the named, originally captured live task, regardless
    /// of task kind. Publication does not propagate to child sessions or require
    /// the task to sample; consumers using initial settings remain unchanged.
    ///
    /// Callers must serialize updates through completion, including model
    /// resolution, so each sparse patch sees the preceding publication.
    pub(crate) async fn apply_turn_settings(
        &self,
        turn_id: &str,
        update: TurnSettingsUpdate,
    ) -> TurnSettingsUpdateOutcome {
        self.apply_routed_turn_settings(
            turn_id, update, /*model_provider*/ None, /*chatgpt_profile_home*/ None,
        )
        .await
    }

    pub(crate) async fn apply_review_turn_settings(
        &self,
        turn_id: &str,
        revision: u64,
        update: TurnSettingsUpdate,
        provider: String,
    ) -> TurnSettingsUpdateOutcome {
        self.apply_guarded_routed_turn_settings(
            turn_id,
            update,
            Some(provider),
            /*chatgpt_profile_home*/ None,
            Some(revision),
            /*recovery_target*/ None,
        )
        .await
    }

    pub(crate) async fn apply_routed_turn_settings(
        &self,
        turn_id: &str,
        update: TurnSettingsUpdate,
        model_provider: Option<String>,
        chatgpt_profile_home: Option<String>,
    ) -> TurnSettingsUpdateOutcome {
        self.apply_guarded_routed_turn_settings(
            turn_id,
            update,
            model_provider,
            chatgpt_profile_home,
            /*review_revision*/ None,
            /*recovery_target*/ None,
        )
        .await
    }

    pub(crate) async fn apply_quota_recovery_settings(
        &self,
        turn_id: &str,
        update: TurnSettingsUpdate,
        model_provider: Option<String>,
        chatgpt_profile_home: Option<String>,
        target: crate::hook_runtime::quota_recovery::RecoveryAdmission,
    ) -> TurnSettingsUpdateOutcome {
        self.apply_guarded_routed_turn_settings(
            turn_id,
            update,
            model_provider,
            chatgpt_profile_home,
            /*review_revision*/ None,
            Some(target),
        )
        .await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the final managed-policy check and active settings publication must remain atomic"
    )]
    async fn apply_guarded_routed_turn_settings(
        &self,
        turn_id: &str,
        update: TurnSettingsUpdate,
        model_provider: Option<String>,
        chatgpt_profile_home: Option<String>,
        review_revision: Option<u64>,
        recovery_target: Option<crate::hook_runtime::quota_recovery::RecoveryAdmission>,
    ) -> TurnSettingsUpdateOutcome {
        let updates_model_settings = update.model.is_some()
            || model_provider.is_some()
            || chatgpt_profile_home.is_some()
            || update.effort.is_some()
            || update.summary.is_some()
            || update.service_tier.is_some();
        let requires_model_switching = updates_model_settings
            || (update.approvals_reviewer.is_none()
                && update.environments.is_none()
                && update.request_country.is_none());
        if requires_model_switching && !self.features.enabled(Feature::StepModelSwitching) {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "turn settings updates require the step_model_switching feature"
                    .to_string(),
            };
        }

        // Capture the running task named by this update and its settings, then release the lock.
        // A task that starts during preparation is never a new target.
        let target = {
            let active = self.active_turn.lock().await;
            active.as_ref().and_then(|active| {
                active.task.as_ref().and_then(|task| {
                    (task.turn_context.sub_id == turn_id && !task.cancellation_token.is_cancelled())
                        .then(|| {
                            (
                                Arc::clone(&task.turn_context),
                                Arc::clone(&task.done),
                                task.turn_context.next_step_settings.load_full(),
                            )
                        })
                })
            })
        };
        let Some((turn_context, task_done, current)) = target else {
            return TurnSettingsUpdateOutcome::TargetUnavailable;
        };
        if update
            .model
            .as_ref()
            .is_some_and(|model| *model != current.model_info.slug)
            && turn_context
                .extension_data
                .get::<crate::agent::helper_daybreak::SavedIntent>()
                .is_some()
        {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "Change the model on the next turn when using a saved Daybreak choice"
                    .to_string(),
            };
        }
        let TurnSettingsUpdate {
            request_country,
            approvals_reviewer,
            environments: environment_requests,
            model,
            effort,
            summary,
            service_tier,
        } = update;
        let environments = environment_requests.map(|requests| {
            requests
                .into_iter()
                .map(|request| {
                    TurnEnvironmentSelection::new(request, &self.services.selected_capability_roots)
                })
                .collect::<Vec<_>>()
        });
        let updates_step_settings =
            updates_model_settings || approvals_reviewer.is_some() || request_country.is_some();
        let recovery_cancellation = recovery_target.as_ref().map(|target| &target.cancellation);
        let requested_provider_id = model_provider.or_else(|| {
            chatgpt_profile_home
                .as_ref()
                .map(|_| turn_context.model_provider_id())
        });
        let requested_provider = if let Some(provider_id) = requested_provider_id {
            if let Some(required) = turn_context
                .config
                .config_layer_stack
                .required_model_provider()
                && required != provider_id
            {
                return TurnSettingsUpdateOutcome::Rejected {
                    reason: format!(
                        "model provider `{provider_id}` is disallowed; managed configuration requires `{required}`"
                    ),
                };
            }
            let Some(provider_info) = turn_context.config.model_providers.get(&provider_id) else {
                return TurnSettingsUpdateOutcome::Rejected {
                    reason: format!("model provider `{provider_id}` is not configured"),
                };
            };
            let auth_manager = if let Some(profile_home) = chatgpt_profile_home {
                if !provider_info.is_openai() || !provider_info.requires_openai_auth {
                    return TurnSettingsUpdateOutcome::Rejected {
                        reason: "ChatGPT profile routing requires the OpenAI provider".to_string(),
                    };
                }
                let profile_home = PathBuf::from(profile_home);
                if !profile_home.is_absolute() {
                    return TurnSettingsUpdateOutcome::Rejected {
                        reason: "ChatGPT profile home must be an absolute path".to_string(),
                    };
                }
                let config = Arc::clone(&turn_context.config);
                let profile_credentials = async move {
                    let auth_manager = AuthManager::shared_from_config_for_codex_home(
                        config.as_ref(),
                        profile_home,
                        /*enable_codex_api_key_env*/ false,
                    )
                    .await
                    .map_err(|error| format!("could not load ChatGPT profile: {error}"))?;
                    if auth_manager
                        .auth()
                        .await
                        .is_none_or(|auth| !auth.is_chatgpt_auth())
                    {
                        return Err(
                            "ChatGPT profile is not signed in or is disallowed by policy"
                                .to_string(),
                        );
                    }
                    Ok(auth_manager)
                };
                let auth_manager =
                    match resolve_route_credentials(profile_credentials, recovery_cancellation)
                        .await
                    {
                        Ok(auth_manager) => auth_manager,
                        Err(outcome) => return outcome,
                    };
                Some(auth_manager)
            } else {
                turn_context.auth_manager.clone()
            };
            Some((
                provider_id,
                provider_info.tool_compatibility,
                create_model_provider(provider_info.clone(), auth_manager),
            ))
        } else {
            None
        };
        let update = StepSettingsUpdate {
            request_country,
            approvals_reviewer,
            model,
            effort,
            reasoning_summary: summary,
            service_tier,
            ..Default::default()
        };
        // Build the proposed model and reviewer settings.
        // Apply only the fields the caller supplied to the settings captured above. The task can
        // progress, finish, or be cancelled while this awaits; we don't hold the update locks here.
        let prepared = if updates_step_settings {
            let current_environments = self.services.turn_environments.selections();
            let proposed = environments.as_deref().unwrap_or(&current_environments);
            self.prepare_step_settings_activation(
                &turn_context,
                &current,
                &update,
                requested_provider.as_ref().map(|(id, _, _)| id.as_str()),
                proposed,
            )
            .await
            .map(Some)
        } else {
            Ok(None)
        };

        // Validate the environment configuration supplied in the update.
        let environment_config_validation = environments
            .as_deref()
            .map(|environments| validate_environment_configs(environments, &self.features));

        // Resolve the candidate account before the publication locks. Bind the
        // selected credential to its owner so a concurrent account change cannot
        // turn an exhausted route into a different one between validation and use.
        let candidate_identity = if let Some(cancellation) = recovery_cancellation {
            let (provider_id, provider) = requested_provider
                .as_ref()
                .map(|(id, _, provider)| (id.clone(), provider.clone()))
                .unwrap_or_else(|| {
                    (
                        turn_context.model_provider_id(),
                        turn_context.model_provider(),
                    )
                });
            let resolve = async move {
                crate::hook_runtime::quota_recovery::request_identity(&provider).await
            };
            let (account, owner) =
                match resolve_route_credentials(resolve, Some(cancellation)).await {
                    Ok(identity) => identity,
                    Err(outcome) => return outcome,
                };
            Some((provider_id, account, owner))
        } else {
            None
        };

        // Confirm the task we originally targeted is still running.
        let active = self.active_turn.lock().await;
        let Some(task) = active.as_ref().and_then(|active| active.task.as_ref()) else {
            return TurnSettingsUpdateOutcome::TargetUnavailable;
        };
        // A later task may reuse the same context and turn ID. `done` is a completion signal
        // created for each task, so matching only the ID/context is insufficient. A mismatch
        // abandons the update without retrying or applying it to the replacement.
        if !Arc::ptr_eq(&task.done, &task_done)
            || !Arc::ptr_eq(&task.turn_context, &turn_context)
            || task.cancellation_token.is_cancelled()
        {
            return TurnSettingsUpdateOutcome::TargetUnavailable;
        }
        if review_revision.is_some()
            && (task
                .turn_context
                .extension_data
                .get::<crate::progress_review_routing::ManualReviewRouteLock>()
                .is_some()
                || task.turn_context.capture_current_model_info().slug != current.model_info.slug)
        {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "review superseded by a route change".into(),
            };
        }
        if recovery_target.as_ref().is_some_and(|admission| {
            admission.cancellation.is_cancelled()
                || !admission.target.still_current(&task.turn_context)
        }) {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "quota recovery superseded by a route or account change".into(),
            };
        }
        let mut updated_settings = match prepared {
            Ok(settings) => settings,
            Err(reason) => return TurnSettingsUpdateOutcome::Rejected { reason },
        };
        if let (Some(destination), Some((_, compatibility, _))) =
            (updated_settings.as_mut(), requested_provider.as_ref())
        {
            let compatible = model_info_for_provider_compatibility(
                &current.model_info,
                &destination.model_info,
                *compatibility,
            );
            Arc::make_mut(&mut destination.model_info).model = Arc::new(compatible);
        }
        if let Some(destination) = updated_settings.as_mut() {
            let provider = requested_provider
                .as_ref()
                .map(|(_, _, provider)| provider.clone())
                .unwrap_or_else(|| turn_context.model_provider());
            apply_provider_context_window(
                Arc::make_mut(&mut Arc::make_mut(&mut destination.model_info).model),
                provider.info(),
            );
        }
        let candidate_settings = updated_settings.as_ref().unwrap_or(current.as_ref());

        // Recheck the latest rules before applying the update.
        // Managed requirements can change during model lookup. Keep the live authorization and
        // safety checks together with applying the update under state and active_turn; no model
        // lookup or other preparation runs under these locks.
        let state = self.state.lock().await;
        if let (Some(admission), Some((provider_id, account_id, owner))) =
            (recovery_target.as_ref(), candidate_identity.as_ref())
        {
            if admission.cancellation.is_cancelled()
                || task.cancellation_token.is_cancelled()
                || !admission.target.still_current(&task.turn_context)
                || owner.as_ref().is_some_and(|owner| !owner.is_current())
            {
                return TurnSettingsUpdateOutcome::Rejected {
                    reason: "quota recovery superseded by a route, account or cancellation".into(),
                };
            }
            if admission
                .expected_account_id
                .as_ref()
                .is_some_and(|expected| Some(expected) != account_id.as_ref() || owner.is_none())
            {
                return TurnSettingsUpdateOutcome::Rejected {
                    reason: "quota recovery destination account changed after its capacity check"
                        .into(),
                };
            }
            if admission.exhausted.iter().any(|route| {
                route.matches_route(
                    provider_id,
                    &candidate_settings.model_info.slug,
                    account_id.as_deref(),
                )
            }) {
                return TurnSettingsUpdateOutcome::Rejected {
                    reason: "quota recovery destination already exhausted".into(),
                };
            }
        }
        if review_revision.is_some_and(|revision| {
            state
                .history
                .conversation_history_snapshot()
                .user_message_revision()
                != revision
        }) {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "review superseded by new user input".into(),
            };
        }
        // Environment configuration can arrive before its executor connects. If this update
        // omits environments, use what the running turn's manager knows now.
        let current_environments = self.services.turn_environments.selections();
        let proposed = environments.as_deref().unwrap_or(&current_environments);
        let validation = (|| {
            if let Some(configs) = environment_config_validation {
                validate_environment_ids_and_cwds(
                    &self.services.turn_environments.environment_manager(),
                    proposed
                        .iter()
                        .map(|selection| (selection.environment_id.as_str(), &selection.cwd)),
                )
                .map_err(|error| error.to_string())?;
                ensure_configs_stay_owner_provided(&current_environments, proposed)
                    .map_err(|error| error.to_string())?;
                configs.map_err(|error| error.to_string())?;
            }
            self.validate_active_step_settings(
                &turn_context,
                candidate_settings,
                &state.session_configuration,
                proposed,
            )
            .map_err(|error| error.to_string())?;
            // Neither a reviewer nor an environment change changes model-owned authority.
            if requires_model_switching {
                check_legacy_turn_safety(
                    &turn_context,
                    &current,
                    candidate_settings,
                    &state.session_configuration.original_config_do_not_use,
                )?;
            }
            Ok::<_, String>(())
        })();
        if let Err(reason) = validation {
            return TurnSettingsUpdateOutcome::Rejected { reason };
        }

        if let (Some(admission), Some((provider_id, _, owner))) =
            (recovery_target.as_ref(), candidate_identity.as_ref())
        {
            if admission.cancellation.is_cancelled()
                || task.cancellation_token.is_cancelled()
                || !admission.target.still_current(&task.turn_context)
                || owner.as_ref().is_some_and(|owner| !owner.is_current())
            {
                return TurnSettingsUpdateOutcome::Rejected {
                    reason: "quota recovery superseded before publication".into(),
                };
            }
            if candidate_settings
                .model_info
                .usable_context_window()
                .is_none_or(|limit| state.get_total_token_usage() >= limit)
            {
                let _ =
                    admission
                        .context_rejection
                        .set(codex_hooks::QuotaRecoveryContextRejection {
                            model_provider: provider_id.clone(),
                            model: candidate_settings.model_info.slug.clone(),
                        });
                return TurnSettingsUpdateOutcome::Rejected {
                    reason:
                        "quota recovery destination context capacity is unknown or insufficient"
                            .into(),
                };
            }
        }

        // Save changed settings first. The manager then installs any new environment list before
        // waking waiting work. The next step cannot read either until we release this lock.
        if let Some(settings) = updated_settings {
            task.turn_context
                .next_step_settings
                .store(Arc::new(settings));
        }
        if environments.is_some() {
            self.services.turn_environments.update_selections(proposed);
        }
        if let Some((provider_id, _, provider)) = requested_provider {
            task.turn_context.set_model_provider(provider_id, provider);
        }
        if let Some(admission) = recovery_target {
            // Reviewer profiles belong to the accepted route. An admitted
            // destination without profiles uses its ordinary reviewer identity.
            if let Some(profiles) = admission.reviewer_profiles {
                task.turn_context.extension_data.insert(profiles);
            } else {
                task.turn_context
                    .extension_data
                    .remove::<GuardianReviewerProfiles>();
            }
            let receipt = crate::hook_runtime::quota_recovery::RecoveryCommit {
                settings: task.turn_context.next_step_settings.load_full(),
                provider: task.turn_context.model_provider(),
                auth_owner: candidate_identity.and_then(|(_, _, owner)| owner),
            };
            // Each admission is private to one recovery attempt; publication
            // and its receipt occur together under the same task/state locks.
            let _ = admission.commit.set(receipt);
        }
        TurnSettingsUpdateOutcome::Applied
    }

    async fn prepare_step_settings_activation(
        &self,
        turn_context: &TurnContext,
        current: &ResolvedStepSettings,
        update: &StepSettingsUpdate,
        model_provider: Option<&str>,
        environments: &[TurnEnvironmentSelection],
    ) -> Result<ResolvedStepSettings, String> {
        let (requirements, overrides, trusted_guardian_reviewer) = {
            let state = self.state.lock().await;
            let configuration = &state.session_configuration;
            let stack = &configuration.original_config_do_not_use.config_layer_stack;
            (
                stack.requirements().clone(),
                configuration.model_info_overrides.clone(),
                configuration.trusted_guardian_reviewer,
            )
        };
        let constraints = StepSettingsConstraints {
            requirements: &requirements,
            guardian_approval_enabled: self.features.enabled(Feature::GuardianApproval),
            trusted_guardian_reviewer,
            has_full_disk_write_access: any_environment_has_full_disk_write(
                turn_context,
                environments,
            ),
        };
        let mut current = current.clone();
        if model_provider.is_some_and(|provider| provider != turn_context.model_provider_id())
            && update
                .model
                .as_deref()
                .is_none_or(|model| model == current.selected_collaboration_mode().model())
        {
            // A provider override may have replaced the pinned catalog limits. Reload
            // the catalog and explicit startup overrides before applying the destination
            // provider, even when the model slug is unchanged. Do this outside the
            // publication locks; the admitted authority is preserved by the caller.
            current.model_info = Arc::new(
                current
                    .selected()
                    .resolve_model_info(self.services.models_manager.as_ref(), &overrides)
                    .await,
            );
        }
        let settings = current
            .apply_update(
                update,
                &constraints,
                self.services.models_manager.as_ref(),
                &overrides,
                &self.features,
            )
            .await
            .map_err(|error| error.to_string())?;
        // Changes to the selected model or reviewer must also satisfy the
        // policy that continues to apply to this turn's MCP actions.
        if update.approvals_reviewer.is_some() || update.model.is_some() {
            let requirements = turn_context.config.config_layer_stack.requirements();
            requirements
                .approvals_reviewer
                .can_set(&settings.approvals_reviewer())
                .and_then(|()| {
                    settings.selected().validate(&StepSettingsConstraints {
                        requirements,
                        ..constraints
                    })
                })
                .map_err(|error| error.to_string())?;
        }
        Ok(settings)
    }

    /// Rechecks ordinary managed authorization after asynchronous resolution.
    /// Unlike the temporary legacy-turn check, these requirements also apply
    /// once all execution consumers read their captured `StepContext`.
    fn validate_active_step_settings(
        &self,
        turn_context: &TurnContext,
        settings: &ResolvedStepSettings,
        configuration: &SessionConfiguration,
        environments: &[TurnEnvironmentSelection],
    ) -> ConstraintResult<()> {
        let requirements = configuration
            .original_config_do_not_use
            .config_layer_stack
            .requirements();
        settings.revalidate(&StepSettingsConstraints {
            requirements,
            guardian_approval_enabled: self.features.enabled(Feature::GuardianApproval),
            trusted_guardian_reviewer: configuration.trusted_guardian_reviewer,
            has_full_disk_write_access: any_environment_has_full_disk_write(
                turn_context,
                environments,
            ),
        })
    }
}

fn any_environment_has_full_disk_write(
    turn: &TurnContext,
    environments: &[TurnEnvironmentSelection],
) -> bool {
    let fallback = turn.config.permissions.permission_profile();
    let mut known = environments.iter().filter_map(|environment| {
        let (profile, roots) = match &environment.config {
            EnvironmentConfigState::FromThread => (fallback, &environment.workspace_roots),
            EnvironmentConfigState::Ready(config) => (
                config.permission_profile.permission_profile(),
                &config.workspace_roots,
            ),
            EnvironmentConfigState::Pending | EnvironmentConfigState::Failed(_) => return None,
        };
        Some(
            profile
                .clone()
                .materialize_project_roots_with_path_uris(roots)
                .file_system_sandbox_policy()
                .has_full_disk_write_access_for_convention(environment.cwd.infer_path_convention()),
        )
    });
    match known.next() {
        Some(first) => first || known.any(|full_write| full_write),
        None => fallback
            .file_system_sandbox_policy()
            .has_full_disk_write_access(),
    }
}

pub(crate) fn apply_provider_context_window(
    model_info: &mut ModelInfo,
    provider: &codex_model_provider_info::ModelProviderInfo,
) {
    if let Some(window) = provider
        .capabilities
        .as_ref()
        .and_then(|capabilities| capabilities.context_windows.get(&model_info.slug).copied())
        .filter(|window| *window > 0)
    {
        model_info.context_window = Some(window);
        model_info.max_context_window = Some(window);
        model_info.auto_compact_token_limit = None;
    }
}

pub(crate) fn model_info_for_provider_compatibility(
    admitted: &ModelInfo,
    destination: &ModelInfo,
    compatibility: Option<ToolCompatibility>,
) -> ModelInfo {
    // Limits, compaction policy, modalities and model guidance belong to the
    // destination. Retain only the authority captured by the admitted turn:
    // switching providers must not silently alter local approval requirements.
    let mut model_info = destination.clone();
    model_info.guardian.clone_from(&admitted.guardian);
    model_info
        .model_specialty
        .clone_from(&admitted.model_specialty);
    model_info.node_repl_auto_review_required = admitted.node_repl_auto_review_required;
    model_info.node_repl_disabled = admitted.node_repl_disabled;
    model_info
        .auto_review_model_override
        .clone_from(&admitted.auto_review_model_override);
    if model_info.model_messages.is_some() || admitted.model_messages.is_some() {
        let messages = model_info.model_messages.get_or_insert_default();
        messages.auto_review = admitted
            .model_messages
            .as_ref()
            .and_then(|m| m.auto_review.clone());
        messages.guardian_v2 = admitted
            .model_messages
            .as_ref()
            .and_then(|m| m.guardian_v2.clone());
    }
    match compatibility {
        Some(ToolCompatibility::FunctionsAndApplyPatch)
        | Some(ToolCompatibility::FunctionsAndApplyPatchPreserveReasoning) => {
            model_info.tool_mode = Some(ToolMode::Direct);
            model_info.apply_patch_tool_type = Some(ApplyPatchToolType::Freeform);
            model_info.supports_search_tool = false;
            model_info.use_responses_lite = false;
            model_info.experimental_supported_tools.clear();
        }
        None => {}
    }
    model_info
}

#[cfg(test)]
#[path = "step_activation_tests.rs"]
mod tests;
