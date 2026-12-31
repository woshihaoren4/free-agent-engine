use std::path::{Component, Path, PathBuf};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock, Weak},
};

use fae_agent::{Event, EventType, RuntimeSelectExec, TaskError, TaskReq, TaskResp, TaskType};
pub use fae_agent::{
    SessionMessage, SessionMessageRole, SessionQuery, SessionRequest, SessionResponse,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use wd_tools::channel::{Channel, Receiver, Sender};

pub const FAE_HOST_ENV: &str = "FAE_HOST";
pub const DEFAULT_FAE_HOST_DIR: &str = ".fae";

mod management;
pub use management::*;

type HistoryLock = tokio::sync::Mutex<()>;

fn history_lock(path: &Path) -> Arc<HistoryLock> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<HistoryLock>>>> = OnceLock::new();
    let mut locks = LOCKS.get_or_init(Mutex::default).lock().unwrap();
    locks.retain(|_, lock| lock.strong_count() != 0);
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(HistoryLock::default());
    locks.insert(path.to_owned(), Arc::downgrade(&lock));
    lock
}

#[derive(Debug)]
pub struct SessionRuntime {
    host_dir: PathBuf,
    event_sender: Sender<Event>,
    event_receiver: Receiver<Event>,
    management_host: Option<Weak<dyn SessionManagementHost>>,
}

impl Default for SessionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRuntime {
    pub const ID: &'static str = "session_default";

    pub fn new() -> Self {
        Self::with_host_dir(default_fae_host())
    }

    pub fn with_host_dir(host_dir: impl Into<PathBuf>) -> Self {
        let (event_sender, event_receiver) = Channel::new(1024);
        Self {
            host_dir: host_dir.into(),
            event_sender,
            event_receiver,
            management_host: None,
        }
    }

    pub fn host_dir(&self) -> &Path {
        &self.host_dir
    }

    pub fn with_management_host(mut self, host: Weak<dyn SessionManagementHost>) -> Self {
        self.management_host = Some(host);
        self
    }

    pub fn session_path(
        &self,
        agent_id: &str,
        user_id: &str,
        session_id: &str,
    ) -> fae_agent::Result<PathBuf> {
        validate_path_segment("agent_id", agent_id)?;
        validate_path_segment("user_id", user_id)?;
        validate_path_segment("session_id", session_id)?;

        Ok(self
            .host_dir
            .join("session")
            .join(agent_id)
            .join(user_id)
            .join(format!("{session_id}.jsonl")))
    }

    pub async fn add(
        &self,
        agent_id: &str,
        user_id: &str,
        session_id: &str,
        messages: &[SessionMessage],
    ) -> fae_agent::Result<SessionResponse> {
        let path = self.session_path(agent_id, user_id, session_id)?;
        let lock = history_lock(&path);
        let _guard = lock.lock().await;
        let mut known = HashSet::new();
        let has_callbacks = messages
            .iter()
            .any(|message| message.role == SessionMessageRole::SubAgent);
        if has_callbacks {
            match tokio::fs::File::open(&path).await {
                Ok(file) => {
                    let mut lines = BufReader::new(file).lines();
                    while let Some(line) = lines.next_line().await.map_err(anyhow::Error::from)? {
                        if let Ok(message) = serde_json::from_str::<SessionMessage>(&line)
                            && let Some(callback) = message.callback()
                        {
                            known.insert(callback.callback_id);
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(anyhow::Error::from(error).into()),
            }
        }
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(anyhow::Error::from)?;
        }

        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(anyhow::Error::from)?;

        let mut added = 0;
        for message in messages {
            if let Some(callback) = message.callback()
                && !known.insert(callback.callback_id)
            {
                continue;
            }
            let mut line = serde_json::to_vec(message).map_err(anyhow::Error::from)?;
            line.push(b'\n');
            file.write_all(&line).await.map_err(anyhow::Error::from)?;
            added += 1;
        }

        file.flush().await.map_err(anyhow::Error::from)?;
        if has_callbacks {
            file.sync_data().await.map_err(anyhow::Error::from)?;
        }

        Ok(SessionResponse::Added { path, added })
    }

    pub async fn clear_callback_messages(
        &self,
        agent_id: &str,
        user_id: &str,
        session_id: &str,
        callbacks: HashSet<fae_agent::RequestId>,
    ) -> fae_agent::Result<()> {
        let path = self.session_path(agent_id, user_id, session_id)?;
        let lock = history_lock(&path);
        let _guard = lock.lock().await;
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            use std::io::{BufRead, BufReader, Write};
            let file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
            for line in BufReader::new(file).split(b'\n') {
                let line = line?;
                if serde_json::from_slice::<SessionMessage>(&line)
                    .ok()
                    .and_then(|message| message.callback())
                    .is_some_and(|callback| callbacks.contains(&callback.callback_id))
                {
                    continue;
                }
                temp.write_all(&line)?;
                temp.write_all(b"\n")?;
            }
            temp.as_file().sync_all()?;
            temp.persist(path)?;
            Ok(())
        })
        .await
        .map_err(anyhow::Error::from)??;
        Ok(())
    }

