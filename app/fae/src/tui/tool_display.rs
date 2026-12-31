use std::collections::HashMap;

use fae_agent::{
    ExecutionId, InvocationId, InvocationKind, InvocationView, SessionEventData, TaskId,
    protocol::{ContentBlock, OutputDelta, OutputSource},
};

use super::state::{Message, MessageKind};

type Invocation = (ExecutionId, InvocationId);
type CallKey = (ExecutionId, InvocationId, String);
type Entry = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Running,
    Success,
    Failed,
    Cancelled,
    Completed,
}

impl Status {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Running => "RUNNING",
            Self::Success => "SUCCESS",
            Self::Failed => "FAILED",
            Self::Cancelled => "CANCELLED",
            Self::Completed => "COMPLETED",
        }
    }

    fn from_result(result: &str) -> Self {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(result) else {
            return Self::Completed;
        };
        match value.get("status").and_then(|status| status.as_str()) {
            Some("success" | "succeeded") => return Self::Success,
            Some("failed" | "error") => return Self::Failed,
            Some("cancelled" | "canceled") => return Self::Cancelled,
            _ => {}
        }
        match value.get("isError").and_then(|flag| flag.as_bool()) {
            Some(false) => return Self::Success,
            Some(true) => return Self::Failed,
            None => {}
        }
        // Built-in ToolResponse::with_error and the Single Agent's routing errors.
        if value.get("error").is_some_and(|error| {
            error.get("type").and_then(|ty| ty.as_str()).is_some()
                && error.get("message").and_then(|msg| msg.as_str()).is_some()
        }) {
            return Self::Failed;
        }
        if value.get("msg").and_then(|msg| msg.as_str()).is_some()
            && let Some(code) = value.get("code").and_then(|code| code.as_i64())
        {
            return if code == 0 {
                Self::Success
            } else {
                Self::Failed
            };
        }
        Self::Completed
    }
}

pub(super) struct Call {
    pub(super) name: Option<String>,
    pub(super) agent: String,
    pub(super) status: Status,
    pub(super) arguments: Option<String>,
    pub(super) progress: Vec<String>,
    pub(super) result: Option<String>,
    pub(super) expanded: bool,
    owner: Option<Entry>,
    delegation: Option<Entry>,
    is_delegation: bool,
    updated: usize,
}

