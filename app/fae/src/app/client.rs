use crate::{protocol::ServerConfig, session_host::LarkPrincipal, token::TokenSource};
use fae_agent::{ExecutionId, RequestId, SessionId, protocol::*};
pub use fae_engine::session::transport::{ResponseError, outcome_result};
use fae_engine::session::transport::{Socket, Transport, response_data};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::Duration,
};
const LARK_ROUTE: &str = "/api/0.1.0/lark/session";

#[derive(Clone)]
enum Target {
    Local { home: PathBuf, config: ServerConfig },
    Remote { origin: String },
}

#[derive(Clone)]
pub(crate) struct Connection {
    target: Target,
    token: TokenSource,
    principal: Option<LarkPrincipal>,
}

impl Connection {
    pub(crate) fn local(
        home: &Path,
        config: &ServerConfig,
        principal: Option<LarkPrincipal>,
    ) -> Self {
        let token = if principal.is_some() {
            TokenSource::File(home.join("lark/lark.token"))
        } else {
            TokenSource::server_file(home)
        };
        Self {
            target: Target::Local {
                home: home.into(),
                config: config.clone(),
            },
            token,
            principal,
        }
    }

    pub(crate) fn local_tui(home: &Path, config: &ServerConfig, token: TokenSource) -> Self {
        Self {
            token,
            ..Self::local(home, config, None)
        }
    }

    pub(crate) fn remote(server: &str, token: TokenSource) -> anyhow::Result<Self> {
        let origin = websocket_origin(server)
            .map_err(|_| anyhow::anyhow!("--server must be ws://host:port or wss://host:port"))?;
        Ok(Self {
            target: Target::Remote { origin },
            token,
            principal: None,
        })
    }

    pub(crate) fn remote_origin(&self) -> Option<&str> {
        match &self.target {
            Target::Remote { origin } => Some(origin),
            Target::Local { .. } => None,
        }
    }

    fn session_route(&self) -> &'static str {
        if self.principal.is_some() {
            LARK_ROUTE
        } else {
            SESSION_ROUTE
        }
    }

    fn refresh(&mut self) -> anyhow::Result<()> {
        if let Target::Local { home, config } = &mut self.target {
            let current = super::daemon::read_config(home)?;
            if current.instance_id != config.instance_id {
                return Err(ResponseError {
                    code: ResponseCode::NotFound,
                    message: "resume_expired: service restarted; execution was not rerun".into(),
                }
                .into());
            }
            *config = current;
        }
        Ok(())
    }

    async fn connect(&self, route: &str) -> anyhow::Result<Socket> {
        Ok(self.connect_with_headers(route).await?.0)
    }

    async fn connect_with_headers(
        &self,
        route: &str,
    ) -> anyhow::Result<(Socket, tokio_tungstenite::tungstenite::http::HeaderMap)> {
        let endpoint = match &self.target {
            Target::Local { config, .. } => config.endpoint(route),
            Target::Remote { origin } => format!("{origin}{route}"),
        };
        let token = self.token.load().await?;
        let principal = self
            .principal
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        fae_engine::session::transport::connect_socket_with_headers(
            &endpoint,
            token.as_str(),
            principal.as_deref(),
            None,
        )
        .await
    }

    pub(crate) async fn query_metadata(
        &self,
        first: RequestPayload,
        on_missing: Option<RequestPayload>,
        legacy: RequestPayload,
    ) -> anyhow::Result<ResponsePayload> {
        let (socket, headers) = self.connect_with_headers(self.session_route()).await?;
        let mut socket = Transport::new(socket);
        if headers
            .get("x-fae-session-metadata")
            .is_none_or(|value| value.as_bytes() != b"1")
        {
            return Self::query_on(&mut socket, legacy).await;
        }
        match Self::query_on(&mut socket, first).await {
            Err(error)
                if on_missing.is_some()
                    && error
                        .downcast_ref::<ResponseError>()
                        .is_some_and(|error| error.code == ResponseCode::NotFound) =>
            {
                Self::query_on(&mut socket, on_missing.unwrap()).await
            }
            result => result,
        }
    }

    async fn query_on(
        socket: &mut Transport,
        body: RequestPayload,
    ) -> anyhow::Result<ResponsePayload> {
        let request = Message::request(RequestId::new(wd_tools::uuid::v4())?, None, body)?;
        socket.send(&request).await?;
        let ServerFrame::Response(response) =
            tokio::time::timeout(Duration::from_secs(10), socket.receive()).await??
        else {
            anyhow::bail!("Expected session query response");
        };
        response_data(&request, response)
    }
}