    pub async fn delete(
        &self,
        agent_id: &str,
        user_id: &str,
        session_id: &str,
    ) -> fae_agent::Result<SessionResponse> {
        let path = self.session_path(agent_id, user_id, session_id)?;
        let lock = history_lock(&path);
        let _guard = lock.lock().await;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(SessionResponse::Deleted {
                path,
                existed: true,
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok(SessionResponse::Deleted {
                    path,
                    existed: false,
                })
            }
            Err(err) => Err(anyhow::Error::from(err).into()),
        }
    }

    pub async fn query(
        &self,
        agent_id: &str,
        user_id: &str,
        session_id: &str,
    ) -> fae_agent::Result<SessionResponse> {
        self.query_page(agent_id, user_id, session_id, None, None)
            .await
    }

    pub async fn query_page(
        &self,
        agent_id: &str,
        user_id: &str,
        session_id: &str,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> fae_agent::Result<SessionResponse> {
        self.query_history(agent_id, user_id, session_id, limit, offset, false)
            .await
    }

    pub async fn query_history(
        &self,
        agent_id: &str,
        user_id: &str,
        session_id: &str,
        limit: Option<usize>,
        offset: Option<usize>,
        include_sub_agent: bool,
    ) -> fae_agent::Result<SessionResponse> {
        let path = self.session_path(agent_id, user_id, session_id)?;
        let lock = history_lock(&path);
        let _guard = lock.lock().await;
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SessionResponse::History {
                    path,
                    messages: Vec::new(),
                });
            }
            Err(err) => return Err(anyhow::Error::from(err).into()),
        };

        let mut messages = Vec::new();
        let mut lines = BufReader::new(file).lines();
        let offset = offset.unwrap_or(0);
        let mut seen = 0usize;
        while let Some(line) = lines.next_line().await.map_err(anyhow::Error::from)? {
            if line.trim().is_empty() {
                continue;
            }

            let message: SessionMessage =
                serde_json::from_str(&line).map_err(anyhow::Error::from)?;
            if !include_sub_agent && message.role == SessionMessageRole::SubAgent {
                continue;
            }
            if seen < offset {
                seen += 1;
                continue;
            }

            if limit.is_some_and(|limit| messages.len() >= limit) {
                break;
            }

            messages.push(message);
            seen += 1;
        }

        Ok(SessionResponse::History { path, messages })
    }

    async fn exec_session(
        &self,
        task: TaskReq<SessionRequest>,
    ) -> fae_agent::Result<TaskResp<SessionResponse>> {
        Self::validate_context(&task)?;
        let TaskReq { ctx, mut meta, req } = task;
        let binding = ctx.scope()?.execution.clone();
        let report_request = req.clone();
        let resp = match req {
            SessionRequest::Add {
                agent_id,
                user_id,
                session_id,
                messages,
            } => {
                self.add(&agent_id, &user_id, &session_id, &messages)
                    .await?
            }
            SessionRequest::Delete {
                agent_id,
                user_id,
                session_id,
            } => self.delete(&agent_id, &user_id, &session_id).await?,
            SessionRequest::Query {
                agent_id,
                user_id,
                session_id,
                limit,
                offset,
            } => {
                self.query_page(&agent_id, &user_id, &session_id, limit, offset)
                    .await?
            }
        };

        if let Some(binding) = binding {
            let partition = match &report_request {
                SessionRequest::Add {
                    agent_id,
                    user_id,
                    session_id,
                    ..
                }
                | SessionRequest::Query {
                    agent_id,
                    user_id,
                    session_id,
                    ..
                }
                | SessionRequest::Delete {
                    agent_id,
                    user_id,
                    session_id,
                } => fae_agent::protocol::ConversationPartition {
                    target_id: agent_id.clone(),
                    user_id: user_id.clone(),
                    session_id: fae_agent::SessionId::new(session_id.clone())
                        .map_err(anyhow::Error::from)?,
                },
            };
            let report = match (&report_request, &resp) {
                (
                    SessionRequest::Query { offset, .. },
                    SessionResponse::History { messages, .. },
                ) => Some(fae_agent::ExecutionReport::HistoryLoaded {
                    partition,
                    messages: messages.clone(),
                    offset: offset.unwrap_or(0),
                }),
                (SessionRequest::Add { messages, .. }, SessionResponse::Added { .. }) => {
                    Some(fae_agent::ExecutionReport::HistoryAdded {
                        invocation_id: binding.invocation_id.clone(),
                        partition,
                        messages: messages.clone(),
                    })
                }
                _ => None,
            };
            if let Some(report) = report {
                let _ = binding.session.report(&binding.execution_id, report);
            }
        }
        if meta.publisher.is_empty() {
            meta.publisher = Self::ID.to_string();
        }
        Ok(TaskResp { ctx, meta, resp })
    }

    fn validate_context(task: &TaskReq<SessionRequest>) -> anyhow::Result<()> {
        let (agent_id, user_id, session_id) = match &task.req {
            SessionRequest::Add {
                agent_id,
                user_id,
                session_id,
                ..
            }
            | SessionRequest::Query {
                agent_id,
                user_id,
                session_id,
                ..
            }
            | SessionRequest::Delete {
                agent_id,
                user_id,
                session_id,
            } => (agent_id, user_id, session_id),
        };
        let scope = task.ctx.scope()?;
        anyhow::ensure!(
            scope.user.user_id == *user_id,
            "session request user does not match context user"
        );
        anyhow::ensure!(
            scope.agent_id.as_ref() == Some(agent_id),
            "session request agent does not match context agent"
        );
        anyhow::ensure!(
            scope
                .execution
                .as_ref()
                .map(|binding| binding.session.key().session_id.as_str() == session_id)
                .unwrap_or_else(|| scope
                    .session
                    .as_ref()
                    .is_some_and(|s| s.session_id == *session_id)),
            "session request session does not match context session"
        );
        Ok(())
    }
}

