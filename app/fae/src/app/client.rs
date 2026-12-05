use crate::{
    protocol::{MAX_FRAME, ServerConfig},
    session_host::LarkPrincipal,
    token::TokenSource,
};
use fae_agent::{ExecutionId, RequestId, SessionId, protocol::*};
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream,
    tungstenite::{Message as WsMessage, client::IntoClientRequest, http::Uri},
};
type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
const SESSION_ROUTE: &str = "/api/0.1.0/session";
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
    fn local(home: &Path, config: &ServerConfig, principal: Option<LarkPrincipal>) -> Self {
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
        let uri = server
            .parse::<Uri>()
            .ok()
            .filter(|uri| matches!(uri.scheme_str(), Some("ws" | "wss")))
            .filter(|uri| uri.path() == "/" && uri.query().is_none() && !server.contains('#'))
            .filter(|uri| {
                uri.authority().is_some_and(|a| {
                    !a.as_str().contains('@')
                        && !a.host().is_empty()
                        && a.port_u16().is_some_and(|p| p > 0)
                })
            })
            .ok_or_else(|| anyhow::anyhow!("--server must be ws://host:port or wss://host:port"))?;
        let origin = format!(
            "{}://{}",
            uri.scheme_str().unwrap(),
            uri.authority().unwrap()
        );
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
        let endpoint = match &self.target {
            Target::Local { config, .. } => config.endpoint(route),
            Target::Remote { origin } => format!("{origin}{route}"),
        };
        let token = self.token.load().await?;
        connect_socket(&endpoint, token.as_str(), self.principal.as_ref()).await
    }

    pub(crate) async fn query(&self, body: RequestPayload) -> anyhow::Result<ResponsePayload> {
        let mut socket = Transport::new(self.connect(self.session_route()).await?);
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

#[derive(Debug)]
pub struct ResponseError {
    pub code: ResponseCode,
    pub message: String,
}
impl std::fmt::Display for ResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code as u16, self.message)
    }
}
impl std::error::Error for ResponseError {}

