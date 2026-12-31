include!("support/service_fixture.rs");
use fae_agent::{
    ExecutionId, ExecutionOutcome, ExecutionStatus, PlanTarget, RequestId, SessionId,
    protocol::{
        AcceptanceCertainty, ConfigUpdateRequest, ContentBlock, ConversationListRequest, Empty,
        EventPayload, ExecutionGetRequest, ExecutionStartRequest, ExecutionSteerRequest,
        ExecutionStopRequest, Message as ProtocolMessage, MessagePayload, RequestPayload,
        ResponseCode, ResponseMessage, ResponsePayload, ServerFrame, SessionCreateRequest,
        SessionListRequest, SessionStateRequest, SubscribeRequest,
    },
};

fn create(service: &Service, target: PlanTarget) -> SessionCreateRequest {
    SessionCreateRequest {
        session_id: None,
        name: "test session".into(),
        target,
        workspace: Some(service.home.to_string_lossy().into()),
        options: Default::default(),
        channels: vec![],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_metadata_tracks_committed_run_and_description() {
    use fae_agent::{
        SessionCatalogRequest, SessionDescUpdateRequest, SessionGetRequest, SessionOwner,
        SessionRunRequest, SessionStatus, SessionTimeRange,
    };

    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (base, mut model_requests, model_task) = model_with_gate(Some(gate.clone())).await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let mut client = agent(&service).await;
    let id = SessionId::new(client.sid()).unwrap();
    let owner = SessionOwner::Agent {
        agent_id: "fae".into(),
    };
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let inspect = || {
        ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            None,
            RequestPayload::SessionInspect(SessionGetRequest {
                owner: owner.clone(),
                session_id: Some(id.clone()),
                name: None,
                user_id: None,
            }),
        )
        .unwrap()
    };
    let request = inspect();
    let Some(ResponsePayload::SessionInspect(new)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(new.status, SessionStatus::New);
    assert_eq!(new.turn_count.accepted, 0);
    assert!(new.turn_count.exact);
    assert_eq!(new.desc, None);

    let run = ProtocolMessage::request(
        RequestId::new("run-metadata").unwrap(),
        None,
        RequestPayload::SessionRun(SessionRunRequest {
            session_id: Some(id.clone()),
            agent_id: None,
            input: client::text_content("metadata input"),
            steer: false,
            name: None,
            desc: Some("track release verification".into()),
            workspace: None,
        }),
    )
    .unwrap();
    let Some(ResponsePayload::SessionRun(first)) =
        exchange(&mut socket, &run).await.decode_for(&run).unwrap()
    else {
        panic!()
    };
    let Some(ResponsePayload::SessionRun(replay)) =
        exchange(&mut socket, &run).await.decode_for(&run).unwrap()
    else {
        panic!()
    };
    assert_eq!(first, replay);
    assert_eq!(first.session_id, id);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), model_requests.recv())
            .await
            .unwrap()
            .as_deref(),
        Some("metadata input")
    );

    let request = inspect();
    let Some(ResponsePayload::SessionInspect(active)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(active.status, SessionStatus::Running);
    assert_eq!(
        active.active_execution.unwrap().execution_id,
        first.execution_id
    );
    assert_eq!(active.turn_count.accepted, 1);
    assert_eq!(active.desc.as_deref(), Some("track release verification"));

    let response = client
        .request(RequestPayload::SessionDescUpdate(
            SessionDescUpdateRequest {
                desc: Some("verified release checklist".into()),
            },
        ))
        .await
        .unwrap();
    let ResponsePayload::SessionDescUpdate(updated) = response else {
        panic!()
    };
    assert_eq!(updated.status, SessionStatus::Running);
    assert_eq!(updated.desc.as_deref(), Some("verified release checklist"));
    assert!(
        client
            .request(RequestPayload::SessionArchive(Empty {}))
            .await
            .is_err()
    );

    gate.add_permits(1);
    assert_eq!(finish(&mut client).await.0, first.execution_id);
    let request = inspect();
    let Some(ResponsePayload::SessionInspect(waiting)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(waiting.status, SessionStatus::Waiting);
    assert_eq!(
        waiting.latest_execution.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert!(waiting.active_execution.is_none());
    assert_eq!(waiting.turn_count.accepted, 1);

    let list = ProtocolMessage::request(
        RequestId::new("list-metadata").unwrap(),
        None,
        RequestPayload::SessionCatalogList(SessionCatalogRequest {
            owner: owner.clone(),
            user_id: None,
            status: Some(SessionStatus::Waiting),
            time: Some(SessionTimeRange {
                from: Some(waiting.last_used_at),
                to: None,
            }),
            regex: Some("(?m)^verified release".into()),
            limit: Some(1),
            cursor: None,
        }),
    )
    .unwrap();
    let Some(ResponsePayload::SessionCatalogList(page)) = exchange(&mut socket, &list)
        .await
        .decode_for(&list)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].session_id, id);
    assert!(page.next_cursor.is_none());

    client
        .request(RequestPayload::SessionDescUpdate(
            SessionDescUpdateRequest { desc: None },
        ))
        .await
        .unwrap();
    client
        .request(RequestPayload::SessionArchive(Empty {}))
        .await
        .unwrap();
    let request = inspect();
    let Some(ResponsePayload::SessionInspect(archived)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!("expected archived metadata");
    };
    assert_eq!(archived.status, SessionStatus::Archived);
    let restart = ProtocolMessage::request(
        RequestId::new("run-after-archive").unwrap(),
        None,
        RequestPayload::SessionRun(SessionRunRequest {
            session_id: Some(id.clone()),
            agent_id: None,
            input: client::text_content("this session is archived"),
            steer: false,
            name: None,
            desc: None,
            workspace: None,
        }),
    )
    .unwrap();
    assert_eq!(
        exchange(&mut socket, &restart).await.code,
        ResponseCode::Conflict
    );
    service.stop().await;
    let entry = fae_engine::SessionRuntime::with_host_dir(&service.home)
        .read_session_entry("fae", "master", id.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(entry.desc, None);
    assert_eq!(entry.turns().accepted, 1);
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_run_and_steer_replay_preserve_admission_after_restart() {
    use fae_agent::SessionRunRequest;

    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (base, mut model_requests, model_task) = model_with_gate(Some(gate)).await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let make_request = |id, session_id, input, steer| {
        ProtocolMessage::request(
            RequestId::new(id).unwrap(),
            None,
            RequestPayload::SessionRun(SessionRunRequest {
                session_id,
                agent_id: Some("fae".into()),
                input: client::text_content(input),
                steer,
                name: None,
                desc: None,
                workspace: None,
            }),
        )
        .unwrap()
    };
    let run = make_request("durable-run", None, "first input", false);
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let Some(ResponsePayload::SessionRun(accepted)) =
        exchange(&mut socket, &run).await.decode_for(&run).unwrap()
    else {
        panic!("expected a run receipt");
    };
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), model_requests.recv())
            .await
            .unwrap()
            .as_deref(),
        Some("first input")
    );
    let steer = make_request(
        "durable-steer",
        Some(accepted.session_id.clone()),
        "supplemental input",
        true,
    );
    let Some(ResponsePayload::SessionRun(steered)) = exchange(&mut socket, &steer)
        .await
        .decode_for(&steer)
        .unwrap()
    else {
        panic!("expected a steer receipt");
    };
    assert!(steered.steered);
    assert_eq!(accepted.execution_id, steered.execution_id);

    service.child.kill().unwrap();
    service.child.wait().unwrap();
    drop(socket);
    let home = std::mem::take(&mut service.home);
    let mut service = Service::start_with_home(Some(&base), Some(&home)).await;
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    for (request, expected) in [(&run, &accepted), (&steer, &steered)] {
        let Some(ResponsePayload::SessionRun(replayed)) = exchange(&mut socket, request)
            .await
            .decode_for(request)
            .unwrap()
        else {
            panic!("expected the original receipt");
        };
        assert_eq!(&replayed, expected);
    }
    let changed = make_request("durable-run", None, "changed input", false);
    let rejection = exchange(&mut socket, &changed).await;
    assert_eq!(rejection.code, ResponseCode::Conflict);
    let entry = fae_engine::SessionRuntime::with_host_dir(&service.home)
        .read_session_entry("fae", "master", accepted.session_id.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(entry.turns().accepted, 1);
    assert_eq!(
        entry.latest_error_code.as_deref(),
        Some("service_interrupted")
    );
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_run_storage_failure_keeps_unaccepted_session_new() {
    let mut service = Service::start(None).await;
    service.init("fae").await;
    let client = agent(&service).await;
    let sid = SessionId::new(client.sid()).unwrap();
    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    let snapshot = runtime
        .session_config_path("fae", "master", sid.as_str())
        .unwrap();
    let original = std::fs::read(&snapshot).unwrap();
    std::fs::remove_file(&snapshot).unwrap();
    std::fs::create_dir(&snapshot).unwrap();
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let run = ProtocolMessage::request(
        RequestId::new("run-storage-failure").unwrap(),
        None,
        RequestPayload::SessionRun(fae_agent::SessionRunRequest {
            session_id: Some(sid.clone()),
            agent_id: Some("fae".into()),
            input: client::text_content("must not start"),
            steer: false,
            name: Some("must not rename".into()),
            desc: Some("must not persist".into()),
            workspace: None,
        }),
    )
    .unwrap();
    assert_eq!(
        exchange(&mut socket, &run).await.code,
        ResponseCode::StorageError
    );
    std::fs::remove_dir(&snapshot).unwrap();
    std::fs::write(&snapshot, original).unwrap();
    let inspect = ProtocolMessage::request(
        RequestId::new("inspect-after-save-failure").unwrap(),
        None,
        RequestPayload::SessionInspect(fae_agent::SessionGetRequest {
            owner: fae_agent::SessionOwner::Agent {
                agent_id: "fae".into(),
            },
            session_id: Some(sid),
            name: None,
            user_id: None,
        }),
    )
    .unwrap();
    let Some(ResponsePayload::SessionInspect(metadata)) = exchange(&mut socket, &inspect)
        .await
        .decode_for(&inspect)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(metadata.status, fae_agent::SessionStatus::New);
    assert_eq!(metadata.name, "test session");
    assert_eq!(metadata.desc, None);
    assert_eq!(metadata.turn_count.accepted, 0);
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_catalog_orders_usage_and_resolves_names_without_touching_sessions() {
    let mut service = Service::start(None).await;
    service.init("fae").await;
    let mut first = agent(&service).await;
    let second = agent(&service).await;
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let list = |limit| {
        ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            None,
            RequestPayload::SessionList(SessionListRequest {
                agent_id: "fae".into(),
                limit,
            }),
        )
        .unwrap()
    };
    let state = |name: &str| {
        ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            None,
            RequestPayload::SessionState(SessionStateRequest {
                agent_id: "fae".into(),
                name: name.into(),
            }),
        )
        .unwrap()
    };
    let request = list(1);
    let Some(ResponsePayload::SessionList(rows)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!("expected catalog list");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id.as_str(), second.sid());
    assert_eq!(
        exchange(&mut socket, &state("test session")).await.code,
        ResponseCode::Conflict
    );
    first
        .request(RequestPayload::SessionConfigUpdate(ConfigUpdateRequest {
            name: Some("发布排查".into()),
            options: Some(fae_agent::ExecutionOptions {
                mode: Some(fae_agent::AgentMode::Todo),
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
    let request = state("发布排查");
    let Some(ResponsePayload::SessionState(found)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!("expected catalog state");
    };
    assert!(found.online);
    assert_eq!(
        found.summary.session_config.session_id.as_str(),
        first.sid()
    );
    assert_eq!(
        found.summary.session_config.options.mode,
        Some(fae_agent::AgentMode::Todo)
    );
    let request = state(second.sid());
    let Some(ResponsePayload::SessionState(queried)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!("expected catalog state by ID");
    };
    assert_eq!(queried.last_used_at, rows[0].last_used_at);
    let request = list(10);
    let Some(ResponsePayload::SessionList(rows)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!("expected updated order");
    };
    assert_eq!(rows[0].session_id.as_str(), first.sid());
    assert_eq!(rows[0].name, "发布排查");
    assert_eq!(rows[1].session_id.as_str(), second.sid());
    assert_eq!(rows[1].name, "test session");
    assert_eq!(
        exchange(&mut socket, &state("不存在")).await.code,
        ResponseCode::NotFound
    );
    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    runtime
        .add(
            "fae",
            "master",
            "older-history",
            &[fae_agent::SessionMessage::user("old")],
        )
        .await
        .unwrap();
    let request = state("older-history");
    let Some(ResponsePayload::SessionState(older)) = exchange(&mut socket, &request)
        .await
        .decode_for(&request)
        .unwrap()
    else {
        panic!("expected legacy history session");
    };
    assert!(older.legacy && !older.online);
    assert!(older.summary.active_execution.is_none());
    let first_id = first.sid().to_owned();
    let config_path = runtime
        .session_config_path("fae", "master", &first_id)
        .unwrap();
    assert!(config_path.is_file());
    assert!(!service.home.join("session-catalog").exists());
    drop(socket);
    drop(first);
    drop(second);
    service.stop().await;
    // Inspect the persisted result after the host no longer has any live session.
    let fae_engine::SessionCatalogMatch::Found(persisted) =
        runtime.session_state("fae", "master", &first_id).unwrap()
    else {
        panic!("missing persisted session");
    };
    assert_eq!(persisted.summary.session_config.name, "发布排查");

    // An old catalog snapshot and workspace-only file can coexist before migration.
    let old = service
        .home
        .join(format!("session-catalog/fae/master/local/{first_id}.json"));
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::rename(&config_path, &old).unwrap();
    std::fs::write(&config_path, serde_json::to_vec(&service.home).unwrap()).unwrap();
    runtime.migrate_session_catalog().unwrap();
    assert!(!service.home.join("session-catalog").exists());
    let Some(fae_engine::StoredSessionConfig::Snapshot(migrated)) = runtime
        .read_session_config("fae", "master", &first_id)
        .unwrap()
    else {
        panic!("expected migrated snapshot alongside history");
    };
    assert_eq!(migrated.summary, persisted.summary);
    assert_eq!(migrated.last_used_at, persisted.last_used_at);
}
async fn agent(service: &Service) -> Client {
    Client::open(
        &service.home,
        &service.config,
        create(
            service,
            PlanTarget::Agent {
                agent_id: "fae".into(),
            },
        ),
        None,
        None,
        None,
    )
    .await
    .unwrap()
}
async fn workflow(service: &Service, id: &str) -> Client {
    Client::open(
        &service.home,
        &service.config,
        create(
            service,
            PlanTarget::Workflow {
                workflow_id: id.into(),
            },
        ),
        None,
        None,
        None,
    )
    .await
    .unwrap()
}
fn start_payload(input: Vec<ContentBlock>) -> RequestPayload {
    RequestPayload::SessionExecutionStart(ExecutionStartRequest {
        input,
        target: None,
        workspace: None,
        options: None,
    })
}
async fn start_agent(client: &mut Client, text: &str) -> ExecutionId {
    let ResponsePayload::SessionExecutionStart(accepted) = client
        .request(start_payload(client::text_content(text)))
        .await
        .unwrap()
    else {
        panic!()
    };
    accepted.execution_id
}
async fn start_workflow(client: &mut Client) -> ExecutionId {
    let ResponsePayload::SessionExecutionStart(accepted) = client
        .request(start_payload(vec![ContentBlock::Json { value: json!({}) }]))
        .await
        .unwrap()
    else {
        panic!()
    };
    accepted.execution_id
}
async fn finish(client: &mut Client) -> (ExecutionId, ExecutionOutcome) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let MessagePayload::Event(EventPayload::ExecutionFinished(finished)) =
                client.next().await.unwrap().payload
            {
                return (finished.execution_id, finished.outcome);
            }
        }
    })
    .await
    .unwrap()
}

fn metrics_request(sid: &str, execution_id: ExecutionId) -> ProtocolMessage {
    ProtocolMessage::request(
        RequestId::new(wd_tools::uuid::v4()).unwrap(),
        Some(SessionId::new(sid).unwrap()),
        RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(execution_id),
            input_request_id: None,
        }),
    )
    .unwrap()
}

