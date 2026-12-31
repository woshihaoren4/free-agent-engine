use super::*;

impl Actor {
    pub(super) fn session_channel(&self) -> Option<SessionChannelAccess> {
        self.lark_hook
            .as_ref()
            .map(|hook| hook.session_channel())
            .or_else(|| self.internal_channel.clone())
    }

    pub(super) async fn maintain_callbacks(&mut self) -> Result<(), ProtocolError> {
        let coordinator = self.coordinator.as_ref().unwrap().clone();
        let Some((entry, _)) = coordinator.catalog_entry() else {
            return Ok(());
        };
        let mut ready: Vec<_> = entry
            .callbacks
            .values()
            .filter(|record| record.ready() && !record.cleared)
            .collect();
        ready.sort_by_key(|record| (record.registered_at.as_str(), &record.result.callback_id));
        let runtime = SessionRuntime::with_host_dir(&self.registry.home);
        for record in &ready {
            if record.history_committed || record.result.outcome.is_none() {
                continue;
            }
            if self.active().as_ref() == Some(&record.result.origin_execution_id)
                && self
                    .handle()
                    .execution(Some(&record.result.origin_execution_id))
                    .is_ok_and(|view| {
                        view.invocations.iter().any(|invocation| {
                            invocation.invocation_id == record.origin_invocation_id
                                && !invocation.status.is_terminal()
                        })
                    })
            {
                continue;
            }
            let message = fae_agent::SessionMessage::sub_agent(&record.result)
                .map_err(|error| ProtocolError::new("storage_failed", error))?;
            runtime
                .add(
                    &record.caller_agent_id,
                    &self.key.user,
                    &self.key.session,
                    &[message],
                )
                .await
                .map_err(|error| ProtocolError::new("storage_failed", error))?;
            coordinator
                .update_callback(&record.result.callback_id, |current| {
                    if current.history_committed || current.cleared {
                        return false;
                    }
                    current.history_committed = true;
                    true
                })
                .map_err(control_error)?;
        }
        if self.active().is_some()
            || entry.summary.session_config.lifecycle == SessionLifecycle::Archived
        {
            return Ok(());
        }
        let Some(record) = ready
            .into_iter()
            .find(|record| record.may_resume() && record.channel == self.session_channel())
        else {
            return Ok(());
        };
        let workspace =
            super::super::workspace::SessionWorkspace::new(&self.registry.home, &self.key)?
                .resolve(Some(Path::new(&record.workspace)), None)?;
        let grant = Path::new(&record.workspace_grant);
        authorize_workspace(&workspace, Some(grant))?;
        if let Some(channel) = &record.channel {
            let config = crate::lark::config::Config::load(&self.registry.home)
                .map_err(|error| ProtocolError::new("forbidden", error))?;
            if channel.app_id != config.app_id
                || channel.tenant_key != config.tenant_key
                || config.agent_id != self.key.target
                || config
                    .user_id_whitelist
                    .as_ref()
                    .is_some_and(|users| !users.contains(&self.key.user))
            {
                return Err(ProtocolError::new(
                    "forbidden",
                    "Lark callback authorization changed",
                ));
            }
        }
        let mut options = entry.summary.session_config.options;
        options.mode = None;
        self.start(
            ExecutionSettings {
                target: PlanTarget::Agent {
                    agent_id: self.key.target.clone(),
                },
                workspace: workspace.to_string_lossy().into_owned(),
                options,
                definitions: Vec::new(),
            },
            Vec::new(),
            SessionAdmission {
                callback_continuation: true,
                workspace_grant: Some(grant.to_owned()),
                ..Default::default()
            },
            Some("session_callback".into()),
        )
        .await?;
        Ok(())
    }

    pub(super) fn metadata(&self) -> SessionManagementResponse {
        let (entry, workspace) = self.coordinator.as_ref().unwrap().catalog_entry().unwrap();
        let owner = entry.owner.clone().expect("Actor owns a session");
        SessionManagementResponse::Metadata(Box::new(entry.metadata(owner, true, workspace)))
    }