struct Transport {
    outgoing:
        tokio::sync::mpsc::Sender<(WsMessage, tokio::sync::oneshot::Sender<anyhow::Result<()>>)>,
    incoming: tokio::sync::mpsc::Receiver<anyhow::Result<ServerFrame>>,
    reader: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
}
impl Transport {
    fn new(socket: Socket) -> Self {
        let (mut sink, mut source) = socket.split();
        let (tx, incoming) = tokio::sync::mpsc::channel(256);
        let (pong_tx, mut pongs) = tokio::sync::mpsc::channel(8);
        let (outgoing, mut writes) = tokio::sync::mpsc::channel::<(
            WsMessage,
            tokio::sync::oneshot::Sender<anyhow::Result<()>>,
        )>(16);
        let writer = tokio::spawn(async move {
            loop {
                tokio::select! {
                    data = pongs.recv() => {
                        let Some(data) = data else { break };
                        if sink.send(WsMessage::Pong(data)).await.is_err() { break; }
                    }
                    write = writes.recv() => {
                        let Some((message, reply)) = write else { break };
                        let result = tokio::time::timeout(Duration::from_secs(10), sink.send(message))
                            .await.map_err(anyhow::Error::from).and_then(|r| r.map_err(Into::into));
                        let failed = result.is_err(); let _ = reply.send(result); if failed { break; }
                    }
                }
            }
        });
        let reader = tokio::spawn(async move {
            while let Some(message) = source.next().await {
                let response = match message {
                    Ok(WsMessage::Text(text)) => serde_json::from_str(&text).map_err(Into::into),
                    Ok(WsMessage::Ping(data)) => {
                        if pong_tx.send(data).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    Ok(WsMessage::Pong(_)) => continue,
                    Ok(_) => Err(anyhow::anyhow!("Service connection closed")),
                    Err(error) => Err(error.into()),
                };
                let failed = response.is_err();
                if tx.send(response).await.is_err() || failed {
                    break;
                }
            }
        });
        Self {
            outgoing,
            incoming,
            reader,
            writer,
        }
    }
    async fn send(&self, request: &Message) -> anyhow::Result<()> {
        let text = serde_json::to_string(request)?;
        anyhow::ensure!(text.len() <= MAX_FRAME, "Input exceeds 8 MiB");
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.outgoing
            .send((WsMessage::Text(text.into()), tx))
            .await?;
        rx.await?
    }
    async fn receive(&mut self) -> anyhow::Result<ServerFrame> {
        self.incoming
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("Service connection closed"))?
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

pub async fn connect(home: &Path, config: &ServerConfig, route: &str) -> anyhow::Result<Socket> {
    let mut connection = Connection::local(home, config, None);
    if route == LARK_ROUTE {
        connection.token = TokenSource::File(home.join("lark/lark.token"));
    }
    connection.connect(route).await
}
async fn connect_socket(
    endpoint: &str,
    token: &str,
    principal: Option<&LarkPrincipal>,
) -> anyhow::Result<Socket> {
    let mut request = endpoint.into_client_request()?;
    let mut authorization: tokio_tungstenite::tungstenite::http::HeaderValue =
        format!("Bearer {token}").parse()?;
    authorization.set_sensitive(true);
    request.headers_mut().insert("authorization", authorization);
    if let Some(principal) = principal {
        request.headers_mut().insert(
            "x-fae-lark-principal",
            serde_json::to_string(principal)?.parse()?,
        );
    }
    // Other dependencies may enable a second Rustls provider. Select one for
    // this connection without changing the process-wide TLS defaults.
    let connector = if request.uri().scheme_str() == Some("wss") {
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()?
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
        Some(Connector::Rustls(Arc::new(config)))
    } else {
        None
    };
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(2),
        tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(
                tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                    .max_message_size(Some(MAX_FRAME))
                    .max_frame_size(Some(MAX_FRAME)),
            ),
            false,
            connector,
        ),
    )
    .await??;
    Ok(socket)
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
pub(crate) async fn query_sessions(
    home: &Path,
    config: &ServerConfig,
    principal: Option<&LarkPrincipal>,
    body: RequestPayload,
) -> anyhow::Result<ResponsePayload> {
    Connection::local(home, config, principal.cloned())
        .query(body)
        .await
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
fn response_data(request: &Message, response: ResponseMessage) -> anyhow::Result<ResponsePayload> {
    response.validate_for(request)?;
    if response.code != ResponseCode::Success {
        return Err(ResponseError {
            code: response.code,
            message: response.msg,
        }
        .into());
    }
    response
        .decode_for(request)?
        .ok_or_else(|| anyhow::anyhow!("Missing response data"))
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
        Self::open_session(connection.clone(), create, session_id, None, tui_default).await
    }

    async fn open_session(
        connection: Connection,
        create: SessionCreateRequest,
        session_id: Option<String>,
        resume: Option<SubscribeRequest>,
        tui_default: bool,
    ) -> anyhow::Result<Self> {
        let principal = connection.principal.as_ref();
        let route = if tui_default {
            crate::protocol::TUI_SESSION_ROUTE
        } else {
            connection.session_route()
        };
        let mut socket = Transport::new(connection.connect(route).await?);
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
        if self.connection.remote_origin().is_some() && self.socket.incoming.is_closed() {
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
                .connect(self.connection.session_route())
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
pub fn text_content(text: impl Into<String>) -> Content {
    vec![ContentBlock::Text { text: text.into() }]
}
pub fn outcome_result(outcome: fae_agent::ExecutionOutcome) -> anyhow::Result<serde_json::Value> {
    match outcome {
        fae_agent::ExecutionOutcome::Succeeded { result } => match result.as_slice() {
            [ContentBlock::Json { value }] => Ok(value.clone()),
            [ContentBlock::Text { text }] => Ok(text.clone().into()),
            _ => Ok(serde_json::to_value(result)?),
        },
        fae_agent::ExecutionOutcome::Failed { error } => {
            anyhow::bail!("{}: {}", error.code, error.message)
        }
        fae_agent::ExecutionOutcome::Cancelled { reason } => anyhow::bail!("Cancelled: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncReadExt, net::TcpListener};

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