async fn execution_metrics(
    service: &Service,
    sid: &str,
    id: ExecutionId,
) -> fae_agent::protocol::ExecutionMetrics {
    let mut socket = client::connect(
        &service.home,
        &service.config,
        "/api/0.1.0/session?thinking=1&metrics=1",
    )
    .await
    .unwrap();
    let get = metrics_request(sid, id);
    let Some(ResponsePayload::SessionExecutionGet(result)) =
        exchange(&mut socket, &get).await.decode_for(&get).unwrap()
    else {
        panic!("expected execution result");
    };
    result.metrics.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn execution_metrics_count_nested_agents_and_negotiate_on_reconnect() {
    let (base, _requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    for id in ["fae", "worker", "leaf"] {
        service.init(id).await;
    }
    for (parent, child) in [("fae", "worker"), ("worker", "leaf")] {
        let path = service.home.join(format!("agents/{parent}_config.json"));
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["sub_agents"] = json!([{"type":"local","id":child}]);
        config["model"]["max_context_tokens"] = json!(128_000);
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    }
    let mut caller = agent(&service).await;
    let mut concurrent = agent(&service).await;
    start_agent(&mut caller, "local:delegate:nested:delegate:leaf task").await;
    start_agent(&mut concurrent, "independent session").await;
    let ((id, result), (other_id, other_result)) =
        tokio::join!(finish(&mut caller), finish(&mut concurrent));
    assert!(client::outcome_result(result).is_ok());
    assert!(client::outcome_result(other_result).is_ok());
    let sid = caller.sid().to_owned();
    drop(caller);

    let get = metrics_request(&sid, id);
    let mut full = client::connect(
        &service.home,
        &service.config,
        "/api/0.1.0/session?thinking=1&metrics=1",
    )
    .await
    .unwrap();
    let response = exchange(&mut full, &get).await;
    let metrics = &response.payload["metrics"];
    assert_eq!(
        metrics["usage"],
        json!({
            "input_tokens":65, "output_tokens":35, "total_tokens":115, "complete":true
        })
    );
    assert!(metrics["next_context_tokens"].as_u64().unwrap() > 0);
    assert_eq!(metrics["max_context_tokens"], 128_000);

    // All three clients send the same request ID, exercising the shared cache.
    let mut legacy = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    assert!(
        exchange(&mut legacy, &get)
            .await
            .payload
            .get("metrics")
            .is_none()
    );
    let mut usage = client::connect(
        &service.home,
        &service.config,
        "/api/0.1.0/session?metrics=usage",
    )
    .await
    .unwrap();
    assert_eq!(
        exchange(&mut usage, &get).await.payload["metrics"],
        json!({"usage":metrics["usage"]})
    );
    assert_eq!(
        execution_metrics(&service, concurrent.sid(), other_id.clone())
            .await
            .usage
            .unwrap()
            .total_tokens,
        23
    );
    let changed = service.home.join("different workspace");
    std::fs::create_dir(&changed).unwrap();
    concurrent
        .request(RequestPayload::SessionConfigUpdate(ConfigUpdateRequest {
            workspace: Some(changed.to_string_lossy().into()),
            ..Default::default()
        }))
        .await
        .unwrap();
    let after_change = execution_metrics(&service, concurrent.sid(), other_id).await;
    assert!(after_change.next_context_tokens.is_none());
    assert_eq!(after_change.usage.unwrap().total_tokens, 23);
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn execution_metrics_count_nonstreaming_compression_and_handle_missing_usage() {
    let (base, mut requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let mut caller = agent(&service).await;
    seed_compression_history(&mut caller, &mut requests).await;
    configure_compression(&service, "compression-test");
    let id = start_agent(&mut caller, "compression probe").await;
    let (result, compression) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut compression = Vec::new();
        loop {
            match caller.next().await.unwrap().payload {
                MessagePayload::Event(EventPayload::OutputDelta(delta)) => {
                    if let Some(event) = delta.compression_event() {
                        assert_eq!(delta.execution_id, id);
                        compression.push((delta.output_id, event));
                    }
                }
                MessagePayload::Event(EventPayload::ExecutionFinished(finished)) => {
                    assert_eq!(finished.execution_id, id);
                    break (finished.outcome, compression);
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    use fae_agent::SessionEventData::{CompressionCompleted, CompressionStarted};
    let [
        (
            start_id,
            CompressionStarted {
                estimated_tokens,
                trigger_compression_size: 5_000,
            },
        ),
        (completed_id, CompressionCompleted { content }),
    ] = compression.as_slice()
    else {
        panic!(
            "expected start and completion notifications, got {compression:?}, outcome {result:?}"
        );
    };
    assert!(*estimated_tokens > 5_000);
    assert_eq!(content, "summary from segment 3");
    assert_ne!(start_id, completed_id);
    let output: Value =
        serde_json::from_str(client::outcome_result(result).unwrap().as_str().unwrap()).unwrap();
    assert_eq!(
        output,
        json!([
            "Compressed conversation context:\nsummary from segment 3",
            "compression probe"
        ])
    );
    for segment in 1..=3 {
        let input = read_compression_segment(&mut requests).await;
        assert_eq!(input["segment"], segment);
        assert_eq!(input["total_segments"], 3);
        if segment > 1 {
            assert_eq!(
                input["previous_summary"],
                format!("summary from segment {}", segment - 1)
            );
        } else {
            assert!(input.get("previous_summary").is_none());
        }
    }
    assert_eq!(requests.try_recv().unwrap(), "compression probe");
    assert!(requests.try_recv().is_err());
    let ResponsePayload::SessionConversationList(conversation) = caller
        .request(RequestPayload::SessionConversationList(
            ConversationListRequest {
                offset: 0,
                limit: 100,
                include_sub_agent: false,
            },
        ))
        .await
        .unwrap()
    else {
        panic!("expected saved conversation");
    };
    let conversation = serde_json::to_value(conversation.messages)
        .unwrap()
        .to_string();
    assert!(conversation.contains("large history"));
    assert!(conversation.contains("summary from segment 3"));
    assert!(!conversation.contains("summary from segment 1"));
    assert!(!conversation.contains("summary from segment 2"));
    let metrics = execution_metrics(&service, caller.sid(), id).await;
    assert_eq!(metrics.usage.unwrap().total_tokens, 92);
    assert!(metrics.usage.unwrap().complete);
    assert!(metrics.next_context_tokens.unwrap() < 5_000);
    start_agent(&mut caller, "omit usage").await;
    let (id, result) = finish(&mut caller).await;
    assert!(client::outcome_result(result).is_ok());
    let metrics = execution_metrics(&service, caller.sid(), id).await;
    assert!(metrics.usage.is_none());
    assert!(metrics.next_context_tokens.is_some());
    assert!(metrics.max_context_tokens.is_none());
    assert_eq!(requests.try_recv().unwrap(), "omit usage");
    start_agent(&mut caller, &"large user input ".repeat(2_500)).await;
    let (_, result) = finish(&mut caller).await;
    assert!(
        client::outcome_result(result)
            .unwrap_err()
            .to_string()
            .contains("输入内容过大")
    );
    assert!(requests.try_recv().is_err());
    service.stop().await;
    model_task.abort();
}

fn configure_compression(service: &Service, model: &str) {
    let path = service.home.join("agents/fae_config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["compression"] = json!({
        "model":model,
        "trigger_compression_size": 5_000,
        "max_context_tokens": 5_400,
        "max_completion_tokens": 128
    });
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}

async fn seed_compression_history(caller: &mut Client, requests: &mut mpsc::Receiver<String>) {
    let history = "large history ".repeat(730);
    start_agent(caller, &history).await;
    let (_, result) = finish(caller).await;
    assert!(client::outcome_result(result).is_ok());
    assert_eq!(requests.try_recv().unwrap(), history);
}

async fn read_compression_segment(requests: &mut mpsc::Receiver<String>) -> Value {
    let text = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compression_applies_input_accepted_while_a_segment_is_running() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let (base, mut requests, model_task) = model_with_gate(Some(gate.clone())).await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let mut caller = agent(&service).await;
    seed_compression_history(&mut caller, &mut requests).await;
    configure_compression(&service, "compression-test");
    let id = start_agent(&mut caller, "compression probe").await;
    assert_eq!(read_compression_segment(&mut requests).await["segment"], 1);
    caller
        .request(RequestPayload::SessionExecutionSteer(
            ExecutionSteerRequest {
                execution_id: id,
                input: client::text_content("steered compression probe"),
            },
        ))
        .await
        .unwrap();
    gate.add_permits(4);
    let (_, result) = finish(&mut caller).await;
    let output = client::outcome_result(result).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(output.as_str().unwrap()).unwrap(),
        json!([
            "Compressed conversation context:\nsummary from segment 3",
            "compression probe",
            "steered compression probe"
        ])
    );
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compression_replaces_only_oversized_tool_result_and_allows_a_new_call() {
    let (base, mut requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    configure_compression(&service, "compression-test");
    std::fs::write(service.home.join("large.txt"), "big record ".repeat(3_000)).unwrap();
    std::fs::write(service.home.join("small.txt"), "small record").unwrap();
    let mut caller = agent(&service).await;
    start_agent(&mut caller, "compression tool probe").await;
    let (_, result) = finish(&mut caller).await;
    assert_eq!(
        client::outcome_result(result).unwrap(),
        "paged read succeeded"
    );
    for _ in 0..3 {
        assert_eq!(requests.try_recv().unwrap(), "compression tool probe");
    }
    assert!(requests.try_recv().is_err());
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compression_cancel_failure_and_provider_limit_do_not_dispatch_a_third_segment() {
    for model in [
        "compression-cancel",
        "compression-fail-second",
        "compression-context-limit",
    ] {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let (base, mut requests, model_task) = model_with_gate(Some(gate.clone())).await;
        let mut service = Service::start(Some(&base)).await;
        service.init("fae").await;
        let mut caller = agent(&service).await;
        seed_compression_history(&mut caller, &mut requests).await;
        configure_compression(&service, model);
        let id = start_agent(&mut caller, "compression probe").await;
        assert_eq!(read_compression_segment(&mut requests).await["segment"], 1);
        assert_eq!(read_compression_segment(&mut requests).await["segment"], 2);
        if model == "compression-cancel" {
            caller
                .request(RequestPayload::SessionExecutionStop(ExecutionStopRequest {
                    execution_id: id,
                    reason: Some("cancel during compression".into()),
                }))
                .await
                .unwrap();
            assert!(matches!(
                finish(&mut caller).await.1,
                ExecutionOutcome::Cancelled { .. }
            ));
        } else {
            gate.add_permits(2);
            let (_, result) = finish(&mut caller).await;
            if model == "compression-context-limit" {
                assert_eq!(
                    client::outcome_result(result).unwrap(),
                    "Please split the input."
                );
                assert_eq!(requests.try_recv().unwrap(), "compression probe");
            } else {
                assert!(
                    client::outcome_result(result)
                        .unwrap_err()
                        .to_string()
                        .contains("mock compression failure")
                );
            }
        }
        assert!(requests.try_recv().is_err());
        let ResponsePayload::SessionConversationList(conversation) = caller
            .request(RequestPayload::SessionConversationList(
                ConversationListRequest {
                    offset: 0,
                    limit: 100,
                    include_sub_agent: false,
                },
            ))
            .await
            .unwrap()
        else {
            panic!("expected saved conversation");
        };
        assert!(
            !serde_json::to_string(&conversation.messages)
                .unwrap()
                .contains("summary from segment")
        );
        service.stop().await;
        model_task.abort();
    }
}

// Forward real protocol traffic, but disconnect after the first accepted start
// so the caller has to recover via the request ID.
async fn lose_first_cloud_start_reply(
    service: &Service,
) -> (String, mpsc::Receiver<()>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = format!("ws://{}", listener.local_addr().unwrap());
    let home = service.home.clone();
    let config = service.config.clone();
    let (starts, observed) = mpsc::channel(16);
    let task = tokio::spawn(async move {
        let mut drop_reply = true;
        while let Ok((tcp, _)) = listener.accept().await {
            let mut peer = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut upstream = client::connect(&home, &config, "/api/0.1.0/session?metrics=usage")
                .await
                .unwrap();
            while let Some(Ok(Message::Text(text))) = peer.next().await {
                let request = serde_json::from_str::<fae_agent::protocol::RequestMessage>(&text)
                    .unwrap()
                    .into_message()
                    .unwrap();
                let response = exchange(&mut upstream, &request).await;
                if matches!(
                    request.as_request().unwrap(),
                    RequestPayload::SessionExecutionStart(_)
                ) {
                    starts.send(()).await.unwrap();
                    if drop_reply {
                        assert_eq!(response.code, ResponseCode::Success);
                        drop_reply = false;
                        break;
                    }
                }
                if peer
                    .send(Message::Text(
                        serde_json::to_string(&response).unwrap().into(),
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    (addr, observed, task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_session_run_carries_the_task_id_owning_child_output() {
    use fae_agent::protocol::OutputSource;
    use std::collections::HashMap;
    let (base, _requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    service.init("worker").await;
    let path = service.home.join("agents/fae_config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["sub_agents"] = json!([{"type":"local","id":"worker"}]);
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();

    let mut client = agent(&service).await;
    start_agent(&mut client, "async:child input").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut invocations = HashMap::new();
        let mut task = None;
        let mut found_child_output = false;
        loop {
            match client.next().await.unwrap().payload {
                MessagePayload::Event(EventPayload::InvocationChanged(event)) => {
                    invocations.insert(event.invocation.invocation_id.clone(), event.invocation);
                }
                MessagePayload::Event(EventPayload::OutputDelta(delta)) => {
                    if let OutputSource::Tool {
                        tool_name: Some(name),
                    } = &delta.source
                        && name == "session"
                        && let [ContentBlock::Json { value }] = delta.content.as_slice()
                        && let fae_agent::SessionEventData::ToolCall { .. } =
                            serde_json::from_value(value.clone()).unwrap()
                    {
                        task = Some(value["data"]["task_id"].as_str().unwrap().to_owned());
                    }
                    if delta.source == OutputSource::Model {
                        let mut parent = Some(&delta.invocation_id);
                        while let Some(view) = parent.and_then(|id| invocations.get(id)) {
                            if let Some(task) = &task
                                && view.task_id.as_ref().is_some_and(|id| id.as_str() == task)
                            {
                                found_child_output = true;
                                break;
                            }
                            parent = view.parent_invocation_id.as_ref();
                        }
                    }
                }
                MessagePayload::Event(EventPayload::ExecutionFinished(event)) => {
                    assert_eq!(
                        client::outcome_result(event.outcome).unwrap(),
                        "mock answer"
                    );
                    assert!(
                        found_child_output,
                        "the tool task is an ancestor of the child model"
                    );
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    service.stop().await;
    model_task.abort();
}

async fn configure_local_delegation(service: &Service, mode: &str) {
    service.init("fae").await;
    service.init("worker").await;
    let path = service.home.join("agents/fae_config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["sub_agents"] = json!([{"type":"local","id":"worker"}]);
    config["sub_agent_mode"] = json!(mode);
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_session_run_waits_for_independent_worker_result() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (base, mut requests, model_task) = model_with_gate(Some(gate.clone())).await;
    let mut service = Service::start(Some(&base)).await;
    configure_local_delegation(&service, "sync").await;
    let mut caller = agent(&service).await;
    let parent_id = start_agent(&mut caller, "sync-session:independent input").await;
    for expected in ["sync-session:independent input", "independent input"] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), requests.recv())
                .await
                .unwrap()
                .as_deref(),
            Some(expected)
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(150), finish(&mut caller))
            .await
            .is_err()
    );
    gate.add_permits(1);
    let (id, outcome) = finish(&mut caller).await;
    assert_eq!(id, parent_id);
    assert_eq!(client::outcome_result(outcome).unwrap(), "mock answer");
    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    let catalog = runtime
        .session_catalog("worker", caller.info.user_info.user_id.as_str())
        .unwrap()
        .into_entries();
    assert_eq!(catalog.len(), 1);
    let child = &catalog[0];
    assert_ne!(
        child.summary.session_config.session_id.as_str(),
        caller.sid()
    );
    assert_eq!(child.summary.session_config.name, "Independent review");
    assert_eq!(child.turns().accepted, 1);
    assert_eq!(child.delegations.len(), 1);
    assert!(child.delegations.values().all(|fact| fact.acknowledged));
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_session_run_returns_before_sub_agent_and_resumes_parent() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (base, _requests, model_task) = model_with_gate(Some(gate.clone())).await;
    let mut service = Service::start(Some(&base)).await;
    configure_local_delegation(&service, "async").await;

    let mut caller = agent(&service).await;
    let parent_id = start_agent(&mut caller, "async:async child").await;
    let (id, outcome) = finish(&mut caller).await;
    assert_eq!(id, parent_id);
    let outcome = client::outcome_result(outcome).unwrap();
    let started: Value = serde_json::from_str(outcome.as_str().unwrap()).unwrap();
    assert_eq!(started["status"], "started");
    assert_ne!(started["session_id"], caller.sid());
    gate.add_permits(1);
    let (continued, outcome) = finish(&mut caller).await;
    assert_ne!(continued, parent_id);
    assert_eq!(
        client::outcome_result(outcome).unwrap(),
        "callback received"
    );
    for (include_sub_agent, expected) in [(false, 3), (true, 4)] {
        let ResponsePayload::SessionConversationList(history) = caller
            .request(RequestPayload::SessionConversationList(
                ConversationListRequest {
                    offset: 0,
                    limit: 10,
                    include_sub_agent,
                },
            ))
            .await
            .unwrap()
        else {
            panic!("expected conversation")
        };
        assert_eq!(history.messages.len(), expected);
        if include_sub_agent {
            let callback = history.messages[2].callback().unwrap();
            assert_eq!(callback.agent_id, "worker");
            assert_eq!(callback.callback_id.as_str(), started["callback_id"]);
            assert_eq!(
                callback.execution_id.unwrap().as_str(),
                started["execution_id"]
            );
        }
    }
    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    let entry = runtime
        .read_session_entry("fae", caller.info.user_info.user_id.as_str(), caller.sid())
        .unwrap()
        .unwrap();
    assert_eq!(entry.turns().accepted, 1);
    assert!(entry.callbacks.values().all(|record| record.processed));
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_session_recovers_original_child_after_service_restart() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (base, mut requests, model_task) = model_with_gate(Some(gate)).await;
    let mut service = Service::start(Some(&base)).await;
    configure_local_delegation(&service, "async").await;
    let mut caller = agent(&service).await;
    let session = caller.sid().to_owned();
    let user = caller.info.user_info.user_id.clone();
    start_agent(&mut caller, "async:async child").await;
    let outcome = client::outcome_result(finish(&mut caller).await.1).unwrap();
    let started: Value = serde_json::from_str(outcome.as_str().unwrap()).unwrap();
    assert_eq!(started["status"], "started", "{started}");
    for _ in 0..3 {
        tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
    }

    service.child.kill().unwrap();
    service.child.wait().unwrap();
    let home = std::mem::take(&mut service.home);
    drop(caller);
    let mut service = Service::start_with_home(Some(&base), Some(&home)).await;
    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    let entry = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let entry = runtime
                .read_session_entry("fae", user.as_str(), &session)
                .unwrap()
                .unwrap();
            if entry.callbacks.values().any(|record| record.processed) {
                break entry;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(entry.turns().accepted, 1);
    let record = entry.callbacks.values().next().unwrap();
    assert_eq!(
        record.result.execution_id.as_ref().unwrap().as_str(),
        started["execution_id"]
    );
    assert!(
        matches!(record.result.outcome, Some(ExecutionOutcome::Failed { ref error })
        if error.code == "service_interrupted")
    );
    let fae_agent::SessionResponse::History { messages, .. } = runtime
        .query_history("fae", user.as_str(), &session, None, None, true)
        .await
        .unwrap()
    else {
        panic!("expected history")
    };
    assert_eq!(
        messages
            .iter()
            .filter(|item| item.callback().is_some())
            .count(),
        1
    );
    let child = runtime
        .read_session_entry(
            "worker",
            user.as_str(),
            started["session_id"].as_str().unwrap(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(child.turns().accepted, 1);
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_cloud_delegation_uses_its_own_credential_and_inherited_user() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (base, _requests, model_task) = model_with_gate(Some(gate.clone())).await;
    let mut parent = Service::start(Some(&base)).await;
    parent.init("fae").await;
    let home = std::env::temp_dir().join(format!("fae-service-test-{}", wd_tools::uuid::v4()));
    std::fs::create_dir_all(&home).unwrap();
    let home = home.canonicalize().unwrap();
    std::fs::write(
        home.join("server.conf"),
        serde_json::to_vec(&json!({
            "delegation_services": {
                "parent": {"token": "test-delegate-credential", "agents": {"worker": home}}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let mut remote = Service::start_with_home(Some(&base), Some(&home)).await;
    remote.init("worker").await;
    let path = parent.home.join("agents/fae_config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["agent"]["user_id"] = json!("alice");
    config["sub_agents"] = json!([{
        "type": "cloud",
        "id": "worker",
        "addr": format!("ws://{}:{}", remote.config.address, remote.config.port),
        "desc": "Test asynchronous delegation",
        "delegation": {"service_id": "parent", "token": "test-delegate-credential"},
    }]);
    config["sub_agent_mode"] = json!("async");
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();

    let mut caller = agent(&parent).await;
    let original = start_agent(&mut caller, "async:async child").await;
    let (id, result) = finish(&mut caller).await;
    assert_eq!(id, original);
    let started = client::outcome_result(result).unwrap();
    let started: Value = serde_json::from_str(started.as_str().unwrap()).unwrap();
    assert_eq!(started["status"], "started", "{started}");
    let session = started["session_id"].as_str().unwrap();
    let runtime = fae_engine::SessionRuntime::with_host_dir(&remote.home);
    let entry = runtime
        .read_session_entry("worker", "alice", session)
        .unwrap()
        .unwrap();
    assert_eq!(entry.turns().accepted, 1);
    assert!(
        runtime
            .read_session_entry("worker", "master", session)
            .unwrap()
            .is_none()
    );
    assert!(
        client::connect(
            &remote.home,
            &remote.config,
            fae_agent::SESSION_DELEGATION_ROUTE
        )
        .await
        .is_err()
    );
    let mut shared = client::connect(&remote.home, &remote.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let get = ProtocolMessage::request(
        RequestId::new("shared-token-delegated-session").unwrap(),
        Some(SessionId::new(session).unwrap()),
        RequestPayload::SessionGet(Empty {}),
    )
    .unwrap();
    assert_eq!(
        exchange(&mut shared, &get).await.code,
        ResponseCode::NotFound
    );
    gate.add_permits(1);
    let (_, result) = finish(&mut caller).await;
    assert_eq!(client::outcome_result(result).unwrap(), "callback received");
    let entry = runtime
        .read_session_entry("worker", "alice", session)
        .unwrap()
        .unwrap();
    assert!(entry.delegations.values().all(|fact| fact.acknowledged));
    parent.stop().await;
    remote.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cloud_sub_agent_preserves_session_workspace_result_and_cancellation() {
    let (parent_base, _parent_requests, parent_model) = model().await;
    let (remote_base, mut remote_requests, remote_model) = model().await;
    let mut remote = Service::start(Some(&remote_base)).await;
    remote.init("worker").await;
    remote.init("other").await;
    let (addr, mut forwarded_starts, proxy) = lose_first_cloud_start_reply(&remote).await;
    let mut parent = Service::start(Some(&parent_base)).await;
    parent.init("fae").await;
    let path = parent.home.join("agents/fae_config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let token = std::fs::read_to_string(remote.home.join("server/server.token")).unwrap();
    config["sub_agents"] = json!([{
        "type":"cloud", "id":"worker", "addr":addr,
        "token":token.trim(), "desc":"Remote test worker",
    }]);
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();

    let mut caller = agent(&parent).await;
    let sid = SessionId::new(caller.sid()).unwrap();
    start_agent(&mut caller, "cloud:delegate:child input").await;
    let (id, outcome) = finish(&mut caller).await;
    assert_eq!(client::outcome_result(outcome).unwrap(), "mock answer");
    let usage = execution_metrics(&parent, caller.sid(), id)
        .await
        .usage
        .unwrap();
    assert_eq!(usage.total_tokens, 69);
    assert!(usage.complete);
    assert_eq!(remote_requests.try_recv().unwrap(), "child input");
    assert!(forwarded_starts.try_recv().is_ok());
    assert!(
        forwarded_starts.try_recv().is_err(),
        "start must not be replayed"
    );

    let open_worker = |agent_id: &str| {
        ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            None,
            RequestPayload::SessionCreate(SessionCreateRequest {
                session_id: Some(sid.clone()),
                target: PlanTarget::Agent {
                    agent_id: agent_id.into(),
                },
                workspace: None,
                ..create(
                    &remote,
                    PlanTarget::Agent {
                        agent_id: agent_id.into(),
                    },
                )
            }),
        )
        .unwrap()
    };
    let mut socket = client::connect(&remote.home, &remote.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let open = open_worker("worker");
    let Some(ResponsePayload::SessionCreate(summary)) = exchange(&mut socket, &open)
        .await
        .decode_for(&open)
        .unwrap()
    else {
        panic!("expected remote session");
    };
    assert_eq!(summary.session_config.session_id, sid);
    assert_eq!(
        std::path::Path::new(&summary.session_config.workspace.root),
        std::env::current_dir().unwrap().canonicalize().unwrap()
    );
    assert_ne!(
        std::path::Path::new(&summary.session_config.workspace.root),
        parent.home
    );
    assert_eq!(
        exchange(&mut socket, &open_worker("other")).await.code,
        ResponseCode::Conflict
    );

    let remote_rpc = |body| {
        ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            Some(sid.clone()),
            body,
        )
        .unwrap()
    };
    let chosen = remote.home.join("chosen workspace");
    std::fs::create_dir(&chosen).unwrap();
    let chosen = chosen.canonicalize().unwrap();
    for (workspace, expected) in [
        (json!(chosen), chosen.as_path()),
        (
            json!(""),
            std::path::Path::new(&summary.session_config.workspace.root),
        ),
    ] {
        config["sub_agents"][0]["workspace"] = workspace;
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        start_agent(&mut caller, "cloud:delegate:workspace check").await;
        assert_eq!(
            client::outcome_result(finish(&mut caller).await.1).unwrap(),
            "mock answer"
        );
        assert_eq!(remote_requests.try_recv().unwrap(), "workspace check");
        let get = remote_rpc(RequestPayload::SessionExecutionGet(
            ExecutionGetRequest::default(),
        ));
        let Some(ResponsePayload::SessionExecutionGet(view)) =
            exchange(&mut socket, &get).await.decode_for(&get).unwrap()
        else {
            panic!("expected remote execution");
        };
        assert_eq!(
            std::path::Path::new(&view.execution.unwrap().effective.workspace),
            expected
        );
    }
    let running = remote_rpc(start_payload(client::text_content("stream then wait")));
    let Some(ResponsePayload::SessionExecutionStart(busy)) = exchange(&mut socket, &running)
        .await
        .decode_for(&running)
        .unwrap()
    else {
        panic!("expected active remote execution");
    };
    assert_eq!(
        remote_requests.recv().await.as_deref(),
        Some("stream then wait")
    );
    start_agent(&mut caller, "cloud:delegate:while busy").await;
    let (id, outcome) = finish(&mut caller).await;
    let error = client::outcome_result(outcome).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(error.as_str().unwrap()).unwrap()["code"],
        409
    );
    let usage = execution_metrics(&parent, caller.sid(), id)
        .await
        .usage
        .unwrap();
    assert_eq!(usage.total_tokens, 46);
    assert!(usage.complete);
    let stop = |execution_id| {
        RequestPayload::SessionExecutionStop(ExecutionStopRequest {
            execution_id,
            reason: None,
        })
    };
    assert_eq!(
        exchange(&mut socket, &remote_rpc(stop(busy.execution_id.clone())))
            .await
            .code,
        ResponseCode::Success
    );
    async fn await_cancelled(
        socket: &mut fae_engine::session::transport::Socket,
        mut request: ProtocolMessage,
    ) {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                request.request_id = Some(RequestId::new(wd_tools::uuid::v4()).unwrap());
                let Some(ResponsePayload::SessionExecutionGet(view)) = exchange(socket, &request)
                    .await
                    .decode_for(&request)
                    .unwrap()
                else {
                    panic!("expected remote execution");
                };
                let execution = view.execution.unwrap();
                if execution.status.is_terminal() {
                    assert_eq!(execution.status, ExecutionStatus::Cancelled);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
    }
    await_cancelled(
        &mut socket,
        remote_rpc(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(busy.execution_id),
            input_request_id: None,
        })),
    )
    .await;

    let parent_run = start_agent(&mut caller, "cloud:delegate:stream then wait").await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(8), remote_requests.recv())
            .await
            .unwrap()
            .as_deref(),
        Some("stream then wait")
    );
    let get = remote_rpc(RequestPayload::SessionExecutionGet(
        ExecutionGetRequest::default(),
    ));
    let Some(ResponsePayload::SessionExecutionGet(view)) =
        exchange(&mut socket, &get).await.decode_for(&get).unwrap()
    else {
        panic!("expected remote execution");
    };
    let remote_run = view.execution.unwrap().execution_id;
    caller.request(stop(parent_run.clone())).await.unwrap();
    assert!(matches!(
        finish(&mut caller).await.1,
        ExecutionOutcome::Cancelled { .. }
    ));
    let usage = execution_metrics(&parent, caller.sid(), parent_run)
        .await
        .usage
        .unwrap();
    assert_eq!(usage.total_tokens, 23);
    assert!(!usage.complete);
    await_cancelled(
        &mut socket,
        remote_rpc(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(remote_run),
            input_request_id: None,
        })),
    )
    .await;

    drop(socket);
    proxy.abort();
    let remote_home = remote.home.clone();
    remote.stop().await;
    let mut restarted = Service::start_with_home(Some(&remote_base), Some(&remote_home)).await;
    remote.home = PathBuf::new();
    let mut socket = client::connect(&restarted.home, &restarted.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let Some(ResponsePayload::SessionCreate(restored)) = exchange(&mut socket, &open)
        .await
        .decode_for(&open)
        .unwrap()
    else {
        panic!("expected restored remote session");
    };
    assert_eq!(restored.session_config.session_id, sid);
    assert_eq!(
        restored.session_config.workspace,
        summary.session_config.workspace
    );
    restarted.stop().await;
    parent.stop().await;
    parent_model.abort();
    remote_model.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_mode_creates_and_reuses_a_session_document() {
    async fn open_default(service: &Service) -> Client {
        let create = create(
            service,
            PlanTarget::Agent {
                agent_id: "fae".into(),
            },
        );
        let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/tui/session")
            .await
            .unwrap();
        let request = ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            None,
            RequestPayload::SessionCreate(create.clone()),
        )
        .unwrap();
        assert_eq!(
            exchange(&mut socket, &request).await.code,
            ResponseCode::Success
        );
        Client::open(
            &service.home,
            &service.config,
            create,
            Some("default".into()),
            None,
            None,
        )
        .await
        .unwrap()
    }

    let (base, _requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    std::fs::write(service.home.join("protected.txt"), "unchanged").unwrap();
    let mut session = open_default(&service).await;
    let sid = session.sid().to_owned();
    session
        .request(RequestPayload::SessionExecutionStart(
            ExecutionStartRequest {
                input: client::text_content("Retry timeout handling"),
                target: None,
                workspace: None,
                options: Some(fae_agent::ExecutionOptions {
                    mode: Some(fae_agent::AgentMode::Plan),
                }),
            },
        ))
        .await
        .unwrap();
    let (id, outcome) = finish(&mut session).await;
    let result = client::outcome_result(outcome).unwrap();
    assert_eq!(result, json!("plan ready for review"));
    let metrics = execution_metrics(&service, &sid, id).await;
    assert_eq!(metrics.usage.unwrap().total_tokens, 92);
    assert!(metrics.next_context_tokens.is_some());
    let directory = service.home.join(".fae/plans");
    let ResponsePayload::SessionGet(summary) = session
        .request(RequestPayload::SessionGet(Empty {}))
        .await
        .unwrap()
    else {
        panic!("expected session configuration")
    };
    assert_eq!(
        summary.session_config.plan_file_dir.as_deref(),
        directory.to_str()
    );
    let plan = fae_agent::find_plan_document(
        directory.clone(),
        "fae",
        summary.user_info.user_id.as_str(),
        &sid,
    )
    .await
    .unwrap()
    .file;
    assert!(
        plan.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("retry-budget--")
    );
    assert_eq!(std::fs::metadata(&plan).unwrap().len(), 0);
    assert_eq!(
        std::fs::read_to_string(service.home.join("protected.txt")).unwrap(),
        "unchanged"
    );

    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    let Some(fae_engine::StoredSessionConfig::Snapshot(saved)) = runtime
        .read_session_config("fae", summary.user_info.user_id.as_str(), &sid)
        .unwrap()
    else {
        panic!("expected persisted session snapshot")
    };
    assert_eq!(
        saved.summary.session_config.plan_file_dir.as_deref(),
        directory.to_str()
    );
    session.close().await.unwrap();
    drop(session);
    service.stop().await;
    let home = std::mem::take(&mut service.home);
    let mut service = Service::start_with_home(Some(&base), Some(&home)).await;
    let mut session = open_default(&service).await;
    assert_eq!(session.sid(), sid);
    start_agent(&mut session, "plan:continue").await;
    let result = client::outcome_result(finish(&mut session).await.1).unwrap();
    assert_eq!(result, json!("progress appended"));
    assert_eq!(
        std::fs::read_to_string(&plan).unwrap(),
        "\nVerified retry behavior.\n"
    );
    session
        .request(RequestPayload::SessionClean(Empty {}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&plan).unwrap(),
        "\nVerified retry behavior.\n"
    );
    assert!(
        !runtime
            .session_config_path("fae", summary.user_info.user_id.as_str(), &sid)
            .unwrap()
            .exists()
    );
    let fresh = open_default(&service).await;
    assert_eq!(fresh.sid(), sid);
    assert!(fresh.info.session_config.plan_file_dir.is_none());
    assert!(fresh.info.context.latest_execution.is_none());
    assert_eq!(
        std::fs::read_to_string(service.home.join("protected.txt")).unwrap(),
        "unchanged"
    );
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_clean_evicts_history_config_and_cached_requests_for_only_one_session() {
    let (base, _requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    service.init("other").await;
    let mut removed = agent(&service).await;
    let mut kept = agent(&service).await;
    let removed_id = removed.sid().to_owned();
    let kept_id = kept.sid().to_owned();
    let user = removed.info.user_info.user_id.to_string();
    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    start_agent(&mut removed, "original history").await;
    finish(&mut removed).await;
    removed
        .request(RequestPayload::SessionExecutionStart(
            ExecutionStartRequest {
                input: client::text_content("alternate target history"),
                target: Some(PlanTarget::Agent {
                    agent_id: "other".into(),
                }),
                workspace: None,
                options: None,
            },
        ))
        .await
        .unwrap();
    finish(&mut removed).await;
    start_agent(&mut kept, "history to keep").await;
    finish(&mut kept).await;
    let todo = service.home.join(format!("session/fae/{user}/todo"));
    std::fs::create_dir_all(&todo).unwrap();
    for (plan, sid) in [("remove", &removed_id), ("keep", &kept_id)] {
        std::fs::write(
            todo.join(format!("{plan}.json")),
            json!({
                "plan_id": plan, "session_id": sid, "next_id": 1, "todos": {}
            })
            .to_string(),
        )
        .unwrap();
    }
    let old_request = RequestId::new("session-clean-reused-request").unwrap();
    removed
        .request_with_id(RequestPayload::SessionGet(Empty {}), old_request.clone())
        .await
        .unwrap();
    let removed_paths = [
        runtime
            .session_config_path("fae", &user, &removed_id)
            .unwrap(),
        runtime.session_path("fae", &user, &removed_id).unwrap(),
        runtime.session_path("other", &user, &removed_id).unwrap(),
        todo.join("remove.json"),
    ];
    assert!(removed_paths.iter().all(|path| path.exists()));
    removed
        .request(RequestPayload::SessionClean(Empty {}))
        .await
        .unwrap();
    assert!(removed_paths.iter().all(|path| !path.exists()));
    let replay = removed
        .request(RequestPayload::SessionSubscribe(SubscribeRequest {
            stream_id: Some(removed.stream.clone()),
            after_seq: Some(0),
        }))
        .await
        .unwrap_err();
    assert!(replay.to_string().contains("session_not_found"));
    kept.request_with_id(RequestPayload::SessionGet(Empty {}), old_request)
        .await
        .unwrap();
    assert!(
        runtime
            .session_config_path("fae", &user, &kept_id)
            .unwrap()
            .exists()
    );
    assert!(todo.join("keep.json").exists());
    let ResponsePayload::SessionConversationList(history) = kept
        .request(RequestPayload::SessionConversationList(
            ConversationListRequest {
                offset: 0,
                limit: 100,
                include_sub_agent: false,
            },
        ))
        .await
        .unwrap()
    else {
        panic!("expected history from the other session");
    };
    assert!(
        history
            .messages
            .iter()
            .any(|message| message.content == "history to keep")
    );
    service.stop().await;
    model_task.abort();
}

async fn exchange(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    request: &ProtocolMessage,
) -> ResponseMessage {
    socket
        .send(Message::Text(
            serde_json::to_string(request).unwrap().into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Text(text) => {
                    if let ServerFrame::Response(response) = serde_json::from_str(&text).unwrap() {
                        if Some(&response.response_id) == request.request_id.as_ref() {
                            return response;
                        }
                    }
                }
                Message::Ping(data) => socket.send(Message::Pong(data)).await.unwrap(),
                _ => {}
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workflow_create_subscribe_and_get_never_launch_execution() {
    let mut service = Service::start(None).await;
    service.write_workflow(
        "explicit",
        "open('launched', 'w').write('yes')\nresult = 42",
    );
    let mut client = workflow(&service, "explicit").await;
    assert!(client.info.active_execution.is_none());
    assert!(!client.info.context.memory.history_loaded);
    let ResponsePayload::SessionGet(summary) = client
        .request(RequestPayload::SessionGet(Empty {}))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(summary.active_execution.is_none());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!service.home.join("launched").exists());
    let execution = start_workflow(&mut client).await;
    let (finished, outcome) = finish(&mut client).await;
    assert_eq!(finished, execution);
    assert_eq!(client::outcome_result(outcome).unwrap(), json!(42));
    assert!(service.home.join("launched").exists());
    let ResponsePayload::SessionExecutionGet(result) = client
        .request(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(execution),
            input_request_id: None,
        }))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(result.execution.unwrap().status, ExecutionStatus::Succeeded);
    let next = start_workflow(&mut client).await;
    assert_eq!(finish(&mut client).await.0, next);
    let ResponsePayload::SessionArchive(archived) = client
        .request(RequestPayload::SessionArchive(Empty {}))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        archived.session_config.lifecycle,
        fae_agent::SessionLifecycle::Archived
    );
    assert!(
        client
            .request(start_payload(vec![ContentBlock::Json { value: json!({}) }]))
            .await
            .is_err()
    );
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_thinking_subscription_replays_without_changing_legacy_cursors() {
    use fae_agent::protocol::{OutputSource, SubscribeResult};
    use fae_engine::session::transport::Transport;

    async fn open(
        service: &Service,
        sid: &SessionId,
        thinking: bool,
        cursor: SubscribeRequest,
    ) -> (Transport, SubscribeResult) {
        let route = if thinking {
            "/api/0.1.0/session?thinking=1"
        } else {
            "/api/0.1.0/session"
        };
        let mut socket = Transport::new(
            client::connect(&service.home, &service.config, route)
                .await
                .unwrap(),
        );
        let request = ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            Some(sid.clone()),
            RequestPayload::SessionSubscribe(cursor),
        )
        .unwrap();
        socket.send(&request).await.unwrap();
        let ServerFrame::Response(response) = socket.receive().await.unwrap() else {
            panic!("expected subscription before stream events");
        };
        let Some(ResponsePayload::SessionSubscribe(subscribed)) =
            response.decode_for(&request).unwrap()
        else {
            panic!("expected subscription response");
        };
        (socket, subscribed)
    }

    async fn round_events(socket: &mut Transport, start_seq: u64) -> Vec<ProtocolMessage> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();
            loop {
                let ServerFrame::Event(event) = socket.receive().await.unwrap() else {
                    panic!("expected a stream event");
                };
                assert_eq!(event.seq, Some(start_seq + events.len() as u64 + 1));
                let finished = matches!(
                    &event.payload,
                    MessagePayload::Event(EventPayload::ExecutionFinished(_))
                );
                events.push(event);
                if finished {
                    return events;
                }
            }
        })
        .await
        .unwrap()
    }

    let (base, _requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let mut starter = agent(&service).await;
    let sid = SessionId::new(starter.sid()).unwrap();
    let (mut legacy, plain_start) = open(&service, &sid, false, SubscribeRequest::default()).await;
    let (mut tui, tui_start) = open(&service, &sid, true, SubscribeRequest::default()).await;
    assert_ne!(plain_start.stream_id, tui_start.stream_id);
    start_agent(&mut starter, "with reasoning").await;
    let (plain_events, tui_events) = tokio::join!(
        round_events(&mut legacy, plain_start.snapshot_seq),
        round_events(&mut tui, tui_start.snapshot_seq),
    );
    let model_outputs = |events: &[ProtocolMessage]| {
        events
            .iter()
            .filter_map(|event| match &event.payload {
                MessagePayload::Event(EventPayload::OutputDelta(delta))
                    if delta.source == OutputSource::Model =>
                {
                    Some(delta.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let plain_output = model_outputs(&plain_events);
    let tui_output = model_outputs(&tui_events);
    assert_eq!(tui_events.len(), plain_events.len() + 1);
    assert_eq!(tui_output.len(), 2);
    assert_eq!(tui_output[0].reasoning(), Some("mock thought"));
    assert_eq!(tui_output[0].output_id, tui_output[1].output_id);
    assert_eq!(tui_output[0].invocation_id, tui_output[1].invocation_id);
    assert_eq!(plain_output, [tui_output[1].clone()]);
    assert_eq!(plain_output[0].content, client::text_content("mock answer"));
    drop(tui);
    drop(legacy);
    for (thinking, start, events) in [
        (false, plain_start, plain_events),
        (true, tui_start, tui_events),
    ] {
        let (mut resumed, resumed_info) = open(
            &service,
            &sid,
            thinking,
            SubscribeRequest {
                stream_id: Some(start.stream_id),
                after_seq: Some(start.snapshot_seq),
            },
        )
        .await;
        assert_eq!(Some(resumed_info.snapshot_seq), events.last().unwrap().seq);
        let live = serde_json::to_value(&events).unwrap();
        let replayed = round_events(&mut resumed, start.snapshot_seq).await;
        assert_eq!(serde_json::to_value(replayed).unwrap(), live);
    }

    let (mut tui, start) = open(&service, &sid, true, SubscribeRequest::default()).await;
    start_agent(&mut starter, "without reasoning").await;
    let outputs = model_outputs(&round_events(&mut tui, start.snapshot_seq).await);
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].reasoning(), None);
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnect_keeps_execution_running_and_fresh_subscription_receives_live_output() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (base, mut requests, model_task) = model_with_gate(Some(gate.clone())).await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let mut original = agent(&service).await;
    let sid = original.sid().to_string();
    let stream = original.stream.clone();
    let execution = start_agent(&mut original, "reconnect while running").await;
    drop(original);
    let open = |after_seq| {
        Client::open(
            &service.home,
            &service.config,
            create(
                &service,
                PlanTarget::Agent {
                    agent_id: "fae".into(),
                },
            ),
            Some(sid.clone()),
            None,
            Some(SubscribeRequest {
                stream_id: Some(stream.clone()),
                after_seq,
            }),
        )
    };
    let mut resumed = open(None).await.unwrap();
    assert_eq!(resumed.info.active_execution.as_ref(), Some(&execution));
    let mut model_request = async || {
        tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
    };
    assert_eq!(
        model_request().await.as_deref(),
        Some("reconnect while running")
    );
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match resumed.next().await.unwrap().payload {
                MessagePayload::Event(EventPayload::OutputDelta(delta)) => {
                    assert_eq!(delta.execution_id, execution);
                    break;
                }
                MessagePayload::Event(EventPayload::ExecutionFinished(_)) => {
                    panic!("expected live output before completion");
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(finish(&mut resumed).await.0, execution);

    let offline = start_agent(&mut resumed, "finish while offline").await;
    assert_eq!(
        model_request().await.as_deref(),
        Some("finish while offline")
    );
    resumed.close().await.unwrap();
    drop(resumed);
    gate.add_permits(1);
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let request = ProtocolMessage::request(
                RequestId::new(wd_tools::uuid::v4()).unwrap(),
                Some(SessionId::new(sid.clone()).unwrap()),
                RequestPayload::SessionExecutionGet(ExecutionGetRequest {
                    execution_id: Some(offline.clone()),
                    input_request_id: None,
                }),
            )
            .unwrap();
            let Some(ResponsePayload::SessionExecutionGet(status)) =
                exchange(&mut socket, &request)
                    .await
                    .decode_for(&request)
                    .unwrap()
            else {
                panic!("expected execution status");
            };
            match status.execution.unwrap().outcome {
                Some(ExecutionOutcome::Succeeded { .. }) => break,
                Some(other) => panic!("unexpected outcome: {other:?}"),
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
    let replay_err = open(Some(0)).await.err().unwrap();
    assert!(replay_err.to_string().contains("resume_gap"));
    let mut finished = open(None).await.unwrap();
    assert!(finished.active().is_none());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), finished.next())
            .await
            .is_err()
    );
    let stopped = start_agent(&mut finished, "explicitly stop after reconnect").await;
    drop(finished);
    let mut resumed = open(None).await.unwrap();
    assert!(resumed.stop_round(Some(stopped.to_string())).await.unwrap());
    let (id, outcome) = finish(&mut resumed).await;
    assert_eq!(id, stopped);
    assert!(matches!(outcome, ExecutionOutcome::Cancelled { .. }));
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_subscribers_observe_same_execution_and_unsubscribe_is_connection_scoped() {
    let mut service = Service::start(None).await;
    service.write_workflow("shared", "import time\ntime.sleep(0.2)\nresult = 42");
    let mut first = workflow(&service, "shared").await;
    let mut second = Client::open(
        &service.home,
        &service.config,
        create(
            &service,
            PlanTarget::Workflow {
                workflow_id: "shared".into(),
            },
        ),
        Some(first.sid().into()),
        None,
        None,
    )
    .await
    .unwrap();
    assert_ne!(first.subscription, second.subscription);
    assert!(
        second
            .request(RequestPayload::SessionUnsubscribe(
                fae_agent::protocol::UnsubscribeRequest {
                    subscription_id: first.subscription.clone()
                }
            ))
            .await
            .is_err()
    );
    let execution = start_workflow(&mut first).await;
    assert_eq!(finish(&mut first).await.0, execution);
    assert_eq!(finish(&mut second).await.0, execution);
    first.close().await.unwrap();
    let next = start_workflow(&mut second).await;
    assert_eq!(finish(&mut second).await.0, next);
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_ids_are_correlated_and_conflicts_do_not_execute_another_operation() {
    let mut service = Service::start(None).await;
    service.write_workflow("dedup", "result = 42");
    let client = workflow(&service, "dedup").await;
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let request = ProtocolMessage::request(
        RequestId::new("same").unwrap(),
        Some(SessionId::new(client.sid()).unwrap()),
        RequestPayload::SessionGet(Empty {}),
    )
    .unwrap();
    let first = exchange(&mut socket, &request).await;
    let repeated = exchange(&mut socket, &request).await;
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        serde_json::to_value(repeated).unwrap()
    );
    let conflict = ProtocolMessage::request(
        RequestId::new("same").unwrap(),
        request.session_id.clone(),
        RequestPayload::SessionArchive(Empty {}),
    )
    .unwrap();
    let response = exchange(&mut socket, &conflict).await;
    assert_eq!(response.code, ResponseCode::Conflict);
    assert!(response.payload.is_null());
    response.validate_for(&conflict).unwrap();
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_routes_versions_and_external_events_are_rejected() {
    let mut service = Service::start(None).await;
    for route in ["/v3/control", "/v3/session", "/v3/lark/session"] {
        assert!(
            client::connect(&service.home, &service.config, route)
                .await
                .is_err()
        );
    }
    for value in [
        json!({"version":3,"request_id":"r","type":"status"}),
        json!({"version":4,"request_id":"r","type":"status"}),
        json!({"version":4,"request_id":"r","path":"/request/session/not_registered","payload":{}}),
        json!({"version":4,"session_id":"s","stream_id":"stream","seq":1,"path":"/event/session/execution/state_changed","payload":{"execution_id":"e","status":"running","reason":null}}),
    ] {
        let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
            .await
            .unwrap();
        socket
            .send(Message::Text(value.to_string().into()))
            .await
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap();
        assert!(!matches!(response, Some(Ok(Message::Text(_)))));
    }
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn execution_limits_keep_queries_responsive_and_busy_start_is_never_steered() {
    let mut service = Service::start(None).await;
    service.write_workflow("slow", "import time\ntime.sleep(30)\nresult = 42");
    let mut clients = vec![];
    for _ in 0..8 {
        let mut client = workflow(&service, "slow").await;
        start_workflow(&mut client).await;
        clients.push(client);
    }
    assert!(
        clients[0]
            .request(start_payload(vec![ContentBlock::Json { value: json!({}) }]))
            .await
            .unwrap_err()
            .to_string()
            .contains("session_busy")
    );
    let mut rejected = workflow(&service, "slow").await;
    assert!(
        rejected
            .request(start_payload(vec![ContentBlock::Json { value: json!({}) }]))
            .await
            .unwrap_err()
            .to_string()
            .contains("resource_exhausted")
    );
    let ResponsePayload::SessionGet(summary) = tokio::time::timeout(
        Duration::from_secs(2),
        clients[0].request(RequestPayload::SessionGet(Empty {})),
    )
    .await
    .unwrap()
    .unwrap() else {
        panic!()
    };
    assert!(summary.active_execution.is_some());
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tui_default_ignores_config_and_existing_sessions() {
    let mut service = Service::start(None).await;
    service.init("fae").await;
    let config_path = service.home.join("agents/fae_config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["agent"]["session_id"] = json!("configured-id");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let regular = agent(&service).await;
    assert_ne!(regular.sid(), "default");
    assert_ne!(regular.sid(), "configured-id");
    let history = service.home.join(format!(
        "session/fae/{}/{}.jsonl",
        regular.info.user_info.user_id,
        regular.sid()
    ));
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    let message = fae_agent::SessionMessage::user("another session's history");
    std::fs::write(
        history,
        format!("{}\n", serde_json::to_string(&message).unwrap()),
    )
    .unwrap();

    let mut create = create(
        &service,
        PlanTarget::Agent {
            agent_id: "fae".into(),
        },
    );
    let error = Client::open(
        &service.home,
        &service.config,
        create.clone(),
        Some("default".into()),
        None,
        None,
    )
    .await
    .err()
    .expect("explicit IDs must not create sessions");
    assert_eq!(
        error.downcast_ref::<client::ResponseError>().unwrap().code,
        ResponseCode::NotFound
    );

    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/tui/session")
        .await
        .unwrap();
    for rid in ["create-default", "reopen-default"] {
        let request = ProtocolMessage::request(
            RequestId::new(rid).unwrap(),
            None,
            RequestPayload::SessionCreate(create.clone()),
        )
        .unwrap();
        let response = exchange(&mut socket, &request).await;
        response.validate_for(&request).unwrap();
        assert_eq!(response.code, ResponseCode::Success);
        let Some(ResponsePayload::SessionCreate(summary)) = response.decode_for(&request).unwrap()
        else {
            panic!("expected session summary");
        };
        assert_eq!(summary.session_config.session_id.as_str(), "default");
        assert_eq!(summary.session_config.name, "test session");
        // A fresh open must return the same session, not overwrite its configuration.
        create.name = "should not replace the existing name".into();
    }
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_session_create_opens_existing_session_without_losing_history() {
    let mut service = Service::start(None).await;
    service.init("fae").await;
    let mut create = create(
        &service,
        PlanTarget::Agent {
            agent_id: "fae".into(),
        },
    );
    create.session_id = Some(SessionId::new("review-42").unwrap());
    let mut first = Client::open(
        &service.home,
        &service.config,
        create.clone(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(first.sid(), "review-42");
    let message = fae_agent::SessionMessage::user("keep this history");
    fae_engine::SessionRuntime::with_host_dir(&service.home)
        .add(
            "fae",
            first.info.user_info.user_id.as_str(),
            first.sid(),
            std::slice::from_ref(&message),
        )
        .await
        .unwrap();

    create.name = "do not overwrite the existing name".into();
    let mut reopened = Client::open(&service.home, &service.config, create, None, None, None)
        .await
        .unwrap();
    first.close().await.unwrap();
    assert_eq!(reopened.sid(), "review-42");
    assert_eq!(reopened.stream, first.stream);
    assert_eq!(reopened.info.session_config.name, "test session");
    let ResponsePayload::SessionConversationList(page) = reopened
        .request(RequestPayload::SessionConversationList(
            ConversationListRequest {
                offset: 0,
                limit: 10,
                include_sub_agent: false,
            },
        ))
        .await
        .unwrap()
    else {
        panic!("expected conversation history");
    };
    assert_eq!(page.messages, vec![message]);
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_use_public_content_multiple_starts_stop_and_existing_history_partition() {
    let (base, mut requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let mut unnamed = create(
        &service,
        PlanTarget::Agent {
            agent_id: "fae".into(),
        },
    );
    unnamed.name.clear();
    let mut client = Client::open(&service.home, &service.config, unnamed, None, None, None)
        .await
        .unwrap();
    assert!(client.info.session_config.name.is_empty());
    assert!(
        client
            .request(start_payload(client::text_content(" \n ")))
            .await
            .is_err()
    );
    let ResponsePayload::SessionGet(before_query) = client
        .request(RequestPayload::SessionGet(Empty {}))
        .await
        .unwrap()
    else {
        panic!("expected session summary");
    };
    assert!(before_query.session_config.name.is_empty());
    let first_query = format!("{}ab后续不进标题", "中".repeat(29));
    let expected_name = format!("{}ab", "中".repeat(29));
    for text in [first_query.as_str(), "again"] {
        let id = start_agent(&mut client, text).await;
        assert_eq!(requests.recv().await.as_deref(), Some(text));
        assert_eq!(finish(&mut client).await.0, id);
        assert_eq!(client.info.session_config.name, expected_name);
    }
    let runtime = fae_engine::SessionRuntime::with_host_dir(&service.home);
    let Some(fae_engine::StoredSessionConfig::Snapshot(saved)) = runtime
        .read_session_config("fae", client.info.user_info.user_id.as_str(), client.sid())
        .unwrap()
    else {
        panic!("expected stored session name");
    };
    assert_eq!(saved.summary.session_config.name, expected_name);
    assert_eq!(saved.name_pending, Some(false));
    // Reproduce a pre-upgrade snapshot where false was omitted and the Agent
    // ID remained the placeholder after a conversation.
    let config_path = runtime
        .session_config_path("fae", client.info.user_info.user_id.as_str(), client.sid())
        .unwrap();
    let mut legacy = serde_json::to_value(&saved).unwrap();
    legacy.as_object_mut().unwrap().remove("name_pending");
    legacy["summary"]["session_config"]["name"] = json!("fae");
    std::fs::write(&config_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let user = client.info.user_info.user_id.as_str();
    let fae_engine::SessionCatalogMatch::Found(restored) =
        runtime.session_state("fae", user, &expected_name).unwrap()
    else {
        panic!("expected legacy name from the first query");
    };
    assert_eq!(
        restored.summary.session_config.session_id.as_str(),
        client.sid()
    );
    assert_eq!(restored.name_pending, Some(false));
    legacy["name_pending"] = json!(false);
    std::fs::write(&config_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let Some(fae_engine::StoredSessionConfig::Snapshot(explicit)) = runtime
        .read_session_config("fae", user, client.sid())
        .unwrap()
    else {
        panic!("expected explicitly named session");
    };
    assert_eq!(explicit.summary.session_config.name, "fae");
    let ResponsePayload::SessionConversationList(page) = client
        .request(RequestPayload::SessionConversationList(
            ConversationListRequest {
                offset: 0,
                limit: 100,
                include_sub_agent: false,
            },
        ))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!page.messages.is_empty());
    assert_eq!(page.partition.session_id.as_str(), client.sid());
    assert!(
        service
            .home
            .join(format!(
                "session/fae/{}/{}.jsonl",
                page.partition.user_id,
                client.sid()
            ))
            .exists()
    );
    let id = start_agent(&mut client, "stream then wait").await;
    assert_eq!(requests.recv().await.as_deref(), Some("stream then wait"));
    loop {
        if matches!(
            client.next().await.unwrap().payload,
            MessagePayload::Event(EventPayload::OutputDelta(_))
        ) {
            break;
        }
    }
    assert!(
        client
            .request(start_payload(client::text_content("must not steer")))
            .await
            .unwrap_err()
            .to_string()
            .contains("session_busy")
    );
    assert!(
        client
            .request(RequestPayload::SessionClean(Empty {}))
            .await
            .unwrap_err()
            .to_string()
            .contains("session_busy")
    );
    client
        .request(RequestPayload::SessionExecutionSteer(
            ExecutionSteerRequest {
                execution_id: ExecutionId::new("stale").unwrap(),
                input: client::text_content("stale"),
            },
        ))
        .await
        .unwrap_err();
    client
        .request(RequestPayload::SessionExecutionStop(ExecutionStopRequest {
            execution_id: id.clone(),
            reason: Some("test stop".into()),
        }))
        .await
        .unwrap();
    assert!(matches!(
        finish(&mut client).await.1,
        ExecutionOutcome::Cancelled { .. }
    ));
    assert!(!client.stop_round(Some(id.to_string())).await.unwrap());
    client
        .request(RequestPayload::SessionConversationClear(Empty {}))
        .await
        .unwrap();
    let ResponsePayload::SessionConversationList(page) = client
        .request(RequestPayload::SessionConversationList(
            ConversationListRequest {
                offset: 0,
                limit: 100,
                include_sub_agent: false,
            },
        ))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(page.messages.is_empty());
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_workspace_changes_affect_next_execution_and_keep_active_settings_fixed() {
    let mut service = Service::start(None).await;
    service.write_workflow(
        "workspace",
        "import time\ntime.sleep(0.3)\nopen('execution-workspace', 'w').write('done')\nresult = 42",
    );
    let next = service.home.join("next");
    std::fs::create_dir(&next).unwrap();
    let mut client = workflow(&service, "workspace").await;
    let id = start_workflow(&mut client).await;
    assert!(
        client
            .request(RequestPayload::SessionConfigUpdate(ConfigUpdateRequest {
                workspace: Some(next.to_string_lossy().into()),
                ..Default::default()
            }))
            .await
            .is_err()
    );
    let ResponsePayload::SessionExecutionGet(result) = client
        .request(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(id),
            input_request_id: None,
        }))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        result.execution.unwrap().effective.workspace,
        service.home.to_string_lossy()
    );
    finish(&mut client).await;
    assert!(service.home.join("execution-workspace").exists());
    assert!(!next.join("execution-workspace").exists());
    client
        .request(RequestPayload::SessionConfigUpdate(ConfigUpdateRequest {
            workspace: Some(next.to_string_lossy().into()),
            ..Default::default()
        }))
        .await
        .unwrap();
    start_workflow(&mut client).await;
    finish(&mut client).await;
    assert!(next.join("execution-workspace").exists());
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_resume_does_not_create_or_start_a_session() {
    let mut service = Service::start(None).await;
    service.write_workflow("expired", "result = 42");
    let client = workflow(&service, "expired").await;
    let error = Client::open(
        &service.home,
        &service.config,
        create(
            &service,
            PlanTarget::Workflow {
                workflow_id: "expired".into(),
            },
        ),
        Some(client.sid().into()),
        None,
        Some(SubscribeRequest {
            stream_id: Some("expired".into()),
            after_seq: Some(0),
        }),
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("resume_expired"));
    assert!(client.info.active_execution.is_none());
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lark_identity_is_host_metadata_and_public_request_id_tracks_acceptance() {
    let (base, mut requests, model_task) = model().await;
    let home = std::env::temp_dir().join(format!("fae-lark-admin-{}", wd_tools::uuid::v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("server.conf"), r#"{"admin_user_ids":["admin"]}"#).unwrap();
    let mut service = Service::start_with_home(Some(&base), Some(&home)).await;
    service.init("fae").await;
    let path = service.home.join("agents/fae_config.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["agent"]["user_id"] = json!("alice");
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    let local = agent(&service).await;
    assert_eq!(local.info.user_info.user_id.as_str(), "alice");
    std::fs::write(service.home.join("lark.config"), serde_json::to_vec(&json!({
        "version":1,"app_id":"cli_test","app_secret":"test-secret","tenant_key":"tenant","agent_id":"fae","workspace":service.home
    })).unwrap()).unwrap();
    let principal = fae::session_host::LarkPrincipal {
        session_mapping_version: 2,
        thread_id: "omt_public".into(),
        channel: "lark".into(),
        user_id: "alice".into(),
        app_id: "cli_test".into(),
        tenant_key: "tenant".into(),
        chat_type: "group".into(),
        chat_id: "group".into(),
    };
    let mut create = create(
        &service,
        PlanTarget::Agent {
            agent_id: "fae".into(),
        },
    );
    create.name.clear();
    let mut alice = Client::open(
        &service.home,
        &service.config,
        create.clone(),
        Some("omt_public".into()),
        Some(principal.clone()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(alice.info.user_info.user_id.as_str(), "alice");
    assert_eq!(alice.sid(), "omt_public");
    assert!(alice.info.session_config.name.is_empty());
    // A chat-level command does not carry a thread ID. The query is bound to
    // the authenticated sender and Agent, independently of the current chat.
    let list = ProtocolMessage::request(
        RequestId::new(wd_tools::uuid::v4()).unwrap(),
        None,
        RequestPayload::SessionList(SessionListRequest {
            agent_id: "fae".into(),
            limit: 10,
        }),
    )
    .unwrap();
    let token = std::fs::read_to_string(service.home.join("lark/lark.token")).unwrap();
    for (user, chat, expected) in [
        ("alice", "group", 2),
        ("bob", "group", 0),
        ("alice", "another_group", 2),
        ("admin", "group", 0),
        ("admin", "another_group", 0),
    ] {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut connection = service
            .config
            .endpoint("/api/0.1.0/lark/session")
            .into_client_request()
            .unwrap();
        let mut caller = principal.clone();
        caller.thread_id.clear();
        caller.chat_id = chat.into();
        caller.user_id = user.into();
        connection.headers_mut().insert(
            "authorization",
            format!("Bearer {}", token.trim()).parse().unwrap(),
        );
        connection.headers_mut().insert(
            "x-fae-lark-principal",
            serde_json::to_string(&caller).unwrap().parse().unwrap(),
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(connection).await.unwrap();
        let Some(ResponsePayload::SessionList(rows)) = exchange(&mut socket, &list)
            .await
            .decode_for(&list)
            .unwrap()
        else {
            panic!("expected scoped Lark sessions");
        };
        assert_eq!(rows.len(), expected);
        if expected == 2 {
            assert_eq!(rows[0].session_id.as_str(), "omt_public");
            assert_eq!(rows[1].session_id.as_str(), local.sid());
        }
        let inspect = ProtocolMessage::request(
            RequestId::new(wd_tools::uuid::v4()).unwrap(),
            None,
            RequestPayload::SessionInspect(fae_agent::SessionGetRequest {
                owner: fae_agent::SessionOwner::Agent {
                    agent_id: "fae".into(),
                },
                session_id: Some(SessionId::new("omt_public").unwrap()),
                name: None,
                user_id: Some(fae_agent::UserId::new("alice").unwrap()),
            }),
        )
        .unwrap();
        let response = exchange(&mut socket, &inspect).await;
        match (user, chat) {
            ("bob", _) => assert_eq!(response.code, ResponseCode::Forbidden),
            (_, "another_group") => assert_eq!(response.code, ResponseCode::NotFound),
            _ => {
                let Some(ResponsePayload::SessionInspect(metadata)) =
                    response.decode_for(&inspect).unwrap()
                else {
                    panic!("expected scoped session metadata");
                };
                assert_eq!(metadata.user_info.user_id.as_str(), "alice");
            }
        }
        if user == "admin" && chat == "group" {
            let update = ProtocolMessage::request(
                RequestId::new(wd_tools::uuid::v4()).unwrap(),
                Some(SessionId::new("omt_public").unwrap()),
                RequestPayload::SessionDescUpdate(fae_agent::SessionDescUpdateRequest {
                    desc: Some("unauthorized cross-user edit".into()),
                }),
            )
            .unwrap();
            assert_eq!(
                exchange(&mut socket, &update).await.code,
                ResponseCode::NotFound
            );
        }
    }
    let rid = fae::lark::identity::receipt_id("cli_test", "tenant", "message");
    let payload = start_payload(client::text_content("hello"));
    let ResponsePayload::SessionExecutionStart(accepted) = alice
        .request_with_id(payload.clone(), RequestId::new(rid.clone()).unwrap())
        .await
        .unwrap()
    else {
        panic!()
    };
    let repeated = alice
        .request_with_id(payload, RequestId::new(rid.clone()).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        repeated,
        ResponsePayload::SessionExecutionStart(_)
    ));
    assert_eq!(requests.recv().await.as_deref(), Some("hello"));
    finish(&mut alice).await;
    assert_eq!(alice.info.session_config.name, "hello");
    let stream = alice.stream.clone();
    drop(alice);
    let mut alice = Client::open(
        &service.home,
        &service.config,
        create.clone(),
        Some("omt_public".into()),
        Some(principal.clone()),
        Some(SubscribeRequest {
            stream_id: Some(stream),
            after_seq: None,
        }),
    )
    .await
    .unwrap();
    assert!(alice.active().is_none());
    let ResponsePayload::SessionExecutionGet(result) = alice
        .request(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: None,
            input_request_id: Some(RequestId::new(rid).unwrap()),
        }))
        .await
        .unwrap()
    else {
        panic!()
    };
    let fact = result.acceptance.unwrap();
    assert_eq!(fact.certainty, AcceptanceCertainty::Known);
    assert_eq!(fact.execution_id, Some(accepted.execution_id));
    assert!(fact.outcome.is_some());
    let mut bob_principal = principal.clone();
    bob_principal.user_id = "bob".into();
    let bob = Client::open(
        &service.home,
        &service.config,
        create.clone(),
        Some("omt_public".into()),
        Some(bob_principal),
        None,
    )
    .await
    .unwrap();
    assert_eq!(bob.info.user_info.user_id.as_str(), "bob");
    assert!(
        Client::open(
            &service.home,
            &service.config,
            create,
            Some("omt_public".into()),
            None,
            None
        )
        .await
        .is_err()
    );
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn timer_keeps_persisted_ownership_after_public_session_clean_and_disconnect() {
    let (base, _requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    let path = service.home.join("agents/fae_config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["agent"]["user_id"] = json!("alice");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut client = agent(&service).await;
    let original = client.sid().to_string();
    start_agent(&mut client, "timer:create:once").await;
    let mut tool_outputs = Vec::new();
    loop {
        match client.next().await.unwrap().payload {
            MessagePayload::Event(EventPayload::OutputDelta(delta)) => {
                tool_outputs.extend(delta.content)
            }
            MessagePayload::Event(EventPayload::ExecutionFinished(finished)) => {
                assert!(matches!(
                    finished.outcome,
                    ExecutionOutcome::Succeeded { .. }
                ));
                break;
            }
            _ => {}
        }
    }
    assert!(
        service.home.join("timer/fae/alice/state.json").exists(),
        "timer creation output: {tool_outputs:?}"
    );
    client
        .request(RequestPayload::SessionClean(Empty {}))
        .await
        .unwrap();
    drop(client);
    config["agent"]["user_id"] = json!("bob");
    config["agent"]["session_id"] = json!("changed-default");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let state = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let state: Value = serde_json::from_slice(
                &std::fs::read(service.home.join("timer/fae/alice/state.json")).unwrap(),
            )
            .unwrap();
            if state["occurrences"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["status"] == "succeeded")
            {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let occurrence = state["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["status"] == "succeeded")
        .unwrap();
    assert_eq!(occurrence["owner"]["user_id"], "alice");
    let session = occurrence["session_id"].as_str().unwrap();
    assert_ne!(session, original);
    assert_ne!(session, "changed-default");
    let history = std::fs::read_to_string(
        service
            .home
            .join(format!("session/fae/alice/{session}.jsonl")),
    )
    .unwrap();
    assert!(history.contains("background timer input"));
    assert!(history.contains("mock answer"));
    assert!(
        !service
            .home
            .join(format!("session/fae/bob/{session}.jsonl"))
            .exists()
    );
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_context_and_target_partitions_follow_coordinator_facts() {
    let (base, mut requests, model_task) = model().await;
    let mut service = Service::start(Some(&base)).await;
    service.init("fae").await;
    service.init("other").await;
    let mut client = agent(&service).await;
    let sid = client.sid().to_string();
    let rid = RequestId::new("initial").unwrap();
    let ResponsePayload::SessionExecutionStart(accepted) = client
        .request_with_id(start_payload(client::text_content("hello")), rid.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(requests.recv().await.as_deref(), Some("hello"));
    assert!(matches!(
        finish(&mut client).await.1,
        ExecutionOutcome::Succeeded { .. }
    ));
    let ResponsePayload::SessionExecutionGet(result) = client
        .request(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(accepted.execution_id.clone()),
            input_request_id: Some(rid),
        }))
        .await
        .unwrap()
    else {
        panic!()
    };
    let execution = result.execution.unwrap();
    let input = result.acceptance.unwrap().input.unwrap();
    assert_eq!(input.status, fae_agent::InputStatus::Applied);
    assert!(execution.invocations.iter().any(|invocation| {
        invocation
            .model
            .as_ref()
            .is_some_and(|model| model.model == "mock" && model.provider == base)
    }));
    let ResponsePayload::SessionGet(summary) = client
        .request(RequestPayload::SessionGet(Empty {}))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(summary.context.memory.history_loaded);
    assert!(summary.context.memory.user_memories_loaded);
    assert_eq!(summary.context.memory.history_count, 2);
    client
        .request(RequestPayload::SessionConfigUpdate(ConfigUpdateRequest {
            target: Some(PlanTarget::Agent {
                agent_id: "other".into(),
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
    let ResponsePayload::SessionConversationList(page) = client
        .request(RequestPayload::SessionConversationList(
            ConversationListRequest {
                offset: 0,
                limit: 100,
                include_sub_agent: false,
            },
        ))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(page.partition.target_id, "other");
    assert!(page.messages.is_empty());
    start_agent(&mut client, "other input").await;
    assert_eq!(requests.recv().await.as_deref(), Some("other input"));
    finish(&mut client).await;
    client
        .request(RequestPayload::SessionArchive(Empty {}))
        .await
        .unwrap();
    client
        .request(RequestPayload::SessionConversationClear(Empty {}))
        .await
        .unwrap();
    assert!(
        !service
            .home
            .join(format!(
                "session/other/{}/{sid}.jsonl",
                summary.user_info.user_id
            ))
            .exists()
    );
    client
        .request(RequestPayload::SessionExecutionGet(
            ExecutionGetRequest::default(),
        ))
        .await
        .unwrap();
    assert!(
        client
            .request(start_payload(client::text_content("archived")))
            .await
            .is_err()
    );
    service.stop().await;
    model_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_cache_is_shared_across_sessions_and_connections() {
    let mut service = Service::start(None).await;
    service.write_workflow("dedup", "result = 42");
    let first = workflow(&service, "dedup").await;
    let second = workflow(&service, "dedup").await;
    let mut a = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let mut b = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let request = ProtocolMessage::request(
        RequestId::new("shared-id").unwrap(),
        Some(SessionId::new(first.sid()).unwrap()),
        RequestPayload::SessionGet(Empty {}),
    )
    .unwrap();
    let original = exchange(&mut a, &request).await;
    assert_eq!(
        serde_json::to_value(exchange(&mut b, &request).await).unwrap(),
        serde_json::to_value(original).unwrap()
    );
    let conflict = ProtocolMessage::request(
        RequestId::new("shared-id").unwrap(),
        Some(SessionId::new(second.sid()).unwrap()),
        RequestPayload::SessionArchive(Empty {}),
    )
    .unwrap();
    assert_eq!(
        exchange(&mut b, &conflict).await.code,
        ResponseCode::Conflict
    );
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_save_failure_releases_reservation_without_committing_defaults() {
    let mut service = Service::start(None).await;
    service.write_workflow("rollback", "result = 42");
    let mut client = workflow(&service, "rollback").await;
    let user = client.info.user_info.user_id.to_string();
    let path = service
        .home
        .join(format!("session/rollback/{user}/{}.json", client.sid()));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let proposed = service.home.join("proposed");
    std::fs::create_dir(&proposed).unwrap();
    let mut socket = client::connect(&service.home, &service.config, "/api/0.1.0/session")
        .await
        .unwrap();
    let request = ProtocolMessage::request(
        RequestId::new("rollback").unwrap(),
        Some(SessionId::new(client.sid()).unwrap()),
        RequestPayload::SessionConfigUpdate(ConfigUpdateRequest {
            workspace: Some(proposed.to_string_lossy().into()),
            name: Some("must not commit".into()),
            ..Default::default()
        }),
    )
    .unwrap();
    let response = exchange(&mut socket, &request).await;
    assert_eq!(response.code, ResponseCode::StorageError);
    assert!(response.payload.is_null());
    let ResponsePayload::SessionGet(summary) = client
        .request(RequestPayload::SessionGet(Empty {}))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(summary.session_config.name, "test session");
    assert_eq!(
        summary.session_config.workspace.root,
        service.home.to_string_lossy()
    );
    start_workflow(&mut client).await;
    assert!(matches!(
        finish(&mut client).await.1,
        ExecutionOutcome::Succeeded { .. }
    ));
    service.stop().await;
}
