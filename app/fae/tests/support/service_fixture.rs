use fae::{
    app::client::{self, Client},
    protocol::*,
};
use fae_agent::protocol::API_VERSION;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU16, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};
use tokio_tungstenite::tungstenite::Message;

struct Service {
    home: PathBuf,
    child: Child,
    config: ServerConfig,
}
impl Service {
    async fn start(model_base: Option<&str>) -> Self {
        Self::start_with_home(model_base, None).await
    }

    async fn start_with_home(model_base: Option<&str>, existing: Option<&std::path::Path>) -> Self {
        for attempt in 0..5 {
            let home = existing.map_or_else(
                || std::env::temp_dir().join(format!("fae-service-test-{}", wd_tools::uuid::v4())),
                std::path::Path::to_path_buf,
            );
            std::fs::create_dir_all(&home).unwrap();
            let home = home.canonicalize().unwrap();
            // Releasing an OS-selected ephemeral port lets another test's outgoing
            // connection claim it before the daemon binds. Keep service fixtures
            // outside the ephemeral range and give each fixture a distinct port.
            static NEXT_PORT: AtomicU16 = AtomicU16::new(20_000);
            let listener = loop {
                let port = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
                assert!(port < 30_000, "service fixture port range exhausted");
                match TcpListener::bind(("127.0.0.1", port)).await {
                    Ok(listener) => break listener,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
                    Err(error) => panic!("reserve service fixture port: {error}"),
                }
            };
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            let mut command = Command::new(env!("CARGO_BIN_EXE_fae"));
            command
                .arg("--fae-home")
                .arg(&home)
                .args(["server", "start", "--foreground", "--port"])
                .arg(port.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::from(
                    std::fs::File::create(home.join("startup.log")).unwrap(),
                ));
            if let Some(base) = model_base {
                command
                    .env("OPENAI_BASE_URL", base)
                    .env("OPENAI_API_KEY", "test-key");
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                // A daemon may be launched by a host that blocks process signals.
                // Exercise restoration before Tokio workers are constructed.
                unsafe {
                    command.pre_exec(|| {
                        let mut signals = std::mem::zeroed();
                        libc::sigemptyset(&mut signals);
                        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGCHLD] {
                            libc::sigaddset(&mut signals, signal);
                        }
                        let result =
                            libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
                        if result != 0 {
                            return Err(std::io::Error::from_raw_os_error(result));
                        }
                        Ok(())
                    });
                }
            }
            let child = command.spawn().unwrap();
            let placeholder = ServerConfig {
                instance_id: "".into(),
                pid: child.id(),
                address: "127.0.0.1".parse().unwrap(),
                port,
                protocol_version: API_VERSION,
                app_version: "".into(),
                started_at: "".into(),
                executable: "fae".into(),
            };
            let mut service = Self {
                home,
                child,
                config: placeholder,
            };
            let ready = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if service.child.try_wait().unwrap().is_some() {
                        return false;
                    }
                    if let Ok(config) = fae::server::lifecycle::read_config(&service.home) {
                        if client::hello(&service.home, &config).await.is_ok() {
                            service.config = config;
                            return true;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            if ready {
                return service;
            }
            let diagnostic = std::fs::read_to_string(service.home.join("startup.log")).unwrap();
            // Concurrent fork/exec can briefly inherit a fixture's reservation
            // socket. Retry only this bind race, never execution or protocol errors.
            assert!(
                attempt < 4 && diagnostic.contains("address_in_use"),
                "service exited before readiness: {diagnostic}"
            );
            if existing.is_some() {
                service.home = PathBuf::new();
            }
        }
        unreachable!()
    }
    async fn init(&self, id: &str) {
        client::control(
            &self.home,
            &self.config,
            fae_agent::protocol::RequestPayload::EngineInitialize(
                fae_agent::protocol::InitializeRequest {
                    agent_id: id.into(),
                    model: "mock".into(),
                    force: false,
                },
            ),
        )
        .await
        .unwrap();
        std::fs::write(
            self.home.join(format!("agents/{id}_prompt.txt")),
            "You are a test agent.",
        )
        .unwrap();
    }
    fn write_workflow(&self, id: &str, code: &str) {
        std::fs::create_dir_all(self.home.join("workflows")).unwrap();
        std::fs::write(
            self.home.join(format!("workflows/{id}.json")),
            serde_json::to_vec(&json!({
                "id":id,"desc":"Controlled process test","nodes":{
                    "start":{"type":"start","next":"python"},
                    "python":{"type":"execute","action":{"type":"python","code":code},"next":"end"},
                    "end":{"type":"end","output":42}
                }
            }))
            .unwrap(),
        )
        .unwrap();
    }
    async fn stop(&mut self) {
        assert!(fae::app::daemon::stop(&self.home).await.unwrap());
        assert!(self.child.wait().unwrap().success());
        assert!(!self.home.join("server.config").exists());
        assert!(!self.home.join("lark/lark.token").exists());
        assert!(!fae::app::daemon::stop(&self.home).await.unwrap());
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn model() -> (String, mpsc::Receiver<String>, tokio::task::JoinHandle<()>) {
    model_with_gate(None).await
}

async fn model_with_gate(
    gate: Option<std::sync::Arc<tokio::sync::Semaphore>>,
) -> (String, mpsc::Receiver<String>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel(32);
    let task = tokio::spawn(async move {
        let mut requests = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = requests.join_next(), if !requests.is_empty() => {},
                accepted = listener.accept() => {
                    let (mut socket, _) = accepted.unwrap();
                    let tx = tx.clone();
                    let gate = gate.clone();
                    requests.spawn(async move {
                        let mut bytes = Vec::new();
                        let body = loop {
                            let mut buffer = [0; 4096];
                            let read = socket.read(&mut buffer).await.unwrap();
                            if read == 0 { return; }
                            bytes.extend_from_slice(&buffer[..read]);
                            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                let header = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                                let length: usize = header.lines().find_map(|line| line.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap();
                                if bytes.len() >= end + 4 + length {
                                    break serde_json::from_slice::<Value>(&bytes[end + 4..end + 4 + length]).unwrap();
                                }
                            }
                        };
                        let messages: Vec<Value> = body["input"].as_array().unwrap().iter().map(|item| {
                            if item["type"] == "function_call_output" {
                                json!({"role": "tool", "content": item["output"]})
                            } else {
                                let content = if item["content"].is_array() {
                                    item["content"].as_array().unwrap().iter()
                                        .filter_map(|part| part["text"].as_str())
                                        .collect::<Vec<_>>().join("\n")
                                } else { item["content"].as_str().unwrap_or_default().into() };
                                json!({"role": item["role"], "content": content})
                            }
                        }).collect();
                        let text = messages.iter().rev()
                            .find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap().to_string();
                        tx.send(text.clone()).await.unwrap();
                        if let Some(gate) = gate.filter(|_| !text.starts_with("async:") && !text.starts_with("sync-session:")) {
                            gate.acquire().await.unwrap().forget();
                        }
                        if matches!(text.as_str(), "stream then wait" | "stream before save") {
                            let (data, end) = responses_events(&json!({"content":"mock answer"}), true);
                            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{data}\r\n", data.len());
                            let _ = socket.write_all(response.as_bytes()).await;
                            if text == "stream then wait" {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            } else {
                                tokio::time::sleep(Duration::from_millis(400)).await;
                                let _ = socket.write_all(format!("{:x}\r\n{end}\r\n0\r\n\r\n", end.len()).as_bytes()).await;
                            }
                            return;
                        }
                        if text.contains("slow") { tokio::time::sleep(Duration::from_secs(30)).await; }
                        let tool_result = messages.last().is_some_and(|m| m["role"] == "tool");
                        let segment = (body["stream"] == false)
                            .then(|| serde_json::from_str::<Value>(&text).ok())
                            .flatten()
                            .and_then(|segment| segment["segment"].as_u64());
                        if segment.is_some() {
                            assert_eq!(body["max_output_tokens"], 128);
                            assert_eq!(messages.len(), 2);
                        }
                        if segment == Some(2) && matches!(body["model"].as_str(), Some("compression-fail-second" | "compression-context-limit")) {
                            let (message, code) = if body["model"] == "compression-context-limit" {
                                ("maximum context length exceeded", "context_length_exceeded")
                            } else {
                                ("mock compression failure", "mock_failure")
                            };
                            let error = json!({"error":{"message":message,"type":"invalid_request_error","code":code}}).to_string();
                            let response = format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}", error.len());
                            let _ = socket.write_all(response.as_bytes()).await;
                            return;
                        }
                        let (delta, reason) = if messages.iter().any(|message| {
                            message["role"] == "system" && message["content"].as_str()
                                .is_some_and(|content| content.contains("\"session_callbacks\"") && content.contains("async child"))
                        }) {
                            (json!({"role":"assistant","content":"callback received"}), "stop")
                        } else if let Some(input) = text.strip_prefix("async:")
                            .or_else(|| text.strip_prefix("sync-session:"))
                        {
                            if tool_result {
                                (json!({"role":"assistant","content":messages.last().unwrap()["content"]}), "stop")
                            } else {
                                let mut args = json!({"operation":"run","agent_id":"worker","input":[{"type":"text","text":input}]});
                                if text.starts_with("sync-session:") {
                                    args["name"] = json!("Independent review");
                                }
                                (json!({"role":"assistant","tool_calls":[{"index":0,"id":"async-1","type":"function","function":{"name":"session","arguments":args.to_string()}}]}), "tool_calls")
                            }
                        } else if let Some(segment) = segment {
                            let output = format!("summary from segment {segment}");
                            (json!({"role":"assistant","content":output}), "stop")
                        } else if messages.iter().any(|m| m["role"] == "system" && m["content"].as_str().unwrap_or_default().contains("The content is too large to process")) {
                            let tools_disabled = body["tools"].as_array().is_none_or(Vec::is_empty);
                            let output = if tools_disabled { "Please split the input." } else { "Unexpected tools in recovery." };
                            (json!({"role":"assistant","content":output}), "stop")
                        } else if text == "compression probe" || text == "steered compression probe" {
                            let users: Vec<_> = messages.iter().filter(|m| m["role"] == "user").map(|m| &m["content"]).collect();
                            (json!({"role":"assistant","content":serde_json::to_string(&users).unwrap()}), "stop")
                        } else if text == "compression tool probe" {
                            let input = body["input"].as_array().unwrap();
                            let result = |id: &str| input.iter().find(|item| item["type"] == "function_call_output" && item["call_id"] == id).and_then(|item| item["output"].as_str());
                            let read = |index, id, args: Value| {
                                json!({"index":index,"id":id,"type":"function","function":{"name":"read_file","arguments":args.to_string()}})
                            };
                            if let Some(retry) = result("paged-read") {
                                let output = if retry.contains("big record") { "paged read succeeded" } else { "paged read missing" };
                                (json!({"role":"assistant","content":output}), "stop")
                            } else if let Some(large) = result("large-read") {
                                let kept_calls = ["large-read", "small-read"].into_iter().all(|id| input.iter().any(|item| item["type"] == "function_call" && item["call_id"] == id));
                                let can_read = body["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "read_file");
                                if large.contains("Tool output is too large") && !large.contains("big record") && result("small-read").is_some_and(|text| text.contains("small record")) && kept_calls && can_read {
                                    (json!({"role":"assistant","tool_calls":[read(0, "paged-read", json!({"path":"large.txt","max_bytes":10}))]}), "tool_calls")
                                } else {
                                    let describe = |text: &str| text.chars().take(200).collect::<String>();
                                    let output = format!("incorrect tool recovery request: large={:?}, small={:?}, calls={kept_calls}, read={can_read}", describe(large), result("small-read").map(describe));
                                    (json!({"role":"assistant","content":output}), "stop")
                                }
                            } else {
                                (json!({"role":"assistant","tool_calls":[read(0,"large-read",json!({"path":"large.txt"})),read(1,"small-read",json!({"path":"small.txt"}))]}), "tool_calls")
                            }
                        } else if let Some((agent_id, input)) = text.strip_prefix("cloud:delegate:")
                            .or_else(|| text.strip_prefix("local:delegate:")).map(|input| ("worker", input))
                            .or_else(|| text.strip_prefix("nested:delegate:").map(|input| ("leaf", input))) {
                            if tool_result {
                                (json!({"role":"assistant","content":messages.last().unwrap()["content"]}), "stop")
                            } else {
                                let args = json!({"agent_id":agent_id,"input":input});
                                (json!({"role":"assistant","tool_calls":[{"index":0,"id":"cloud-1","type":"function","function":{"name":"agent","arguments":args.to_string()}}]}), "tool_calls")
                            }
                        } else if matches!(text.as_str(), "Retry timeout handling" | "plan:continue") {
                            plan_model_response(&body, &messages, &text)
                        } else if text.starts_with("timer:create:") && !tool_result {
                            use chrono::{Datelike, Timelike};
                            let at = chrono::Utc::now() + chrono::Duration::seconds(4);
                            let schedule = if text.ends_with("repeat") {
                                json!({"kind":"repeat","cron":"0/2 * * * * *","max_fires":3})
                            } else {
                                json!({"kind":"once","cron":format!("{} {} {} {} {} * {}", at.second(), at.minute(), at.hour(), at.day(), at.month(), at.year())})
                            };
                            let args = json!({"operation":"create","idempotency_key":text,"name":"Service timer","input":"background timer input","schedule":schedule});
                            (json!({"role":"assistant","tool_calls":[{"index":0,"id":"timer-1","type":"function","function":{"name":"timer","arguments":args.to_string()}}]}), "tool_calls")
                        } else if text == "workspace:probe" && !tool_result {
                            (json!({"role":"assistant","tool_calls":[{"index":0,"id":"workspace-1","type":"function","function":{"name":"execute_command","arguments":"{\"command\":\"pwd\"}"}}]}), "tool_calls")
                        } else if text == "workspace:probe" {
                            let prompt = messages.iter()
                                .filter(|m| m["role"] == "system")
                                .map(|m| m["content"].as_str().unwrap_or_default())
                                .collect::<Vec<_>>().join("\n");
                            let tool = messages.last().unwrap()["content"].clone();
                            (json!({"role":"assistant","content":json!({"prompt":prompt,"tool":tool}).to_string()}), "stop")
                        } else if text == "lark:probe" {
                            let prompt = messages.iter()
                                .filter(|m| m["role"] == "system")
                                .map(|m| m["content"].as_str().unwrap_or_default())
                                .collect::<Vec<_>>().join("\n");
                            (json!({"role":"assistant","content":json!({"prompt":prompt,"query":text}).to_string()}), "stop")
                        } else if text == "delegate" {
                            (json!({"role":"assistant","tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"agent","arguments":"{\"agent_id\":\"worker\",\"input\":\"slow child\"}"}}]}), "tool_calls")
                        } else if text == "with reasoning" {
                            (json!({"role":"assistant","content":"mock answer","reasoning":"mock thought"}), "stop")
                        } else { (json!({"role":"assistant","content":"mock answer"}), "stop") };
                        let _ = reason;
                        let (start, end) = responses_events(&delta, text != "omit usage");
                        let (data, content_type) = if body["stream"] == true {
                            (format!("{start}{end}"), "text/event-stream")
                        } else {
                            let data = end.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
                            let event: Value = serde_json::from_str(data).unwrap();
                            (event["response"].to_string(), "application/json")
                        };
                        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len());
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            }
        }
    });
    (base, rx, task)
}

fn plan_model_response(body: &Value, messages: &[Value], text: &str) -> (Value, &'static str) {
    let answer = |content: &str| (json!({"role":"assistant","content":content}), "stop");
    let call = |id: &str, name: &str, args: Value| {
        (
            json!({"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function",
            "function":{"name":name,"arguments":args.to_string()}}]}),
            "tool_calls",
        )
    };
    let tools: Vec<_> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["name"].as_str())
        .collect();
    let prompt = messages
        .iter()
        .filter(|message| message["role"] == "system")
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if prompt.matches("<plan priority=\"100\">").count() != 1
        || prompt.matches("</plan>").count() != 1
    {
        return answer("missing or duplicated plan prompt section");
    }
    let results: Vec<Value> = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| serde_json::from_str(m["content"].as_str()?).ok())
        .collect();
    if text == "plan:continue" {
        let file = prompt
            .lines()
            .find_map(|line| line.strip_prefix("Plan document: "));
        if tools.contains(&"plan") || !tools.contains(&"write_file") || file.is_none() {
            return answer("missing or incorrect continuation context");
        }
        return match results.as_slice() {
            [] => call(
                "plan-progress",
                "write_file",
                json!({
                    "path": file.unwrap(), "content": "\nVerified retry behavior.\n", "append": true
                }),
            ),
            [result] if result["bytes_written"].is_number() => answer("progress appended"),
            _ => answer("progress write failed"),
        };
    }
    if results.len() < 2 && (tools.as_slice() != ["plan"] || !prompt.contains("Call the plan tool"))
    {
        return answer("incorrect initial planning tools");
    }
    match results.as_slice() {
        [] => {
            let Some(suffix) = prompt
                .lines()
                .find_map(|line| line.strip_prefix("Plan filename suffix: "))
            else {
                return answer("missing plan filename suffix");
            };
            call(
                "plan-invalid-path",
                "plan",
                json!({"path":format!("../outside{suffix}")}),
            )
        }
        [invalid] if invalid["error"]["type"] == "planning_tool_failed" => {
            let Some(suffix) = prompt
                .lines()
                .find_map(|line| line.strip_prefix("Plan filename suffix: "))
            else {
                return answer("missing plan filename suffix");
            };
            call(
                "plan-create",
                "plan",
                json!({"path":format!(".fae/plans/retry-budget{suffix}")}),
            )
        }
        [_, created, ..]
            if created["file"]
                .as_str()
                .is_some_and(|file| prompt.contains(file) && tools.is_empty()) =>
        {
            match results.len() {
                2 => call(
                    "plan-denied-write",
                    "write_file",
                    json!({"path":created["file"],"content":"bad"}),
                ),
                3 if results[2]["error"]["type"] == "unavailable_tool" => {
                    answer("plan ready for review")
                }
                _ => answer("unexpected planning writes"),
            }
        }
        _ => answer("incorrect planning document or prompt"),
    }
}

