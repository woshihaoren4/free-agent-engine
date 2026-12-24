use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use async_openai::types::chat::ChatCompletionResponseStream;
use fae_agent::{ExecutionUsage, ModelResponse, ModelUsageAttempt};
use tokio_stream::Stream;

/// Carries provider usage when response conversion has to return an error.
#[derive(Clone, Default)]
pub(super) struct FailedResponseUsage(Arc<Mutex<Option<ExecutionUsage>>>);

impl FailedResponseUsage {
    pub(super) fn observe(&self, response: &async_openai::types::responses::Response) {
        if let Some(usage) = &response.usage {
            *self.0.lock().unwrap() = Some(ExecutionUsage {
                input_tokens: usage.input_tokens.into(),
                output_tokens: usage.output_tokens.into(),
                total_tokens: usage.total_tokens.into(),
                complete: true,
            });
        }
    }

    pub(super) fn get(&self) -> Option<ExecutionUsage> {
        *self.0.lock().unwrap()
    }
}

pub(super) fn track(
    response: ModelResponse,
    attempt: Option<ModelUsageAttempt>,
    failed_response: Option<FailedResponseUsage>,
) -> ModelResponse {
    let Some(attempt) = attempt else {
        return response;
    };
    match response {
        ModelResponse::Completed(response) => {
            attempt.reported(response.usage.as_ref().map(Into::into));
            ModelResponse::Completed(response)
        }
        ModelResponse::Streaming(inner) => ModelResponse::Streaming(Box::pin(UsageStream {
            inner,
            attempt: Some(attempt),
            usage: None,
            failed_response,
            terminal_usage: false,
        })),
    }
}

struct UsageStream {
    inner: ChatCompletionResponseStream,
    attempt: Option<ModelUsageAttempt>,
    usage: Option<ExecutionUsage>,
    failed_response: Option<FailedResponseUsage>,
    terminal_usage: bool,
}

impl UsageStream {
    fn finish(&mut self, complete: bool) {
        if let Some(attempt) = self.attempt.take() {
            let terminal_usage = self
                .failed_response
                .as_ref()
                .and_then(FailedResponseUsage::get);
            attempt.reported(
                terminal_usage.or(self.usage.map(|usage| ExecutionUsage { complete, ..usage })),
            );
        }
    }
}

impl Stream for UsageStream {
    type Item = <ChatCompletionResponseStream as Stream>::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = self.inner.as_mut().poll_next(cx);
        match &result {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(usage) = &chunk.usage {
                    self.usage = Some(usage.into());
                    self.terminal_usage = chunk.choices.is_empty()
                        || chunk
                            .choices
                            .iter()
                            .any(|choice| choice.finish_reason.is_some());
                }
            }
            Poll::Ready(Some(Err(_))) => self.finish(false),
            Poll::Ready(None) => {
                let complete = self.terminal_usage;
                self.finish(complete);
            }
            Poll::Pending => {}
        }
        result
    }
}

impl Drop for UsageStream {
    fn drop(&mut self) {
        // Some callers stop at the terminal chunk instead of polling for EOF.
        // The provider's usage can already be available on that chunk.
        self.finish(self.terminal_usage);
    }
}