    pub(super) async fn manage(
        &mut self,
        access: &SessionAccess,
        request: SessionManagementRequest,
    ) -> Result<SessionManagementResponse, ProtocolError> {
        use SessionManagementRequest::*;
        let result = match request {
            Create(_) | Open(_) => {
                self.record_session_use()?;
                self.publish_handle();
                self.metadata()
            }
            Run(run) => SessionManagementResponse::Run(self.managed_run(access, run).await?),
            Update {
                metadata, defaults, ..
            } => {
                self.update(access.workspace.as_deref(), defaults, metadata)
                    .await?;
                self.metadata()
            }
            Rename { name, .. } => {
                self.update(
                    None,
                    ConfigUpdateRequest::default(),
                    SessionMetadataUpdate {
                        name: Some(name),
                        ..Default::default()
                    },
                )
                .await?;
                self.metadata()
            }
            Archive { .. } => {
                self.handle().archive().map_err(control_error)?;
                self.metadata()
            }
            UpdateDesc { desc, .. } => {
                self.handle()
                    .update_metadata(SessionMetadataUpdate {
                        desc: Some(desc),
                        ..Default::default()
                    })
                    .map_err(control_error)?;
                self.metadata()
            }
            Stop {
                execution_id,
                reason,
                ..
            } => {
                let accepted = self
                    .handle()
                    .stop(
                        &execution_id,
                        reason.unwrap_or_else(|| "Cancelled by client".into()),
                    )
                    .map_err(control_error)?;
                let status = self
                    .handle()
                    .execution(Some(&execution_id))
                    .map_err(control_error)?
                    .status;
                SessionManagementResponse::Stop(ExecutionStopResult {
                    execution_id,
                    accepted,
                    status,
                })
            }
            ExecutionGet { execution_id, .. } => {
                let execution = self.handle().execution(execution_id.as_ref());
                let execution = match execution {
                    Ok(view) => Some(view),
                    Err(error) if execution_id.is_some() => return Err(control_error(error)),
                    Err(_) => None,
                };
                SessionManagementResponse::Execution(execution)
            }
            History {
                offset,
                limit,
                include_sub_agent,
                ..
            } => SessionManagementResponse::History(
                self.history(offset, limit, include_sub_agent).await?,
            ),
            ClearHistory { .. } => {
                self.clear_conversation().await?;
                SessionManagementResponse::Cleared
            }
            Clean { .. } => {
                let _reservation =
                    SessionReservation::new(self.handle().clone(), SessionOperation::Clear)
                        .map_err(control_error)?;
                self.clean()
                    .await
                    .map_err(|error| ProtocolError::new("storage_failed", error))?;
                self.registry.mark_closing(&self.key);
                self.stop = true;
                SessionManagementResponse::Cleared
            }
            Get(_) | List(_) => unreachable!("Runtime handles directory requests"),
        };
        Ok(result)
    }

    async fn managed_run(
        &mut self,
        access: &SessionAccess,
        run: SessionRunRequest,
    ) -> Result<SessionRunAccepted, ProtocolError> {
        let config = self.summary().session_config;
        let session_id = config.session_id;
        let store = super::super::workspace::SessionWorkspace::new(&self.registry.home, &self.key)?;
        let execution_id = if run.steer {
            let id = access
                .expected_execution
                .clone()
                .filter(|id| self.active().as_ref() == Some(id))
                .ok_or_else(|| {
                    ProtocolError::new("round_not_active", "Session has no active Agent execution")
                })?;
            let view = self.handle().execution(Some(&id)).map_err(control_error)?;
            authorize_workspace(
                Path::new(&view.effective.workspace),
                access.workspace.as_deref(),
            )?;
            if let Some(workspace) = &run.workspace
                && store.resolve(Some(Path::new(workspace)), None)?
                    != Path::new(&view.effective.workspace)
            {
                return Err(ProtocolError::new(
                    "invalid_workspace",
                    "Steering uses the active execution workspace",
                ));
            }
            let input =
                fae_agent::AgentInput::from_content(&run.input, access.workspace.as_deref())
                    .await
                    .map_err(|error| ProtocolError::new(&error.code, error.message))?;
            let content = if access.workspace.is_some() {
                input
                    .portable_content()
                    .await
                    .map_err(|error| ProtocolError::new("invalid_message", error))?
            } else {
                run.input
            };
            self.handle()
                .steer_with_metadata(
                    &id,
                    request_id(access),
                    content,
                    SessionMetadataUpdate {
                        name: run.name,
                        desc: run.desc.map(Some),
                        archive: false,
                    },
                    access.run_fingerprint.clone(),
                )
                .map_err(control_error)?;
            id
        } else {
            let workspace = store.resolve(
                run.workspace.as_deref().map(Path::new),
                Some(Path::new(&config.workspace.root)),
            )?;
            authorize_workspace(&workspace, access.workspace.as_deref())?;
            let mut options = config.options;
            if access.origin == SessionOrigin::SessionTool {
                options.mode = None;
            }
            let id = self
                .start(
                    ExecutionSettings {
                        target: PlanTarget::Agent {
                            agent_id: self.key.target.clone(),
                        },
                        workspace: workspace.to_string_lossy().into_owned(),
                        options,
                        definitions: vec![],
                    },
                    run.input,
                    SessionAdmission {
                        request_id: Some(request_id(access)),
                        run_fingerprint: access.run_fingerprint.clone(),
                        workspace_grant: access.workspace.clone(),
                        delegation: access
                            .delegation
                            .as_ref()
                            .map(|delegation| delegation.callback_id.clone()),
                        delegation_service: access
                            .delegation
                            .as_ref()
                            .and_then(|delegation| delegation.service_id.clone()),
                        ancestor_agents: access.ancestor_agents.clone(),
                        title: run.name,
                        desc: run.desc,
                        ..Default::default()
                    },
                    (access.origin == SessionOrigin::SessionTool).then(|| "session.run".into()),
                )
                .await?;
            ExecutionId::new(id).expect("generated Execution ID")
        };
        Ok(SessionRunAccepted {
            session_id,
            execution_id,
            accepted: true,
            steered: run.steer,
        })
    }

