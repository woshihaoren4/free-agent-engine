use super::{
    config::Config,
    identity, output,
    sdk::Sdk,
    store::{Record, State, Store},
};
use crate::{app::client::Client, session_command::mode_request};
use fae_agent::{AgentMode, ExecutionOptions, PlanTarget, RequestId, protocol::*};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, watch};

struct Owner {
    receipt: String,
    _permit: OwnedSemaphorePermit,
    terminal_only: bool,
}
#[derive(Default)]
pub struct LiveSession {
    client: Option<Client>,
    owners: HashMap<String, Owner>,
    monitoring: bool,
}
pub struct Gateway {
    pub home: PathBuf,
    pub config: Config,
    pub whitelist: super::whitelist::Policy,
    pub store: Arc<Store>,
    pub sdk: Sdk,
    pub stopping: watch::Receiver<bool>,
    pub slots: Arc<Semaphore>,
    pub sessions: Mutex<HashMap<String, Arc<Mutex<LiveSession>>>>,
    pub tasks: std::sync::Mutex<tokio::task::JoinSet<()>>,
}
fn thread_help() -> &'static str {
    "话题外发送普通消息开始新会话；话题内发送消息继续当前会话。\n群聊话题内外均需 @智能体。\n/status, /session  查看当前话题状态\n/session list [N]  查看自己最近使用的会话（默认 10 个）\n/session state <名称或 ID>  查看会话状态和配置\n/plan <message>  编写方案供审阅\n/todo <message>  规划并执行\n/session clean, /clean  清理当前会话的配置、历史和缓存\n/steer <message>  补充当前话题执行\n/stop  停止当前话题执行，空闲时忽略\n执行中的普通输入自动作为 /steer"
}
impl Gateway {
    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().unwrap();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(future);
    }
    pub fn dispatch(self: &Arc<Self>, id: String) {
        if *self.stopping.borrow() {
            self.fail(&id, "网关已停止");
            return;
        }
        let gateway = self.clone();
        self.spawn(async move {
            if let Err(error) = gateway.process(&id).await
                && !*gateway.stopping.borrow()
            {
                gateway.fail(&id, &format!("{error:#}"));
            }
        });
    }
    pub async fn recover(self: &Arc<Self>, id: String) {
        if let Err(error) = self.process(&id).await {
            self.fail(&id, &format!("{error:#}"));
        }
    }
    pub async fn shutdown(&self) {
        let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        while tasks.join_next().await.is_some() {}
    }
    pub fn fail(&self, id: &str, error: &str) {
        let safe = self.sdk.sanitize(error);
        eprintln!("Lark input {id} failed: {safe}");
        let _ = self.store.update(id, |r| {
            if r.session_mapping_version == 2
                && r.thread_state == super::store::ThreadState::AcceptanceUnknown
            {
                r.last_error = Some(safe.clone());
                return;
            }
            r.discard_unsent_responses();
            r.state = State::Delivering;
            r.outcome = Some("failed".into());
            r.notice = Some(format!("ERROR：{safe}\n追踪：{}", &r.id[..12]));
        });
    }
    fn notice(&self, id: &str, text: String) -> anyhow::Result<()> {
        self.store.update(id, |r| {
            r.state = State::Delivering;
            r.outcome = Some("succeeded".into());
            r.notice = Some(text);
        })?;
        Ok(())
    }
    fn typing(self: &Arc<Self>, id: &str) {
        let record = self.store.get(id);
        if record.inbound_thread_id.is_empty()
            || record.reaction_id.is_some()
            || record.state == State::Delivered
        {
            return;
        }
        let gateway = self.clone();
        let receipt = id.to_owned();
        self.spawn(async move {
            if let Ok(reaction) = gateway.sdk.typing(&record.message_id).await {
                let saved = gateway.store.update(&receipt, |r| {
                    r.reaction_id = Some(reaction.clone());
                    // A late API response must re-enter durable cleanup rather than
                    // leave an untracked reaction on an already delivered message.
                    if r.state == State::Delivered {
                        r.state = State::Delivering;
                        r.delivered_at = None;
                    }
                });
                if saved.is_err() {
                    let _ = gateway.sdk.untype(&record.message_id, &reaction).await;
                }
            }
        });
    }
    fn supplement(
        self: &Arc<Self>,
        id: &str,
        round: &str,
        live: &LiveSession,
        recovering: bool,
    ) -> anyhow::Result<()> {
        let owner = live
            .owners
            .get(round)
            .map(|owner| owner.receipt.clone())
            .or_else(|| self.store.round_receipt(&self.store.get(id), round))
            .ok_or_else(|| anyhow::anyhow!("补充已接受，但找不到原执行记录"))?;
        self.store.update(id, |r| {
            r.round_id = Some(round.into());
            r.completion_receipt = Some(owner);
        })?;
        self.notice(id, "已补充到当前执行中".into())?;
        if !recovering {
            self.typing(id);
        }
        Ok(())
    }
    async fn process(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let mut admission = self.store.admission(id).await;
        let Some(mut record) = self.prepare_admission(id).await? else {
            return Ok(());
        };
        // Both live dispatch and recovery order admission, not execution completion.
        // Keep suspended receipts and their guards on the heap.
        let mut parents = Vec::new();
        let mut admitted = HashSet::new();
        let mut blocked = false;
        loop {
            let receipt = record.id.clone();
            let result = if blocked {
                self.store
                    .update(&record.id, |r| {
                        r.last_error = Some("话题首条消息仍待确认；本次暂不提交".into())
                    })
                    .map(|_| ())
            } else if let Some(previous) = self.store.next_predecessor(&record, &admitted) {
                // Edges lead to an older receipt or to a root with no predecessors.
                let previous_admission = self.store.admission(&previous).await;
                let predecessor = self.store.get(&previous);
                let confirmation = if predecessor.message_id == record.root_id
                    && !record.binding.thread_id.is_empty()
                {
                    super::thread::confirm_root_event(self, &previous, &record)
                } else {
                    Ok(())
                };
                match confirmation {
                    Err(error) => Err(error),
                    Ok(()) => {
                        match self.prepare_admission(&previous).await {
                            Ok(Some(prepared)) => {
                                parents.push((record, admission));
                                record = prepared;
                                admission = previous_admission;
                            }
                            result => {
                                blocked = self.complete_predecessor(
                                    &previous,
                                    result.map(|_| ()),
                                    &mut admitted,
                                );
                            }
                        }
                        continue;
                    }
                }
            } else {
                self.admit(&receipt, record).await
            };
            let Some((parent, parent_admission)) = parents.pop() else {
                return result;
            };
            blocked = self.complete_predecessor(&receipt, result, &mut admitted);
            record = parent;
            admission = parent_admission;
        }
    }

    fn complete_predecessor(
        &self,
        id: &str,
        result: anyhow::Result<()>,
        admitted: &mut HashSet<String>,
    ) -> bool {
        if let Err(error) = result {
            self.fail(id, &format!("{error:#}"));
        }
        let record = self.store.get(id);
        let blocked = record.outcome.is_none() && record.state == State::Received;
        if !blocked {
            // In particular a running receipt may still have no outcome. Do not
            // recover it again while admitting the rest of this traversal.
            admitted.insert(id.to_owned());
        }
        blocked
    }

    async fn prepare_admission(&self, id: &str) -> anyhow::Result<Option<Record>> {
        let record = self.store.get(id);
        if record.outcome.is_some() {
            return Ok(None);
        }
        anyhow::ensure!(!*self.stopping.borrow(), "网关已停止");
        // Apply the current policy to both live input and recovered receipts,
        // before creating a thread, opening a session, or executing commands.
        if !self.whitelist.allows_user(&record.binding.user_id) {
            self.notice(id, "权限不足".into())?;
            return Ok(None);
        }
        if let Some(error) = &record.rejection {
            anyhow::bail!("{error}");
        }
        if record.state == State::Received
            && let Some(query) = crate::session_command::parse(&record.text)
        {
            let query = match query {
                Ok(query) => query,
                Err(error) => {
                    self.notice(id, error.to_string())?;
                    return Ok(None);
                }
            };
            let server = crate::app::daemon::discover(&self.home)
                .await?
                .ok_or_else(|| anyhow::anyhow!("服务不可用，请稍后重试"))?;
            let text = query
                .run(
                    &self.home,
                    &server,
                    Some(&record.binding),
                    &self.config.agent_id,
                )
                .await?;
            self.notice(id, text)?;
            return Ok(None);
        }
        if record.session_mapping_version == 2
            && record.inbound_thread_id.is_empty()
            && record.thread_create_attempt.is_none()
        {
            let command = record.text.trim();
            if matches!(command, "/help" | "/session -h" | "/session --help") {
                self.notice(id, thread_help().into())?;
                return Ok(None);
            }
            if let Some(Err(error)) = mode_request(command) {
                self.notice(id, error.to_string())?;
                return Ok(None);
            }
            if command.starts_with('/') && mode_request(command).is_none() {
                self.notice(id, "请在对应话题中发送命令；在话题外发送普通消息会开始新会话。使用 /help 查看帮助。".into())?;
                return Ok(None);
            }
        }
        Ok(Some(record))
    }

    async fn admit(self: &Arc<Self>, id: &str, mut record: Record) -> anyhow::Result<()> {
        let thread_mode = record.session_mapping_version == 2;
        if thread_mode {
            let command = record.text.trim().to_owned();
            record = super::thread::resolve(self, id).await?;
            if command == "/session new" {
                return self.notice(id, "请在话题外发送消息以开始新会话".into());
            }
            if command.starts_with("/session id=") {
                return self.notice(id, "请在对应话题中发送消息以继续会话".into());
            }
        } else {
            anyhow::ensure!(
                record.state != State::Received,
                "旧聊天记录尚未提交；升级后不会自动执行，请发送新的普通消息"
            );
        }
        let key = if thread_mode {
            identity::worker_key(&record.binding, &self.config.agent_id)
        } else {
            identity::session_id(&record.binding)
        };
        let recovering = record.state != State::Received;
        // Download before locking the live session or sampling its active execution.
        // A slow image fetch must not block monitoring or leave the steering target stale.
        let prepared_input = if recovering {
            None
        } else {
            Some(super::content::input(&self.sdk, &record, record.text.clone()).await?)
        };
        let shared = self
            .sessions
            .lock()
            .await
            .entry(key.clone())
            .or_default()
            .clone();
        // Serialize admission only. No lock or queue waits for an agent round to finish.
        let mut live = shared.lock().await;
        anyhow::ensure!(!*self.stopping.borrow(), "网关已停止");
        if live.owners.values().any(|owner| owner.receipt == id) {
            return Ok(());
        }
        anyhow::ensure!(
            identity::owns_session(&record.binding, &record.session_id),
            "Invalid saved Lark session"
        );
        let server = crate::app::daemon::discover(&self.home)
            .await?
            .ok_or_else(|| anyhow::anyhow!("服务不可用；本次不会排队或自动重跑"))?;
        if recovering {
            anyhow::ensure!(
                record.service_instance.as_deref() == Some(&server.instance_id),
                "服务重启，本次不会自动重跑"
            );
        }
        if live.client.is_none() {
            let client =
                Client::open(
                    &self.home,
                    &server,
                    SessionCreateRequest {
                        session_id: None,
                        name: String::new(),
                        target: PlanTarget::Agent {
                            agent_id: self.config.agent_id.clone(),
                        },
                        workspace: Some(self.config.workspace.to_string_lossy().into()),
                        options: Default::default(),
                        channels: vec![fae_agent::ChannelBinding::Lark {
                            app_id: record.binding.app_id.clone(),
                            chat_id: record.binding.chat_id.clone(),
                            thread_id: Some(record.binding.thread_id.clone()),
                        }],
                    },
                    Some(record.session_id.clone()),
                    Some(record.binding.clone()),
                    if recovering {
                        Some(SubscribeRequest {
                            stream_id: Some(record.stream_id.clone().ok_or_else(|| {
                                anyhow::anyhow!("接受状态不确定；本次不会自动重跑")
                            })?),
                            after_seq: None,
                        })
                    } else {
                        None
                    },
                )
                .await?;
            live.client = Some(client);
        }
        if !live.monitoring {
            live.monitoring = true;
            let gateway = self.clone();
            let shared = shared.clone();
            self.spawn(async move {
                gateway.monitor(shared).await;
            });
        }
        let client = live.client.as_mut().unwrap();
        let selected = client.sid().to_string();
        anyhow::ensure!(
            selected == record.session_id,
            "会话不匹配；本次不会自动重跑"
        );
        let ResponsePayload::SessionGet(status) =
            request(client, RequestPayload::SessionGet(Empty {})).await?
        else {
            anyhow::bail!("Invalid session status");
        };
        let busy = status.active_execution.is_some();
        // Status may overtake the local monitor after Finished was buffered by
        // request(). Commit that output and release its slot before idle commands.
        if !busy {
            while !live.owners.is_empty() {
                let message = tokio::time::timeout(
                    Duration::from_secs(2),
                    live.client.as_mut().unwrap().next_connected(),
                )
                .await
                .map_err(|_| anyhow::anyhow!("正在保存上一轮结果，请稍后重试"))??;
                self.ingest(&mut live, &message)?;
            }
        }
        let client = live.client.as_mut().unwrap();
        let command = record.text.trim();
        let requested_mode = if recovering {
            None
        } else {
            match mode_request(command).transpose() {
                Ok(mode) => mode,
                Err(error) => return self.notice(id, error.to_string()),
            }
        };
        if busy && requested_mode.is_some_and(|(mode, _)| mode == AgentMode::Plan) {
            return self.notice(id, "当前执行尚未结束，请在会话空闲后发送 /plan。".into());
        }
        if busy && matches!(command, "/clean" | "/session clean") {
            return self.notice(id, "当前执行尚未结束，请在会话空闲后清理。".into());
        }
        if command == "/stop" {
            // Never replay a cancellation after a crash: a newer round may be running.
            let stopped = if !recovering {
                self.store.update(id, |r| r.state = State::Submitting)?;
                tokio::time::timeout(
                    Duration::from_secs(10),
                    client.stop_round(status.active_execution.clone().map(|id| id.to_string())),
                )
                .await
                .map_err(|_| anyhow::anyhow!("停止状态不确定：服务请求超时"))??
            } else {
                false
            };
            if stopped {
                return self.notice(id, "已请求停止当前执行".into());
            }
            self.store.update(id, |r| {
                r.state = State::Delivering;
                r.outcome = Some("succeeded".into());
            })?;
            return Ok(());
        }
        if !recovering && !busy {
            match command {
                "/help" | "/session -h" | "/session --help" => {
                    return self.notice(id, thread_help().into());
                }
                "/status" | "/session" => {
                    return self.notice(
                        id,
                        format!(
                            "session: {selected}\nstate: {}",
                            if busy { "running" } else { "idle" }
                        ),
                    );
                }
                "/clean" | "/session clean" => {
                    // Save command intent before the destructive operation; never replay it after a crash.
                    self.store.update(id, |r| {
                        r.state = State::Submitting;
                        r.session_id = selected.clone();
                    })?;
                    request(client, RequestPayload::SessionClean(Empty {})).await?;
                    live.client = None;
                    self.store.forget_session_history(&record).await?;
                    return self.notice(
                        id,
                        format!("已清理当前会话的配置、历史和缓存\nsession: {selected}"),
                    );
                }
                value
                    if value.starts_with('/')
                        && requested_mode.is_none()
                        && !value.starts_with("/steer ") =>
                {
                    anyhow::bail!("未知命令或缺少参数，请使用 /help");
                }
                _ => {}
            }
        }
        let permit = if !busy && !recovering {
            Some(
                self.slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| anyhow::anyhow!("当前执行数已达上限，请稍后重试；本次不会排队"))?,
            )
        } else {
            None
        };
        let client = live.client.as_mut().unwrap();
        let steer = if recovering {
            record.completion_receipt.is_some()
        } else {
            busy || command.starts_with("/steer ")
        };
        let mut terminal_only = recovering;
        let (round, outcome) = if recovering {
            accepted_execution(client, id).await?
        } else {
            let text = if let Some(text) = command.strip_prefix("/steer ") {
                anyhow::ensure!(!text.trim().is_empty(), "/steer 需要补充内容");
                text.to_string()
            } else if !busy {
                requested_mode
                    .map_or(&*record.text, |(_, text)| text)
                    .to_string()
            } else {
                record.text.clone()
            };
            let mut input = prepared_input.unwrap();
            if let Some(ContentBlock::Text { text: input_text }) = input.first_mut() {
                *input_text = text;
            }
            let payload = if steer {
                let execution_id = status
                    .active_execution
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("没有可补充的执行"))?;
                RequestPayload::SessionExecutionSteer(ExecutionSteerRequest {
                    execution_id,
                    input,
                })
            } else {
                RequestPayload::SessionExecutionStart(ExecutionStartRequest {
                    input,
                    target: None,
                    workspace: None,
                    options: Some(ExecutionOptions {
                        mode: requested_mode.map(|(mode, _)| mode),
                    }),
                })
            };
            // Persist the explicit operation choice before sending, so recovery never changes start into steer.
            let completion = if steer {
                status
                    .active_execution
                    .as_ref()
                    .and_then(|round| self.store.round_receipt(&record, round.as_str()))
            } else {
                None
            };
            anyhow::ensure!(
                !steer || completion.is_some(),
                "找不到原执行记录，补充未发送"
            );
            self.store.update(id, |r| {
                r.session_id = selected.clone();
                r.stream_id = Some(client.stream.clone());
                r.service_instance = Some(server.instance_id.clone());
                r.state = State::Submitting;
                r.completion_receipt = completion.clone();
            })?;
            match tokio::time::timeout(
                Duration::from_secs(10),
                client.request_with_id(payload, RequestId::new(id.to_string())?),
            )
            .await
            {
                Ok(Ok(ResponsePayload::SessionExecutionStart(accepted))) => {
                    (accepted.execution_id.to_string(), None)
                }
                Ok(Ok(ResponsePayload::SessionExecutionSteer(accepted))) => {
                    (accepted.execution_id.to_string(), None)
                }
                _ => {
                    // Query only; no automatic resubmission after an ambiguous transport failure.
                    if client.reattach().await.is_err() {
                        self.store
                            .update(id, |r| r.state = State::AcceptanceUnknown)?;
                        anyhow::bail!("输入未确认；本次不会自动重跑");
                    }
                    terminal_only = true;
                    self.resume_owners(&mut live).await?;
                    match accepted_execution(live.client.as_mut().unwrap(), id).await {
                        Ok(accepted) => accepted,
                        Err(error) => {
                            self.store
                                .update(id, |r| r.state = State::AcceptanceUnknown)?;
                            return Err(error);
                        }
                    }
                }
            }
        };
        if steer {
            return self.supplement(id, &round, &live, recovering);
        }
        self.store.update(id, |r| {
            r.round_id = Some(round.clone());
            r.state = State::Running;
        })?;
        if let Some(outcome) = outcome {
            return self.save_terminal(id, &round, outcome);
        }
        // A recovered steering receipt needs no execution slot. Reserve a slot
        // only after acceptance identifies a round whose output we must monitor.
        let permit = match permit {
            Some(permit) => permit,
            None if recovering => self
                .slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| anyhow::anyhow!("执行数已达上限，无法恢复本次输出"))?,
            None => anyhow::bail!("会话刚刚结束；请重新发送，本次不会排队"),
        };
        live.owners.insert(
            round,
            Owner {
                receipt: id.into(),
                _permit: permit,
                terminal_only,
            },
        );
        // Thread creation already shows Typing; react only to inputs received inside a thread.
        // Feedback never delays admission or steering.
        if !recovering {
            self.typing(id);
        }
        Ok(())
    }
    async fn monitor(self: Arc<Self>, shared: Arc<Mutex<LiveSession>>) {
        let mut idle = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        loop {
            tick.tick().await;
            let mut live = shared.lock().await;
            if *self.stopping.borrow() {
                live.owners.clear();
                live.client = None;
                live.monitoring = false;
                return;
            }
            if live.owners.is_empty() {
                if idle.elapsed().as_secs() >= self.config.execution.session_idle_secs {
                    if let Some(client) = &mut live.client {
                        let _ = client.close().await;
                    }
                    live.client = None;
                    live.monitoring = false;
                    return;
                }
            } else {
                idle = tokio::time::Instant::now();
            }
            let Some(client) = &mut live.client else {
                continue;
            };
            // Transport::receive is cancellation safe. Bound the read so admission can
            // use this same connection while the model is waiting or streaming.
            let message = match tokio::time::timeout(
                Duration::from_millis(50),
                client.next_connected(),
            )
            .await
            {
                Err(_) => continue,
                Ok(Ok(message)) => message,
                Ok(Err(error)) => {
                    let reattached = client.reattach().await;
                    if *self.stopping.borrow() {
                        continue;
                    }
                    if reattached.is_ok() {
                        if let Err(error) = self.resume_owners(&mut live).await {
                            eprintln!("Lark execution recovery: {error:#}");
                        }
                        continue;
                    }
                    for (_, owner) in live.owners.drain() {
                        self.fail(&owner.receipt, &format!("{error:#}"));
                    }
                    live.client = None;
                    live.monitoring = false;
                    return;
                }
            };
            if let Err(error) = self.ingest(&mut live, &message) {
                if *self.stopping.borrow() {
                    continue;
                }
                for (_, owner) in live.owners.drain() {
                    self.fail(&owner.receipt, &format!("无法保存执行输出：{error}"));
                }
                live.client = None;
                live.monitoring = false;
                return;
            }
        }
    }
    fn ingest(&self, live: &mut LiveSession, message: &Message) -> anyhow::Result<()> {
        let round = match &message.payload {
            MessagePayload::Event(EventPayload::OutputDelta(delta)) => delta.execution_id.as_str(),
            MessagePayload::Event(EventPayload::ExecutionFinished(finished)) => {
                finished.execution_id.as_str()
            }
            _ => return Ok(()),
        };
        if let Some(owner) = live.owners.get(round) {
            let finished = matches!(
                message.payload,
                MessagePayload::Event(EventPayload::ExecutionFinished(_))
            );
            if owner.terminal_only && !finished {
                return Ok(());
            }
            self.store.update(&owner.receipt, |r| {
                output::ingest(r, message);
                if let Some(text) = &r.notice {
                    r.notice = Some(self.sdk.sanitize(text));
                }
            })?;
            if finished {
                live.owners.remove(round);
            }
        }
        Ok(())
    }
    async fn resume_owners(&self, live: &mut LiveSession) -> anyhow::Result<()> {
        let client = live.client.as_mut().unwrap();
        let active = client.active();
        let mut finished = Vec::new();
        for (round, owner) in &mut live.owners {
            owner.terminal_only = true;
            if active.as_ref() != Some(round) {
                finished.push((round.clone(), owner.receipt.clone()));
            }
        }
        for (round, receipt) in finished {
            let (accepted, outcome) = accepted_execution(client, &receipt).await?;
            anyhow::ensure!(accepted == round, "恢复的执行 ID 不匹配");
            if let Some(outcome) = outcome {
                self.save_terminal(&receipt, &round, outcome)?;
                live.owners.remove(&round);
            }
        }
        Ok(())
    }

    fn save_terminal(
        &self,
        receipt: &str,
        round: &str,
        outcome: fae_agent::ExecutionOutcome,
    ) -> anyhow::Result<()> {
        self.store.update(receipt, |r| {
            output::recover_terminal(r, round, outcome);
            if let Some(text) = &r.notice {
                r.notice = Some(self.sdk.sanitize(text));
            }
        })?;
        Ok(())
    }
}
async fn request(client: &mut Client, message: RequestPayload) -> anyhow::Result<ResponsePayload> {
    tokio::time::timeout(Duration::from_secs(10), client.request(message))
        .await
        .map_err(|_| anyhow::anyhow!("接受状态不确定：服务请求超时"))?
}
async fn accepted_execution(
    client: &mut Client,
    id: &str,
) -> anyhow::Result<(String, Option<fae_agent::ExecutionOutcome>)> {
    let ResponsePayload::SessionExecutionGet(result) = request(
        client,
        RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: None,
            input_request_id: Some(RequestId::new(id.to_string())?),
        }),
    )
    .await?
    else {
        anyhow::bail!("Invalid acceptance response");
    };
    let fact = result
        .acceptance
        .ok_or_else(|| anyhow::anyhow!("接受状态不确定"))?;
    anyhow::ensure!(
        fact.certainty == AcceptanceCertainty::Known,
        "输入未确认；本次不会自动重跑"
    );
    Ok((
        fact.execution_id
            .ok_or_else(|| anyhow::anyhow!("缺少执行 ID"))?
            .to_string(),
        fact.outcome,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_host::LarkPrincipal as SessionBinding;
    use serde_json::json;

    fn feedback_gateway(base: String) -> Arc<Gateway> {
        let home = std::env::temp_dir().join(format!("fae-feedback-{}", wd_tools::uuid::v4()));
        std::fs::create_dir_all(&home).unwrap();
        let config: Config = serde_json::from_value(json!({
            "version":1,"app_id":"app","app_secret":"secret","tenant_key":"tenant",
            "agent_id":"fae","workspace":home
        }))
        .unwrap();
        let (_, stopping) = watch::channel(false);
        Arc::new(Gateway {
            home: home.clone(),
            config: config.clone(),
            whitelist: super::super::whitelist::Policy::new(config.user_id_whitelist.clone()),
            store: Arc::new(Store::open(&home, 7).unwrap()),
            sdk: Sdk::for_test(config, base),
            stopping,
            slots: Arc::new(Semaphore::new(1)),
            sessions: Mutex::new(HashMap::new()),
            tasks: std::sync::Mutex::new(tokio::task::JoinSet::new()),
        })
    }

    fn feedback_record(message: &str) -> Record {
        let binding: SessionBinding = serde_json::from_value(json!({
            "session_mapping_version":2,"thread_id":"omt_feedback","channel":"lark",
            "app_id":"app","tenant_key":"tenant","user_id":"ou_user",
            "chat_type":"p2p","chat_id":"chat"
        }))
        .unwrap();
        let mut record = Record::new(
            identity::receipt_id("app", "tenant", message),
            "omt_feedback".into(),
            binding,
            message.into(),
            "input".into(),
            None,
        );
        record.service_instance = Some("service".into());
        record.stream_id = Some("stream".into());
        record
    }

    #[tokio::test]
    async fn recovery_drains_backlog_with_a_late_root_and_live_dispatch() {
        let gateway = feedback_gateway("http://127.0.0.1:1".into());
        // A live owner has no outcome yet; walking the backlog must not
        // resubmit it or keep choosing it as the oldest predecessor.
        let mut running = feedback_record("om_running");
        running.state = State::Running;
        running.round_id = Some("running".into());
        let running_id = running.id.clone();
        let key = identity::worker_key(&running.binding, &gateway.config.agent_id);
        assert!(gateway.store.insert(running).unwrap());
        gateway.sessions.lock().await.insert(
            key,
            Arc::new(Mutex::new(LiveSession {
                owners: HashMap::from([(
                    "running".into(),
                    Owner {
                        receipt: running_id.clone(),
                        _permit: gateway.slots.clone().try_acquire_owned().unwrap(),
                        terminal_only: false,
                    },
                )]),
                ..Default::default()
            })),
        );
        let mut followups = Vec::new();
        for index in 0..128 {
            let mut record = feedback_record(&format!("om_followup_{index}"));
            record.root_id = "om_late_root".into();
            record.text = "/session new".into();
            followups.push(record.id.clone());
            assert!(gateway.store.insert(record).unwrap());
        }
        let mut root = feedback_record("om_late_root");
        root.binding.thread_id.clear();
        root.inbound_thread_id.clear();
        root.session_id.clear();
        root.thread_state = super::super::store::ThreadState::Unresolved;
        root.text = "/help".into();
        let root_id = root.id.clone();
        assert!(gateway.store.insert(root).unwrap());

        let newest = followups.last().unwrap().clone();
        gateway.dispatch(newest.clone());
        tokio::time::timeout(Duration::from_secs(10), async {
            gateway.recover(newest).await;
            gateway.shutdown().await;
        })
        .await
        .unwrap();
        let root = gateway.store.get(&root_id);
        assert_eq!(root.binding.thread_id, "omt_feedback");
        assert_eq!(root.notice.as_deref(), Some(thread_help()));
        let running = gateway.store.get(&running_id);
        assert!(running.state == State::Running && running.outcome.is_none());
        for id in followups {
            let record = gateway.store.get(&id);
            assert_eq!(record.outcome.as_deref(), Some("succeeded"));
            assert!(record.notice.unwrap().contains("请在话题外"));
            assert!(record.last_error.is_none());
        }
        std::fs::remove_dir_all(&gateway.home).unwrap();
    }

    #[tokio::test]
    async fn received_predecessor_defers_later_receipts_and_recovery_can_resume() {
        let gateway = feedback_gateway("http://127.0.0.1:1".into());
        let mut first = feedback_record("om_first");
        first.rejection = Some("invalid input".into());
        let first_id = first.id.clone();
        assert!(gateway.store.insert(first).unwrap());
        let first_path = gateway.home.join(format!("lark/records/{first_id}.json"));
        // Force the predecessor's failure receipt to remain Received until the
        // store can write it again. Later receipts must not overtake it.
        let backup = first_path.with_extension("bak");
        std::fs::rename(&first_path, &backup).unwrap();
        std::fs::create_dir(&first_path).unwrap();
        let mut later = Vec::new();
        for message in ["om_second", "om_third"] {
            let mut record = feedback_record(message);
            record.text = "/session new".into();
            later.push(record.id.clone());
            assert!(gateway.store.insert(record).unwrap());
        }
        gateway.recover(later[1].clone()).await;
        assert!(gateway.store.get(&first_id).outcome.is_none());
        for id in &later {
            let record = gateway.store.get(id);
            assert!(record.state == State::Received && record.outcome.is_none());
        }
        assert!(
            gateway
                .store
                .get(&later[1])
                .last_error
                .unwrap()
                .contains("暂不提交")
        );

        std::fs::remove_dir(&first_path).unwrap();
        std::fs::rename(&backup, &first_path).unwrap();
        gateway.recover(later[1].clone()).await;
        assert_eq!(
            gateway.store.get(&first_id).outcome.as_deref(),
            Some("failed")
        );
        for id in later {
            assert_eq!(gateway.store.get(&id).outcome.as_deref(), Some("succeeded"));
        }
        std::fs::remove_dir_all(&gateway.home).unwrap();
    }

    #[test]
    fn failure_discards_partial_answer_and_preserves_existing_delivery_metadata() {
        let gateway = feedback_gateway("http://127.0.0.1:1".into());
        let mut record = feedback_record("om_failed");
        let mut partial = super::super::card::Card::new("partial".into());
        partial.text = "未完成正文".into();
        record.responses.push(partial.clone());
        let mut delivered = partial.clone();
        delivered.reply_id = Some("om_existing".into());
        delivered.closed = true;
        record.responses.push(delivered);
        let id = record.id.clone();
        gateway.store.insert(record).unwrap();
        gateway.fail(&id, "service disconnected");
        let saved = gateway.store.get(&id);
        assert_eq!(saved.outcome.as_deref(), Some("failed"));
        assert!(saved.notice.unwrap().contains("service disconnected"));
        assert_eq!(saved.responses.len(), 1);
        assert_eq!(saved.responses[0].reply_id.as_deref(), Some("om_existing"));
        let mut uncertain = partial;
        uncertain.reply_attempt = Some(1);
        gateway
            .store
            .update(&id, |r| r.responses = vec![uncertain])
            .unwrap();
        gateway.fail(&id, "again");
        assert_eq!(gateway.store.get(&id).responses.len(), 1);
        std::fs::remove_dir_all(&gateway.home).unwrap();
    }

    #[tokio::test]
    async fn shutdown_preserves_running_receipt_and_recovered_owner_uses_terminal_result() {
        let mut gateway = feedback_gateway("http://127.0.0.1:1".into());
        let (shutdown, stopping) = watch::channel(false);
        Arc::get_mut(&mut gateway).unwrap().stopping = stopping;
        let mut record = feedback_record("om_recover");
        let round = fae_agent::ExecutionId::new("running").unwrap();
        record.round_id = Some(round.to_string());
        record.state = State::Running;
        let id = record.id.clone();
        gateway.store.insert(record).unwrap();
        let owner = |terminal_only| Owner {
            receipt: id.clone(),
            _permit: gateway.slots.clone().try_acquire_owned().unwrap(),
            terminal_only,
        };
        let shared = Arc::new(Mutex::new(LiveSession {
            owners: HashMap::from([(round.to_string(), owner(false))]),
            monitoring: true,
            ..Default::default()
        }));
        shutdown.send(true).unwrap();
        gateway.clone().monitor(shared.clone()).await;
        let mut live = shared.lock().await;
        assert!(live.owners.is_empty());
        let saved = gateway.store.get(&id);
        assert!(saved.state == State::Running);
        assert!(saved.outcome.is_none());

        live.owners.insert(round.to_string(), owner(true));
        let event = |seq, payload| {
            Message::event(
                fae_agent::SessionId::new("omt_feedback").unwrap(),
                "stream".into(),
                seq,
                None,
                payload,
            )
            .unwrap()
        };
        gateway
            .ingest(
                &mut live,
                &event(
                    1,
                    EventPayload::OutputDelta(OutputDelta {
                        execution_id: round.clone(),
                        invocation_id: fae_agent::InvocationId::new("model").unwrap(),
                        output_id: "output".into(),
                        source: OutputSource::Model,
                        content: crate::app::client::text_content("intermediate"),
                    }),
                ),
            )
            .unwrap();
        assert!(gateway.store.get(&id).responses.is_empty());
        gateway
            .ingest(
                &mut live,
                &event(
                    2,
                    EventPayload::ExecutionFinished(ExecutionFinished {
                        execution_id: round,
                        outcome: fae_agent::ExecutionOutcome::Succeeded {
                            result: crate::app::client::text_content("final answer"),
                        },
                    }),
                ),
            )
            .unwrap();
        let saved = gateway.store.get(&id);
        assert!(saved.state == State::Delivering);
        assert_eq!(saved.responses[0].text, "final answer");
        assert!(live.owners.is_empty());
        std::fs::remove_dir_all(&gateway.home).unwrap();
    }

    #[tokio::test]
    async fn whitelist_denial_replies_without_thread_or_agent_admission() {
        let (base, requests, task) = super::super::sdk::tests::mock(|path, body| {
            assert!(path.ends_with("/reply"));
            assert_eq!(body["msg_type"], "text");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(body["content"].as_str().unwrap())
                    .unwrap()["text"],
                "权限不足"
            );
            json!({"code":0,"data":{"message_id":"om_denied_reply",
                "chat_id":"chat","thread_id":"omt_feedback","root_id":"om_root"}})
        })
        .await;
        let gateway = feedback_gateway(base);
        std::fs::write(
            gateway.home.join("lark.config"),
            serde_json::to_vec(&gateway.config).unwrap(),
        )
        .unwrap();
        gateway
            .whitelist
            .update(
                &gateway.home,
                &super::super::whitelist::Update::Set(vec!["ou_other".into()]),
            )
            .unwrap();
        // These receipts have no saved rejection: recovery must enforce the
        // current whitelist before accepting input under an older policy.
        for (index, text, in_thread) in [
            (0, "hello", false),
            (1, "/help", false),
            (2, "/clean", true),
            (3, "/steer update", true),
        ] {
            let mut record = feedback_record(&format!("om_denied_{index}"));
            record.text = text.into();
            if !in_thread {
                record.binding.thread_id.clear();
                record.session_id.clear();
                record.inbound_thread_id.clear();
                record.thread_state = super::super::store::ThreadState::Unresolved;
            }
            let id = record.id.clone();
            gateway.store.insert(record).unwrap();
            gateway.recover(id.clone()).await;
            let saved = gateway.store.get(&id);
            assert_eq!(saved.notice.as_deref(), Some("权限不足"));
            assert!(saved.round_id.is_none());
            assert!(saved.thread_create_attempt.is_none());
            assert!(saved.reaction_id.is_none());
            assert!(gateway.sessions.lock().await.is_empty());
            super::super::card::Writer {
                sdk: gateway.sdk.clone(),
                store: gateway.store.clone(),
            }
            .flush(&id)
            .await
            .unwrap();
            assert!(gateway.store.get(&id).state == State::Delivered);
        }
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _)| path.ends_with("/reply"))
                .count(),
            4
        );
        // The same gateway must admit newly allowed users and reject them again
        // after removal, including receipts restored from disk.
        for (index, update, expected) in [
            (
                0,
                super::super::whitelist::Update::Add(vec!["ou_user".into()]),
                thread_help(),
            ),
            (
                1,
                super::super::whitelist::Update::Remove(vec!["ou_user".into()]),
                "权限不足",
            ),
        ] {
            let mut record = feedback_record(&format!("om_policy_change_{index}"));
            record.text = "/help".into();
            record.binding.thread_id.clear();
            record.session_id.clear();
            record.inbound_thread_id.clear();
            record.thread_state = super::super::store::ThreadState::Unresolved;
            let id = record.id.clone();
            gateway.store.insert(record).unwrap();
            gateway.whitelist.update(&gateway.home, &update).unwrap();
            gateway.recover(id.clone()).await;
            assert_eq!(gateway.store.get(&id).notice.as_deref(), Some(expected));
            assert!(gateway.sessions.lock().await.is_empty());
        }
        task.abort();
        std::fs::remove_dir_all(&gateway.home).unwrap();
    }

    #[tokio::test]
    async fn late_typing_response_reenters_durable_cleanup() {
        let receipt = Arc::new(std::sync::Mutex::new(None::<(Arc<Store>, String)>));
        let callback = receipt.clone();
        let (base, _, task) = super::super::sdk::tests::mock(move |path, _| {
            if path.ends_with("/reactions") {
                let saved = callback.lock().unwrap();
                let (store, id) = saved.as_ref().unwrap();
                store
                    .update(id, |r| {
                        r.state = State::Delivered;
                        r.delivered_at = Some(1);
                    })
                    .unwrap();
                json!({"code":0,"data":{"reaction_id":"late"}})
            } else {
                assert!(path.ends_with("/reactions/late"));
                json!({"code":0})
            }
        })
        .await;
        let gateway = feedback_gateway(base);
        let mut record = feedback_record("om_late");
        record.outcome = Some("succeeded".into());
        record.state = State::Delivering;
        let id = record.id.clone();
        gateway.store.insert(record).unwrap();
        *receipt.lock().unwrap() = Some((gateway.store.clone(), id.clone()));
        gateway.typing(&id);
        gateway.shutdown().await;
        let saved = gateway.store.get(&id);
        assert!(saved.state == State::Delivering);
        assert_eq!(saved.reaction_id.as_deref(), Some("late"));
        let writer = super::super::card::Writer {
            sdk: gateway.sdk.clone(),
            store: gateway.store.clone(),
        };
        writer.flush(&id).await.unwrap();
        assert!(gateway.store.get(&id).state == State::Delivered);
        assert!(gateway.store.get(&id).reaction_id.is_none());
        task.abort();
        std::fs::remove_dir_all(&gateway.home).unwrap();
    }

    #[tokio::test]
    async fn supplement_reaction_waits_for_final_delivery_and_survives_restart() {
        let mut deletion_failed = false;
        let (base, requests, task) = super::super::sdk::tests::mock(move |path, body| {
            if path.ends_with("/om_follow/reactions") {
                assert_eq!(body["reaction_type"]["emoji_type"], "Typing");
                json!({"code":0,"data":{"reaction_id":"reaction"}})
            } else if path.ends_with("/reactions/reaction") {
                if !deletion_failed {
                    deletion_failed = true;
                    json!({"code":99991400,"msg":"temporary failure"})
                } else {
                    json!({"code":0})
                }
            } else if path.ends_with("/reply") {
                assert_eq!(body["reply_in_thread"], true);
                json!({"code":0,"data":{"message_id":"om_reply","thread_id":"omt_feedback","chat_id":"chat","root_id":"om_parent"}})
            } else {
                panic!("Unexpected feedback request: {path}");
            }
        }).await;
        let gateway = feedback_gateway(base);
        let mut parent = feedback_record("om_parent");
        parent.round_id = Some("round".into());
        parent.state = State::Running;
        let parent_id = parent.id.clone();
        gateway.store.insert(parent).unwrap();
        let follow = feedback_record("om_follow");
        let id = follow.id.clone();
        gateway.store.insert(follow).unwrap();
        gateway
            .supplement(&id, "round", &LiveSession::default(), false)
            .unwrap();
        gateway.shutdown().await;
        assert_eq!(
            gateway.store.get(&id).reaction_id.as_deref(),
            Some("reaction")
        );
        let writer = super::super::card::Writer {
            sdk: gateway.sdk.clone(),
            store: gateway.store.clone(),
        };
        writer.flush(&id).await.unwrap();
        let saved = gateway.store.get(&id);
        assert!(saved.notice_sent);
        assert!(saved.state == State::Delivering);
        assert_eq!(
            saved.completion_receipt.as_deref(),
            Some(parent_id.as_str())
        );
        assert_eq!(saved.reaction_id.as_deref(), Some("reaction"));
        let restarted = super::super::card::Writer {
            sdk: gateway.sdk.clone(),
            store: Arc::new(Store::open(&gateway.home, 7).unwrap()),
        };
        restarted.flush(&id).await.unwrap();
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with("/reactions/reaction"))
                .count(),
            0
        );
        restarted
            .store
            .update(&parent_id, |r| {
                r.state = State::Delivering;
                r.outcome = Some("succeeded".into());
                r.notice = Some("最终答复".into());
            })
            .unwrap();
        restarted.flush(&parent_id).await.unwrap();
        assert!(restarted.flush(&id).await.is_err());
        assert_eq!(
            restarted.store.get(&id).reaction_id.as_deref(),
            Some("reaction")
        );
        restarted.flush(&id).await.unwrap();
        assert!(restarted.store.get(&id).state == State::Delivered);
        assert!(restarted.store.get(&id).reaction_id.is_none());
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with("/om_follow/reply"))
                .count(),
            1
        );
        task.abort();
        std::fs::remove_dir_all(&gateway.home).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn idle_thread_commands_preserve_binding_and_clean_connections() {
        let home = std::env::temp_dir().join(format!("fae-lark-commands-{}", wd_tools::uuid::v4()));
        std::fs::create_dir_all(&home).unwrap();
        let home = home.canonicalize().unwrap();
        crate::server::init::initialize(
            &home,
            &fae_agent::protocol::InitializeRequest {
                agent_id: "fae".into(),
                model: "unused".into(),
                force: false,
            },
        )
        .await
        .unwrap();
        std::fs::write(home.join("agents/fae_prompt.txt"), "Test agent.").unwrap();
        Config::init(&home, home.clone(), false).unwrap();
        let mut config: Config =
            serde_json::from_slice(&std::fs::read(home.join("lark.config")).unwrap()).unwrap();
        config.app_id = "test".into();
        config.app_secret = "unused".into();
        config.tenant_key = "tenant".into();
        std::fs::write(
            home.join("lark.config"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let server_home = home.clone();
        let server = tokio::spawn(async move {
            crate::server::run(server_home, "127.0.0.1".parse().unwrap(), port).await
        });
        let service = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                // Wait for publication before discovery probes the service lock;
                // otherwise this test can acquire it before the spawned server.
                if crate::app::daemon::read_config(&home).is_ok() {
                    if let Ok(Some(service)) = crate::app::daemon::discover(&home).await {
                        break service;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let (shutdown, stopping) = watch::channel(false);
        let gateway = Arc::new(Gateway {
            home: home.clone(),
            config: config.clone(),
            whitelist: super::super::whitelist::Policy::new(config.user_id_whitelist.clone()),
            store: Arc::new(Store::open(&home, 7).unwrap()),
            sdk: Sdk::for_test(config, "http://127.0.0.1:1".into()),
            stopping,
            slots: Arc::new(Semaphore::new(1)),
            sessions: Mutex::new(HashMap::new()),
            tasks: std::sync::Mutex::new(tokio::task::JoinSet::new()),
        });
        let binding = SessionBinding {
            session_mapping_version: 2,
            thread_id: "omt_commands".into(),
            channel: "lark".into(),
            app_id: "test".into(),
            tenant_key: "tenant".into(),
            user_id: "ou_alice".into(),
            chat_type: "p2p".into(),
            chat_id: "chat".into(),
        };
        let original = identity::session_id(&binding);
        let submit = |message: &'static str, text: String| {
            let gateway = gateway.clone();
            let binding = binding.clone();
            async move {
                let id = identity::receipt_id("test", "tenant", message);
                gateway
                    .store
                    .insert(Record::new(
                        id.clone(),
                        identity::session_id(&binding),
                        binding,
                        message.into(),
                        text,
                        None,
                    ))
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(5), gateway.process(&id))
                    .await
                    .unwrap()
                    .unwrap();
                gateway.store.get(&id).notice.unwrap_or_default()
            }
        };
        assert!(submit("help", "/help".into()).await.contains("/steer"));
        assert!(submit("status", "/status".into()).await.contains(&original));
        assert!(
            submit("new", "/session new".into())
                .await
                .contains("话题外")
        );
        assert!(
            submit("selected", "/session".into())
                .await
                .contains(&original)
        );
        assert!(submit("clean", "/clean".into()).await.contains(&original));
        let previous = identity::receipt_id("test", "tenant", "help");
        assert!(gateway.store.get(&previous).text.is_empty());
        assert!(gateway.store.get(&previous).notice.is_none());
        let stored: serde_json::Value = serde_json::from_slice(
            &std::fs::read(home.join(format!("lark/records/{previous}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["text"], "");
        assert!(stored["notice"].is_null());
        // Clean terminates the actor; the following status must open a fresh connection.
        assert!(
            submit("after-clean", "/status".into())
                .await
                .contains(&original)
        );
        assert!(
            submit("switch", format!("/session id={original}"))
                .await
                .contains("对应话题")
        );
        assert!(
            submit("after-switch", "/status".into())
                .await
                .contains(&original)
        );
        let occupied = gateway.slots.clone().try_acquire_owned().unwrap();
        assert!(submit("stop-idle", "/stop".into()).await.is_empty());
        let stopped = gateway
            .store
            .get(&identity::receipt_id("test", "tenant", "stop-idle"));
        assert_eq!(stopped.outcome.as_deref(), Some("succeeded"));
        assert!(stopped.round_id.is_none());
        assert!(stopped.responses.is_empty());
        assert!(
            submit("after-stop-idle", "/status".into())
                .await
                .contains("idle")
        );
        let blocked = identity::receipt_id("test", "tenant", "blocked");
        gateway
            .store
            .insert(Record::new(
                blocked.clone(),
                original.clone(),
                binding.clone(),
                "blocked".into(),
                "must not queue".into(),
                None,
            ))
            .unwrap();
        gateway.dispatch(blocked.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            while gateway.store.get(&blocked).outcome.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            gateway.store.get(&blocked).outcome.as_deref(),
            Some("failed")
        );
        assert!(
            gateway
                .store
                .get(&blocked)
                .notice
                .unwrap()
                .contains("不会排队")
        );
        drop(occupied);
        assert!(
            submit("after-rejection", "/status".into())
                .await
                .contains("idle")
        );
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), gateway.shutdown())
            .await
            .unwrap();
        crate::app::client::control(
            &home,
            &service,
            fae_agent::protocol::RequestPayload::EngineShutdown(fae_agent::protocol::Empty {}),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(gateway);
        std::fs::remove_dir_all(home).unwrap();
    }
}