#[async_trait::async_trait]
impl RuntimeSelectExec<SessionRequest, SessionResponse, SessionQuery, SessionResponse>
    for SessionRuntime
{
    fn id(&self) -> &str {
        Self::ID
    }

    fn tys(&self) -> Vec<TaskType> {
        vec![TaskType::Session]
    }

    async fn watch(&self) -> fae_agent::Result<Receiver<Event>> {
        Ok(self.event_receiver.clone())
    }

    async fn select(&self, ty: TaskType, cond: SessionQuery) -> fae_agent::Result<SessionResponse> {
        if ty != TaskType::Session {
            return Err(fae_agent::Error::RuntimeNoSupport);
        }

        self.query_page(
            &cond.agent_id,
            &cond.user_id,
            &cond.session_id,
            cond.limit,
            cond.offset,
        )
        .await
    }

    async fn spawn(&self, task: TaskReq<SessionRequest>) -> fae_agent::Result<()> {
        Self::validate_context(&task)?;
        let event_sender = self.event_sender.clone();
        let host_dir = self.host_dir.clone();

        tokio::spawn(async move {
            let TaskReq { ctx, mut meta, req } = task;
            let _ = ctx.append_stack(fae_agent::ContextStackDraft::new(
                meta.clone(),
                fae_agent::ContextStackPhase::Started,
            ));
            if meta.publisher.is_empty() {
                meta.publisher = Self::ID.to_string();
            }
            let error_meta = meta.clone();
            let runtime = SessionRuntime::with_host_dir(host_dir);
            let result = runtime
                .exec_session(TaskReq {
                    ctx: ctx.clone(),
                    meta,
                    req,
                })
                .await
                .map(|response| Event {
                    from_rt_id: Self::ID.to_string(),
                    event_type: EventType::TaskResult(response.into_response()),
                });

            match result {
                Ok(event) => {
                    if let Err(err) = event_sender.send(event).await {
                        wd_log::log_error_ln!("send session task result failed: {:?}", err);
                    }
                }
                Err(error) => {
                    let event = Event {
                        from_rt_id: Self::ID.to_string(),
                        event_type: EventType::TaskError(TaskError {
                            ctx,
                            meta: error_meta,
                            error: error.to_string(),
                        }),
                    };
                    if let Err(error) = event_sender.send(event).await {
                        wd_log::log_error_ln!("send session task error failed: {:?}", error);
                    }
                }
            }
        });

        Ok(())
    }

    async fn exec(
        &self,
        task: TaskReq<SessionRequest>,
    ) -> fae_agent::Result<TaskResp<SessionResponse>> {
        self.exec_session(task).await
    }
}

