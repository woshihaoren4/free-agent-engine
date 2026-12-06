use crate::session::transport::{
    ResponseError, Transport, connect_socket, outcome_result, response_data,
};
use anyhow::Context;
use fae_agent::{
    CloudSubAgent, Ctx, ExecutionId, ExecutionStatus, PlanTarget, RequestId, SessionId, protocol::*,
};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const EXECUTION_TIMEOUT: Duration = Duration::from_secs(600);
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

pub(super) async fn call(
    ctx: &Ctx,
    target: &CloudSubAgent,
    session_id: SessionId,
    agent_id: &str,
    input: String,
) -> anyhow::Result<serde_json::Value> {
    let client = RemoteSession {
        endpoint: format!("{}{SESSION_ROUTE}", target.addr),
        token: target.token()?,
        session_id,
    };
    let mut run = RemoteRun::default();
    let reason = tokio::select! {
        biased;
        reason = ctx.cancellation() => reason.to_string(),
        result = timeout(EXECUTION_TIMEOUT, client.execute(agent_id, input, target.workspace.clone(), &mut run)) => {
            match result {
                Ok(result) => return result,
                Err(_) => "Timed out waiting for remote execution".into(),
            }
        }
    };
    if run.start_request.is_some() {
        match timeout(STOP_TIMEOUT, client.stop(&run, &reason)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => anyhow::bail!("{reason}; remote execution state is unknown: {error}"),
            Err(_) => anyhow::bail!("{reason}; remote execution state is unknown: stop timed out"),
        }
    }
    anyhow::bail!("{reason}")
}

struct RemoteSession {
    endpoint: String,
    token: String,
    session_id: SessionId,
}

#[derive(Default)]
struct RemoteRun {
    start_request: Option<RequestId>,
    execution_id: Option<ExecutionId>,
}

impl RemoteSession {
    async fn connect(&self) -> anyhow::Result<Transport> {
        Ok(Transport::new(
            connect_socket(&self.endpoint, &self.token, None)
                .await
                .context("connect to remote FAE")?,
        ))
    }

