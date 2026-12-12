use async_openai::types::chat::CreateChatCompletionRequest;

use crate::{Ctx, ModelResponse};

/// A model implementation for an already selected request.
#[async_trait::async_trait]
pub trait ModelHook: std::fmt::Debug + Send + Sync + 'static {
    async fn exec(
        &self,
        ctx: &Ctx,
        request: CreateChatCompletionRequest,
    ) -> anyhow::Result<ModelResponse>;
}