pub async fn connect(home: &Path, config: &ServerConfig, route: &str) -> anyhow::Result<Socket> {
    let mut connection = Connection::local(home, config, None);
    if route == LARK_ROUTE {
        connection.token = TokenSource::File(home.join("lark/lark.token"));
    }
    connection.connect(route).await
}
pub async fn control(
    home: &Path,
    config: &ServerConfig,
    body: RequestPayload,
) -> anyhow::Result<ResponsePayload> {
    anyhow::ensure!(!body.event().is_session(), "Expected engine operation");
    let mut socket = Transport::new(connect(home, config, "/api/0.1.0/control").await?);
    let request = Message::request(RequestId::new(wd_tools::uuid::v4())?, None, body)?;
    socket.send(&request).await?;
    let response = tokio::time::timeout(Duration::from_secs(10), socket.receive()).await??;
    let ServerFrame::Response(response) = response else {
        anyhow::bail!("Expected engine response");
    };
    validate_response(&request, &response)?;
    response_data(&request, response)
}
pub async fn hello(home: &Path, config: &ServerConfig) -> anyhow::Result<HelloResult> {
    anyhow::ensure!(
        config.protocol_version == API_VERSION,
        "unsupported_version: stop the old service before upgrading"
    );
    let ResponsePayload::EngineHello(info) =
        control(home, config, RequestPayload::EngineHello(HelloRequest {})).await?
    else {
        anyhow::bail!("Invalid service handshake");
    };
    anyhow::ensure!(
        Path::new(&info.instance.home) == home
            && info.instance.pid == config.pid
            && info.instance.id == config.instance_id
            && info.api_version == API_VERSION,
        "Service identity mismatch"
    );
    Ok(info)
}
fn validate_response(request: &Message, response: &ResponseMessage) -> anyhow::Result<()> {
    response.validate_for(request)?;
    Ok(())
}
fn validate_stream(expected: Option<&str>, actual: &str) -> anyhow::Result<()> {
    if expected.is_some_and(|stream| stream != actual) {
        return Err(ResponseError {
            code: ResponseCode::NotFound,
            message: "resume_expired: stream no longer exists; execution was not rerun".into(),
        }
        .into());
    }
    Ok(())
}

pub struct Client {
    socket: Transport,
    connection: Connection,
    pub info: SessionSummary,
    pub stream: String,
    pub subscription: String,
    seq: u64,
    pending: VecDeque<Message>,
    replay_gap: bool,
    replay_through: u64,
    thinking: bool,
}
impl Client {
    pub async fn open(
        home: &Path,
        config: &ServerConfig,
        create: SessionCreateRequest,
        session_id: Option<String>,
        principal: Option<LarkPrincipal>,
        resume: Option<SubscribeRequest>,
    ) -> anyhow::Result<Self> {
        Self::open_session(
            Connection::local(home, config, principal),
            create,
            session_id,
            resume,
            false,
            false,
        )
        .await
    }

    // The dedicated server route opens or creates the literal `default` Agent session.
    pub(crate) async fn open_tui(
        connection: &Connection,
        create: SessionCreateRequest,
        session_id: Option<String>,
        tui_default: bool,
    ) -> anyhow::Result<Self> {
        Self::open_session(
            connection.clone(),
            create,
            session_id,
            None,
            tui_default,
            true,
        )
        .await
    }

