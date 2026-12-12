use crate::{Engine, EngineBuilder};
use async_openai::types::chat::CreateChatCompletionRequest;
use fae_agent::hook::{SingleAgentHook, SingleAgentHookContext};
use fae_agent::{
    plugin::{PluginManager, adapter::PluginAdapter},
    *,
};
use std::{path::Path, sync::Arc};
use tokio_stream::StreamExt;

fn write(root: &Path, id: &str, mode: &str, point: &str, body: &str) {
    let config = serde_json::json!({"plugin_version":"1.0.0","description":id,"registration_mode":mode,
        "mounts":[{"point":point,"implementation":"Demo"}]});
    write_configured(root, id, config, body);
}
fn write_routed(root: &Path, id: &str, mode: &str, mounts: serde_json::Value, body: &str) {
    write_configured(
        root,
        id,
        serde_json::json!({
            "plugin_version":"1.0.0","description":id,"registration_mode":mode,
            "fae_plugin_api_version":"0.4.0","mounts":mounts,
        }),
        body,
    );
}
fn write_model(root: &Path, id: &str, name: &str, body: &str) {
    write_routed(
        root,
        id,
        "direct",
        serde_json::json!([{"point":"Models","name":name,"implementation":"Demo"}]),
        body,
    );
}
fn write_configured(root: &Path, id: &str, config: serde_json::Value, body: &str) {
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    std::fs::write(root.join(format!("plugins/{id}.py")),format!(
        "from fae_plugin import *\nimport asyncio, json\ndef plugin_config():\n    return json.loads({:?})\n{body}\n",
        config.to_string())).unwrap();
    register_fixture(root, id);
}

// Seed installation metadata for startup tests, including deliberately invalid sources.
fn register_fixture(root: &Path, id: &str) {
    use plugin::config::{InstalledPlugin, PluginsConfig};
    let mut config = PluginsConfig::read(root).unwrap();
    let entry = InstalledPlugin {
        id: id.into(),
        source: format!("{id}.py"),
        directory_path: String::new(),
        installed: true,
        enabled: true,
    };
    if let Some(existing) = config
        .plugins
        .iter_mut()
        .find(|entry| entry.id == id && entry.installed)
    {
        *existing = entry;
    } else {
        config.plugins.retain(|entry| entry.id != id);
        config.plugins.push(entry);
    }
    config.write(root).unwrap();
}
async fn setup(root: &Path) -> (Arc<PluginManager>, Engine, PluginAdapter) {
    let manager = Arc::new(PluginManager::new(root));
    let engine = EngineBuilder::new().build().await;
    let adapter = PluginAdapter::new(manager.clone());
    (manager, engine, adapter)
}
struct SessionProbe {
    events: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<SessionControlEvent>>,
}
impl SessionProbe {
    async fn outputs(&self) -> Vec<fae_agent::protocol::OutputDelta> {
        let mut events = self.events.lock().await;
        let mut outputs = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let SessionControlEvent::Output {
                execution_id,
                invocation_id,
                output_id,
                source,
                content,
            } = event
            {
                outputs.push(fae_agent::protocol::OutputDelta {
                    execution_id,
                    invocation_id,
                    output_id,
                    source,
                    content,
                });
            }
        }
        outputs
    }
}
fn root(engine: &Engine, manager: &PluginManager, user: &str) -> (Ctx, SessionProbe) {
    let target = PlanTarget::Agent {
        agent_id: "fae".into(),
    };
    let workspace = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let coordinator = crate::SessionCoordinator::new(
        engine.clone(),
        ContextData {
            user_info: UserInfo {
                user_id: UserId::new(user).unwrap(),
                name: None,
            },
            session_config: SessionConfig {
                session_id: SessionId::new(format!("s-{user}")).unwrap(),
                name: user.into(),
                lifecycle: SessionLifecycle::Open,
                created_at: Timestamp::now(),
                updated_at: Timestamp::now(),
                target: target.clone(),
                workspace: WorkspaceBinding {
                    root: workspace.clone(),
                    project_files: vec![],
                },
                options: ExecutionOptions::default(),
                channels: vec![],
                plan_file_dir: None,
            },
            memory_view: MemoryView::default(),
            latest_execution_view: None,
        },
    )
    .unwrap();
    let events = coordinator.subscribe();
    let execution = coordinator
        .prepare(ExecutionSettings {
            target,
            workspace,
            options: ExecutionOptions::default(),
            definitions: vec![],
        })
        .unwrap();
    coordinator.running(&execution.execution_id).unwrap();
    let ctx = execution.ctx;
    ctx.bind_plugin_execution(Arc::new(plugin::PluginExecutionBinding {
        snapshot: manager.snapshot(),
        root: ctx.downgrade(),
        execution_id: execution.execution_id,
    }));
    ctx.set_state(ContextState::Running).unwrap();
    (
        ctx,
        SessionProbe {
            events: tokio::sync::Mutex::new(events),
        },
    )
}
async fn prompt(adapter: &PluginAdapter, ctx: &Ctx, value: &str) -> anyhow::Result<String> {
    agent_prompt(adapter, ctx, "fae", value).await
}
async fn agent_prompt(
    adapter: &PluginAdapter,
    ctx: &Ctx,
    id: &str,
    value: &str,
) -> anyhow::Result<String> {
    let agent = SingleAgentInfo {
        name: id.into(),
        desc: "".into(),
        user_id: ctx.scope()?.user.user_id.clone(),
        session_id: "s".into(),
        metadata: Default::default(),
    };
    adapter
        .on_prompt(
            &SingleAgentHookContext {
                ctx,
                plan_id: "p",
                turn_id: 1,
                agent: &agent,
                task_id: None,
            },
            value.into(),
        )
        .await
}

#[tokio::test]
async fn saved_plugin_capability_cannot_send_into_the_next_execution() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "saved",
        "direct",
        "SingleAgentHook",
        r#"class Demo(SingleAgentHook):
    def __init__(self):
        self.previous = None
    async def on_prompt(self, ctx, value):
        if self.previous:
            for action in (
                lambda: self.previous.session.send([TextContent('stale')]),
                lambda: self.previous.session.steer([TextContent('stale')], 'stale-steer'),
                lambda: self.previous.session.stop('stale-stop'),
            ):
                try:
                    await action()
                    raise AssertionError('old capability remained live')
                except PluginHostError:
                    pass
            summary = await ctx.read_summary()
            assert summary.active_execution == ctx.execution_id
        self.previous = ctx
        await ctx.session.send([TextContent(value)])
        await ctx.stacks(ContextStackQuery(limit=10))
        return value
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("saved").await.unwrap();
    let (ctx, probe) = root(&engine, &manager, "alice");
    let binding = ctx.scope().unwrap().execution.clone().unwrap();
    let session = binding.session.clone();
    let settings = session.execution(None).unwrap().effective;
    assert_eq!(prompt(&adapter, &ctx, "first").await.unwrap(), "first");
    ctx.set_state(ContextState::succeeded(String::new()))
        .unwrap();
    session
        .finishing(
            &binding.execution_id,
            ExecutionOutcome::Succeeded { result: vec![] },
        )
        .unwrap();
    session
        .cleaned(&binding.execution_id, &binding.invocation_id)
        .unwrap();
    let mut events = session.subscribe();
    if session.read_summary().active_execution.is_some() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !matches!(
                events.recv().await,
                Some(SessionControlEvent::Finished { .. })
            ) {}
        })
        .await
        .unwrap();
    }
    let next = session.prepare(settings).unwrap();
    next.ctx
        .bind_plugin_execution(Arc::new(plugin::PluginExecutionBinding {
            snapshot: manager.snapshot(),
            root: next.ctx.downgrade(),
            execution_id: next.execution_id.clone(),
        }));
    session.running(&next.execution_id).unwrap();
    next.ctx.set_state(ContextState::Running).unwrap();
    assert_eq!(
        prompt(&adapter, &next.ctx, "second").await.unwrap(),
        "second"
    );
    let outputs = probe.outputs().await;
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0].execution_id, binding.execution_id);
    assert_eq!(outputs[1].execution_id, next.execution_id);
    assert!(
        matches!(&outputs[1].source, protocol::OutputSource::Plugin { plugin_id } if plugin_id == "saved")
    );
}