    async fn execute(
        &self,
        agent_id: &str,
        input: String,
        workspace: Option<String>,
        run: &mut RemoteRun,
    ) -> anyhow::Result<serde_json::Value> {
        let target = PlanTarget::Agent {
            agent_id: agent_id.into(),
        };
        let mut socket = self.connect().await?;
        let response = rpc(
            &mut socket,
            request_id()?,
            None,
            RequestPayload::SessionCreate(SessionCreateRequest {
                session_id: Some(self.session_id.clone()),
                name: String::new(),
                target: target.clone(),
                workspace: None,
                options: Default::default(),
                channels: vec![],
            }),
        )
        .await?;
        let ResponsePayload::SessionCreate(summary) = response else {
            anyhow::bail!("Expected remote session summary");
        };
        anyhow::ensure!(
            summary.session_config.session_id == self.session_id
                && summary.session_config.target == target,
            "Remote FAE returned a different session ID or Agent target"
        );

        let request_id = request_id()?;
        run.start_request = Some(request_id.clone());
        let started = self
            .rpc(
                &mut socket,
                request_id,
                RequestPayload::SessionExecutionStart(ExecutionStartRequest {
                    input: vec![ContentBlock::Text { text: input }],
                    target: None,
                    workspace,
                    options: None,
                }),
            )
            .await;
        let execution_id = match started {
            Ok(ResponsePayload::SessionExecutionStart(started)) if started.accepted => {
                started.execution_id
            }
            Ok(_) => anyhow::bail!("Remote FAE did not accept execution"),
            Err(error) if error.is::<ResponseError>() => return Err(error),
            Err(_) => {
                // The start may already have run. Reconnect only for a read.
                socket = self
                    .connect()
                    .await
                    .context("Remote execution state is unknown")?;
                let fact = self
                    .acceptance(&mut socket, run)
                    .await
                    .context("Remote execution state is unknown")?;
                if let Some(outcome) = fact.outcome {
                    return outcome_result(outcome);
                }
                fact.execution_id
                    .context("Remote execution state is unknown")?
            }
        };
        run.execution_id = Some(execution_id.clone());
        loop {
            let args = ExecutionGetRequest {
                execution_id: Some(execution_id.clone()),
                input_request_id: None,
            };
            let view = match self.get(&mut socket, args.clone()).await {
                Ok(view) => view,
                Err(error) if error.is::<ResponseError>() => {
                    return Err(error.context("Remote execution state is unknown"));
                }
                Err(_) => {
                    socket = self
                        .connect()
                        .await
                        .context("Remote execution state is unknown")?;
                    self.get(&mut socket, args)
                        .await
                        .context("Remote execution state is unknown")?
                }
            };
            let execution = view
                .execution
                .filter(|view| view.execution_id == execution_id && view.target == target)
                .context("Remote execution state is unknown: execution is missing or mismatched")?;
            if execution.status.is_terminal() {
                return outcome_result(
                    execution
                        .outcome
                        .context("Remote execution has no outcome")?,
                );
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    async fn stop(&self, run: &RemoteRun, reason: &str) -> anyhow::Result<()> {
        let mut socket = self.connect().await?;
        let execution_id = match &run.execution_id {
            Some(id) => id.clone(),
            None => {
                let fact = self.acceptance(&mut socket, run).await?;
                if fact.outcome.is_some() {
                    return Ok(());
                }
                fact.execution_id
                    .context("could not confirm which execution was accepted")?
            }
        };
        let reply = self
            .rpc(
                &mut socket,
                request_id()?,
                RequestPayload::SessionExecutionStop(ExecutionStopRequest {
                    execution_id: execution_id.clone(),
                    reason: Some(reason.into()),
                }),
            )
            .await?;
        anyhow::ensure!(
            matches!(reply, ResponsePayload::SessionExecutionStop(stopped)
                if stopped.execution_id == execution_id
                    && (stopped.accepted || stopped.status.is_terminal()
                        || matches!(stopped.status, ExecutionStatus::Stopping | ExecutionStatus::Finishing))),
            "Remote FAE did not acknowledge stop"
        );
        Ok(())
    }

    async fn acceptance(
        &self,
        socket: &mut Transport,
        run: &RemoteRun,
    ) -> anyhow::Result<AcceptanceFact> {
        let request = run
            .start_request
            .as_ref()
            .context("No remote start was sent")?;
        timeout(Duration::from_secs(2), async {
            loop {
                let fact = self
                    .get(
                        socket,
                        ExecutionGetRequest {
                            execution_id: None,
                            input_request_id: Some(request.clone()),
                        },
                    )
                    .await?
                    .acceptance
                    .filter(|fact| &fact.request_id == request)
                    .context("Remote FAE returned a mismatched acceptance fact")?;
                if fact.certainty == AcceptanceCertainty::Known {
                    return Ok(fact);
                }
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .context("Could not confirm acceptance of the remote start")?
    }

    async fn get(
        &self,
        socket: &mut Transport,
        args: ExecutionGetRequest,
    ) -> anyhow::Result<ExecutionGetResult> {
        match self
            .rpc(
                socket,
                request_id()?,
                RequestPayload::SessionExecutionGet(args),
            )
            .await?
        {
            ResponsePayload::SessionExecutionGet(result) => Ok(result),
            _ => anyhow::bail!("Expected remote execution view"),
        }
    }

    async fn rpc(
        &self,
        socket: &mut Transport,
        id: RequestId,
        body: RequestPayload,
    ) -> anyhow::Result<ResponsePayload> {
        rpc(socket, id, Some(self.session_id.clone()), body).await
    }
}

fn request_id() -> anyhow::Result<RequestId> {
    Ok(RequestId::new(wd_tools::uuid::v4())?)
}

async fn rpc(
    socket: &mut Transport,
    id: RequestId,
    session: Option<SessionId>,
    body: RequestPayload,
) -> anyhow::Result<ResponsePayload> {
    let request = Message::request(id, session, body)?;
    timeout(RPC_TIMEOUT, async {
        socket.send(&request).await?;
        let ServerFrame::Response(response) = socket.receive().await? else {
            anyhow::bail!("Expected remote FAE response");
        };
        response_data(&request, response)
    })
    .await?
}