    pub(super) async fn update(
        &self,
        workspace_scope: Option<&Path>,
        mut defaults: ConfigUpdateRequest,
        metadata: SessionMetadataUpdate,
    ) -> Result<SessionConfig, ProtocolError> {
        if metadata
            .name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty() || name.chars().any(char::is_control))
        {
            return Err(ProtocolError::new(
                "invalid_message",
                "name must be nonempty and contain no control characters",
            ));
        }
        if defaults.target.is_none() && defaults.workspace.is_none() && defaults.options.is_none() {
            let metadata = SessionMetadataUpdate {
                name: metadata.name.or(defaults.name),
                ..metadata
            };
            if metadata.name.is_none() && metadata.desc.is_none() && !metadata.archive {
                return Err(ProtocolError::new(
                    "invalid_message",
                    "Provide a session update",
                ));
            }
            self.handle()
                .update_metadata(metadata)
                .map_err(control_error)?;
            return Ok(self.summary().session_config);
        }
        let reservation =
            SessionReservation::new(self.handle().clone(), SessionOperation::Configure)
                .map_err(control_error)?;
        let config = self.summary().session_config;
        if let Some(target) = &defaults.target {
            if target != &config.target
                && (self.lark_hook.is_some()
                    || config
                        .channels
                        .iter()
                        .any(|channel| matches!(channel, fae_agent::ChannelBinding::Lark { .. })))
            {
                return Err(ProtocolError::new(
                    "session_binding_conflict",
                    "Lark session target is immutable",
                ));
            }
            self.validate_target(target).await?;
        }
        if let Some(workspace) = &defaults.workspace {
            let store =
                super::super::workspace::SessionWorkspace::new(&self.registry.home, &self.key)?;
            let path = store.resolve(Some(Path::new(workspace)), None)?;
            authorize_workspace(&path, workspace_scope)?;
            defaults.workspace = Some(path.to_string_lossy().into_owned());
        }
        self.handle()
            .commit_config_with_metadata(reservation.token(), defaults, metadata)
            .map_err(control_error)
    }

    pub(super) async fn history(
        &self,
        offset: usize,
        limit: usize,
        include_sub_agent: bool,
    ) -> Result<ConversationPage, ProtocolError> {
        if limit > 100 {
            return Err(ProtocolError::new(
                "invalid_message",
                "History page limit is 100",
            ));
        }
        let key = self.storage_key();
        let response = SessionRuntime::with_host_dir(&self.registry.home)
            .query_history(
                &key.target,
                &key.user,
                &key.session,
                Some(limit),
                Some(offset),
                include_sub_agent,
            )
            .await
            .map_err(|e| ProtocolError::new("storage_failed", e))?;
        let fae_agent::SessionResponse::History { messages, .. } = response else {
            unreachable!()
        };
        let next_offset =
            (messages.len() == limit && limit > 0).then(|| offset.saturating_add(messages.len()));
        Ok(ConversationPage {
            partition: ConversationPartition {
                target_id: key.target,
                user_id: key.user,
                session_id: self.handle().key().session_id,
            },
            offset,
            next_offset,
            messages,
        })
    }

    pub(super) async fn clear_conversation(&self) -> Result<(), ProtocolError> {
        let reservation = SessionReservation::new(self.handle().clone(), SessionOperation::Clear)
            .map_err(control_error)?;
        let key = self.storage_key();
        self.registry.begin_clean(&key)?;
        let result = async {
            let coordinator = self.coordinator.as_ref().unwrap();
            let mut partitions = HashMap::<String, std::collections::HashSet<RequestId>>::new();
            if let Some((entry, _)) = coordinator.catalog_entry() {
                for record in entry.callbacks.into_values() {
                    if record.caller_agent_id != key.target {
                        partitions
                            .entry(record.caller_agent_id)
                            .or_default()
                            .insert(record.result.callback_id);
                    }
                }
            }
            coordinator
                .mark_callbacks_cleared(reservation.token())
                .map_err(control_error)?;
            let runtime = SessionRuntime::with_host_dir(&self.registry.home);
            runtime
                .delete(&key.target, &key.user, &key.session)
                .await
                .map_err(|error| ProtocolError::new("storage_failed", error))?;
            for (caller, callbacks) in partitions {
                runtime
                    .clear_callback_messages(&caller, &key.user, &key.session, callbacks)
                    .await
                    .map_err(|error| ProtocolError::new("storage_failed", error))?;
            }
            Ok::<_, ProtocolError>(())
        }
        .await;
        self.registry.end_clean(&key);
        result?;
        self.handle()
            .commit_clear(reservation.token())
            .map_err(control_error)?;
        self.record_session_use()
    }
}

fn request_id(access: &SessionAccess) -> RequestId {
    access
        .request_id
        .clone()
        .unwrap_or_else(|| RequestId::new(wd_tools::uuid::v4()).unwrap())
}

pub(in crate::server) fn authorize_workspace(
    path: &Path,
    scope: Option<&Path>,
) -> Result<(), ProtocolError> {
    if scope.is_some_and(|root| !path.starts_with(root)) {
        return Err(ProtocolError::new(
            "forbidden",
            "Path is outside the authorized workspace",
        ));
    }
    Ok(())
}