#[tokio::test]
async fn plugin_steer_acceptance_and_repeatable_processed_records_are_separate() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inputs",
        "direct",
        "SingleAgentHook",
        r#"class Demo(SingleAgentHook):
    async def on_prompt(self, ctx, value):
        for request_id in ('applied', 'not-applied', 'left-queued'):
            receipt = await ctx.session.steer([TextContent(request_id)], request_id)
            assert receipt['accepted'] is True
            assert receipt['execution_id'] == ctx.execution_id
            record = await ctx.session.input_record(request_id)
            assert record.status == InputStatus.QUEUED
        await ctx.session.send([TextContent('queued')])
        while True:
            applied = await ctx.session.input_record('applied')
            rejected = await ctx.session.input_record('not-applied')
            if applied.status == InputStatus.APPLIED and rejected.status == InputStatus.NOT_APPLIED:
                assert applied == await ctx.session.input_record('applied')
                assert rejected == await ctx.session.input_record('not-applied')
                assert rejected.reason == 'plan closed input'
                break
            await asyncio.sleep(0.01)
        return value
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("inputs").await.unwrap();
    let (ctx, probe) = root(&engine, &manager, "alice");
    let binding = ctx.scope().unwrap().execution.clone().unwrap();
    let caller = ctx.clone();
    let call = tokio::spawn(async move { prompt(&adapter, &caller, "done").await });
    let mut events = probe.events.lock().await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !matches!(
            events.recv().await,
            Some(SessionControlEvent::Output { .. })
        ) {}
    })
    .await
    .unwrap();
    let queued = binding.session.take_inputs(&binding.execution_id).unwrap();
    assert_eq!(queued.len(), 3); // send does not enter the mailbox.
    for (id, applied) in [("applied", true), ("not-applied", false)] {
        binding
            .session
            .report(
                &binding.execution_id,
                ExecutionReport::InputProcessed {
                    request_id: RequestId::new(id).unwrap(),
                    applied,
                    reason: (!applied).then(|| "plan closed input".into()),
                },
            )
            .unwrap();
    }
    assert_eq!(call.await.unwrap().unwrap(), "done");
    binding
        .session
        .finishing(
            &binding.execution_id,
            ExecutionOutcome::Succeeded { result: vec![] },
        )
        .unwrap();
    binding
        .session
        .cleaned(&binding.execution_id, &binding.invocation_id)
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !matches!(
            events.recv().await,
            Some(SessionControlEvent::Finished { .. })
        ) {}
    })
    .await
    .unwrap();
    let view = binding
        .session
        .execution(Some(&binding.execution_id))
        .unwrap();
    assert_eq!(view.inputs[0].status, InputStatus::Applied);
    assert_eq!(view.inputs[1].status, InputStatus::NotApplied);
    assert_eq!(view.inputs[2].status, InputStatus::NotApplied);
}

#[tokio::test]
async fn plugin_release_waits_for_cancelled_synchronous_thread_before_finished() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    write(
        dir.path(),
        "thread",
        "direct",
        "SingleAgentHook",
        &format!(
            r#"class Demo(SingleAgentHook):
    def on_prompt(self, ctx, value):
        import socket
        with socket.create_connection(('127.0.0.1', {port})) as connection:
            connection.recv(1)
        return value
"#
        ),
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("thread").await.unwrap();
    let (ctx, _) = root(&engine, &manager, "alice");
    let binding = ctx.scope().unwrap().execution.clone().unwrap();
    let mut events = binding.session.subscribe();
    let running = tokio::spawn(async move { prompt(&adapter, &ctx, "blocked").await });
    let (mut connection, _) =
        tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
    binding
        .session
        .stop(&binding.execution_id, "test stop".into())
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    binding
        .session
        .finishing(
            &binding.execution_id,
            ExecutionOutcome::Cancelled {
                reason: "test stop".into(),
            },
        )
        .unwrap();
    binding
        .session
        .cleaned(&binding.execution_id, &binding.invocation_id)
        .unwrap();
    assert_eq!(
        binding.session.execution(None).unwrap().status,
        ExecutionStatus::Finishing
    );
    assert!(binding.session.read_summary().active_execution.is_some());
    use tokio::io::AsyncWriteExt;
    connection.write_all(b"x").await.unwrap();
    let finished = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(SessionControlEvent::Finished { outcome, .. }) = events.recv().await {
                break outcome;
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(finished, ExecutionOutcome::Cancelled { .. }));
    assert!(binding.session.read_summary().active_execution.is_none());
}

#[tokio::test]
async fn install_overwrites_files_and_directories_and_uninstall_records_lifecycle() {
    use fae_agent::plugin::config::{PluginsConfig, install, uninstall};
    let dir = tempfile::tempdir().unwrap();
    let sources = tempfile::tempdir().unwrap();
    let file = sources.path().join("demo.py");
    let code = r#"def plugin_config():
    return {"plugin_version":"1.0.0","description":"Test",
            "mounts":[{"point":"SingleAgentHook","implementation":"Demo"}]}
"#;
    std::fs::write(&file, format!("{code}# old\n")).unwrap();
    install(dir.path(), &file).await.unwrap();
    let other = sources.path().join("other.py");
    std::fs::write(&other, code).unwrap();
    install(dir.path(), &other).await.unwrap();
    let replacement = format!("{code}# new\n");
    std::fs::write(&file, &replacement).unwrap();
    install(dir.path(), &file).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("plugins/demo.py")).unwrap(),
        replacement
    );
    assert_eq!(
        PluginsConfig::read(dir.path()).unwrap().plugins[0].id,
        "demo"
    );
    let directory = sources.path().join("demo");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(directory.join("plugin.config"), r#"{"id":"demo","engine":"py","plugin_version":"1.0.0","description":"Test","mounts":[{"point":"SingleAgentHook","implementation":"plugin.py:Demo"}]}"#).unwrap();
    std::fs::write(directory.join("data.txt"), "directory").unwrap();
    install(dir.path(), &directory).await.unwrap();
    assert!(!dir.path().join("plugins/demo.py").exists());
    assert!(dir.path().join("plugins/demo/data.txt").exists());
    std::fs::remove_file(directory.join("data.txt")).unwrap();
    std::fs::write(directory.join("new.txt"), "replacement").unwrap();
    install(dir.path(), &directory).await.unwrap();
    assert!(!dir.path().join("plugins/demo/data.txt").exists());
    assert!(dir.path().join("plugins/demo/new.txt").exists());
    install(dir.path(), &file).await.unwrap();
    assert!(!dir.path().join("plugins/demo").exists());
    uninstall(dir.path(), "demo").unwrap();
    assert!(dir.path().join("plugins/demo.py").exists());
    let config = PluginsConfig::read(dir.path()).unwrap();
    assert!(!config.plugins[0].installed);
    assert!(!config.plugins[0].enabled);
    assert!(uninstall(dir.path(), "demo").is_err());
    install(dir.path(), &file).await.unwrap();
    let config = PluginsConfig::read(dir.path()).unwrap();
    assert_eq!(
        config
            .plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect::<Vec<_>>(),
        ["other", "demo"]
    );
    assert!(config.plugins[1].installed && config.plugins[1].enabled);
    assert!(!dir.path().join("plugin-state").exists());
}

