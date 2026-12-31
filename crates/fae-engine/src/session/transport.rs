//! Session WebSocket transport shared by the CLI and the remote Agent tool.
use fae_agent::{ExecutionOutcome, protocol::*};
use futures_util::{SinkExt, StreamExt};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream,
    tungstenite::{Message as WsMessage, client::IntoClientRequest, http::HeaderValue},
};

pub type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub async fn connect_socket(
    endpoint: &str,
    token: &str,
    lark_principal: Option<&str>,
) -> anyhow::Result<Socket> {
    Ok(
        connect_socket_with_headers(endpoint, token, lark_principal, None)
            .await?
            .0,
    )
}

pub async fn connect_socket_with_headers(
    endpoint: &str,
    token: &str,
    lark_principal: Option<&str>,
    delegation_service: Option<&str>,
) -> anyhow::Result<(Socket, tokio_tungstenite::tungstenite::http::HeaderMap)> {
    let mut request = endpoint.into_client_request()?;
    let mut authorization: HeaderValue = format!("Bearer {token}").parse()?;
    authorization.set_sensitive(true);
    request.headers_mut().insert("authorization", authorization);
    if let Some(principal) = lark_principal {
        request
            .headers_mut()
            .insert("x-fae-lark-principal", principal.parse()?);
    }
    if let Some(service) = delegation_service {
        request
            .headers_mut()
            .insert("x-fae-delegation-service", service.parse()?);
    }
    // Select a TLS provider without changing the process-wide default.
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
    let (socket, response) = tokio::time::timeout(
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
    Ok((socket, response.into_parts().0.headers))
}

pub struct Transport {
    outgoing: mpsc::Sender<(WsMessage, oneshot::Sender<anyhow::Result<()>>)>,
    incoming: mpsc::Receiver<anyhow::Result<ServerFrame>>,
    reader: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
}

impl Transport {
    pub fn new(socket: Socket) -> Self {
        let (mut sink, mut source) = socket.split();
        let (tx, incoming) = mpsc::channel(256);
        let (pong_tx, mut pongs) = mpsc::channel(8);
        let (outgoing, mut writes) =
            mpsc::channel::<(WsMessage, oneshot::Sender<anyhow::Result<()>>)>(16);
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

    pub async fn send(&self, request: &Message) -> anyhow::Result<()> {
        let text = serde_json::to_string(request)?;
        anyhow::ensure!(text.len() <= MAX_FRAME, "Input exceeds 8 MiB");
        let (tx, rx) = oneshot::channel();
        self.outgoing
            .send((WsMessage::Text(text.into()), tx))
            .await?;
        rx.await?
    }

    pub async fn receive(&mut self) -> anyhow::Result<ServerFrame> {
        self.incoming
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("Service connection closed"))?
    }

    pub fn is_closed(&self) -> bool {
        self.incoming.is_closed()
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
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

pub fn response_data(
    request: &Message,
    response: ResponseMessage,
) -> anyhow::Result<ResponsePayload> {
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

pub fn outcome_result(outcome: ExecutionOutcome) -> anyhow::Result<serde_json::Value> {
    match outcome {
        ExecutionOutcome::Succeeded { result } => match result.as_slice() {
            [ContentBlock::Json { value }] => Ok(value.clone()),
            [ContentBlock::Text { text }] => Ok(text.clone().into()),
            _ => Ok(serde_json::to_value(result)?),
        },
        ExecutionOutcome::Failed { error } => anyhow::bail!("{}: {}", error.code, error.message),
        ExecutionOutcome::Cancelled { reason } => anyhow::bail!("Cancelled: {reason}"),
    }
}