pub fn default_fae_host() -> PathBuf {
    match std::env::var_os(FAE_HOST_ENV) {
        Some(host) if !host.is_empty() => expand_home(PathBuf::from(host)),
        _ => home_dir()
            .map(|home| home.join(DEFAULT_FAE_HOST_DIR))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_FAE_HOST_DIR)),
    }
}

fn expand_home(path: PathBuf) -> PathBuf {
    let Some(path_str) = path.to_str() else {
        return path;
    };

    if path_str == "~" {
        return home_dir().unwrap_or(path);
    }

    if let Some(rest) = path_str.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }

    path
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from)
        })
}

pub(crate) fn validate_path_segment(name: &str, segment: &str) -> fae_agent::Result<()> {
    if segment.is_empty() {
        return Err(anyhow::anyhow!("{name} must not be empty").into());
    }

    if segment.contains('/') || segment.contains('\\') {
        return Err(anyhow::anyhow!("{name} must be a single path segment").into());
    }

    let path = Path::new(segment);
    if path.components().count() != 1 {
        return Err(anyhow::anyhow!("{name} must be a single path segment").into());
    }

    match path.components().next() {
        Some(Component::Normal(_)) => Ok(()),
        _ => Err(anyhow::anyhow!("{name} must be a normal path segment").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fae_agent::{ContextScope, ContextSession, TaskMeta};
    use std::sync::Arc;

    fn task(req: SessionRequest) -> TaskReq<SessionRequest> {
        let (agent_id, user_id, session_id) = match &req {
            SessionRequest::Add {
                agent_id,
                user_id,
                session_id,
                ..
            }
            | SessionRequest::Query {
                agent_id,
                user_id,
                session_id,
                ..
            }
            | SessionRequest::Delete {
                agent_id,
                user_id,
                session_id,
            } => (agent_id, user_id, session_id),
        };
        let (_, session) =
            fae_agent::SingleAgentEnv::from_agent_id_with_user_id(agent_id, "test", user_id);
        let engine = crate::Engine::new(
            Default::default(),
            fae_agent::RT::new(Arc::new(fae_agent::RuntimeNull)),
        );
        let mut scope = ContextScope::root(user_id);
        scope.agent_id = Some(agent_id.clone());
        scope.session = Some(ContextSession {
            session_id: session_id.clone(),
            session,
        });
        TaskReq {
            ctx: engine.ctx_with_scope(scope).unwrap(),
            meta: TaskMeta {
                ty: TaskType::Session,
                ..Default::default()
            },
            req,
        }
    }

    #[tokio::test]
    async fn test_session_runtime_add_query_delete_bits_ut() -> anyhow::Result<()> {
        let host = std::env::temp_dir().join(format!("fae-session-runtime-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&host).await;
        let runtime = SessionRuntime::with_host_dir(&host);

        let response = runtime
            .exec(task(SessionRequest::Add {
                agent_id: "agent-1".to_string(),
                user_id: "user-1".to_string(),
                session_id: "session-1".to_string(),
                messages: vec![
                    SessionMessage::user("hello"),
                    SessionMessage::assistant("hi"),
                ],
            }))
            .await?;
        assert_eq!(response.meta.publisher, SessionRuntime::ID);
        assert_eq!(
            response.resp,
            SessionResponse::Added {
                path: host
                    .join("session")
                    .join("agent-1")
                    .join("user-1")
                    .join("session-1.jsonl"),
                added: 2,
            }
        );

        let response = runtime
            .exec(task(SessionRequest::Query {
                agent_id: "agent-1".to_string(),
                user_id: "user-1".to_string(),
                session_id: "session-1".to_string(),
                limit: None,
                offset: None,
            }))
            .await?;
        let SessionResponse::History { messages, .. } = response.resp else {
            anyhow::bail!("expected history response");
        };
        assert_eq!(
            messages,
            vec![
                SessionMessage::user("hello"),
                SessionMessage::assistant("hi"),
            ]
        );

        let content = tokio::fs::read_to_string(
            host.join("session")
                .join("agent-1")
                .join("user-1")
                .join("session-1.jsonl"),
        )
        .await?;
        assert_eq!(
            content,
            "{\"role\":\"user\",\"content\":\"hello\"}\n{\"role\":\"assistant\",\"content\":\"hi\"}\n"
        );

        let response = runtime
            .exec(task(SessionRequest::Delete {
                agent_id: "agent-1".to_string(),
                user_id: "user-1".to_string(),
                session_id: "session-1".to_string(),
            }))
            .await?;
        assert!(matches!(
            response.resp,
            SessionResponse::Deleted { existed: true, .. }
        ));

        let response = runtime
            .exec(task(SessionRequest::Query {
                agent_id: "agent-1".to_string(),
                user_id: "user-1".to_string(),
                session_id: "session-1".to_string(),
                limit: None,
                offset: None,
            }))
            .await?;
        assert!(matches!(
            response.resp,
            SessionResponse::History { messages, .. } if messages.is_empty()
        ));

        let _ = tokio::fs::remove_dir_all(&host).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_session_runtime_select_queries_history_bits_ut() -> anyhow::Result<()> {
        let host =
            std::env::temp_dir().join(format!("fae-session-runtime-select-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&host).await;
        let runtime = SessionRuntime::with_host_dir(&host);

        runtime
            .add(
                "agent-1",
                "user-1",
                "session-1",
                &[
                    SessionMessage::user("question"),
                    SessionMessage::assistant("answer"),
                ],
            )
            .await?;

        let response = runtime
            .select(
                TaskType::Session,
                SessionQuery::new("agent-1", "user-1", "session-1"),
            )
            .await?;

        let SessionResponse::History { messages, .. } = response else {
            anyhow::bail!("expected history response");
        };
        assert_eq!(
            messages,
            vec![
                SessionMessage::user("question"),
                SessionMessage::assistant("answer"),
            ]
        );

        let _ = tokio::fs::remove_dir_all(&host).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_session_runtime_query_supports_limit_offset_bits_ut() -> anyhow::Result<()> {
        let host =
            std::env::temp_dir().join(format!("fae-session-runtime-page-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&host).await;
        let runtime = SessionRuntime::with_host_dir(&host);

        runtime
            .add(
                "agent-1",
                "user-1",
                "session-1",
                &[
                    SessionMessage::user("m0"),
                    SessionMessage::assistant("m1"),
                    SessionMessage::user("m2"),
                    SessionMessage::assistant("m3"),
                ],
            )
            .await?;

        let response = runtime
            .select(
                TaskType::Session,
                SessionQuery::with_page("agent-1", "user-1", "session-1", Some(2), Some(1)),
            )
            .await?;

        let SessionResponse::History { messages, .. } = response else {
            anyhow::bail!("expected history response");
        };
        assert_eq!(
            messages,
            vec![SessionMessage::assistant("m1"), SessionMessage::user("m2"),]
        );

        let response = runtime
            .exec(task(SessionRequest::Query {
                agent_id: "agent-1".to_string(),
                user_id: "user-1".to_string(),
                session_id: "session-1".to_string(),
                limit: Some(1),
                offset: Some(3),
            }))
            .await?;
        assert!(matches!(
            response.resp,
            SessionResponse::History { messages, .. } if messages == vec![SessionMessage::assistant("m3")]
        ));

        let _ = tokio::fs::remove_dir_all(&host).await;
        Ok(())
    }

    #[test]
    fn test_session_path_rejects_nested_segments_bits_ut() {
        let runtime = SessionRuntime::with_host_dir("/tmp/fae-session-runtime");

        assert!(
            runtime
                .session_path("../agent", "user-1", "session-1")
                .is_err()
        );
        assert!(
            runtime
                .session_path("agent-1", "../user", "session-1")
                .is_err()
        );
        assert!(
            runtime
                .session_path("agent-1", "user-1", "nested/session")
                .is_err()
        );
        assert!(runtime.session_path("agent-1", "user-1", "").is_err());
    }
}