#[tokio::test]
async fn startup_skips_disabled_plugins_and_rejects_invalid_config_and_mounts() {
    use fae_agent::plugin::config::PluginsConfig;
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "broken",
        "direct",
        "SingleAgentHook",
        "raise RuntimeError('disabled')",
    );
    let mut config = PluginsConfig::read(dir.path()).unwrap();
    config.plugins[0].enabled = false;
    config.write(dir.path()).unwrap();
    let manager = PluginManager::new(dir.path());
    manager.load_all().await.unwrap();
    assert!(manager.snapshot().nodes.is_empty());
    write(dir.path(), "tools", "direct", "ToolsHook", "");
    let error = manager.load_all().await.unwrap_err();
    assert!(
        format!("{error:#}").contains("migrate ToolsHook to Tools"),
        "{error:#}"
    );
    std::fs::write(dir.path().join("plugins/plugins.config"), "{bad config").unwrap();
    assert!(manager.load_all().await.is_err());
}

#[tokio::test]
async fn startup_executes_direct_hooks_in_installation_order() {
    let dir = tempfile::tempdir().unwrap();
    for (id, suffix) in [("z", "Z"), ("a", "A")] {
        write(
            dir.path(),
            id,
            "direct",
            "SingleAgentHook",
            &format!(
                "class Demo(SingleAgentHook):\n    async def on_prompt(self,ctx,value):\n        return value+'{suffix}'"
            ),
        );
    }
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load_all().await.unwrap();
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "alice").0, "")
            .await
            .unwrap(),
        "ZA"
    );
}

#[tokio::test]
async fn startup_loads_only_configured_plugins_and_propagates_failures() {
    let dir = tempfile::tempdir().unwrap();
    let manager = PluginManager::new(dir.path());
    manager.load_all().await.unwrap();
    assert!(manager.snapshot().nodes.is_empty());
    write(
        dir.path(),
        "single",
        "direct",
        "SingleAgentHook",
        "class Demo(SingleAgentHook): pass",
    );
    let directory = dir.path().join("plugins/Directory-Release");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("plugin.py"),
        "from fae_plugin import SingleAgentHook\nclass Demo(SingleAgentHook): pass\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("plugin.config"),
        serde_json::json!({"id":"directory","plugin_version":"1.0.0","description":"directory","engine":"py",
            "mounts":[{"point":"SingleAgentHook","implementation":"plugin.py:Demo"}]})
        .to_string(),
    )
    .unwrap();
    fae_agent::plugin::config::install(dir.path(), &directory)
        .await
        .unwrap();
    std::fs::write(
        dir.path().join("plugins/broken.py"),
        "raise RuntimeError('broken plugin')",
    )
    .unwrap();
    std::fs::write(dir.path().join("plugins/notes.txt"), "not a plugin").unwrap();
    std::fs::create_dir_all(dir.path().join("plugins/__pycache__")).unwrap();
    manager.load_all().await.unwrap();
    let snapshot = manager.snapshot();
    assert_eq!(snapshot.nodes.len(), 2);
    assert!(snapshot.nodes.contains_key("single"));
    assert!(snapshot.nodes.contains_key("directory"));
    assert_eq!(
        snapshot.nodes["directory"].members[0].source,
        directory.canonicalize().unwrap()
    );
    manager.load("directory").await.unwrap();
    assert_eq!(manager.install(&directory).await.unwrap(), "directory");
    assert_eq!(
        manager.status("directory").unwrap()["directory"]["loaded"],
        true
    );

    // Explicit relative paths can also refer to nested directories.
    let nested = dir.path().join("plugins/releases/Directory-Release");
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    std::fs::rename(&directory, &nested).unwrap();
    let mut config = fae_agent::plugin::config::PluginsConfig::read(dir.path()).unwrap();
    config.plugins[1].directory_path = "releases/Directory-Release".into();
    config.write(dir.path()).unwrap();
    manager.load_all().await.unwrap();
    manager.load("directory").await.unwrap();
    assert_eq!(
        manager.snapshot().nodes["directory"].members[0].source,
        nested.canonicalize().unwrap()
    );

    // Empty paths fall back to ID-based discovery, including legacy manifests.
    let legacy = dir.path().join("plugins/directory");
    std::fs::rename(&nested, &legacy).unwrap();
    config.plugins[1].directory_path.clear();
    let mut legacy_config = serde_json::to_value(&config).unwrap();
    for plugin in legacy_config["plugins"].as_array_mut().unwrap() {
        plugin.as_object_mut().unwrap().remove("directory_path");
    }
    std::fs::write(
        dir.path().join("plugins/plugins.config"),
        legacy_config.to_string(),
    )
    .unwrap();
    manager.load_all().await.unwrap();
    manager.load("directory").await.unwrap();
    assert_eq!(
        manager.snapshot().nodes["directory"].members[0].source,
        legacy.canonicalize().unwrap()
    );

    // An explicit directory path takes priority over an ID-named file.
    std::fs::write(
        dir.path().join("plugins/directory.py"),
        "raise RuntimeError('wrong source')",
    )
    .unwrap();
    config.plugins[1].directory_path = "directory".into();
    config.write(dir.path()).unwrap();
    manager.load_all().await.unwrap();
    manager.load("directory").await.unwrap();

    let previous = manager.snapshot();
    for invalid in ["../outside", "/absolute", "single.py", "missing"] {
        config.plugins[1].directory_path = invalid.into();
        config.write(dir.path()).unwrap();
        assert!(manager.load_all().await.is_err());
        assert!(Arc::ptr_eq(&previous, &manager.snapshot()));
    }
    config.plugins[1].directory_path = "directory".into();
    config.write(dir.path()).unwrap();
    assert!(manager.status("*").unwrap().get("broken").is_none());
    register_fixture(dir.path(), "broken");
    let restarted = PluginManager::new(dir.path());
    assert!(restarted.load_all().await.is_err());
    assert!(restarted.snapshot().nodes.is_empty());
    assert!(!dir.path().join("plugin-state").exists());
}

#[tokio::test]
async fn startup_reads_current_sources_and_preserves_installation_order() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "z",
        "chain",
        "SingleAgentHook",
        "class Demo(ChainSingleAgentHook):\n    async def on_prompt(self,ctx,value,*,next):\n        return await next(value+'Z')",
    );
    let manager = PluginManager::new(dir.path());
    manager.load("z").await.unwrap();
    write(
        dir.path(),
        "z",
        "chain",
        "SingleAgentHook",
        "class Demo(ChainSingleAgentHook):\n    async def on_prompt(self,ctx,value,*,next):\n        return await next(value+'new')",
    );
    for (id, suffix) in [("b", "B"), ("a", "A")] {
        write(
            dir.path(),
            id,
            "chain",
            "SingleAgentHook",
            &format!(
                "class Demo(ChainSingleAgentHook):\n    async def on_prompt(self,ctx,value,*,next):\n        return await next(value+'{suffix}')"
            ),
        );
    }
    let (restored, engine, adapter) = setup(dir.path()).await;
    restored.load_all().await.unwrap();
    assert_eq!(restored.snapshot().nodes.len(), 1);
    assert_eq!(
        restored.status("z").unwrap()["z"]["chain_order"],
        serde_json::json!(["z", "b", "a"])
    );
    assert_eq!(
        prompt(&adapter, &root(&engine, &restored, "alice").0, "")
            .await
            .unwrap(),
        "newBA"
    );
}