    async fn open_session(
        connection: Connection,
        create: SessionCreateRequest,
        session_id: Option<String>,
        resume: Option<SubscribeRequest>,
        tui_default: bool,
        thinking: bool,
    ) -> anyhow::Result<Self> {
        let principal = connection.principal.as_ref();
        let route = if tui_default {
            crate::protocol::TUI_SESSION_ROUTE
        } else {
            connection.session_route()
        };
        let mut socket = Transport::new(
            connection
                .connect(&subscription_route(route, thinking))
                .await?,
        );
        let candidate = session_id.or_else(|| principal.map(crate::lark::identity::session_id));
        let request = match &candidate {
            Some(id) => Message::request(
                RequestId::new(wd_tools::uuid::v4())?,
                Some(SessionId::new(id.clone())?),
                RequestPayload::SessionGet(Empty {}),
            )?,
            None => Message::request(
                RequestId::new(wd_tools::uuid::v4())?,
                None,
                RequestPayload::SessionCreate(create.clone()),
            )?,
        };
        socket.send(&request).await?;
        let ServerFrame::Response(response) =
            tokio::time::timeout(Duration::from_secs(10), socket.receive()).await??
        else {
            anyhow::bail!("Expected session response");
        };
        validate_response(&request, &response)?;
        // Gateway creation derives the thread identity from authenticated host metadata.
        let (request, response) =
            if response.code == ResponseCode::NotFound && principal.is_some() && resume.is_none() {
                let request = Message::request(
                    RequestId::new(wd_tools::uuid::v4())?,
                    None,
                    RequestPayload::SessionCreate(create.clone()),
                )?;
                socket.send(&request).await?;
                let ServerFrame::Response(response) = socket.receive().await? else {
                    anyhow::bail!("Expected create response");
                };
                validate_response(&request, &response)?;
                (request, response)
            } else {
                (request, response)
            };
        let info = match response_data(&request, response)? {
            ResponsePayload::SessionGet(info) | ResponsePayload::SessionCreate(info) => info,
            _ => anyhow::bail!("Expected session summary"),
        };
        let selected_session =
            tui_default || (candidate.is_some() && principal.is_none() && resume.is_none());
        if selected_session {
            anyhow::ensure!(
                info.session_config.target == create.target,
                "session_conflict: Existing Session has a different target"
            );
        }
        let mut client = Self {
            socket,
            connection,
            info,
            stream: String::new(),
            subscription: String::new(),
            seq: resume.as_ref().and_then(|r| r.after_seq).unwrap_or(0),
            pending: VecDeque::new(),
            replay_gap: false,
            replay_through: 0,
            thinking,
        };
        if selected_session && client.active().is_none() {
            if let Some(workspace) = &create.workspace {
                if workspace != &client.info.session_config.workspace.root {
                    let ResponsePayload::SessionConfigUpdate(updated) = client
                        .request(RequestPayload::SessionConfigUpdate(ConfigUpdateRequest {
                            workspace: Some(workspace.clone()),
                            ..Default::default()
                        }))
                        .await?
                    else {
                        anyhow::bail!("Expected session configuration");
                    };
                    client.info.session_config = updated;
                }
            }
        }
        let mut cursor = resume.unwrap_or_default();
        let cursor_is_live = cursor.after_seq.is_none();
        let expected_stream = cursor.stream_id.clone();
        // The wire cursor accepts both fields together, or neither for live output.
        if cursor_is_live {
            cursor.stream_id = None;
        }
        let ResponsePayload::SessionSubscribe(subscribed) = client
            .request(RequestPayload::SessionSubscribe(cursor))
            .await?
        else {
            anyhow::bail!("Expected subscription");
        };
        validate_stream(expected_stream.as_deref(), &subscribed.stream_id)?;
        client.stream = subscribed.stream_id;
        client.subscription = subscribed.subscription_id;
        client.info = subscribed.snapshot;
        if cursor_is_live {
            client.seq = subscribed.snapshot_seq;
        }
        Ok(client)
    }
    pub fn sid(&self) -> &str {
        self.info.session_config.session_id.as_str()
    }
    pub fn active(&self) -> Option<String> {
        self.info.active_execution.as_ref().map(ToString::to_string)
    }
    pub(super) fn take_replay_gap(&mut self) -> bool {
        std::mem::take(&mut self.replay_gap)
    }
    pub(super) fn replaying(&self) -> bool {
        self.seq < self.replay_through
    }
    pub(super) async fn ready_for_tui_request(&mut self) -> anyhow::Result<()> {
        if self.connection.remote_origin().is_some() && self.socket.is_closed() {
            self.reattach().await?;
        }
        Ok(())
    }
    pub async fn send(&mut self, body: RequestPayload) -> anyhow::Result<String> {
        let id = RequestId::new(wd_tools::uuid::v4())?;
        let request = Message::request(
            id.clone(),
            Some(self.info.session_config.session_id.clone()),
            body,
        )?;
        self.socket.send(&request).await?;
        Ok(id.to_string())
    }
    pub async fn request(&mut self, body: RequestPayload) -> anyhow::Result<ResponsePayload> {
        self.request_with_id(body, RequestId::new(wd_tools::uuid::v4())?)
            .await
    }
    pub async fn request_with_id(
        &mut self,
        body: RequestPayload,
        id: RequestId,
    ) -> anyhow::Result<ResponsePayload> {
        let request =
            Message::request(id, Some(self.info.session_config.session_id.clone()), body)?;
        self.socket.send(&request).await?;
        loop {
            let frame = self.socket.receive().await?;
            match frame {
                ServerFrame::Response(response)
                    if Some(&response.response_id) == request.request_id.as_ref() =>
                {
                    validate_response(&request, &response)?;
                    let data = response_data(&request, response)?;
                    match &data {
                        ResponsePayload::SessionExecutionStart(accepted) => {
                            self.info.active_execution = Some(accepted.execution_id.clone())
                        }
                        ResponsePayload::SessionGet(info) => self.info = info.clone(),
                        _ => {}
                    }
                    return Ok(data);
                }
                ServerFrame::Event(event) => {
                    self.validate_event(&event)?;
                    self.pending.push_back(event);
                }
                ServerFrame::Response(_) => {}
            }
        }
    }
    pub async fn stop_round(&mut self, round_id: Option<String>) -> anyhow::Result<bool> {
        let Some(id) = round_id else {
            return Ok(false);
        };
        let result = self
            .request(RequestPayload::SessionExecutionStop(ExecutionStopRequest {
                execution_id: ExecutionId::new(id)?,
                reason: None,
            }))
            .await;
        match result {
            Ok(ResponsePayload::SessionExecutionStop(result)) => Ok(result.accepted),
            Ok(_) => anyhow::bail!("Expected execution stop result"),
            Err(error)
                if error
                    .downcast_ref::<ResponseError>()
                    .is_some_and(|error| error.code == ResponseCode::NotFound) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
    pub async fn close(&mut self) -> anyhow::Result<()> {
        self.request(RequestPayload::SessionUnsubscribe(UnsubscribeRequest {
            subscription_id: self.subscription.clone(),
        }))
        .await?;
        Ok(())
    }
    fn validate_event(&self, event: &Message) -> anyhow::Result<()> {
        anyhow::ensure!(
            event.session_id.as_ref() == Some(&self.info.session_config.session_id)
                && (self.stream.is_empty() || event.stream_id.as_deref() == Some(&self.stream)),
            "Session stream mismatch"
        );
        Ok(())
    }
    pub async fn next(&mut self) -> anyhow::Result<Message> {
        self.next_message(true).await
    }
    pub(crate) async fn next_connected(&mut self) -> anyhow::Result<Message> {
        self.next_message(false).await
    }
    async fn next_message(&mut self, reconnect: bool) -> anyhow::Result<Message> {
        loop {
            let event = if let Some(event) = self.pending.pop_front() {
                event
            } else {
                match self.socket.receive().await {
                    Ok(ServerFrame::Event(event)) => event,
                    Ok(ServerFrame::Response(_)) => continue,
                    Err(error) => {
                        if !reconnect {
                            return Err(error);
                        }
                        self.reconnect()
                            .await
                            .map_err(|e| anyhow::anyhow!("{error}; reconnect failed: {e}"))?;
                        if self.take_replay_gap() {
                            anyhow::bail!(
                                "resume_gap: output incomplete; query execution/get and conversation/list"
                            );
                        }
                        continue;
                    }
                }
            };
            self.validate_event(&event)?;
            let seq = event.seq.unwrap();
            if seq <= self.seq {
                continue;
            }
            self.seq = seq;
            match &event.payload {
                MessagePayload::Event(EventPayload::ExecutionFinished(finished))
                    if self.info.active_execution.as_ref() == Some(&finished.execution_id) =>
                {
                    self.info.active_execution = None;
                }
                MessagePayload::Event(EventPayload::ConfigUpdated(updated)) => {
                    self.info.session_config = updated.config.clone();
                }
                _ => {}
            }
            return Ok(event);
        }
    }
    async fn reconnect(&mut self) -> anyhow::Result<()> {
        self.resubscribe(Some(self.seq)).await
    }

    pub(crate) async fn reattach(&mut self) -> anyhow::Result<()> {
        let after_seq = self.connection.remote_origin().map(|_| self.seq);
        tokio::time::timeout(Duration::from_secs(10), self.resubscribe(after_seq)).await?
    }

    async fn resubscribe(&mut self, after_seq: Option<u64>) -> anyhow::Result<()> {
        self.connection.refresh()?;
        self.socket = Transport::new(
            self.connection
                .connect(&subscription_route(
                    self.connection.session_route(),
                    self.thinking,
                ))
                .await?,
        );
        self.pending.clear();
        self.replay_gap = false;
        self.replay_through = 0;
        let result = self
            .request(RequestPayload::SessionSubscribe(SubscribeRequest {
                stream_id: after_seq.map(|_| self.stream.clone()),
                after_seq,
            }))
            .await;
        let data = match result {
            Err(error) if error.to_string().contains("resume_gap") => {
                self.replay_gap = true;
                self.pending.clear();
                let data = self
                    .request(RequestPayload::SessionSubscribe(SubscribeRequest::default()))
                    .await?;
                if let ResponsePayload::SessionSubscribe(snapshot) = &data {
                    self.seq = snapshot.snapshot_seq;
                }
                data
            }
            result => result?,
        };
        let ResponsePayload::SessionSubscribe(subscribed) = data else {
            anyhow::bail!("Expected subscription");
        };
        validate_stream(Some(&self.stream), &subscribed.stream_id)?;
        if after_seq.is_none() {
            self.seq = subscribed.snapshot_seq;
        } else if !self.replay_gap {
            self.replay_through = subscribed.snapshot_seq;
        }
        self.subscription = subscribed.subscription_id;
        self.info = subscribed.snapshot;
        Ok(())
    }
}
fn subscription_route(route: &str, thinking: bool) -> std::borrow::Cow<'_, str> {
    if thinking {
        format!("{route}?{}&metrics=1", crate::protocol::THINKING_QUERY).into()
    } else {
        route.into()
    }
}

pub fn text_content(text: impl Into<String>) -> Content {
    vec![ContentBlock::Text { text: text.into() }]
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    #[tokio::test]
    async fn agent_tui_can_subscribe_to_a_service_that_ignores_the_thinking_query()
    -> anyhow::Result<()> {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{
            Message as WsMessage,
            handshake::server::{Request, Response},
        };

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let connection = Connection::remote(
            &format!("ws://{}", listener.local_addr()?),
            TokenSource::Fixed(crate::token::Token::parse("test-key".into(), "test token")?),
        )?;
        let sid = SessionId::new("session")?;
        let target = fae_agent::PlanTarget::Agent {
            agent_id: "agent".into(),
        };
        let now = fae_agent::Timestamp::now();
        let summary = SessionSummary {
            user_info: fae_agent::UserInfo {
                user_id: fae_agent::UserId::new("user")?,
                name: None,
            },
            session_config: fae_agent::SessionConfig {
                session_id: sid.clone(),
                name: "session".into(),
                lifecycle: fae_agent::SessionLifecycle::Open,
                created_at: now.clone(),
                updated_at: now,
                target: target.clone(),
                workspace: fae_agent::WorkspaceBinding {
                    root: "/workspace".into(),
                    project_files: vec![],
                },
                options: Default::default(),
                channels: vec![],
                plan_file_dir: None,
            },
            context: ContextSummary {
                latest_execution: None,
                memory: MemorySummary {
                    history_loaded: false,
                    history_offset: 0,
                    history_count: 0,
                    user_memories_loaded: false,
                    user_memory_count: 0,
                    project_files_loaded: false,
                },
            },
            active_execution: Some(ExecutionId::new("exec")?),
        };
        let peer = async {
            let (socket, _) = listener.accept().await?;
            let mut socket = tokio_tungstenite::accept_hdr_async(
                socket,
                |request: &Request, response: Response| {
                    // Old services route by path and never inspect the query.
                    assert_eq!(request.uri().path(), SESSION_ROUTE);
                    assert_eq!(request.uri().query(), Some("thinking=1&metrics=1"));
                    Ok(response)
                },
            )
            .await?;
            for response in [
                ResponsePayload::SessionGet(summary.clone()),
                ResponsePayload::SessionSubscribe(SubscribeResult {
                    subscription_id: "sub".into(),
                    stream_id: "legacy".into(),
                    snapshot_seq: 0,
                    snapshot: summary,
                    replay: ReplayCapabilities {
                        max_events: 4096,
                        max_bytes: 16 * 1024 * 1024,
                        persistent: false,
                    },
                }),
            ] {
                let ws = socket.next().await.unwrap()?;
                let request =
                    serde_json::from_str::<RequestMessage>(ws.to_text()?)?.into_message()?;
                if matches!(response, ResponsePayload::SessionSubscribe(_)) {
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(ws.to_text()?)?["payload"],
                        serde_json::json!({})
                    );
                }
                let frame =
                    ResponseMessage::success(&request, Some(sid.clone()), "OK", Some(response))?;
                socket
                    .send(WsMessage::Text(serde_json::to_string(&frame)?.into()))
                    .await?;
            }
            let event = Message::event(
                sid.clone(),
                "legacy".into(),
                1,
                None,
                EventPayload::OutputDelta(OutputDelta {
                    execution_id: ExecutionId::new("exec")?,
                    invocation_id: fae_agent::InvocationId::new("inv")?,
                    output_id: "response".into(),
                    source: OutputSource::Model,
                    content: text_content("legacy answer"),
                }),
            )?;
            socket
                .send(WsMessage::Text(serde_json::to_string(&event)?.into()))
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        let tui = async {
            let mut client = Client::open_tui(
                &connection,
                SessionCreateRequest {
                    session_id: None,
                    name: String::new(),
                    target,
                    workspace: None,
                    options: Default::default(),
                    channels: vec![],
                },
                Some(sid.to_string()),
                false,
            )
            .await?;
            assert_eq!(client.stream, "legacy");
            let event = client.next_connected().await?;
            let MessagePayload::Event(EventPayload::OutputDelta(delta)) = event.payload else {
                anyhow::bail!("expected legacy model output");
            };
            assert_eq!(delta.reasoning(), None);
            assert_eq!(delta.content, text_content("legacy answer"));
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(peer, tui)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn wss_sends_tls_client_hello_before_websocket_upgrade() -> anyhow::Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let connection = Connection::remote(
            &format!("wss://{}", listener.local_addr()?),
            TokenSource::Fixed(crate::token::Token::parse("test-key".into(), "test token")?),
        )?;
        let peer = async {
            let (mut socket, _) = listener.accept().await?;
            let mut prefix = [0; 3];
            socket.read_exact(&mut prefix).await?;
            Ok::<_, std::io::Error>(prefix)
        };
        let (prefix, result) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(peer, connection.connect(SESSION_ROUTE))
        })
        .await?;
        assert_eq!(prefix?, [0x16, 0x03, 0x01]);
        assert!(result.is_err(), "the test peer does not complete TLS");
        Ok(())
    }
}
