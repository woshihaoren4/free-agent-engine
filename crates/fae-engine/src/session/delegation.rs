use super::transport::{ResponseError, Transport, connect_socket_with_headers, response_data};
use fae_agent::{protocol::*, *};
use std::time::Duration;

pub const EXECUTION_TIMEOUT: Duration = Duration::from_secs(600);
pub const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct DelegationClient {
    identity: SessionCallbackRemote,
    credentials: CloudDelegationConfig,
    scope: SessionDelegationScope,
}

type Result<T> = std::result::Result<T, SessionManagementError>;

impl DelegationClient {
    pub fn new(
        addr: &str,
        credentials: CloudDelegationConfig,
        scope: SessionDelegationScope,
    ) -> Result<Self> {
        let endpoint = websocket_origin(addr)
            .map_err(|error| SessionManagementError::new("remote_delegation_unavailable", error))?;
        credentials
            .token()
            .map_err(|error| SessionManagementError::new("remote_delegation_forbidden", error))?;
        Ok(Self {
            identity: SessionCallbackRemote {
                endpoint,
                service_id: credentials.service_id.clone(),
            },
            credentials,
            scope,
        })
    }

    pub fn identity(&self) -> &SessionCallbackRemote {
        &self.identity
    }

    async fn connect(&self) -> Result<Transport> {
        let endpoint = format!("{}{SESSION_DELEGATION_ROUTE}", self.identity.endpoint);
        let token = self
            .credentials
            .token()
            .map_err(|error| SessionManagementError::new("remote_delegation_forbidden", error))?;
        let (socket, headers) = tokio::time::timeout(
            RPC_TIMEOUT,
            connect_socket_with_headers(&endpoint, token, None, Some(&self.credentials.service_id)),
        )
        .await
        .map_err(|_| SessionManagementError::new(
            "remote_delegation_unavailable",
            "The remote delegation connection timed out",
        ))?
        .map_err(|error| {
            let denied = matches!(error.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
                Some(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == 403);
            SessionManagementError::new(
                if denied { "remote_delegation_forbidden" } else { "remote_delegation_unavailable" },
                "The remote service did not accept the delegation connection",
            )
        })?;
        if headers
            .get("x-fae-session-delegation")
            .is_none_or(|value| value.as_bytes() != b"1")
        {
            return Err(SessionManagementError::new(
                "remote_delegation_unavailable",
                "The remote service does not support session delegation",
            ));
        }
        Ok(Transport::new(socket))
    }

    async fn request(
        &self,
        socket: &mut Transport,
        operation: SessionDelegationOperation,
    ) -> Result<SessionDelegationResult> {
        let result: anyhow::Result<_> = async {
            let request = Message::request(
                RequestId::new(wd_tools::uuid::v4())?,
                None,
                RequestPayload::SessionDelegation(SessionDelegationRequest {
                    scope: self.scope.clone(),
                    operation,
                }),
            )?;
            tokio::time::timeout(RPC_TIMEOUT, async {
                socket.send(&request).await?;
                let ServerFrame::Response(response) = socket.receive().await? else {
                    anyhow::bail!("Expected a delegation response");
                };
                let ResponsePayload::SessionDelegation(result) = response_data(&request, response)?
                else {
                    anyhow::bail!("Expected a delegation result");
                };
                Ok(result)
            })
            .await?
        }
        .await;
        result.map_err(|error| {
            if let Some(response) = error.downcast_ref::<ResponseError>()
                && matches!(
                    response.code,
                    ResponseCode::BadRequest
                        | ResponseCode::Forbidden
                        | ResponseCode::NotFound
                        | ResponseCode::Conflict
                        | ResponseCode::Unavailable
                )
            {
                let (code, _) = response
                    .message
                    .split_once(": ")
                    .unwrap_or(("remote_delegation_rejected", ""));
                return SessionManagementError::new(code, response);
            }
            SessionManagementError::new("remote_execution_unconfirmed", error)
        })
    }

    pub async fn run(
        &self,
        key: SessionDelegationKey,
        run: SessionRunRequest,
        ancestors: Vec<String>,
    ) -> Result<SessionRunAccepted> {
        let mut socket = self.connect().await?;
        let steered = run.steer;
        let response = self
            .request(
                &mut socket,
                SessionDelegationOperation::Run {
                    key: key.clone(),
                    run,
                    ancestors,
                },
            )
            .await;
        match response {
            Ok(SessionDelegationResult::Accepted { receipt })
                if receipt.session_id == key.session_id
                    && receipt.accepted
                    && receipt.steered == steered =>
            {
                return Ok(receipt);
            }
            Err(error) if error.code != "remote_execution_unconfirmed" => return Err(error),
            _ => {}
        }
        if !steered && let Ok((Some(view), _)) = self.get(key.clone()).await {
            return Ok(SessionRunAccepted {
                session_id: key.session_id,
                execution_id: view.execution_id,
                accepted: true,
                steered: false,
            });
        }
        Err(SessionManagementError::new(
            "run_acceptance_unknown",
            "Could not confirm admission for the original remote request",
        ))
    }

    pub async fn get(
        &self,
        key: SessionDelegationKey,
    ) -> Result<(Option<ExecutionView>, Option<ExecutionUsage>)> {
        let mut socket = self.connect().await?;
        match self
            .request(&mut socket, SessionDelegationOperation::Get { key })
            .await?
        {
            SessionDelegationResult::Execution { view, usage }
                if view
                    .as_ref()
                    .is_none_or(|view| view.target.definition_id() == self.scope.agent_id) =>
            {
                Ok((view.map(|view| *view), usage))
            }
            _ => Err(SessionManagementError::new(
                "remote_execution_unconfirmed",
                "Delegated execution did not match the target",
            )),
        }
    }

    pub async fn finish(
        &self,
        key: SessionDelegationKey,
        execution_id: ExecutionId,
        stop: bool,
    ) -> Result<()> {
        let mut socket = self.connect().await?;
        let operation = if stop {
            SessionDelegationOperation::Stop { key, execution_id }
        } else {
            SessionDelegationOperation::Acknowledge { key, execution_id }
        };
        match self.request(&mut socket, operation).await? {
            SessionDelegationResult::Done => Ok(()),
            _ => Err(SessionManagementError::new(
                "remote_execution_unconfirmed",
                "Expected delegation confirmation",
            )),
        }
    }
}