#[tokio::test]
async fn live_reinstall_keeps_running_workers_but_restart_rejects_invalid_source() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "demo",
        "direct",
        "SingleAgentHook",
        "class Demo(SingleAgentHook):\n    async def on_prompt(self,ctx,value):\n        return value+'old'",
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager
        .install(&dir.path().join("plugins/demo.py"))
        .await
        .unwrap();
    let (old, _) = root(&engine, &manager, "alice");
    assert_eq!(prompt(&adapter, &old, "").await.unwrap(), "old");
    write(
        dir.path(),
        "demo",
        "direct",
        "SingleAgentHook",
        "class Demo(SingleAgentHook):\n    async def on_prompt(self,ctx,value):\n        return value+'new'",
    );
    manager
        .install(&dir.path().join("plugins/demo.py"))
        .await
        .unwrap();
    let (new, _) = root(&engine, &manager, "bob");
    assert_eq!(prompt(&adapter, &old, "").await.unwrap(), "old");
    assert_eq!(prompt(&adapter, &new, "").await.unwrap(), "new");
    std::fs::write(
        dir.path().join("plugins/demo.py"),
        "def plugin_config(): raise ValueError('invalid')",
    )
    .unwrap();
    assert!(
        manager
            .install(&dir.path().join("plugins/demo.py"))
            .await
            .is_err()
    );
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "charlie").0, "")
            .await
            .unwrap(),
        "new"
    );
    // Restart reads the edited file and propagates its configuration error.
    let restored = Arc::new(PluginManager::new(dir.path()));
    assert!(restored.load_all().await.is_err());
}
#[tokio::test]
async fn chain_order_persists_and_short_circuit_preserves_onion() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "z",
        "chain",
        "SingleAgentHook",
        "class Demo(ChainSingleAgentHook):\n    async def on_prompt(self,ctx,value,*,next):\n        return (await next(value+'Z'))+'z'",
    );
    // Keep installation order distinct from the Rust node's ID sort order.
    write(
        dir.path(),
        "a",
        "chain",
        "SingleAgentHook",
        "class Demo(ChainSingleAgentHook):\n    async def on_prompt(self,ctx,value,*,next):\n        return value+'A'",
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("z").await.unwrap();
    manager.load("a").await.unwrap();
    assert_eq!(manager.snapshot().nodes.len(), 1);
    assert!(manager.snapshot().nodes.contains_key("z"));
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "alice").0, "")
            .await
            .unwrap(),
        "ZAz"
    );
    let restored = Arc::new(PluginManager::new(dir.path()));
    restored.load_all().await.unwrap();
    let engine = EngineBuilder::new()
        .build()
        .await
        .with_plugins(restored.clone());
    assert_eq!(
        prompt(
            &PluginAdapter::new(restored.clone()),
            &root(&engine, &restored, "alice").0,
            ""
        )
        .await
        .unwrap(),
        "ZAz"
    );
}
#[tokio::test]
async fn live_install_and_uninstall_publish_snapshots_and_keep_sources() {
    let dir = tempfile::tempdir().unwrap();
    for (id, mode, suffix) in [
        ("direct", "direct", "D"),
        ("z", "chain", "Z"),
        ("b", "chain", "B"),
        ("a", "chain", "A"),
    ] {
        let body = if mode == "direct" {
            format!(
                "class Demo(SingleAgentHook):\n    async def on_prompt(self,ctx,value):\n        return value+'{suffix}'"
            )
        } else {
            format!(
                "class Demo(ChainSingleAgentHook):\n    async def on_prompt(self,ctx,value,*,next):\n        return await next(value+'{suffix}')"
            )
        };
        write(dir.path(), id, mode, "SingleAgentHook", &body);
    }
    let (manager, engine, adapter) = setup(dir.path()).await;
    for id in ["direct", "z", "b", "a"] {
        manager
            .install(&dir.path().join(format!("plugins/{id}.py")))
            .await
            .unwrap();
    }
    let (old, _) = root(&engine, &manager, "old");
    assert_eq!(prompt(&adapter, &old, "").await.unwrap(), "DZBA");
    let direct = manager.snapshot().nodes["direct"].clone();
    manager.uninstall("b").await.unwrap();
    assert_eq!(manager.snapshot().order, ["direct", "z"]);
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "middle_removed").0, "")
            .await
            .unwrap(),
        "DZA"
    );
    manager.uninstall("z").await.unwrap();
    assert!(Arc::ptr_eq(&direct, &manager.snapshot().nodes["direct"]));
    assert_eq!(manager.snapshot().order, ["direct", "a"]);
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "new").0, "")
            .await
            .unwrap(),
        "DA"
    );
    assert_eq!(prompt(&adapter, &old, "").await.unwrap(), "DZBA");
    manager.uninstall("a").await.unwrap();
    assert_eq!(manager.snapshot().order, ["direct"]);
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "direct_only").0, "")
            .await
            .unwrap(),
        "D"
    );
    manager.uninstall("direct").await.unwrap();
    assert!(manager.snapshot().nodes.is_empty());
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "empty").0, "")
            .await
            .unwrap(),
        ""
    );
    for id in ["direct", "z", "b", "a"] {
        assert!(dir.path().join(format!("plugins/{id}.py")).exists());
        let value = manager.status(id).unwrap();
        assert_eq!(value[id]["installed"], false);
        assert_eq!(value[id]["enabled"], false);
        assert_eq!(value[id]["loaded"], false);
    }
    let restored = PluginManager::new(dir.path());
    restored.load_all().await.unwrap();
    assert!(restored.snapshot().nodes.is_empty());
    manager
        .install(&dir.path().join("plugins/a.py"))
        .await
        .unwrap();
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "reinstalled").0, "")
            .await
            .unwrap(),
        "A"
    );
}

#[tokio::test]
async fn failed_chain_uninstall_keeps_configuration_and_runtime() {
    let dir = tempfile::tempdir().unwrap();
    for id in ["a", "b"] {
        write(
            dir.path(),
            id,
            "chain",
            "SingleAgentHook",
            "class Demo(ChainSingleAgentHook):\n    async def on_prompt(self,ctx,value,*,next):\n        return await next(value+'ok')",
        );
    }
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load_all().await.unwrap();
    let previous = manager.snapshot();
    let config_path = dir.path().join("plugins/plugins.config");
    let config_before = std::fs::read(&config_path).unwrap();
    std::fs::write(
        dir.path().join("plugins/b.py"),
        "raise RuntimeError('broken chain')",
    )
    .unwrap();
    assert!(manager.uninstall("a").await.is_err());
    assert!(Arc::ptr_eq(&previous, &manager.snapshot()));
    assert_eq!(std::fs::read(config_path).unwrap(), config_before);
    assert_eq!(
        prompt(&adapter, &root(&engine, &manager, "alice").0, "")
            .await
            .unwrap(),
        "okok"
    );
}

