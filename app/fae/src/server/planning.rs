use fae_agent::{ExecutionId, PlanDocument, PlanningHost};
use tokio::sync::{mpsc, oneshot};

use super::session::Command;

#[derive(Debug)]
pub(super) struct SessionPlanningHost {
    pub(super) actor: mpsc::WeakSender<Command>,
    pub(super) execution_id: ExecutionId,
}

#[async_trait::async_trait]
impl PlanningHost for SessionPlanningHost {
    async fn create_document(&self, path: String) -> anyhow::Result<PlanDocument> {
        let actor = self
            .actor
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("session is closed"))?;
        let (reply, result) = oneshot::channel();
        actor
            .send(Command::CreatePlanDocument {
                execution_id: self.execution_id.clone(),
                path,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("session is closed"))?;
        result.await?
    }
}
