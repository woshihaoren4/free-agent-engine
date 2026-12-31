use super::*;

impl SessionCoordinator {
    pub fn mark_callbacks_cleared(&self, reservation: &str) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        Self::reserved(&state, reservation, SessionOperation::Clear)?;
        if state
            .persisted
            .as_ref()
            .is_some_and(|store| !store.entry.callbacks.is_empty())
        {
            let summary = Self::summary(&state);
            Self::persist(&mut state, summary, clear_callbacks)?;
        }
        Ok(())
    }

    pub(super) fn register_session_callback(
        &self,
        record: SessionCallbackRecord,
    ) -> ControlResult<SessionCallbackRecord> {
        let mut state = self.state.lock().unwrap();
        let view = Self::view(&mut state, &record.result.origin_execution_id)?;
        if !matches!(
            view.status,
            ExecutionStatus::Running | ExecutionStatus::Waiting
        ) || !view.invocations.iter().any(|invocation| {
            invocation.invocation_id == record.origin_invocation_id
                && !invocation.status.is_terminal()
        }) {
            return Err(Self::conflict("Callback caller is no longer running"));
        }
        let persisted = state
            .persisted
            .as_ref()
            .ok_or_else(|| SessionControlError::Storage("Session has no callback store".into()))?;
        if let Some(existing) = persisted.entry.callbacks.get(&record.result.callback_id) {
            if existing.caller_agent_id != record.caller_agent_id
                || existing.result.agent_id != record.result.agent_id
                || existing.result.origin_execution_id != record.result.origin_execution_id
                || existing.origin_invocation_id != record.origin_invocation_id
            {
                return Err(Self::conflict("Callback request ID already exists"));
            }
            return Ok(existing.clone());
        }
        let summary = Self::summary(&state);
        Self::persist(&mut state, summary, |entry| {
            if !entry.history_targets.contains(&record.caller_agent_id) {
                entry.history_targets.push(record.caller_agent_id.clone());
            }
            entry
                .callbacks
                .insert(record.result.callback_id.clone(), record.clone());
        })?;
        Ok(record)
    }

    pub fn update_callback(
        &self,
        callback_id: &RequestId,
        mutate: impl FnOnce(&mut SessionCallbackRecord) -> bool,
    ) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let Some(mut record) = state
            .persisted
            .as_ref()
            .and_then(|store| store.entry.callbacks.get(callback_id))
            .cloned()
        else {
            return Ok(());
        };
        if !mutate(&mut record) {
            return Ok(());
        }
        let summary = Self::summary(&state);
        Self::persist(&mut state, summary, |entry| {
            entry.callbacks.insert(callback_id.clone(), record);
        })
    }

    pub fn remove_callback(&self, callback_id: &RequestId) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let summary = Self::summary(&state);
        Self::persist(&mut state, summary, |entry| {
            entry.callbacks.remove(callback_id);
        })
    }

    pub fn acknowledge_delegation(
        &self,
        request_id: &RequestId,
        callback_id: &RequestId,
        execution_id: &ExecutionId,
    ) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let fact = state
            .persisted
            .as_ref()
            .and_then(|store| store.entry.delegations.get(request_id));
        if let Some(fact) = fact {
            if &fact.callback_id != callback_id
                || &fact.execution.execution_id != execution_id
                || !fact.execution.status.is_terminal()
            {
                return Err(Self::conflict(
                    "Delegated execution fact does not match the acknowledgement",
                ));
            }
            if fact.acknowledged {
                return Ok(());
            }
            let summary = Self::summary(&state);
            Self::persist(&mut state, summary, |entry| {
                let fact = entry
                    .delegations
                    .get_mut(request_id)
                    .expect("matched delegation fact");
                fact.acknowledged = true;
                fact.execution.outcome = None;
                fact.execution.inputs.clear();
                fact.execution.invocations.clear();
                fact.usage = None;
            })?;
        }
        Ok(())
    }

    pub(super) fn claim_session_callbacks(
        &self,
        execution: &ExecutionId,
        invocation: &InvocationId,
        caller: &str,
        limit: usize,
        close_if_empty: bool,
    ) -> ControlResult<Vec<SessionCallback>> {
        let mut state = self.state.lock().unwrap();
        if state.data.session_config.lifecycle == SessionLifecycle::Archived {
            return Ok(Vec::new());
        }
        let view = Self::view(&mut state, execution)?;
        if !matches!(
            view.status,
            ExecutionStatus::Running | ExecutionStatus::Waiting
        ) || !view
            .invocations
            .iter()
            .any(|item| &item.invocation_id == invocation && !item.status.is_terminal())
        {
            return Ok(Vec::new());
        }
        let Some(store) = &state.persisted else {
            return Ok(Vec::new());
        };
        let active = state.active.as_ref().expect("execution is active");
        if active.closing_invocations.contains(invocation) {
            return Ok(Vec::new());
        }
        let scope = active
            .ctx
            .scope()
            .map_err(|error| SessionControlError::Invalid(error.to_string()))?;
        let effective = scope.workspace.as_deref();
        let channel = scope
            .session_tools
            .as_ref()
            .and_then(|binding| binding.channel.as_ref());
        let mut pending = store
            .entry
            .callbacks
            .values()
            .filter(|record| {
                record.caller_agent_id == caller
                    && record.ready()
                    && !record.processed
                    && !record.cleared
                    && !record.origin_stopped
                    && (record.result.origin_execution_id != *execution
                        || record.origin_invocation_id == *invocation)
                    && (!active.callback_continuation || record.may_resume())
                    && effective == Some(std::path::Path::new(&record.workspace))
                    && channel == record.channel.as_ref()
                    && !active
                        .callback_claims
                        .contains_key(&record.result.callback_id)
            })
            .collect::<Vec<_>>();
        pending.sort_unstable_by(|left, right| {
            (left.registered_at.as_str(), &left.result.callback_id)
                .cmp(&(right.registered_at.as_str(), &right.result.callback_id))
        });
        let result = pending
            .into_iter()
            .take(limit)
            .map(|record| record.result.clone())
            .collect::<Vec<_>>();
        let active = state.active.as_mut().expect("execution is active");
        if result.is_empty() && close_if_empty {
            active.closing_invocations.insert(invocation.clone());
        }
        for callback in &result {
            active
                .callback_claims
                .insert(callback.callback_id.clone(), invocation.clone());
        }
        Ok(result)
    }
}

