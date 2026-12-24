use crate::session::transport::{
    ResponseError, Transport, connect_socket, outcome_result, response_data,
};
use anyhow::Context;
use fae_agent::{
    CloudSubAgent, Ctx, ExecutionId, ExecutionStatus, ExecutionUsageCollector, PlanTarget,
    RequestId, SessionId, protocol::*,
};
use std::{sync::Arc, time::Duration};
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
        target: PlanTarget::Agent {
            agent_id: agent_id.into(),
        },
    };
    let collector = ctx.scope().ok().and_then(|scope| {
        scope
            .execution
            .as_ref()
            .map(|binding| binding.usage.clone())
    });
    let mut run = RemoteRun::default();
    run.collector = collector;
    let reason = tokio::select! {
        biased;
        reason = ctx.cancellation() => reason.to_string(),
        result = timeout(EXECUTION_TIMEOUT, client.execute(input, target.workspace.clone(), &mut run)) => {
            match result {
                Ok(result) => return result,
                Err(_) => "Timed out waiting for remote execution".into(),
            }
        }
    };
    if run.start_request.is_some() {
        match timeout(STOP_TIMEOUT, client.stop(&mut run, &reason)).await {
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
    target: PlanTarget,
}

#[derive(Default)]
struct RemoteRun {
    start_request: Option<RequestId>,
    execution_id: Option<ExecutionId>,
    collector: Option<Arc<ExecutionUsageCollector>>,
    terminal_observed: bool,
}

impl Drop for RemoteRun {
    fn drop(&mut self) {
        if self.start_request.is_some()
            && !self.terminal_observed
            && let Some(collector) = &self.collector
        {
            collector.missing();
        }
    }
}

impl RemoteSession {
    async fn connect(&self) -> anyhow::Result<Transport> {
        Ok(Transport::new(
            connect_socket(
                &format!("{}?metrics=usage", self.endpoint),
                &self.token,
                None,
            )
            .await
            .context("connect to remote FAE")?,
        ))
    }

    async fn execute(
        &self,
        input: String,
        workspace: Option<String>,
        run: &mut RemoteRun,
    ) -> anyhow::Result<serde_json::Value> {
        let target = &self.target;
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
                && &summary.session_config.target == target,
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
            Ok(ResponsePayload::SessionExecutionStart(_)) => {
                run.start_request = None;
                anyhow::bail!("Remote FAE did not accept execution")
            }
            Err(error)
                if error.downcast_ref::<ResponseError>().is_some_and(|error| {
                    matches!(
                        error.code,
                        ResponseCode::BadRequest
                            | ResponseCode::Forbidden
                            | ResponseCode::NotFound
                            | ResponseCode::Conflict
                            | ResponseCode::Unavailable
                    )
                }) =>
            {
                run.start_request = None;
                return Err(error);
            }
            _ => {
                // The start may already have run. Reconnect only for a read.
                socket = self
                    .connect()
                    .await
                    .context("Remote execution state is unknown")?;
                let (fact, result) = self
                    .acceptance(&mut socket, run)
                    .await
                    .context("Remote execution state is unknown")?;
                if let Some(outcome) = fact.outcome {
                    if let Some(id) = &fact.execution_id {
                        self.observe_terminal(run, id, &result);
                    }
                    return outcome_result(outcome);
                }
                fact.execution_id
                    .context("Remote execution state is unknown")?
            }
        };
        run.execution_id = Some(execution_id.clone());
        let result = self.wait_terminal(&mut socket, &execution_id).await?;
        self.observe_terminal(run, &execution_id, &result);
        outcome_result(
            result
                .execution
                .and_then(|execution| execution.outcome)
                .context("Remote execution has no outcome")?,
        )
    }

    async fn wait_terminal(
        &self,
        socket: &mut Transport,
        execution_id: &ExecutionId,
    ) -> anyhow::Result<ExecutionGetResult> {
        loop {
            let args = ExecutionGetRequest {
                execution_id: Some(execution_id.clone()),
                input_request_id: None,
            };
            let result = match self.get(socket, args.clone()).await {
                Ok(view) => view,
                Err(error) if error.is::<ResponseError>() => {
                    return Err(error.context("Remote execution state is unknown"));
                }
                Err(_) => {
                    *socket = self
                        .connect()
                        .await
                        .context("Remote execution state is unknown")?;
                    self.get(socket, args)
                        .await
                        .context("Remote execution state is unknown")?
                }
            };
            let execution = result
                .execution
                .as_ref()
                .filter(|view| &view.execution_id == execution_id && view.target == self.target)
                .context("Remote execution state is unknown: execution is missing or mismatched")?;
            if execution.status.is_terminal() {
                return Ok(result);
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    fn observe_terminal(&self, run: &mut RemoteRun, id: &ExecutionId, result: &ExecutionGetResult) {
        if result.execution.as_ref().is_some_and(|view| {
            &view.execution_id == id && view.target == self.target && view.status.is_terminal()
        }) {
            if let Some(collector) = &run.collector {
                collector.merge_remote(
                    (self.endpoint.clone(), self.session_id.clone(), id.clone()),
                    result.metrics.as_ref().and_then(|metrics| metrics.usage),
                );
            }
            run.terminal_observed = true;
        }
    }

    async fn stop(&self, run: &mut RemoteRun, reason: &str) -> anyhow::Result<()> {
        let mut socket = self.connect().await?;
        let execution_id = match &run.execution_id {
            Some(id) => id.clone(),
            None => {
                let (fact, result) = self.acceptance(&mut socket, run).await?;
                let Some(id) = fact.execution_id else {
                    run.start_request = None;
                    return Ok(());
                };
                if fact.outcome.is_some() {
                    self.observe_terminal(run, &id, &result);
                    return Ok(());
                }
                id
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
        let result = self.wait_terminal(&mut socket, &execution_id).await?;
        self.observe_terminal(run, &execution_id, &result);
        Ok(())
    }

    async fn acceptance(
        &self,
        socket: &mut Transport,
        run: &RemoteRun,
    ) -> anyhow::Result<(AcceptanceFact, ExecutionGetResult)> {
        let request = run
            .start_request
            .as_ref()
            .context("No remote start was sent")?;
        timeout(Duration::from_secs(2), async {
            loop {
                let result = self
                    .get(
                        socket,
                        ExecutionGetRequest {
                            execution_id: None,
                            input_request_id: Some(request.clone()),
                        },
                    )
                    .await?;
                let fact = result
                    .acceptance
                    .as_ref()
                    .filter(|fact| &fact.request_id == request)
                    .context("Remote FAE returned a mismatched acceptance fact")?;
                if fact.certainty == AcceptanceCertainty::Known {
                    return Ok((fact.clone(), result));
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