impl Call {
    pub(super) fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("tool")
    }

    pub(super) fn delegation_input(&self) -> Option<String> {
        let args: serde_json::Value = serde_json::from_str(self.arguments.as_deref()?).ok()?;
        let input = args.get("input")?;
        if let Some(text) = input.as_str() {
            return Some(text.to_owned());
        }
        let blocks: Vec<ContentBlock> = serde_json::from_value(input.clone()).ok()?;
        Some(
            blocks
                .into_iter()
                .map(|block| match block {
                    ContentBlock::Text { text } => text,
                    ContentBlock::Resource { resource } => format!("[{}]", resource.media_type),
                    ContentBlock::Json { value } => value.to_string(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

fn is_agent_call(name: Option<&str>, agent: &str, event: &SessionEventData) -> bool {
    if name == Some("agent") {
        return true;
    }
    let SessionEventData::ToolCall { arguments, .. } = event else {
        return false;
    };
    name == Some("session")
        && serde_json::from_str::<serde_json::Value>(arguments).is_ok_and(|args| {
            args["operation"] == "run"
                && args["steer"] != true
                && args["agent_id"]
                    .as_str()
                    .is_some_and(|target| !target.is_empty() && target != agent)
        })
}

#[derive(Default)]
pub(super) struct ToolList {
    pub(super) expanded: bool,
    pub(super) calls: Vec<usize>,
    pub(super) recent: usize,
}

pub(super) struct Delegation {
    pub(super) call: usize,
    pub(super) target: Option<String>,
    pub(super) input_expanded: bool,
    pub(super) answer_expanded: bool,
    pub(super) result_entry: Option<Entry>,
    caller: Invocation,
    has_task: bool,
}

#[derive(Clone)]
struct Segment {
    invocation: Invocation,
    output_id: String,
    kind: MessageKind,
    entry: Entry,
}

#[derive(Default)]
pub(super) struct ToolDisplay {
    pub(super) lists: HashMap<Entry, ToolList>,
    pub(super) calls: Vec<Call>,
    pub(super) delegations: HashMap<Entry, Delegation>,
    delegation_tasks: HashMap<(ExecutionId, TaskId), Entry>,
    delegation_segments: HashMap<Entry, Segment>,
    segments: Vec<Segment>,
    keys: HashMap<CallKey, usize>,
    pending: HashMap<ExecutionId, Vec<(InvocationId, usize)>>,
    invocations: HashMap<Invocation, InvocationView>,
    users: HashMap<ExecutionId, Entry>,
    models: HashMap<Invocation, Entry>,
    last_model: Option<Segment>,
    clock: usize,
}

impl ToolDisplay {
    pub(super) fn invocation(
        &mut self,
        messages: &mut [Message],
        execution: &ExecutionId,
        view: &InvocationView,
    ) {
        let key = (execution.clone(), view.invocation_id.clone());
        if self.invocations.get(&key).is_some_and(|prior| {
            prior.agent_id == view.agent_id
                && prior.parent_invocation_id == view.parent_invocation_id
                && prior.kind == view.kind
                && prior.task_id == view.task_id
        }) {
            return;
        }
        // A replay may fill in the name or parent after an output was received.
        if let Some(name) = &view.agent_id {
            for ((exec, inv, _), index) in &self.keys {
                if exec == execution && inv == &view.invocation_id {
                    self.calls[*index].agent.clone_from(name);
                }
            }
        }
        self.invocations.insert(key.clone(), view.clone());
        if let Some(entry) = self.models.get(&key).copied() {
            self.record_model(&key, entry);
        }
        self.reconcile_delegations(messages, execution);
    }

    pub(super) fn user(&mut self, execution: &ExecutionId, entry: Entry) {
        self.users.insert(execution.clone(), entry);
        self.last_model = None;
        self.attach_pending(execution, None);
    }

    pub(super) fn has_user(&self, execution: &ExecutionId) -> bool {
        self.users.contains_key(execution)
    }

    pub(super) fn last_answer(&self, execution: &ExecutionId) -> Option<Entry> {
        self.last_model
            .as_ref()
            .filter(|segment| {
                segment.kind == MessageKind::Assistant && &segment.invocation.0 == execution
            })
            .map(|segment| segment.entry)
    }

    pub(super) fn stop_output_for_tool(&self, messages: &mut [Message], delta: &OutputDelta) {
        let invocation = (delta.execution_id.clone(), delta.invocation_id.clone());
        let latest = match self.delegation_owner(&invocation) {
            Some(entry) => self.delegation_segments.get(&entry),
            None => self.last_model.as_ref(),
        };
        if let Some(segment) = latest
            && self.model_owner(&segment.invocation) == invocation
            && let Some(message) = messages
                .iter_mut()
                .rev()
                .find(|m| m.entry == Some(segment.entry))
        {
            finish_model_message(message);
        }
    }

    fn model_owner(&self, invocation: &Invocation) -> Invocation {
        // Model deltas are emitted by the model runtime; tool events are emitted
        // by its enclosing Single Agent plan.
        let mut key = invocation.clone();
        for _ in 0..self.invocations.len() {
            let Some(view) = self.invocations.get(&key) else {
                break;
            };
            let Some(parent) = view.parent_invocation_id.as_ref() else {
                break;
            };
            if view.kind == InvocationKind::Plan || &key.1 == parent {
                break;
            }
            key.1 = parent.clone();
        }
        key
    }

    fn record_model(&mut self, invocation: &Invocation, entry: Entry) {
        for key in [invocation.clone(), self.model_owner(invocation)] {
            let latest = self.models.entry(key).or_insert(entry);
            *latest = (*latest).max(entry);
        }
    }

    pub(super) fn model(
        &mut self,
        messages: &mut Vec<Message>,
        delta: &OutputDelta,
        kind: MessageKind,
        title: &str,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        let invocation = (delta.execution_id.clone(), delta.invocation_id.clone());
        let delegation = self.delegation_owner(&invocation);
        let latest = match delegation {
            Some(entry) => self.delegation_segments.get(&entry),
            None => self.last_model.as_ref(),
        };
        if let Some(segment) = latest
            && segment.invocation == invocation
            && segment.output_id == delta.output_id
            && segment.kind == kind
            && let Some(message) = messages
                .iter_mut()
                .rev()
                .find(|m| m.entry == Some(segment.entry))
        {
            message.content.push_str(text);
            message.stream_id = Some(delta.output_id.clone());
            return;
        }
        stop_model_output(messages);
        let entry = messages.len();
        let mut message = Message::new(kind, title, text, Some(delta.output_id.clone()));
        message.entry = Some(entry);
        message.sub_agent = delegation;
        messages.push(message);
        self.record_model(&invocation, entry);
        let segment = Segment {
            invocation,
            output_id: delta.output_id.clone(),
            kind,
            entry,
        };
        self.segments.push(segment.clone());
        if let Some(entry) = delegation {
            self.delegation_segments.insert(entry, segment);
        } else {
            self.last_model = Some(segment);
        }
        self.attach_pending(&delta.execution_id, Some(entry));
    }

    pub(super) fn tool(
        &mut self,
        delta: &OutputDelta,
        agent: &str,
        event: &SessionEventData,
    ) -> Option<usize> {
        let OutputSource::Tool { tool_name } = &delta.source else {
            return None;
        };
        let call_id = match event {
            SessionEventData::ToolCall { call_id, .. }
            | SessionEventData::ToolOutput { call_id, .. }
                if !call_id.is_empty() =>
            {
                call_id
            }
            _ => return None,
        };
        let key = (
            delta.execution_id.clone(),
            delta.invocation_id.clone(),
            call_id.clone(),
        );
        let name = tool_name.as_ref().filter(|name| !name.trim().is_empty());
        self.clock += 1;
        let is_delegation = is_agent_call(name.map(String::as_str), agent, event);
        let index = *self.keys.entry(key).or_insert_with(|| {
            let index = self.calls.len();
            self.calls.push(Call {
                name: name.cloned(),
                agent: agent.to_owned(),
                status: Status::Running,
                arguments: None,
                progress: Vec::new(),
                result: None,
                expanded: false,
                owner: None,
                delegation: None,
                is_delegation,
                updated: self.clock,
            });
            if !is_delegation {
                self.pending
                    .entry(delta.execution_id.clone())
                    .or_default()
                    .push((delta.invocation_id.clone(), index));
            }
            index
        });
        if is_delegation && !self.calls[index].is_delegation {
            // A replay can supply the arguments after an output-only event.
            self.detach_call(index);
            if let Some(pending) = self.pending.get_mut(&delta.execution_id) {
                pending.retain(|(_, call)| *call != index);
            }
        }
        let call = &mut self.calls[index];
        call.is_delegation |= is_delegation;
        if name.is_some() {
            call.name = name.cloned();
        }
        match event {
            SessionEventData::ToolCall { arguments, .. } => {
                call.arguments = Some(arguments.clone());
            }
            SessionEventData::ToolOutput {
                output,
                completed: true,
                ..
            } => {
                let status = Status::from_result(output);
                if call.status == Status::Running || status != Status::Completed {
                    call.status = status;
                }
                call.result = Some(output.clone());
            }
            SessionEventData::ToolOutput { output, .. } => call.progress.push(output.clone()),
            _ => unreachable!(),
        }
        call.updated = self.clock;
        if let Some(owner) = call.owner {
            self.lists
                .get_mut(&owner)
                .expect("attached tool list")
                .recent = index;
        } else {
            self.attach_pending(&delta.execution_id, None);
        }
        Some(index)
    }

    pub(super) fn delegation(
        &mut self,
        messages: &mut [Message],
        delta: &OutputDelta,
        call: usize,
        task: Option<TaskId>,
    ) -> Option<Entry> {
        let call_state = &mut self.calls[call];
        if !call_state.is_delegation {
            return None;
        }
        let new = call_state.delegation.is_none();
        let message_entry = messages.len();
        let entry = *call_state.delegation.get_or_insert(message_entry);
        let delegation = self.delegations.entry(entry).or_insert(Delegation {
            call,
            target: None,
            input_expanded: false,
            answer_expanded: false,
            result_entry: None,
            caller: (delta.execution_id.clone(), delta.invocation_id.clone()),
            has_task: false,
        });
        let target = call_state
            .arguments
            .as_deref()
            .and_then(|args| serde_json::from_str::<serde_json::Value>(args).ok())
            .and_then(|args| args.get("agent_id")?.as_str().map(str::to_owned));
        let target_changed = target != delegation.target;
        delegation.target = target;
        if let Some(result) = &call_state.result
            && !(call_state.name() == "session"
                && serde_json::from_str::<serde_json::Value>(result).is_ok_and(|receipt| {
                    receipt["status"] == "started" && receipt["callback_id"].is_string()
                }))
        {
            delegation.result_entry.get_or_insert(message_entry);
        }
        let show_at_message = new || delegation.result_entry == Some(message_entry);
        let mut task_changed = false;
        if let Some(task) = task {
            delegation.has_task = true;
            task_changed = self
                .delegation_tasks
                .insert((delta.execution_id.clone(), task), entry)
                != Some(entry);
        }
        if new || target_changed || task_changed {
            self.reconcile_delegations(messages, &delta.execution_id);
        }
        show_at_message.then_some(message_entry)
    }

    fn delegation_owner(&self, invocation: &Invocation) -> Option<Entry> {
        let mut key = invocation.clone();
        let mut child = None;
        for _ in 0..self.invocations.len() {
            let view = self.invocations.get(&key)?;
            if let Some(entry) = view
                .task_id
                .as_ref()
                .and_then(|task| self.delegation_tasks.get(&(key.0.clone(), task.clone())))
            {
                return Some(*entry);
            }
            if view.kind == InvocationKind::Plan {
                // Older streams lack the call's task ID. Match only a unique
                // call from this parent plan to its immediate child Agent.
                if let Some(target) = child {
                    let mut candidates = self.delegations.iter().filter(|(_, delegation)| {
                        !delegation.has_task
                            && delegation.caller == key
                            && delegation.target.as_deref() == Some(target)
                    });
                    if let Some((&entry, _)) = candidates.next() {
                        return candidates.next().is_none().then_some(entry);
                    }
                }
                child = view.agent_id.as_deref();
            }
            key.1 = view.parent_invocation_id.clone()?;
        }
        None
    }

    fn reconcile_delegations(&mut self, messages: &mut [Message], execution: &ExecutionId) {
        if self.delegations.is_empty() {
            self.attach_pending(execution, None);
            return;
        }
        let mut messages = messages.iter_mut().rev();
        let mut latest = None;
        let mut by_delegation = HashMap::new();
        for segment in self.segments.iter().rev() {
            let Some(message) = messages.find(|message| message.entry == Some(segment.entry))
            else {
                break;
            };
            if &segment.invocation.0 != execution {
                continue;
            }
            let owner = self.delegation_owner(&segment.invocation);
            message.sub_agent = owner;
            if let Some(entry) = owner {
                by_delegation.entry(entry).or_insert(segment);
            } else if self
                .users
                .get(execution)
                .is_none_or(|user| segment.entry > *user)
            {
                latest.get_or_insert(segment);
            }
        }
        self.delegation_segments
            .retain(|_, segment| &segment.invocation.0 != execution);
        self.delegation_segments.extend(
            by_delegation
                .into_iter()
                .map(|(entry, segment)| (entry, segment.clone())),
        );
        if self
            .last_model
            .as_ref()
            .is_none_or(|segment| &segment.invocation.0 == execution)
        {
            self.last_model = latest.cloned();
        }
        let moves: Vec<_> = self
            .keys
            .iter()
            .filter(|((exec, _, _), index)| exec == execution && !self.calls[**index].is_delegation)
            .filter_map(|((exec, inv, _), &index)| {
                let previous = self.calls[index].owner?;
                let owner = self.delegation_owner(&(exec.clone(), inv.clone()));
                if owner == Some(previous)
                    || (owner.is_none() && !self.delegations.contains_key(&previous))
                {
                    return None;
                }
                Some((inv.clone(), index))
            })
            .collect();
        for (invocation, index) in moves {
            self.detach_call(index);
            self.pending
                .entry(execution.clone())
                .or_default()
                .push((invocation, index));
        }
        self.attach_pending(execution, None);
    }

    fn detach_call(&mut self, index: usize) {
        let Some(owner) = self.calls[index].owner.take() else {
            return;
        };
        let list = self.lists.get_mut(&owner).expect("attached tool list");
        list.calls.retain(|&call| call != index);
        if let Some(&recent) = list
            .calls
            .iter()
            .max_by_key(|&&call| self.calls[call].updated)
        {
            list.recent = recent;
        } else {
            self.lists.remove(&owner);
        }
    }

    fn owner(&self, execution: &ExecutionId, invocation: &InvocationId) -> Option<Entry> {
        let mut key = (execution.clone(), invocation.clone());
        if let Some(entry) = self.delegation_owner(&key) {
            return Some(entry);
        }
        // Bound the walk even if a remote peer supplies a cyclic invocation graph.
        for _ in 0..=self.invocations.len() {
            let view = self.invocations.get(&key);
            if let Some(entry) = self.models.get(&key) {
                return Some(*entry);
            }
            let Some(parent) = view.and_then(|view| view.parent_invocation_id.as_ref()) else {
                break;
            };
            key.1 = parent.clone();
        }
        self.users.get(execution).copied()
    }

    pub(super) fn attach_pending(&mut self, execution: &ExecutionId, fallback: Option<Entry>) {
        let Some(pending) = self.pending.remove(execution) else {
            return;
        };
        for (invocation, index) in pending {
            let Some(owner) = self.owner(execution, &invocation).or(fallback) else {
                self.pending
                    .entry(execution.clone())
                    .or_default()
                    .push((invocation, index));
                continue;
            };
            let list = self.lists.entry(owner).or_insert_with(|| ToolList {
                recent: index,
                ..ToolList::default()
            });
            let position = list.calls.binary_search(&index).unwrap_err();
            list.calls.insert(position, index);
            if self.calls[index].updated > self.calls[list.recent].updated {
                list.recent = index;
            }
            self.calls[index].owner = Some(owner);
        }
    }

    pub(super) fn finish(&mut self) {
        self.invocations.clear();
        self.users.clear();
        self.models.clear();
        self.pending.clear();
        self.keys.clear();
        self.delegation_tasks.clear();
        self.delegation_segments.clear();
        self.segments.clear();
        self.last_model = None;
    }
}

pub(super) fn tool_events(
    delta: &OutputDelta,
) -> impl Iterator<Item = anyhow::Result<(SessionEventData, Option<TaskId>)>> + '_ {
    delta.content.iter().filter_map(|block| match block {
        ContentBlock::Json { value } => {
            let task = value
                .get("data")
                .and_then(|data| data.get("task_id"))
                .and_then(|id| id.as_str())
                .and_then(|id| TaskId::new(id).ok());
            Some(
                serde_json::from_value(value.clone())
                    .map(|event| (event, task))
                    .map_err(Into::into),
            )
        }
        _ => None,
    })
}

pub(super) fn stop_model_output(messages: &mut [Message]) {
    for message in messages.iter_mut().rev() {
        finish_model_message(message);
    }
}

fn finish_model_message(message: &mut Message) {
    if message.stream_id.take().is_some() && message.kind == MessageKind::Assistant {
        message.render_markdown = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fae_agent::{InvocationStatus, PlanInstanceId};

    fn id(value: &str) -> InvocationId {
        InvocationId::new(value).unwrap()
    }

    #[test]
    fn session_management_calls_stay_in_the_callers_tool_list() {
        for args in [
            r#"{"operation":"get"}"#,
            r#"{"operation":"list"}"#,
            r#"{"operation":"update","name":"title"}"#,
            r#"{"operation":"run","agent_id":"worker","steer":true}"#,
            r#"{"operation":"run","agent_id":"parent"}"#,
        ] {
            let event = SessionEventData::ToolCall {
                call_id: "call".into(),
                arguments: args.into(),
            };
            assert!(!is_agent_call(Some("session"), "parent", &event));
        }
    }

    fn invocation(
        name: &str,
        parent: Option<&str>,
        kind: InvocationKind,
        agent: &str,
    ) -> InvocationView {
        InvocationView {
            invocation_id: id(name),
            parent_invocation_id: parent.map(id),
            kind,
            plan_id: PlanInstanceId::new("plan").unwrap(),
            task_id: None,
            runtime_id: None,
            agent_id: Some(agent.into()),
            workflow_id: None,
            node_id: None,
            model: None,
            status: InvocationStatus::Running,
        }
    }

    fn model(
        display: &mut ToolDisplay,
        messages: &mut Vec<Message>,
        execution: &ExecutionId,
        invocation: &str,
        response: &str,
        kind: MessageKind,
        text: &str,
    ) {
        display.model(
            messages,
            &OutputDelta {
                execution_id: execution.clone(),
                invocation_id: id(invocation),
                source: OutputSource::Model,
                output_id: response.into(),
                content: vec![],
            },
            kind,
            "model",
            text,
        );
    }

    fn tool(
        display: &mut ToolDisplay,
        execution: &ExecutionId,
        invocation: &str,
        agent: &str,
        call: &str,
        output: Option<(&str, bool)>,
    ) {
        let event = match output {
            Some((output, completed)) => SessionEventData::ToolOutput {
                call_id: call.into(),
                output: output.into(),
                completed,
            },
            None => SessionEventData::ToolCall {
                call_id: call.into(),
                arguments: format!("args:{call}"),
            },
        };
        assert!(
            display
                .tool(
                    &OutputDelta {
                        execution_id: execution.clone(),
                        invocation_id: id(invocation),
                        source: OutputSource::Tool {
                            tool_name: Some("read_file".into())
                        },
                        output_id: call.into(),
                        content: vec![],
                    },
                    agent,
                    &event
                )
                .is_some()
        );
    }

    #[test]
    fn segments_keep_their_tools_across_responses_and_child_invocations() {
        use MessageKind::{Assistant, Reasoning};
        let execution = ExecutionId::new("execution").unwrap();
        let mut display = ToolDisplay::default();
        let mut messages = vec![Message::new(MessageKind::User, "", "user", None)];
        display.user(&execution, 0);
        for view in [
            invocation("root", None, InvocationKind::Plan, "agent"),
            invocation("model", Some("root"), InvocationKind::Runtime, "agent"),
            invocation("child", Some("root"), InvocationKind::Plan, "worker"),
            invocation(
                "child-model",
                Some("child"),
                InvocationKind::Runtime,
                "worker",
            ),
        ] {
            display.invocation(&mut messages, &execution, &view);
        }
        tool(&mut display, &execution, "root", "agent", "direct", None);
        model(
            &mut display,
            &mut messages,
            &execution,
            "model",
            "one",
            Reasoning,
            "think",
        );
        tool(&mut display, &execution, "root", "agent", "shared", None);
        tool(&mut display, &execution, "root", "agent", "parallel", None);
        model(
            &mut display,
            &mut messages,
            &execution,
            "model",
            "one",
            Reasoning,
            " more",
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "think more");
        model(
            &mut display,
            &mut messages,
            &execution,
            "model",
            "one",
            Assistant,
            "answer",
        );
        tool(&mut display, &execution, "child", "worker", "shared", None);
        model(
            &mut display,
            &mut messages,
            &execution,
            "child-model",
            "two",
            Assistant,
            "child output",
        );
        tool(&mut display, &execution, "child", "worker", "own", None);
        tool(
            &mut display,
            &execution,
            "root",
            "agent",
            "parallel",
            Some(("progress", false)),
        );
        tool(
            &mut display,
            &execution,
            "root",
            "agent",
            "shared",
            Some((r#"{"status":"success"}"#, true)),
        );
        tool(
            &mut display,
            &execution,
            "child",
            "worker",
            "shared",
            Some((r#"{"code":500,"msg":"failed"}"#, true)),
        );
        assert_eq!(display.lists[&0].calls, [0]);
        assert_eq!(display.lists[&1].calls, [1, 2]);
        assert_eq!(display.lists[&1].recent, 1);
        assert_eq!(display.lists[&2].calls, [3]);
        assert_eq!(display.lists[&3].calls, [4]);
        assert_eq!(display.calls[1].status, Status::Success);
        assert_eq!(display.calls[2].progress, ["progress"]);
        assert_eq!(display.calls[3].status, Status::Failed);
        assert_eq!(display.calls[3].agent, "worker");
        model(
            &mut display,
            &mut messages,
            &execution,
            "model",
            "three",
            Assistant,
            "",
        );
        assert_eq!(messages.len(), 4);
        model(
            &mut display,
            &mut messages,
            &execution,
            "model",
            "three",
            Assistant,
            "later",
        );
        model(
            &mut display,
            &mut messages,
            &execution,
            "model",
            "four",
            Assistant,
            "next response",
        );
        assert_eq!(messages.len(), 6);
    }

    #[test]
    fn late_start_and_steer_keep_existing_ownership_after_a_replay_gap() {
        let old = ExecutionId::new("old").unwrap();
        let execution = ExecutionId::new("live").unwrap();
        let mut display = ToolDisplay::default();
        let mut messages = vec![Message::new(MessageKind::User, "", "old input", None)];
        display.user(&old, 0);
        tool(
            &mut display,
            &execution,
            "root",
            "agent",
            "call",
            Some(("looks successful", true)),
        );
        assert!(display.lists.is_empty());
        assert!(display.calls[0].arguments.is_none());
        assert_eq!(display.calls[0].status, Status::Completed);
        model(
            &mut display,
            &mut messages,
            &execution,
            "root",
            "one",
            MessageKind::Assistant,
            "entry after gap",
        );
        display.user(&execution, 2);
        tool(&mut display, &execution, "root", "agent", "call", None);
        assert_eq!(display.lists[&1].calls, [0]);
        assert_eq!(display.calls[0].arguments.as_deref(), Some("args:call"));
        assert_eq!(display.calls[0].status, Status::Completed);
        assert_eq!(display.calls[0].result.as_deref(), Some("looks successful"));
        assert!(!display.lists.contains_key(&2));
        assert_eq!(
            Status::from_result(r#"{"status":"cancelled"}"#),
            Status::Cancelled
        );
    }
}