#[tokio::test]
async fn offline_show_never_imports_unloaded_sources() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("plugins")).unwrap();
    let marker = dir.path().join("imported");
    std::fs::write(dir.path().join("plugins/offline.py"),
        format!("from pathlib import Path\nPath({:?}).touch()\ndef plugin_config(): raise RuntimeError()\n", marker)).unwrap();
    register_fixture(dir.path(), "offline");
    let status = PluginManager::show(dir.path(), "offline").unwrap();
    assert_eq!(status["offline"]["host"], "offline");
    assert!(status["offline"]["declaration"].is_null());
    assert!(!marker.exists());
}
#[tokio::test]
async fn cancellation_acknowledges_before_release_and_does_not_cancel_other_session() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("acknowledged");
    write(
        dir.path(),
        "cancel",
        "direct",
        "SingleAgentHook",
        &format!(
            r#"class Demo(SingleAgentHook):
    async def on_prompt(self,ctx,value):
        if value == 'cancel':
            await ctx.cancel_execution('plugin-stop')
            from pathlib import Path
            Path({marker:?}).touch()
            return 'must be discarded'
        await ctx.session.send([TextContent('other still alive')])
        return value
"#
        ),
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("cancel").await.unwrap();
    let (a, _) = root(&engine, &manager, "alice");
    let (b, session) = root(&engine, &manager, "bob");
    let (cancel, other) = tokio::join!(prompt(&adapter, &a, "cancel"), prompt(&adapter, &b, "ok"));
    assert!(cancel.is_err());
    assert_eq!(other.unwrap(), "ok");
    assert!(a.cancel_requested());
    assert!(!b.state().current().is_terminal());
    // Synchronize with the worker through a subsequent request, rather than sleeping.
    prompt(&adapter, &b, "barrier").await.unwrap();
    assert!(
        marker.exists(),
        "the cancellation RPC did not reach its awaiting caller"
    );
    assert_eq!(session.outputs().await.len(), 2);
}
#[tokio::test]
async fn tools_route_by_full_name_with_plugin_priority_and_no_failure_fallback() {
    use fae_agent::RuntimeSelectExec;
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let body = r#"class Demo(Tools):
    async def desc(self,ctx,name):
        return {'name':name,'description':'plugin','parameters':{'type':'object'}}
    async def exec(self,ctx,request):
        if request.arguments_json().get('fail'): raise RuntimeError('selected plugin failed')
        return ToolResponse.completed('plugin:'+request.tool_name)
"#;
    write_routed(
        dir.path(),
        "echo",
        "direct",
        json!([{"point":"Tools","name":"(read_file|default__read_file|fae_echo__echo)","implementation":"Demo"}]),
        body,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("echo").await.unwrap();
    let (ctx, _) = root(&engine, &manager, "alice");
    let mut runtime = crate::ToolsRuntime::new().with_plugins(manager.clone());
    crate::tools::register_default_tools(&mut runtime);
    let task = |ctx: &Ctx, name: &str, args: &str| TaskReq {
        ctx: ctx.clone(),
        meta: TaskMeta::default(),
        req: ToolRequest::new(name.into(), args.into()),
    };
    for name in ["fae_echo__echo", "read_file", "default__read_file"] {
        let desc = runtime
            .select_with_context(&ctx, TaskType::Tool, name.into())
            .await
            .unwrap();
        assert_eq!(desc["description"], "plugin");
        let mut response = runtime.exec(task(&ctx, name, "{}")).await.unwrap().resp;
        assert!(
            matches!(response.next().await.unwrap(),ToolRespItem::Completed(text) if text==format!("plugin:{name}"))
        );
    }
    assert!(
        runtime
            .exec(task(&ctx, "read_file", r#"{"fail":true}"#))
            .await
            .unwrap_err()
            .to_string()
            .contains("selected plugin failed")
    );
    assert_eq!(
        runtime
            .select_with_context(&ctx, TaskType::Tool, "default__list_directory".into())
            .await
            .unwrap()["readiness"]["status"],
        "available"
    );
    let mut native = runtime
        .exec(task(&ctx, "default__list_directory", r#"{"path":"."}"#))
        .await
        .unwrap()
        .resp;
    assert!(
        matches!(native.next().await.unwrap(), ToolRespItem::Completed(text) if !text.contains("plugin:"))
    );
    for name in ["fae_echo__echo_more", "other__read_file"] {
        assert!(
            runtime
                .select_with_context(&ctx, TaskType::Tool, name.into())
                .await
                .unwrap_err()
                .to_string()
                .contains(name)
        );
        assert!(
            runtime
                .exec(task(&ctx, name, "{}"))
                .await
                .unwrap_err()
                .to_string()
                .contains(name)
        );
    }
    std::fs::create_dir_all(dir.path().join("plugins/conflict")).unwrap();
    std::fs::write(
        dir.path().join("plugins/conflict/plugin.py"),
        format!("from fae_plugin import *\n{body}"),
    )
    .unwrap();
    let config = json!({"engine":"py","plugin_version":"1.0.0","description":"Conflict","fae_plugin_api_version":"0.4.0",
        "mounts":[{"point":"Tools","implementation":"plugin.py:Demo","name":"fae_echo__.*"}]});
    std::fs::write(
        dir.path().join("plugins/conflict/plugin.config"),
        config.to_string(),
    )
    .unwrap();
    manager.load("conflict").await.unwrap();
    assert!(adapter.tool(&ctx, "fae_echo__echo").unwrap().is_some());
    let (new, _) = root(&engine, &manager, "bob");
    let error = runtime
        .exec(task(&new, "fae_echo__echo", "{}"))
        .await
        .unwrap_err()
        .to_string();
    for part in [
        "plugin_mount_conflict",
        "fae_echo__echo",
        "echo:0",
        "conflict:0",
    ] {
        assert!(error.contains(part), "{error}");
    }
    assert_eq!(
        runtime
            .select_with_context(&new, TaskType::Tool, "fae_echo__echo".into())
            .await
            .unwrap_err()
            .to_string(),
        error
    );
}

#[tokio::test]
async fn tool_chain_runs_only_selected_members_and_does_not_fall_through_to_native() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    write_routed(
        dir.path(),
        "chain",
        "chain",
        json!([
            {"point":"Tools","name":"(shared|read_file)","implementation":"Outer"},
            {"point":"Tools","name":"unmatched","implementation":"Skipped"},
            {"point":"Tools","name":"shared","implementation":"Terminal"},
            {"point":"Tools","name":"no_handler","implementation":"Empty"},
        ]),
        r#"class Outer(ChainTools):
    async def desc(self,ctx,name,*,next):
        value = await next(name)
        value['description'] += ':outer'
        return value
    async def exec(self,ctx,request,*,next):
        response = await next(request)
        return ToolResponse.completed(response.result+':outer')
class Skipped(ChainTools):
    async def desc(self,ctx,name,*,next): raise AssertionError('unmatched')
    async def exec(self,ctx,request,*,next): raise AssertionError('unmatched')
class Terminal(ChainTools):
    async def desc(self,ctx,name,*,next): return {'description':'terminal'}
    async def exec(self,ctx,request,*,next): return ToolResponse.completed('terminal')
class Empty(ChainTools): pass
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load_all().await.unwrap();
    let (ctx, _) = root(&engine, &manager, "alice");
    let tool = adapter.tool(&ctx, "shared").unwrap().unwrap();
    assert_eq!(
        tool.desc(&ctx, "shared").await.unwrap()["description"],
        "terminal:outer"
    );
    let mut output = tool
        .exec(&ctx, ToolRequest::new("shared".into(), "{}".into()))
        .await
        .unwrap();
    assert!(
        matches!(output.next().await.unwrap(), ToolRespItem::Completed(text) if text == "terminal:outer")
    );
    let mut runtime = crate::ToolsRuntime::new().with_plugins(manager);
    crate::tools::register_default_tools(&mut runtime);
    let describe = |name: &str| runtime.select_with_context(&ctx, TaskType::Tool, name.to_owned());
    assert!(
        describe("read_file")
            .await
            .unwrap_err()
            .to_string()
            .contains("No terminal Tools.desc handler")
    );
    assert!(
        describe("no_handler")
            .await
            .unwrap_err()
            .to_string()
            .contains("No selected Tools.desc implementation")
    );
}

#[tokio::test]
async fn agent_hook_routes_actual_id_and_deduplicates_the_first_matching_class() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    write_routed(
        dir.path(),
        "agent_hooks",
        "direct",
        json!([
            {"point":"SingleAgentHook","agent_id":"fae-[a-z]+","implementation":"Scoped"},
            {"point":"SingleAgentHook","implementation":"Global"},
            {"point":"SingleAgentHook","agent_id":"fae-child","implementation":"Scoped"},
        ]),
        r#"class Scoped(SingleAgentHook):
    async def on_prompt(self,ctx,value): return value+'S'
class Global(SingleAgentHook):
    async def on_prompt(self,ctx,value): return value+'G'
"#,
    );
    for (id, api) in [("legacy_two", "0.2.0"), ("legacy_three", "0.3.0")] {
        write_configured(
            dir.path(),
            id,
            json!({
                "plugin_version":"1.0.0","description":id,"fae_plugin_api_version":api,
                "mounts":[{"point":"SingleAgentHook","agent_id":"fae-.*","implementation":"Demo"}]
            }),
            "class Demo(SingleAgentHook):\n    async def on_prompt(self,ctx,value): return value+'L'",
        );
    }
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load_all().await.unwrap();
    let (ctx, _) = root(&engine, &manager, "alice");
    for (id, expected) in [
        ("fae", "G"),
        ("fae-child", "SG"),
        ("fae-child2", "G"),
        ("fae-.*", "GLL"),
    ] {
        assert_eq!(
            agent_prompt(&adapter, &ctx, id, "").await.unwrap(),
            expected,
            "{id}"
        );
    }
}

#[tokio::test]
async fn one_direct_node_cannot_claim_the_same_model_twice() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    write_routed(
        dir.path(),
        "models",
        "direct",
        json!([
            {"point":"Models","name":"plugin:vendor/.+","implementation":"Demo"},
            {"point":"Models","name":r"plugin:vendor/model\.v2","implementation":"Demo"},
        ]),
        "class Demo(Models):\n    async def exec(self,ctx,request): raise AssertionError('conflicting model executed')",
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load_all().await.unwrap();
    let (ctx, _) = root(&engine, &manager, "alice");
    let request = serde_json::from_value(json!({
        "model":"plugin:vendor/model.v2","messages":[{"role":"user","content":"hi"}],
    }))
    .unwrap();
    assert!(
        adapter
            .model(&ctx, request)
            .await
            .unwrap_err()
            .to_string()
            .contains("plugin:vendor/model.v2: models:0, models:1")
    );
}

#[tokio::test]
async fn context_bridge_public_facts_output_and_local_child_cancel() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "bridge",
        "direct",
        "SingleAgentHook",
        r#"class Demo(SingleAgentHook):
    async def on_prompt(self,ctx,value):
        engine=await ctx.get_engine()
        assert engine.same_engine(await ctx.get_engine())
        assert (await ctx.read_summary()).user_info.user_id == 'alice'
        session=await ctx.get_session()
        await session.send([TextContent('before')])
        child=await ctx.fork(ContextChildSpec('plugin-child'))
        assert child.execution_id == ctx.execution_id
        assert child.invocation_id != ctx.invocation_id
        await child.cancel_local('child only')
        assert (await ctx.read_summary()).context.latest_execution.status == ExecutionStatus.RUNNING
        await session.send([TextContent('after')])
        return value+'ok'
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("bridge").await.unwrap();
    let (ctx, session) = root(&engine, &manager, "alice");
    assert_eq!(prompt(&adapter, &ctx, "").await.unwrap(), "ok");
    let outputs = session.outputs().await;
    assert_eq!(outputs.len(), 2);
    assert!(outputs.iter().all(|o| {
        o.execution_id
            == ctx
                .scope()
                .unwrap()
                .execution
                .as_ref()
                .unwrap()
                .execution_id
    }));
    assert_eq!(
        outputs[0].content,
        vec![fae_agent::protocol::ContentBlock::Text {
            text: "before".into()
        }]
    );
    assert_eq!(
        outputs[1].content,
        vec![fae_agent::protocol::ContentBlock::Text {
            text: "after".into()
        }]
    );
    assert!(!ctx.state().current().is_terminal());
}
#[tokio::test]
async fn concurrent_sessions_use_one_worker_without_serializing() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "parallel",
        "direct",
        "SingleAgentHook",
        r#"class Demo(SingleAgentHook):
    def __init__(self):
        self.count=0
        self.ready=asyncio.Event()
    async def on_prompt(self,ctx,value):
        self.count+=1
        if self.count==2: self.ready.set()
        await self.ready.wait()
        return (await ctx.read_summary()).user_info.user_id
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("parallel").await.unwrap();
    let (a, _) = root(&engine, &manager, "alice");
    let (b, _) = root(&engine, &manager, "bob");
    let (a, b) = tokio::join!(prompt(&adapter, &a, ""), prompt(&adapter, &b, ""));
    assert_eq!(a.unwrap(), "alice");
    assert_eq!(b.unwrap(), "bob");
}
#[tokio::test]
async fn model_patterns_route_aliases_and_keep_running_execution_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let executions = dir.path().join("executions");
    let body = format!(
        r#"class Demo(Models):
    async def exec(self,ctx,request):
        from pathlib import Path
        with Path({executions:?}).open('a') as output:
            output.write(request.model+'\n')
        return ModelResponse.completed({{'id':'r','object':'chat.completion','created':0,
            'model':request.model,'choices':[{{'index':0,'message':{{'role':'assistant',
            'content':request.model}},'finish_reason':'stop'}}]}})
"#
    );
    write_model(dir.path(), "alpha", "family-.+", &body);
    write_model(
        dir.path(),
        "beta",
        "other",
        "class Demo(Models):\n    async def exec(self,ctx,request): raise AssertionError('unmatched model executed')",
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("alpha").await.unwrap();
    manager.load("beta").await.unwrap();
    let (old, _) = root(&engine, &manager, "alice");
    let request = |model: &str| {
        serde_json::from_value::<CreateChatCompletionRequest>(
            serde_json::json!({"model":model,"messages":[{"role":"user","content":"hi"}]}),
        )
        .unwrap()
    };
    for model in ["family-one", "family-two"] {
        let response = adapter.model(&old, request(model)).await.unwrap();
        assert!(matches!(response,ModelResponse::Completed(response)
            if response.choices[0].message.content.as_deref()==Some(model)));
    }
    assert!(
        adapter
            .try_model(&old, request("native"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        adapter
            .model(&old, request("bad-result"))
            .await
            .unwrap_err()
            .to_string()
            .contains("plugin_model_not_found")
    );
    let before = manager.snapshot();
    let candidate = dir.path().join("beta.py");
    std::fs::write(&candidate, format!(
        "from fae_plugin import *\ndef plugin_config():\n    return {{'plugin_version':'1.0.0','description':'invalid','fae_plugin_api_version':'0.4.0','mounts':[{{'point':'Models','name':'[','implementation':'Demo'}}]}}\n{body}"
    )).unwrap();
    let error = manager.install(&candidate).await.unwrap_err();
    assert!(format!("{error:#}").contains("plugin beta: Models.name has invalid regex"));
    assert!(Arc::ptr_eq(&before, &manager.snapshot()));
    assert!(
        std::fs::read_to_string(dir.path().join("plugins/beta.py"))
            .unwrap()
            .contains("other")
    );
    write_model(dir.path(), "beta", "family-one", &body);
    manager.load("beta").await.unwrap();
    let (new, _) = root(&engine, &manager, "bob");
    assert!(
        adapter
            .model(&new, request("family-one"))
            .await
            .unwrap_err()
            .to_string()
            .contains("plugin_model_conflict: Models family-one: alpha:0, beta:0")
    );
    assert_eq!(
        std::fs::read_to_string(&executions)
            .unwrap()
            .lines()
            .count(),
        2
    );
    // Existing runs keep their matchers and Worker instances.
    let response = adapter.model(&old, request("family-one")).await.unwrap();
    assert!(matches!(response,ModelResponse::Completed(response)
        if response.choices[0].message.content.as_deref()==Some("family-one")));
    let restored = PluginManager::new(dir.path());
    restored.load_all().await.unwrap();
    assert_eq!(restored.snapshot().nodes.len(), 2);
    assert_eq!(
        restored.status("alpha").unwrap()["alpha"]["declaration"]["mounts"][0]["name"],
        "family-.+"
    );
}

#[tokio::test]
async fn model_stream_and_python_wrapper_pull_host_chunks() {
    let dir = tempfile::tempdir().unwrap();
    write_model(
        dir.path(),
        "model",
        "plugin:model/default",
        r#"class Demo(Models):
    async def exec(self,ctx,request):
        return ModelResponse.streaming(self.chunks(ctx,request))
    async def chunks(self,ctx,request):
        await ctx.session.send([TextContent('stream alive')])
        base={'id':'r','object':'chat.completion.chunk','created':0,'model':request.model}
        yield {**base,'choices':[{'index':0,'delta':{'role':'assistant','content':'hello'},'finish_reason':None}]}
        yield {**base,'choices':[{'index':0,'delta':{},'finish_reason':'stop'}]}
"#,
    );
    write(
        dir.path(),
        "wrapper",
        "direct",
        "SingleAgentHook",
        r#"class Demo(SingleAgentHook):
    async def on_model_resp(self,ctx,response):
        if not response.is_streaming: return response
        return ModelResponse.streaming(self.wrap(response))
    async def wrap(self,response):
        async for chunk in response:
            if chunk['choices'][0]['delta'].get('content'):
                chunk['choices'][0]['delta']['content']+='!'
            yield chunk
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("model").await.unwrap();
    manager.load("wrapper").await.unwrap();
    let (ctx, session) = root(&engine, &manager, "alice");
    let request: CreateChatCompletionRequest = serde_json::from_value(serde_json::json!({
        "model":"plugin:model/default","messages":[{"role":"user","content":"hi"}],"stream":true}))
    .unwrap();
    let response = adapter.model(&ctx, request).await.unwrap();
    let agent = SingleAgentInfo {
        name: "fae".into(),
        desc: "".into(),
        user_id: "alice".into(),
        session_id: "s".into(),
        metadata: Default::default(),
    };
    let response = adapter
        .on_model_resp(
            &SingleAgentHookContext {
                ctx: &ctx,
                plan_id: "p",
                turn_id: 1,
                agent: &agent,
                task_id: None,
            },
            response,
        )
        .await
        .unwrap();
    let chunks = response.into_stream().unwrap().collect::<Vec<_>>().await;
    assert_eq!(chunks.len(), 2);
    assert_eq!(
        chunks[0].as_ref().unwrap().choices[0]
            .delta
            .content
            .as_deref(),
        Some("hello!")
    );
    assert!(chunks.iter().all(|c| c.is_ok()));
    assert_eq!(
        session.outputs().await[0].content,
        vec![fae_agent::protocol::ContentBlock::Text {
            text: "stream alive".into()
        }]
    );
}

#[tokio::test]
async fn cancelling_an_idle_stream_closes_generator_without_another_poll() {
    let dir = tempfile::tempdir().unwrap();
    write_model(
        dir.path(),
        "idle",
        "plugin:idle/default",
        r#"class Demo(Models):
    def __init__(self):
        self.closed = asyncio.Event()
    async def exec(self,ctx,request):
        if (await ctx.read_summary()).user_info.user_id == 'bob':
            await self.closed.wait()
            return ModelResponse.completed({'id':'r','object':'chat.completion','created':0,
                'model':request.model,'choices':[{'index':0,'message':{'role':'assistant','content':'closed'},
                'finish_reason':'stop'}]})
        return ModelResponse.streaming(self.chunks(request))
    async def chunks(self,request):
        try:
            yield {'id':'r','object':'chat.completion.chunk','created':0,'model':request.model,
                'choices':[{'index':0,'delta':{'content':'visible'},'finish_reason':None}]}
            await asyncio.Event().wait()
        finally:
            self.closed.set()
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("idle").await.unwrap();
    let (alice, probe) = root(&engine, &manager, "alice");
    let (bob, _) = root(&engine, &manager, "bob");
    let request: CreateChatCompletionRequest = serde_json::from_value(serde_json::json!({
        "model":"plugin:idle/default","messages":[{"role":"user","content":"hi"}],"stream":true
    }))
    .unwrap();
    let mut stream = adapter
        .model(&alice, request.clone())
        .await
        .unwrap()
        .into_stream()
        .unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().choices[0]
            .delta
            .content
            .as_deref(),
        Some("visible")
    );
    let scope = alice.scope().unwrap();
    let binding = scope.execution.as_ref().unwrap();
    binding
        .session
        .stop(&binding.execution_id, "stop idle stream".into())
        .unwrap();
    binding
        .session
        .finishing(
            &binding.execution_id,
            ExecutionOutcome::Cancelled {
                reason: "stop idle stream".into(),
            },
        )
        .unwrap();
    binding
        .session
        .cleaned(&binding.execution_id, &binding.invocation_id)
        .unwrap();
    assert!(binding.session.read_summary().active_execution.is_some());
    // Keep the stream alive without polling. Bob's request is a cleanup barrier.
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        adapter.model(&bob, request),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(response,ModelResponse::Completed(response) if response.choices[0].message.content.as_deref()==Some("closed"))
    );
    assert!(stream.next().await.unwrap().is_err());
    let mut events = probe.events.lock().await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(event) = events.recv().await {
            if matches!(event, SessionControlEvent::Finished { .. }) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(binding.session.read_summary().active_execution.is_none());
}

#[tokio::test]
async fn query_completion_sends_final_output_and_skips_later_plugins() {
    for mode in ["direct", "chain"] {
        let dir = tempfile::tempdir().unwrap();
        if mode == "chain" {
            for id in ["outer", "middle"] {
                write(
                    dir.path(),
                    id,
                    "chain",
                    "SingleAgentHook",
                    r#"class Demo(ChainSingleAgentHook):
    async def on_query(self,ctx,value,*,next):
        result = await next(value)
        if value == 'byte --models':
            raise RuntimeError('completed query resumed outer chain')
        return result
"#,
                );
            }
        }
        let base = if mode == "chain" {
            "ChainSingleAgentHook"
        } else {
            "SingleAgentHook"
        };
        let next = if mode == "chain" { ",*,next" } else { "" };
        write(
            dir.path(),
            "command",
            mode,
            "SingleAgentHook",
            &format!(
                "class Demo({base}):\n    async def on_query(self,ctx,value{next}):\n        if value.strip() == 'byte --models':\n            await ctx.complete_query('model table')\n            raise RuntimeError('completion must not return')\n        return {}\n",
                if mode == "chain" {
                    "await next(value)"
                } else {
                    "value"
                }
            ),
        );
        write(
            dir.path(),
            "later",
            "direct",
            "SingleAgentHook",
            "class Demo(SingleAgentHook):\n    async def on_query(self,ctx,value):\n        return value+' later'",
        );
        let (manager, engine, adapter) = setup(dir.path()).await;
        manager.load_all().await.unwrap();
        let (ctx, probe) = root(&engine, &manager, "alice");
        let agent = SingleAgentInfo {
            name: "fae".into(),
            desc: "".into(),
            user_id: "alice".into(),
            session_id: "s".into(),
            metadata: Default::default(),
        };
        let query = adapter
            .on_query(
                &SingleAgentHookContext {
                    ctx: &ctx,
                    plan_id: "p",
                    turn_id: 1,
                    agent: &agent,
                    task_id: None,
                },
                "byte --models".into(),
            )
            .await
            .unwrap();
        assert_eq!(query, "byte --models");
        assert!(matches!(
            &*ctx.state().current(),
            ContextState::Succeeded { .. }
        ));
        assert_eq!(
            ctx.result::<serde_json::Value>().await.unwrap(),
            "model table"
        );
        let outputs = probe.outputs().await;
        assert_eq!(outputs.len(), 1);
        assert_eq!(
            outputs[0].content,
            vec![fae_agent::protocol::ContentBlock::Text {
                text: "model table".into()
            }]
        );
        assert!(matches!(&outputs[0].source,
            fae_agent::protocol::OutputSource::PluginResult { plugin_id } if plugin_id == "command"));
        let (normal, normal_probe) = root(&engine, &manager, "bob");
        assert_eq!(
            adapter
                .on_query(
                    &SingleAgentHookContext {
                        ctx: &normal,
                        plan_id: "p",
                        turn_id: 1,
                        agent: &agent,
                        task_id: None
                    },
                    "hello".into()
                )
                .await
                .unwrap(),
            "hello later"
        );
        assert!(!normal.state().current().is_terminal());
        assert!(normal_probe.outputs().await.is_empty());
    }
}

#[tokio::test]
async fn query_completion_is_rejected_outside_query_and_on_child_contexts() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "restricted",
        "direct",
        "SingleAgentHook",
        r#"class Demo(SingleAgentHook):
    async def on_query(self,ctx,value):
        child = await ctx.fork(ContextChildSpec(operation='test'))
        try:
            await child.complete_query('invalid child result')
        except Exception as error:
            assert 'on_query context' in str(error)
        else:
            raise RuntimeError('child completed its parent')
        await child.cancel_local()
        return value
    async def on_prompt(self,ctx,value):
        try:
            await ctx.complete_query('invalid prompt result')
        except Exception as error:
            assert 'on_query context' in str(error)
        else:
            raise RuntimeError('prompt completed query')
        return value
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load_all().await.unwrap();
    let (ctx, probe) = root(&engine, &manager, "alice");
    assert_eq!(prompt(&adapter, &ctx, "prompt").await.unwrap(), "prompt");
    let agent = SingleAgentInfo {
        name: "fae".into(),
        desc: "".into(),
        user_id: "alice".into(),
        session_id: "s".into(),
        metadata: Default::default(),
    };
    assert_eq!(
        adapter
            .on_query(
                &SingleAgentHookContext {
                    ctx: &ctx,
                    plan_id: "p",
                    turn_id: 1,
                    agent: &agent,
                    task_id: None
                },
                "hello".into()
            )
            .await
            .unwrap(),
        "hello"
    );
    assert!(!ctx.state().current().is_terminal());
    assert!(probe.outputs().await.is_empty());
}

#[tokio::test]
async fn plugin_completion_uses_hook_return_and_exposes_no_terminal_write_api() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "success",
        "direct",
        "SingleAgentHook",
        r#"class Demo(SingleAgentHook):
    async def on_prompt(self,ctx,value):
        assert not hasattr(ctx, 'set_state')
        assert not hasattr(ctx, 'bind_scope')
        return 'plugin result'
"#,
    );
    write_model(
        dir.path(),
        "typed",
        "plugin:typed/default",
        r#"class Demo(Models):
    async def exec(self,ctx,request):
        assert not hasattr(ctx, 'set_state')
        return ModelResponse.completed({'id':'r','object':'chat.completion','created':0,
            'model':request.model,'choices':[{'index':0,'message':{'role':'assistant','content':'typed'},
            'finish_reason':'stop'}]})
"#,
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("success").await.unwrap();
    manager.load("typed").await.unwrap();
    let (agent, _) = root(&engine, &manager, "alice");
    assert_eq!(prompt(&adapter, &agent, "").await.unwrap(), "plugin result");
    assert!(!agent.state().current().is_terminal());
    let (model, _) = root(&engine, &manager, "bob");
    let request = serde_json::from_value(serde_json::json!({
        "model":"plugin:typed/default","messages":[{"role":"user","content":"hi"}]
    }))
    .unwrap();
    let response = adapter.model(&model, request).await.unwrap();
    assert!(matches!(response,ModelResponse::Completed(response)
        if response.choices[0].message.content.as_deref()==Some("typed")));
    assert!(!model.state().current().is_terminal());
}

#[tokio::test]
async fn passthrough_native_stream_retains_lease_until_eof() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "passthrough",
        "direct",
        "SingleAgentHook",
        "class Demo(SingleAgentHook):\n    pass",
    );
    let (manager, engine, adapter) = setup(dir.path()).await;
    manager.load("passthrough").await.unwrap();
    let (ctx, _) = root(&engine, &manager, "alice");
    let agent = SingleAgentInfo {
        name: "fae".into(),
        desc: "".into(),
        user_id: "alice".into(),
        session_id: "s".into(),
        metadata: Default::default(),
    };
    let native=ModelResponse::Streaming(Box::pin(tokio_stream::iter(vec![Ok(
        serde_json::from_value(serde_json::json!({"id":"r","object":"chat.completion.chunk","model":"native","created":0,
            "choices":[{"index":0,"delta":{"content":"native"},"finish_reason":"stop"}]})).unwrap()
    )])));
    let response = adapter
        .on_model_resp(
            &SingleAgentHookContext {
                ctx: &ctx,
                plan_id: "p",
                turn_id: 1,
                agent: &agent,
                task_id: None,
            },
            native,
        )
        .await
        .unwrap();
    assert_eq!(
        manager.status("passthrough").unwrap()["passthrough"]["runtime"]["active_streams"],
        1
    );
    let mut stream = response.into_stream().unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().choices[0]
            .delta
            .content
            .as_deref(),
        Some("native")
    );
    assert!(stream.next().await.is_none());
    assert_eq!(
        manager.status("passthrough").unwrap()["passthrough"]["runtime"]["active_streams"],
        0
    );
}
