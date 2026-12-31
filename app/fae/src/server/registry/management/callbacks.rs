use super::*;
use fae_engine::session::delegation::{self, DelegationClient};
use futures_util::{StreamExt, stream};

const RECONCILE_INTERVAL: Duration = Duration::from_millis(250);
const ACCEPTANCE_WINDOW_SECS: i64 = 30;

impl Registry {
    pub(in crate::server) fn start_callback_reconciliation(self: &Arc<Self>) {
        let registry = Arc::downgrade(self);
        tokio::spawn(async move {
            let Some(host) = registry.upgrade() else {
                return;
            };
            let home = host.home.clone();
            let restored = tokio::task::spawn_blocking(move || restore_parents(&home)).await;
            match restored {
                Ok(Ok(keys)) => host.callback_parents.lock().unwrap().extend(keys),
                Ok(Err(error)) => eprintln!("Restore session callbacks: {error:#}"),
                Err(error) => eprintln!("Restore session callbacks: {error}"),
            }
            drop(host);
            let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(host) = registry.upgrade() else {
                    break;
                };
                if host.state.lock().unwrap().stopping {
                    break;
                }
                let keys: Vec<_> = host.callback_parents.lock().unwrap().drain().collect();
                let mut pending = stream::iter(keys.into_iter().map(|key| {
                    let host = host.clone();
                    async move {
                        let result = host.reconcile_callbacks(&key).await;
                        (key, result)
                    }
                }))
                .buffer_unordered(16);
                while let Some((key, result)) = pending.next().await {
                    match result {
                        Ok(true) => {
                            host.callback_parents.lock().unwrap().insert(key);
                        }
                        Ok(false) => {}
                        Err(error) => {
                            if !matches!(
                                error.code.as_str(),
                                "session_busy" | "resource_exhausted" | "cleanup_busy"
                            ) {
                                eprintln!(
                                    "Reconcile session callbacks for {}: {error}",
                                    key.session
                                );
                            }
                            host.callback_parents.lock().unwrap().insert(key);
                        }
                    }
                }
            }
        });
    }

    pub(super) fn live_callback_session(
        &self,
        key: &Key,
    ) -> Result<Option<(Arc<fae_engine::SessionCoordinator>, mpsc::Sender<Command>)>> {
        let state = self.state.lock().unwrap();
        let Some(entry) = state
            .entries
            .get(&key.logical())
            .filter(|entry| entry.key == *key)
        else {
            return Ok(None);
        };
        if entry.closing || entry.coordinator.is_none() {
            return Err(ProtocolError::new(
                "session_busy",
                "Session is opening or closing",
            ));
        }
        Ok(Some((entry.coordinator.clone().unwrap(), entry.tx.clone())))
    }

    pub(super) fn callback_snapshot(&self, key: &Key) -> Result<Option<SessionCatalogEntry>> {
        if let Some((coordinator, _)) = self.live_callback_session(key)? {
            coordinator.retry_snapshot().map_err(storage)?;
            return Ok(coordinator.catalog_entry().map(|(snapshot, _)| snapshot));
        }
        SessionRuntime::with_host_dir(&self.home)
            .read_session_entry(&key.target, &key.user, &key.session)
            .map_err(storage)
    }

    pub(super) async fn callback_actor(
        self: &Arc<Self>,
        key: &Key,
        channel: Option<SessionChannelAccess>,
    ) -> Result<(Arc<fae_engine::SessionCoordinator>, mpsc::Sender<Command>)> {
        if let Some(live) = self.live_callback_session(key)? {
            return Ok(live);
        }
        let binding = key.logical();
        let owner = key.owner();
        let access = SessionAccess {
            user_id: binding.user_id,
            metadata_admin: false,
            origin: SessionOrigin::SessionTool,
            channel,
            legacy_lark_directory: false,
            workspace: None,
            inherited_workspace: None,
            owner: Some(owner.clone()),
            request_id: None,
            run_fingerprint: None,
            expected_execution: None,
            ancestor_agents: Vec::new(),
            delegation: None,
        };
        self.locate(&access, &binding.session_id, false)?;
        self.managed(
            access,
            SessionManagementRequest::Open(SessionCreateRequest {
                session_id: Some(binding.session_id),
                target: target_for(&owner),
                name: String::new(),
                workspace: None,
                options: Default::default(),
                channels: Vec::new(),
            }),
        )
        .await?;
        self.live_callback_session(key)?.ok_or_else(missing)
    }

    async fn reconcile_callbacks(self: &Arc<Self>, key: &Key) -> Result<bool> {
        let Some(parent_snapshot) = self.callback_snapshot(key)? else {
            return Ok(false);
        };
        for record in parent_snapshot
            .callbacks
            .values()
            .filter(|record| !record.acknowledged)
        {
            self.reconcile_callback(key, record).await?;
        }
        let Some(snapshot) = self.callback_snapshot(key)? else {
            return Ok(false);
        };
        let pending_history = snapshot
            .callbacks
            .values()
            .find(|record| callback_work(&snapshot, record));
        if let Some(record) = pending_history {
            let (_, actor) = self.callback_actor(key, record.channel.clone()).await?;
            let (reply, result) = oneshot::channel();
            actor
                .send(Command::MaintainCallbacks { reply })
                .await
                .map_err(|_| missing())?;
            result.await.map_err(|_| missing())??;
        }
        let Some(snapshot) = self.callback_snapshot(key)? else {
            return Ok(false);
        };
        Ok(snapshot
            .callbacks
            .values()
            .any(|record| !record.acknowledged || callback_work(&snapshot, record)))
    }

    async fn reconcile_callback(
        self: &Arc<Self>,
        key: &Key,
        record: &SessionCallbackRecord,
    ) -> Result<()> {
        if let Some(remote) = &record.remote {
            return self.reconcile_remote_callback(key, record, remote).await;
        }
        let child_key = Key::from_owner(
            &SessionOwner::Agent {
                agent_id: record.result.agent_id.clone(),
            },
            &key.logical().user_id,
            &record.result.session_id,
        );
        let snapshot = self.callback_snapshot(&child_key)?;
        let fact = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.delegations.get(&record.input_request_id))
            .filter(|fact| {
                fact.callback_id == record.result.callback_id
                    && record
                        .result
                        .execution_id
                        .as_ref()
                        .is_none_or(|id| id == &fact.execution.execution_id)
            });
        let id = &record.result.callback_id;
        if let Some(fact) = fact {
            let view = &fact.execution;
            if record.origin_stopped
                && !view.status.is_terminal()
                && let Some((coordinator, _)) = self.live_callback_session(&child_key)?
            {
                let _ = coordinator
                    .handle()
                    .stop(&view.execution_id, "Parent execution stopped".into());
            }
            if record.result.execution_id.is_none() || view.outcome.is_some() && !record.ready() {
                let (parent, _) = self.callback_actor(key, record.channel.clone()).await?;
                parent
                    .update_callback(id, |current| {
                        current.result.execution_id = Some(view.execution_id.clone());
                        if view.status.is_terminal() && !current.cleared {
                            current.result.outcome.clone_from(&view.outcome);
                        }
                        true
                    })
                    .map_err(storage)?;
            }
            if !view.status.is_terminal() || (!fact.acknowledged && view.outcome.is_none()) {
                return Ok(());
            }
            let (child, _) = self
                .callback_actor(&child_key, record.channel.clone())
                .await?;
            child
                .acknowledge_delegation(&record.input_request_id, id, &view.execution_id)
                .map_err(storage)?;
        } else if !record.ready() && !record.cleared {
            let elapsed = chrono::DateTime::parse_from_rfc3339(record.registered_at.as_str())
                .map(|date| chrono::Utc::now().signed_duration_since(date).num_seconds())
                .unwrap_or_default();
            if elapsed < ACCEPTANCE_WINDOW_SECS {
                return Ok(());
            }
            let (parent, _) = self.callback_actor(key, record.channel.clone()).await?;
            parent
                .update_callback(id, |current| {
                    if current.result.outcome.is_none() && !current.cleared {
                        let (code, message) = if current.result.execution_id.is_some() {
                            (
                                "execution_unconfirmed",
                                "The delegated execution result could not be recovered",
                            )
                        } else {
                            (
                                "run_not_accepted",
                                "No admission was found for the delegated request",
                            )
                        };
                        current.result.error = Some(ErrorInfo {
                            code: code.into(),
                            message: message.into(),
                        });
                    }
                    current.acknowledged = true;
                    true
                })
                .map_err(storage)?;
            return Ok(());
        } else if record.cleared && record.result.execution_id.is_none() && !record.ready() {
            // A registered admission can still race with clear.
            let elapsed = chrono::DateTime::parse_from_rfc3339(record.registered_at.as_str())
                .map(|date| chrono::Utc::now().signed_duration_since(date).num_seconds())
                .unwrap_or_default();
            if elapsed < ACCEPTANCE_WINDOW_SECS {
                return Ok(());
            }
        }
        let (parent, _) = self.callback_actor(key, record.channel.clone()).await?;
        parent
            .update_callback(id, |current| {
                if current.acknowledged {
                    return false;
                }
                current.acknowledged = true;
                true
            })
            .map_err(storage)?;
        Ok(())
    }

    async fn reconcile_remote_callback(
        self: &Arc<Self>,
        parent_key: &Key,
        record: &SessionCallbackRecord,
        remote: &SessionCallbackRemote,
    ) -> Result<()> {
        let age = chrono::DateTime::parse_from_rfc3339(record.registered_at.as_str())
            .map(|time| {
                chrono::Utc::now()
                    .signed_duration_since(time)
                    .to_std()
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let until = delegation::EXECUTION_TIMEOUT + delegation::STOP_TIMEOUT;
        let client = self
            .remote_callback_client(parent_key, record, remote)
            .await;
        if let Some(client) = client {
            let request = record.delegation_key();
            if let Ok((view, _)) = client.get(request.clone()).await {
                if let Some(view) = view.filter(|view| {
                    record
                        .result
                        .execution_id
                        .as_ref()
                        .is_none_or(|id| id == &view.execution_id)
                }) {
                    let (parent, _) = self
                        .callback_actor(parent_key, record.channel.clone())
                        .await?;
                    parent
                        .update_callback(&record.result.callback_id, |current| {
                            let outcome = view.status.is_terminal()
                                && view.outcome.is_some()
                                && !current.ready()
                                && !current.cleared;
                            if current.result.execution_id.is_some() && !outcome {
                                return false;
                            }
                            current.result.execution_id = Some(view.execution_id.clone());
                            if outcome {
                                current.result.outcome.clone_from(&view.outcome);
                            }
                            true
                        })
                        .map_err(storage)?;
                    if view.status.is_terminal() && view.outcome.is_some() {
                        if client
                            .finish(request, view.execution_id, false)
                            .await
                            .is_ok()
                        {
                            return self.finish_remote_callback(parent_key, record, None).await;
                        }
                    } else if record.origin_stopped || age >= delegation::EXECUTION_TIMEOUT {
                        let _ = tokio::time::timeout(
                            delegation::STOP_TIMEOUT,
                            client.finish(request, view.execution_id, true),
                        )
                        .await;
                    }
                } else if record.ready() || record.cleared && record.result.execution_id.is_some() {
                    return self.finish_remote_callback(parent_key, record, None).await;
                } else if record.result.execution_id.is_none()
                    && age.as_secs() >= ACCEPTANCE_WINDOW_SECS as u64
                {
                    return self
                        .finish_remote_callback(
                            parent_key,
                            record,
                            Some(ErrorInfo {
                                code: "run_not_accepted".into(),
                                message: "No admission was found for the delegated request".into(),
                            }),
                        )
                        .await;
                }
            }
        }
        if age >= until {
            return self.finish_remote_callback(parent_key, record, Some(ErrorInfo {
                code: "remote_execution_unconfirmed".into(),
                message: "The remote execution did not produce a confirmed terminal result before the deadline".into(),
            })).await;
        }
        Ok(())
    }

    async fn finish_remote_callback(
        self: &Arc<Self>,
        parent_key: &Key,
        record: &SessionCallbackRecord,
        error: Option<ErrorInfo>,
    ) -> Result<()> {
        let (parent, _) = self
            .callback_actor(parent_key, record.channel.clone())
            .await?;
        parent
            .update_callback(&record.result.callback_id, |current| {
                if !current.ready() && !current.cleared {
                    current.result.error = error;
                }
                current.acknowledged = true;
                true
            })
            .map_err(storage)
    }

    async fn remote_callback_client(
        &self,
        parent_key: &Key,
        record: &SessionCallbackRecord,
        remote: &SessionCallbackRemote,
    ) -> Option<DelegationClient> {
        let (config, _) = SingleAgentPlanBuilder::with_home_dir(&self.home)
            .load_config(&SingleAgentSource::AgentId(record.caller_agent_id.clone()))
            .await
            .ok()?;
        let (address, credentials) =
            config
                .sub_agents
                .into_iter()
                .find_map(|agent| match agent {
                    SubAgentConfig::Cloud {
                        id,
                        addr,
                        delegation: Some(credentials),
                        ..
                    } if id == record.result.agent_id
                        && credentials.service_id == remote.service_id =>
                    {
                        Some((addr, credentials))
                    }
                    _ => None,
                })?;
        let client = DelegationClient::new(
            &address,
            credentials,
            SessionDelegationScope {
                user_id: parent_key.logical().user_id,
                agent_id: record.result.agent_id.clone(),
                channel: record.channel.clone(),
            },
        )
        .ok()?;
        (client.identity() == remote).then_some(client)
    }
}

fn callback_work(entry: &SessionCatalogEntry, record: &SessionCallbackRecord) -> bool {
    !record.cleared
        && (record.result.outcome.is_some() && !record.history_committed
            || entry.summary.session_config.lifecycle != SessionLifecycle::Archived
                && record.may_resume())
}

fn restore_parents(home: &Path) -> anyhow::Result<Vec<Key>> {
    let runtime = SessionRuntime::with_host_dir(home);
    let mut keys = Vec::new();
    for target in runtime.session_targets()? {
        for user in runtime.session_users(&target)? {
            for entry in runtime
                .session_catalog(&target, user.as_str())?
                .into_entries()
            {
                if entry
                    .callbacks
                    .values()
                    .any(|record| !record.acknowledged || callback_work(&entry, record))
                {
                    let owner = entry.owner.clone().unwrap_or_else(|| {
                        SessionOwner::from(&entry.summary.session_config.target)
                    });
                    keys.push(Key::from_owner(
                        &owner,
                        &user,
                        &entry.summary.session_config.session_id,
                    ));
                }
            }
        }
    }
    Ok(keys)
}