fn responses_events(delta: &Value, include_usage: bool) -> (String, String) {
    let (events, output) = if let Some(calls) = delta["tool_calls"]
        .as_array()
        .filter(|calls| !calls.is_empty())
    {
        let items: Vec<_> = calls.iter().map(|call| {
            json!({"type":"function_call", "id":call["id"], "call_id":call["id"],
                "name":call["function"]["name"], "arguments":call["function"]["arguments"], "status":"completed"})
        }).collect();
        let events = items.iter().enumerate().map(|(index, item)| {
            json!({"type":"response.output_item.added", "sequence_number":index + 1,
                "output_index":index, "item":item})
        }).collect();
        (events, json!(items))
    } else {
        let text = delta["content"].as_str().unwrap_or_default();
        (
            vec![json!({"type":"response.output_text.delta", "sequence_number":1,
            "item_id":"msg", "output_index":0, "content_index":0, "delta":text})],
            json!([{"type":"message", "id":"msg", "role":"assistant", "status":"completed",
            "content":[{"type":"output_text", "text":text, "annotations":[]}]}]),
        )
    };
    let mut start = String::new();
    if let Some(text) = delta["reasoning"].as_str() {
        let reasoning = json!({
            "type": "response.reasoning_summary_text.delta", "sequence_number": 0,
            "item_id": "reasoning", "output_index": 0, "summary_index": 0, "delta": text
        });
        start.push_str(&format!(
            "event: response.reasoning_summary_text.delta\ndata: {reasoning}\n\n"
        ));
    }
    let mut complete = json!({"type":"response.completed", "sequence_number":events.len() + 1,
        "response":{"id":"mock", "object":"response", "created_at":1, "model":"mock",
            "status":"completed", "output":output}});
    if include_usage {
        complete["response"]["usage"] = json!({
            "input_tokens":13,"input_tokens_details":{"cached_tokens":4},
            "output_tokens":7,"output_tokens_details":{"reasoning_tokens":3},
            "total_tokens":23
        });
    }
    for event in events {
        start.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        ));
    }
    (
        start,
        format!("event: response.completed\ndata: {complete}\n\n"),
    )
}