pub(super) fn clear_callbacks(entry: &mut SessionCatalogEntry) {
    for record in entry.callbacks.values_mut() {
        record.cleared = true;
        record.result.input_excerpt.clear();
        record.result.outcome = None;
        record.result.error = None;
    }
}

pub(super) fn commit_terminal(
    entry: &mut SessionCatalogEntry,
    active: &ActiveExecution,
    terminal: &ExecutionView,
    usage: Option<ExecutionUsage>,
) {
    if let Some(fact) = active
        .initial_input
        .as_ref()
        .and_then(|request| entry.delegations.get_mut(request))
    {
        fact.execution = terminal.clone();
        fact.usage = usage;
    }
    for (id, record) in &mut entry.callbacks {
        if record.result.origin_execution_id == terminal.execution_id {
            record.origin_succeeded = terminal.status == ExecutionStatus::Succeeded;
        }
        if let Some(invocation) = active.callback_claims.get(id) {
            record.processed = terminal.status == ExecutionStatus::Succeeded
                && terminal.invocations.iter().any(|item| {
                    &item.invocation_id == invocation && item.status == InvocationStatus::Succeeded
                });
        }
        let attempted = record.automatic_resume_attempt.as_ref() == Some(&terminal.execution_id);
        if attempted {
            record.automatic_resume_attempt = None;
        }
        if active.callback_continuation
            && terminal.status != ExecutionStatus::Succeeded
            && (attempted || active.callback_claims.contains_key(id))
        {
            record.origin_succeeded = false;
        }
    }
}
