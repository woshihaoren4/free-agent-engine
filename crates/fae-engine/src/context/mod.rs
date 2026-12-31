#[cfg(test)]
mod context_integration;

use crate::Engine;
use fae_agent::*;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::watch;

const STACK_CAPACITY: usize = 16_384;
#[derive(Debug, Default)]
struct StackStore {
    entries: Vec<ContextStack>,
    parents: HashMap<String, Option<String>>,
    sequence: u64,
    starts: HashMap<(String, String), (u64, std::time::Instant)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn root() -> Ctx {
        crate::EngineBuilder::new()
            .build()
            .await
            .ctx_with_scope(ContextScope::root("alice"))
            .unwrap()
    }

    #[tokio::test]
    async fn scope_binding_clone_fork_and_terminal_ownership() {
        let ctx = root().await;
        assert!(ctx.bind_scope(ContextScope::root("bob")).is_err());
        assert!(ctx.set_state(ContextState::succeeded(1u8)).is_err());
        assert_eq!(
            ctx.set_state(ContextState::Running).unwrap(),
            ContextStateUpdate::Applied
        );
        assert_eq!(
            ctx.clone().set_state(ContextState::Running).unwrap(),
            ContextStateUpdate::Unchanged
        );
        let child = ctx
            .fork(ContextChildSpec {
                agent_id: Some("worker".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(child.scope().unwrap().user.user_id, "alice");
        assert_eq!(
            child.scope().unwrap().parent_scope_id.as_deref(),
            Some(ctx.scope().unwrap().scope_id.as_str())
        );
        child.set_state(ContextState::Running).unwrap();
        child.set_state(ContextState::succeeded(42u32)).unwrap();
        assert!(matches!(&*ctx.state().current(), ContextState::Running));
        ctx.set_state(ContextState::cancelled("stop tree")).unwrap();
        assert_eq!(child.result::<u32>().await.unwrap(), 42);
        assert!(matches!(
            &*child.state().current(),
            ContextState::Succeeded { .. }
        ));
        assert!(ctx.fork(ContextChildSpec::default()).is_err());
        assert!(ctx.set_state(ContextState::failed("late failure")).is_err());
        assert_eq!(
            ctx.result::<()>().await.unwrap_err().to_string(),
            "stop tree"
        );
    }

    #[tokio::test]
    async fn results_preserve_type_and_support_early_and_late_waiters() {
        let ctx = root().await;
        ctx.set_state(ContextState::Running).unwrap();
        let early = ctx.clone();
        let waiter = tokio::spawn(async move { early.result::<Vec<u8>>().await });
        ctx.set_state(ContextState::succeeded(vec![1u8, 2]))
            .unwrap();
        assert!(
            ctx.result::<String>()
                .await
                .unwrap_err()
                .to_string()
                .contains("type does not match")
        );
        assert_eq!(waiter.await.unwrap().unwrap(), vec![1, 2]);
        assert!(
            ctx.result::<Vec<u8>>()
                .await
                .unwrap_err()
                .to_string()
                .contains("already been consumed")
        );
        assert!(matches!(
            &*ctx.state().current(),
            ContextState::Succeeded { .. }
        ));
        assert!(matches!(
            &*ctx.terminal().await.unwrap(),
            ContextState::Succeeded { .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_terminal_writes_have_one_winner_and_one_consumer() {
        let ctx = root().await;
        ctx.set_state(ContextState::Running).unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(4));
        let mut writers = Vec::new();
        for state in [
            ContextState::succeeded(7u8),
            ContextState::failed("failed"),
            ContextState::cancelled("cancelled"),
        ] {
            let ctx = ctx.clone();
            let barrier = barrier.clone();
            writers.push(tokio::spawn(async move {
                barrier.wait().await;
                ctx.set_state(state).is_ok()
            }));
        }
        barrier.wait().await;
        let mut winners = 0;
        for writer in writers {
            winners += usize::from(writer.await.unwrap());
        }
        assert_eq!(winners, 1);
        assert!(ctx.state().current().is_terminal());

        let success = root().await;
        success.set_state(ContextState::Running).unwrap();
        success.set_state(ContextState::succeeded(9u8)).unwrap();
        let left = success.clone();
        let right = success.clone();
        let (left, right) = tokio::join!(left.result::<u8>(), right.result::<u8>());
        assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fork_racing_parent_cancellation_cannot_escape_tree() {
        for _ in 0..64 {
            let ctx = root().await;
            ctx.set_state(ContextState::Running).unwrap();
            let fork_ctx = ctx.clone();
            let fork = tokio::spawn(async move { fork_ctx.fork(ContextChildSpec::default()) });
            ctx.set_state(ContextState::cancelled("tree reason"))
                .unwrap();
            if let Ok(child) = fork.await.unwrap() {
                assert_eq!(
                    child.result::<()>().await.unwrap_err().to_string(),
                    "tree reason"
                );
            }
        }
        let ctx = root().await;
        let child = ctx.fork(ContextChildSpec::default()).unwrap();
        let grandchild = child.fork(ContextChildSpec::default()).unwrap();
        ctx.set_state(ContextState::failed("root failed")).unwrap();
        assert_eq!(
            grandchild.result::<()>().await.unwrap_err().to_string(),
            "root failed"
        );
    }

    #[tokio::test]
    async fn child_session_cannot_replace_inherited_user_or_parent_ownership() {
        let ctx = root().await;
        let (_, wrong_session) =
            WorkflowEnv::new_with_user_id("child", serde_json::Value::Null, "bob");
        assert!(
            ctx.fork(ContextChildSpec {
                session: Some(ContextSession {
                    session_id: "child-session".into(),
                    session: wrong_session
                }),
                ..Default::default()
            })
            .is_err()
        );
        let task = ctx
            .fork(ContextChildSpec {
                agent_id: Some("worker".into()),
                turn_id: Some(2),
                ..Default::default()
            })
            .unwrap();
        let execution = task
            .fork(ContextChildSpec {
                execution: true,
                workflow_id: Some("flow".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(execution.scope().unwrap().user.user_id, "alice");
        assert!(execution.scope().unwrap().agent_id.is_none());
        assert!(execution.scope().unwrap().turn_id.is_none());
        assert_eq!(task.scope().unwrap().agent_id.as_deref(), Some("worker"));
    }

    #[tokio::test]
    async fn todo_plan_scope_inherits_only_inside_its_orchestration() {
        let ctx = root()
            .await
            .fork(ContextChildSpec {
                agent_id: Some("worker".into()),
                ..Default::default()
            })
            .unwrap();
        let owner = ctx
            .with_todo_plan("plan-a".into(), "request".into())
            .unwrap();
        assert!(ctx.scope().unwrap().todo.is_none());
        let task = owner.fork(ContextChildSpec::default()).unwrap();
        assert_eq!(
            task.scope().unwrap().todo.as_ref().unwrap().plan_id,
            "plan-a"
        );
        let delegated = owner
            .fork(ContextChildSpec {
                execution: true,
                agent_id: Some("worker".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(delegated.scope().unwrap().todo.is_none());
        let internal = owner
            .fork(ContextChildSpec {
                execution: true,
                agent_id: Some("worker".into()),
                todo: TodoContextBinding::Inherit,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            internal.scope().unwrap().todo.as_ref().unwrap().plan_id,
            "plan-a"
        );
        assert!(
            owner
                .fork(ContextChildSpec {
                    execution: true,
                    agent_id: Some("other".into()),
                    todo: TodoContextBinding::Inherit,
                    ..Default::default()
                })
                .is_err()
        );
        assert!(
            ctx.with_todo_plan("../escape".into(), "request".into())
                .is_err()
        );
        let nested = internal
            .with_todo_plan("plan-b".into(), "nested".into())
            .unwrap();
        assert_eq!(
            nested.scope().unwrap().todo.as_ref().unwrap().plan_id,
            "plan-b"
        );
        assert_eq!(
            owner.scope().unwrap().todo.as_ref().unwrap().plan_id,
            "plan-a"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn structured_stacks_preserve_meta_order_subtrees_and_pagination() {
        let ctx = root().await;
        let mut writers = Vec::new();
        for n in 0..8 {
            let child = ctx.fork(ContextChildSpec::default()).unwrap();
            writers.push(tokio::spawn(async move {
                let meta = TaskMeta {
                    id: format!("task-{n}"),
                    plan_run_id: "parent-plan".into(),
                    ty: TaskType::Tool,
                    publisher: "publisher".into(),
                    executor: "tools".into(),
                    ..Default::default()
                };
                let start = child
                    .append_stack(ContextStackDraft::new(
                        meta.clone(),
                        ContextStackPhase::Started,
                    ))
                    .unwrap();
                child
                    .append_stack(ContextStackDraft::new(meta, ContextStackPhase::Succeeded))
                    .unwrap();
                let local = child.stacks(ContextStackQuery::default()).unwrap();
                assert_eq!(local.len(), 2);
                assert_eq!(local[1].parent_entry_id, Some(start));
                assert!(local[1].elapsed_ms.is_some());
            }));
        }
        for writer in writers {
            writer.await.unwrap();
        }
        assert!(ctx.stacks(ContextStackQuery::default()).unwrap().is_empty());
        let snapshot = ctx
            .stacks(ContextStackQuery {
                tree: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(snapshot.len(), 16);
        assert!(
            snapshot
                .windows(2)
                .all(|entries| entries[0].sequence < entries[1].sequence)
        );
        let filtered = ctx
            .stacks(ContextStackQuery {
                tree: true,
                task_id: Some("task-3".into()),
                plan_id: Some("parent-plan".into()),
                executor: Some("tools".into()),
                phase: Some(ContextStackPhase::Succeeded),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].task_meta.publisher, "publisher");
        let page = ctx
            .stacks(ContextStackQuery {
                tree: true,
                after_sequence: Some(snapshot[4].sequence),
                limit: Some(3),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            page.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            snapshot[5..8]
                .iter()
                .map(|e| e.sequence)
                .collect::<Vec<_>>()
        );
        ctx.append_stack(ContextStackDraft::new(
            TaskMeta::default(),
            ContextStackPhase::CleanupFinished,
        ))
        .unwrap();
        assert_eq!(snapshot.len(), 16);
    }

    #[tokio::test]
    async fn stack_capacity_failure_does_not_block_terminal_publication() {
        let ctx = root().await;
        for _ in 0..STACK_CAPACITY {
            ctx.append_stack(ContextStackDraft::new(
                TaskMeta::default(),
                ContextStackPhase::CleanupFinished,
            ))
            .unwrap();
        }
        assert!(
            ctx.append_stack(ContextStackDraft::new(
                TaskMeta::default(),
                ContextStackPhase::Failed
            ))
            .is_err()
        );
        ctx.set_state(ContextState::failed("still publishes"))
            .unwrap();
        assert_eq!(
            ctx.result::<()>().await.unwrap_err().to_string(),
            "still publishes"
        );
    }
}
#[derive(Debug)]
struct Local {
    scope: Option<Arc<ContextScope>>,
    state: watch::Sender<Arc<ContextState>>,
    children: Vec<Weak<EngineContext>>,
    cancellation: watch::Sender<Option<Arc<str>>>,
    pending_output: Option<ContextOutput>,
    cleanups: Vec<ContextCleanup>,
    cleanup_started: bool,
    cleanup_finished: Arc<std::sync::atomic::AtomicBool>,
}
#[derive(Debug)]
pub struct EngineContext {
    engine: EngineRef,
    local: Mutex<Local>,
    stacks: Arc<Mutex<StackStore>>,
    plugins: Mutex<Option<Arc<fae_agent::plugin::PluginExecutionBinding>>>,
}
impl EngineContext {
    pub fn new(engine: Engine) -> Self {
        Self::with_store(
            Arc::new(engine),
            Arc::new(Mutex::new(StackStore::default())),
            None,
        )
    }
    fn with_store(
        engine: EngineRef,
        stacks: Arc<Mutex<StackStore>>,
        scope: Option<Arc<ContextScope>>,
    ) -> Self {
        let (state, _) = watch::channel(Arc::new(ContextState::Created));
        Self {
            engine,
            stacks,
            plugins: Mutex::new(None),
            local: Mutex::new(Local {
                scope,
                state,
                children: Vec::new(),
                cancellation: watch::channel(None).0,
                pending_output: None,
                cleanups: Vec::new(),
                cleanup_started: false,
                cleanup_finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
        }
    }
    pub fn into_arc(engine: Engine) -> Arc<Self> {
        Arc::new(Self::new(engine))
    }
    fn validate(scope: &ContextScope) -> anyhow::Result<()> {
        if let Some(workspace) = &scope.workspace {
            anyhow::ensure!(
                workspace.is_absolute(),
                "session workspace must be an absolute path"
            );
        }
        if let Some(todo) = &scope.todo {
            crate::validate_path_segment("plan_id", &todo.plan_id)?;
            anyhow::ensure!(
                scope.agent_id.as_deref() == Some(todo.agent_id.as_str())
                    && scope.user.user_id == todo.user_id,
                "todo plan owner does not match context"
            );
        }
        anyhow::ensure!(
            !scope.user.user_id.trim().is_empty(),
            "user_id cannot be empty"
        );
        crate::validate_path_segment("user_id", &scope.user.user_id)?;
        anyhow::ensure!(!scope.scope_id.is_empty(), "scope_id cannot be empty");
        if let Some(session) = &scope.session {
            anyhow::ensure!(!session.session_id.is_empty(), "session_id cannot be empty");
            anyhow::ensure!(
                session.session.user_id() == scope.user.user_id,
                "session user does not match context user"
            );
        }
        Ok(())
    }
}
impl Context for EngineContext {
    fn submit_output(&self, output: ContextOutput) -> anyhow::Result<()> {
        let mut local = self.local.lock().unwrap();
        anyhow::ensure!(
            matches!(&**local.state.borrow(), ContextState::Running)
                && local.cancellation.borrow().is_none()
                && !local.cleanup_started,
            "ContextFinished"
        );
        anyhow::ensure!(
            local.pending_output.is_none(),
            "Conflict: result already submitted"
        );
        local.pending_output = Some(output);
        Ok(())
    }
    fn discard_output(&self) {
        self.local.lock().unwrap().pending_output = None;
    }
    fn publish_output(&self) -> anyhow::Result<()> {
        let mut local = self.local.lock().unwrap();
        anyhow::ensure!(
            matches!(&**local.state.borrow(), ContextState::Running),
            "ContextFinished"
        );
        anyhow::ensure!(local.cancellation.borrow().is_none(), "ContextAborted");
        anyhow::ensure!(
            local
                .cleanup_finished
                .load(std::sync::atomic::Ordering::Acquire),
            "cleanup not finished"
        );
        let output = local
            .pending_output
            .take()
            .unwrap_or_else(|| ContextOutput::new(Box::new(())));
        local
            .state
            .send_replace(Arc::new(ContextState::Succeeded { output }));
        Ok(())
    }
    fn register_cleanup(&self, cleanup: ContextCleanup) -> anyhow::Result<()> {
        let mut local = self.local.lock().unwrap();
        anyhow::ensure!(
            !local.state.borrow().is_terminal()
                && local.cancellation.borrow().is_none()
                && !local.cleanup_started,
            "ContextFinished"
        );
        anyhow::ensure!(
            local.cleanups.len() < 64,
            "execution cleanup capacity exceeded"
        );
        local.cleanups.push(cleanup);
        Ok(())
    }
    fn cleanup(&self) -> ContextCleanupFuture {
        let (cleanups, finished) = {
            let mut local = self.local.lock().unwrap();
            if local.cleanup_started {
                return Box::pin(async { anyhow::bail!("execution cleanup already started") });
            }
            local.cleanup_started = true;
            (
                std::mem::take(&mut local.cleanups),
                local.cleanup_finished.clone(),
            )
        };
        Box::pin(async move {
            let mut first_error = None;
            // A single deadline bounds the whole execution's cleanup.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            for ContextCleanup(cleanup) in cleanups {
                let result = tokio::time::timeout_at(deadline, cleanup)
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("execution cleanup timed out")));
                if let Err(error) = result {
                    first_error.get_or_insert(error);
                }
            }
            match first_error {
                Some(error) => Err(error),
                None => {
                    finished.store(true, std::sync::atomic::Ordering::Release);
                    Ok(())
                }
            }
        })
    }
    fn cancellation_signal(&self) -> Option<watch::Receiver<Option<Arc<str>>>> {
        let local = self.local.lock().unwrap();
        local
            .scope
            .as_ref()
            .filter(|s| s.execution.is_some())
            .map(|_| local.cancellation.subscribe())
    }
    fn request_cancel(&self, reason: Arc<str>) -> anyhow::Result<()> {
        if self.scope()?.execution.is_none() {
            self.set_state(ContextState::Cancelled { reason })?;
            return Ok(());
        }
        let children = {
            let local = self.local.lock().unwrap();
            if local.cancellation.borrow().is_none() {
                local.cancellation.send_replace(Some(reason.clone()));
            }
            local
                .children
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>()
        };
        for child in children {
            child.request_cancel(reason.clone())?;
        }
        Ok(())
    }
    fn with_active(&self, action: &mut dyn FnMut() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let local = self.local.lock().unwrap();
        anyhow::ensure!(!local.state.borrow().is_terminal(), "ContextFinished");
        action()
    }
    fn plugin_execution(&self) -> Option<Arc<fae_agent::plugin::PluginExecutionBinding>> {
        self.plugins.lock().unwrap().clone()
    }
    fn bind_plugin_execution(&self, run: Arc<fae_agent::plugin::PluginExecutionBinding>) {
        let mut slot = self.plugins.lock().unwrap();
        if slot.is_none() {
            *slot = Some(run);
        }
    }
    fn get_engine(&self) -> EngineRef {
        self.engine.clone()
    }
    fn scope(&self) -> anyhow::Result<Arc<ContextScope>> {
        self.local
            .lock()
            .unwrap()
            .scope
            .clone()
            .ok_or_else(|| anyhow::anyhow!("context scope is not bound"))
    }
    fn bind_scope(&self, scope: ContextScope) -> anyhow::Result<()> {
        Self::validate(&scope)?;
        let mut local = self.local.lock().unwrap();
        anyhow::ensure!(local.scope.is_none(), "context scope is already bound");
        anyhow::ensure!(
            matches!(&**local.state.borrow(), ContextState::Created),
            "context must be Created when binding"
        );
        anyhow::ensure!(
            scope.parent_scope_id.is_none(),
            "root binding cannot specify a parent scope"
        );
        self.stacks
            .lock()
            .unwrap()
            .parents
            .insert(scope.scope_id.clone(), None);
        local.scope = Some(Arc::new(scope));
        Ok(())
    }
    fn fork(&self, spec: ContextChildSpec) -> anyhow::Result<Ctx> {
        let mut local = self.local.lock().unwrap();
        anyhow::ensure!(
            !local.state.borrow().is_terminal() && local.cancellation.borrow().is_none(),
            "parent context is already terminal"
        );
        let parent = local
            .scope
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("context scope is not bound"))?;
        let timer_execution = spec.timer_binding(parent);
        let scope = ContextScope {
            execution: parent.execution.as_ref().map(|binding| ExecutionBinding {
                session: binding.session.clone(),
                execution_id: binding.execution_id.clone(),
                invocation_id: InvocationId::new(wd_tools::uuid::v4()).unwrap(),
                parent_invocation_id: binding
                    .session
                    .execution(Some(&binding.execution_id))
                    .ok()
                    .filter(|view| {
                        view.invocations
                            .iter()
                            .any(|v| v.invocation_id == binding.invocation_id)
                    })
                    .map(|_| binding.invocation_id.clone())
                    .or_else(|| binding.parent_invocation_id.clone()),
                definitions: binding.definitions.clone(),
                usage: binding.usage.clone(),
            }),
            scope_id: wd_tools::uuid::v4(),
            prompt_preview: parent.prompt_preview,
            parent_scope_id: Some(parent.scope_id.clone()),
            user: parent.user.clone(),
            session: if parent.execution.is_some() {
                parent.session.clone()
            } else {
                spec.session.or_else(|| {
                    if spec.execution {
                        None
                    } else {
                        parent.session.clone()
                    }
                })
            },
            agent_id: spec.agent_id.or_else(|| {
                if spec.execution {
                    None
                } else {
                    parent.agent_id.clone()
                }
            }),
            workflow_id: spec.workflow_id.or_else(|| {
                if spec.execution {
                    None
                } else {
                    parent.workflow_id.clone()
                }
            }),
            node_id: spec.node_id.or_else(|| {
                if spec.execution {
                    None
                } else {
                    parent.node_id.clone()
                }
            }),
            turn_id: spec
                .turn_id
                .or_else(|| if spec.execution { None } else { parent.turn_id }),
            todo: spec.todo.resolve(&parent.todo, spec.execution),
            workspace: parent.workspace.clone().or(spec.workspace),
            execution_origin: parent.execution_origin.clone(),
            session_tools: parent.session_tools.clone(),
            session_desc: if spec.execution {
                None
            } else {
                parent.session_desc.clone()
            },
            timer_execution,
        };
        Self::validate(&scope)?;
        self.stacks
            .lock()
            .unwrap()
            .parents
            .insert(scope.scope_id.clone(), scope.parent_scope_id.clone());
        let child = Arc::new(Self::with_store(
            self.engine.clone(),
            self.stacks.clone(),
            Some(Arc::new(scope)),
        ));
        if parent.execution.is_some() {
            // Invocation scopes may outlive intermediate debug scopes. Execution
            // cancellation must not depend on those intermediate weak links.
            child.local.lock().unwrap().cancellation = local.cancellation.clone();
        }
        if let Some(run) = self.plugin_execution() {
            child.bind_plugin_execution(run);
        }
        local.children.retain(|child| child.strong_count() > 0);
        local.children.push(Arc::downgrade(&child));
        Ok(Ctx::new(child))
    }
    fn owns_scope(&self, scope_id: &str) -> bool {
        let Ok(scope) = self.scope() else {
            return false;
        };
        let store = self.stacks.lock().unwrap();
        let mut current = Some(scope_id);
        while let Some(id) = current {
            if id == scope.scope_id {
                return true;
            }
            current = store.parents.get(id).and_then(|parent| parent.as_deref());
        }
        false
    }
    fn state(&self) -> ContextStateView {
        ContextStateView::new(self.local.lock().unwrap().state.subscribe())
    }
    fn set_state(&self, state: ContextState) -> anyhow::Result<ContextStateUpdate> {
        let children = {
            let mut local = self.local.lock().unwrap();
            let current = local.state.borrow().clone();
            anyhow::ensure!(!current.is_terminal(), "context is already terminal");
            if matches!(
                (&*current, &state),
                (ContextState::Created, ContextState::Created)
                    | (ContextState::Running, ContextState::Running)
            ) {
                return Ok(ContextStateUpdate::Unchanged);
            }
            anyhow::ensure!(
                matches!(
                    (&*current, &state),
                    (
                        ContextState::Created,
                        ContextState::Running
                            | ContextState::Failed { .. }
                            | ContextState::Cancelled { .. }
                    ) | (
                        ContextState::Running,
                        ContextState::Succeeded { .. }
                            | ContextState::Failed { .. }
                            | ContextState::Cancelled { .. }
                    )
                ),
                "invalid context state transition"
            );
            local.state.send_replace(Arc::new(state.clone()));
            local.children.retain(|child| child.strong_count() > 0);
            local
                .children
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>()
        };
        let reason = match state {
            ContextState::Cancelled { reason } => Some(reason),
            ContextState::Failed { error } => Some(Arc::<str>::from(error.message.clone())),
            _ => None,
        };
        if let Some(reason) = reason {
            for child in children {
                let _ = child.set_state(ContextState::Cancelled {
                    reason: reason.clone(),
                });
            }
        }
        Ok(ContextStateUpdate::Applied)
    }
    fn append_stack(&self, mut draft: ContextStackDraft) -> anyhow::Result<StackEntryId> {
        let scope = self.scope()?;
        let mut store = self.stacks.lock().unwrap();
        anyhow::ensure!(
            store.entries.len() < STACK_CAPACITY,
            "context stack capacity exceeded"
        );
        if let Some(parent) = draft.parent_entry_id {
            anyhow::ensure!(
                store.entries.iter().any(|entry| entry.entry_id == parent),
                "stack parent entry does not exist"
            );
        }
        store.sequence += 1;
        let sequence = store.sequence;
        let key = (scope.scope_id.clone(), draft.task_meta.id.clone());
        if draft.phase == ContextStackPhase::Started {
            store
                .starts
                .insert(key, (sequence, std::time::Instant::now()));
        } else if draft.phase == ContextStackPhase::Dispatched {
            store
                .starts
                .entry(key)
                .or_insert((sequence, std::time::Instant::now()));
        } else if let Some((parent, started)) = store.starts.remove(&key) {
            draft.parent_entry_id.get_or_insert(parent);
            draft
                .elapsed_ms
                .get_or_insert(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        }
        store.entries.push(ContextStack {
            entry_id: sequence,
            sequence,
            parent_entry_id: draft.parent_entry_id,
            scope_id: scope.scope_id.clone(),
            task_meta: draft.task_meta,
            phase: draft.phase,
            timestamp: chrono::Utc::now().to_rfc3339(),
            elapsed_ms: draft.elapsed_ms,
            message: draft.message.map(|s| s.chars().take(1024).collect()),
        });
        Ok(sequence)
    }
    fn stacks(&self, query: ContextStackQuery) -> anyhow::Result<Vec<ContextStack>> {
        let scope = self.scope()?;
        let store = self.stacks.lock().unwrap();
        Ok(store
            .entries
            .iter()
            .filter(|entry| {
                let mut id = Some(entry.scope_id.as_str());
                let mut belongs = false;
                while let Some(current) = id {
                    if current == scope.scope_id {
                        belongs = true;
                        break;
                    }
                    if !query.tree {
                        break;
                    }
                    id = store
                        .parents
                        .get(current)
                        .and_then(|parent| parent.as_deref());
                }
                belongs
                    && query
                        .task_id
                        .as_ref()
                        .is_none_or(|v| *v == entry.task_meta.id)
                    && query
                        .plan_id
                        .as_ref()
                        .is_none_or(|v| *v == entry.task_meta.plan_run_id)
                    && query
                        .executor
                        .as_ref()
                        .is_none_or(|v| *v == entry.task_meta.executor)
                    && query.phase.as_ref().is_none_or(|v| *v == entry.phase)
                    && query.after_sequence.is_none_or(|v| entry.sequence > v)
            })
            .take(query.limit.unwrap_or(256))
            .cloned()
            .collect())
    }
}
