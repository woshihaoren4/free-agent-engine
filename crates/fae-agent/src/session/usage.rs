use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use async_openai::types::chat::CompletionUsage;
use serde::{Deserialize, Serialize};

use super::{ExecutionId, SessionId};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub complete: bool,
}

impl From<&CompletionUsage> for ExecutionUsage {
    fn from(usage: &CompletionUsage) -> Self {
        Self {
            input_tokens: usage.prompt_tokens.into(),
            output_tokens: usage.completion_tokens.into(),
            total_tokens: usage.total_tokens.into(),
            complete: true,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    usage: ExecutionUsage,
    known: bool,
    missing: bool,
    pending: usize,
    frozen: bool,
    remote: HashSet<(String, SessionId, ExecutionId)>,
}

impl State {
    fn add(&mut self, usage: Option<ExecutionUsage>) {
        if let Some(usage) = usage {
            self.known = true;
            self.missing |= !usage.complete;
            self.usage.input_tokens = self.usage.input_tokens.saturating_add(usage.input_tokens);
            self.usage.output_tokens = self.usage.output_tokens.saturating_add(usage.output_tokens);
            self.usage.total_tokens = self.usage.total_tokens.saturating_add(usage.total_tokens);
        } else {
            self.missing = true;
        }
    }
}

#[derive(Debug, Default)]
pub struct ExecutionUsageCollector(Mutex<State>);

impl ExecutionUsageCollector {
    pub fn begin(self: &Arc<Self>) -> ModelUsageAttempt {
        let mut state = self.0.lock().unwrap();
        if state.frozen {
            return ModelUsageAttempt(None);
        }
        state.pending += 1;
        ModelUsageAttempt(Some(self.clone()))
    }

    pub fn missing(&self) {
        let mut state = self.0.lock().unwrap();
        if !state.frozen {
            state.missing = true;
        }
    }

    pub fn merge_remote(
        &self,
        key: (String, SessionId, ExecutionId),
        usage: Option<ExecutionUsage>,
    ) {
        let mut state = self.0.lock().unwrap();
        if !state.frozen && state.remote.insert(key) {
            state.add(usage);
        }
    }

    pub fn freeze(&self) -> Option<ExecutionUsage> {
        let mut state = self.0.lock().unwrap();
        state.frozen = true;
        state.missing |= state.pending > 0;
        state.remote.clear();
        (state.known || !state.missing).then_some(ExecutionUsage {
            complete: !state.missing,
            ..state.usage
        })
    }
}

pub struct ModelUsageAttempt(Option<Arc<ExecutionUsageCollector>>);

impl ModelUsageAttempt {
    pub fn reported(mut self, usage: Option<ExecutionUsage>) {
        self.finish(|state| state.add(usage));
    }

    pub fn rejected(mut self) {
        self.finish(|_| {});
    }

    fn finish(&mut self, update: impl FnOnce(&mut State)) {
        if let Some(collector) = self.0.take() {
            let mut state = collector.0.lock().unwrap();
            if !state.frozen {
                state.pending -= 1;
                update(&mut state);
            }
        }
    }
}

impl Drop for ModelUsageAttempt {
    fn drop(&mut self) {
        self.finish(|state| state.missing = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freeze_distinguishes_no_calls_missing_usage_and_known_totals() {
        let empty = Arc::<ExecutionUsageCollector>::default();
        empty.begin().rejected();
        assert_eq!(
            empty.freeze(),
            Some(ExecutionUsage {
                complete: true,
                ..Default::default()
            })
        );

        let unknown = Arc::<ExecutionUsageCollector>::default();
        drop(unknown.begin());
        assert_eq!(unknown.freeze(), None);

        let root = Arc::<ExecutionUsageCollector>::default();
        let remote = (
            "service".into(),
            SessionId::new("session").unwrap(),
            ExecutionId::new("remote").unwrap(),
        );
        let usage = ExecutionUsage {
            input_tokens: 2,
            output_tokens: 3,
            total_tokens: 7,
            complete: true,
        };
        root.begin().reported(Some(usage));
        root.merge_remote(remote.clone(), Some(usage));
        root.merge_remote(remote, Some(usage));
        let pending = root.begin();
        let summary = root.freeze();
        assert_eq!(
            summary,
            Some(ExecutionUsage {
                input_tokens: 4,
                output_tokens: 6,
                total_tokens: 14,
                complete: false,
            })
        );
        pending.reported(Some(usage));
        assert_eq!(root.freeze(), summary);
        let late = empty.begin();
        assert_eq!(
            empty.freeze(),
            Some(ExecutionUsage {
                complete: true,
                ..Default::default()
            })
        );
        drop(late);
    }
}
