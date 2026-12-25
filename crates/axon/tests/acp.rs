//! `axon acp` as a client sees it: the real binary over stdio, with the
//! core's model requests answered by a mock server.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{
    ContentBlock, InitializeRequest, NewSessionRequest, PromptRequest, SessionNotification,
    SessionUpdate, StopReason, TextContent, ToolCallStatus,
};
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Client};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The environment for the binary: the model at `url`, sessions in
/// `sessions` and `home` as the home folder. The caller's own settings are
/// blanked, which axon reads as unset: when axon runs these tests itself,
/// they inherit its profile.
fn environment(url: &str, sessions: &Path, home: &Path) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| name.starts_with("AXON_") || name.starts_with("OPENAI_"))
        .map(|name| (name, String::new()))
        .collect();
    env.extend(
        [
            ("AXON_BACKEND", "openai"),
            ("AXON_MODEL", "m"),
            ("OPENAI_BASE_URL", url),
            ("AXON_SESSIONS_DIR", sessions.to_str().unwrap()),
            // So the MCP servers in the real ~/.axon aren't started.
            ("HOME", home.to_str().unwrap()),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string())),
    );
    env
}

/// A streamed chat completion made of these chunk deltas, the last one
/// finishing with `finish`.
fn stream(deltas: &[Value], finish: &str) -> ResponseTemplate {
    let mut body = String::new();
    for (i, delta) in deltas.iter().enumerate() {
        let finish_reason = (i + 1 == deltas.len()).then_some(finish);
        let chunk = json!({
            "id": "c", "object": "chat.completion.chunk", "created": 0, "model": "m",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
        });
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

#[tokio::test]
async fn a_prompt_runs_a_turn_with_a_tool_call_through_the_binary() {
    let server = MockServer::start().await;
    let call = json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
        "function": {"name": "read_file", "arguments": "{\"path\":\"notes.txt\"}"}}]});
    for response in [
        stream(&[call], "tool_calls"),
        stream(&[json!({"content": "Buy milk."})], "stop"),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(response)
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("notes.txt"), "milk\n").unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let agent = AcpAgent::new(
        AcpAgentConfig::new(env!("CARGO_BIN_EXE_axon"))
            .arg("acp")
            .envs(environment(
                &format!("{}/v1", server.uri()),
                sessions.path(),
                home.path(),
            )),
    );
    let (update_tx, mut updates) = mpsc::unbounded_channel();
    let cwd = work.path().canonicalize().unwrap();

    let stop = tokio::time::timeout(
        Duration::from_secs(30),
        Client
            .builder()
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    let _ = update_tx.send(notification.update);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(agent, async |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?
                    .session_id;
                let prompt = vec![ContentBlock::Text(TextContent::new("what's in my notes?"))];
                let response = connection
                    .send_request(PromptRequest::new(session, prompt))
                    .block_task()
                    .await?;
                Ok(response.stop_reason)
            }),
    )
    .await
    .expect("timed out")
    .unwrap();

    assert_eq!(stop, StopReason::EndTurn);
    let mut seen = Vec::new();
    while let Ok(update) = updates.try_recv() {
        seen.push(match update {
            SessionUpdate::ToolCall(call) => format!("call {} {:?}", call.title, call.status),
            SessionUpdate::ToolCallUpdate(update) => {
                format!(
                    "update {:?} {:?}",
                    update.fields.status, update.fields.content
                )
            }
            SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
                ContentBlock::Text(text) => format!("message {}", text.text),
                other => format!("message {other:?}"),
            },
            SessionUpdate::AvailableCommandsUpdate(update) => {
                let names: Vec<_> = update.available_commands.iter().map(|c| &c.name).collect();
                format!("commands {names:?}")
            }
            other => format!("{other:?}"),
        });
    }
    assert_eq!(seen.len(), 4, "{seen:#?}");
    assert_eq!(seen[0], r#"commands ["compact"]"#);
    assert_eq!(
        seen[1],
        format!("call read_file {:?}", ToolCallStatus::InProgress)
    );
    assert!(
        seen[2].starts_with(&format!("update Some({:?})", ToolCallStatus::Completed)),
        "{}",
        seen[2]
    );
    assert!(seen[2].contains("milk"), "{}", seen[2]);
    assert_eq!(seen[3], "message Buy milk.");
}

#[tokio::test]
async fn a_broken_mcp_file_fails_new_session_with_a_message_naming_it() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".axon")).unwrap();
    std::fs::write(
        home.path().join(".axon/mcp.toml"),
        "[mcp_servers.x]\nargs = []\n",
    )
    .unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let agent = AcpAgent::new(
        AcpAgentConfig::new(env!("CARGO_BIN_EXE_axon"))
            .arg("acp")
            .envs(environment(
                "http://127.0.0.1:1/v1",
                sessions.path(),
                home.path(),
            )),
    );
    let cwd = work.path().canonicalize().unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(30),
        Client.builder().connect_with(agent, async |connection| {
            connection
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            connection
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await
                .map(|_| ())
        }),
    )
    .await
    .expect("timed out");

    let error = format!("{:?}", result.unwrap_err());
    assert!(
        error.contains("mcp.toml: mcp_servers.x: command is missing"),
        "{error}"
    );
}

/// A signal ends axon as closing stdin does: the commands it started are
/// killed, not left running.
#[cfg(unix)]
#[tokio::test]
async fn a_signal_kills_the_background_commands_on_the_way_out() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let server = MockServer::start().await;
    let call = json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
        "function": {"name": "run_command",
            "arguments": "{\"command\":\"echo $$ > pid; sleep 300\",\"background\":true}"}}]});
    for response in [
        stream(&[call], "tool_calls"),
        stream(&[json!({"content": "On it."})], "stop"),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(response)
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    let work = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut axon = tokio::process::Command::new(env!("CARGO_BIN_EXE_axon"))
        .arg("acp")
        .envs(environment(
            &format!("{}/v1", server.uri()),
            sessions.path(),
            home.path(),
        ))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = axon.stdin.take().unwrap();
    let mut lines = BufReader::new(axon.stdout.take().unwrap()).lines();
    let cwd = work.path().canonicalize().unwrap();
    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}});
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .unwrap();

    // Open a session, prompt, allow the command, wait for the turn.
    let turn = async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let message: Value = serde_json::from_str(&line).unwrap();
            let reply = if message["id"] == 1 {
                json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
                    "params": {"cwd": cwd, "mcpServers": []}})
            } else if message["id"] == 2 {
                json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
                    "sessionId": message["result"]["sessionId"],
                    "prompt": [{"type": "text", "text": "run it"}]}})
            } else if message["method"] == "session/request_permission" {
                let allow = message["params"]["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|o| o["kind"] == "allow_once")
                    .unwrap()["optionId"]
                    .clone();
                json!({"jsonrpc": "2.0", "id": message["id"], "result":
                    {"outcome": {"outcome": "selected", "optionId": allow}}})
            } else if message["id"] == 3 {
                return message["result"]["stopReason"].clone();
            } else {
                continue;
            };
            stdin
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
        Value::Null
    };
    let stop = tokio::time::timeout(Duration::from_secs(30), turn)
        .await
        .expect("timed out");
    assert_eq!(stop, "end_turn");
    let pid_file = work.path().join("pid");
    let pid = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_file)
                && !pid.trim().is_empty()
            {
                return pid.trim().to_string();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the command didn't start");
    let alive = |pid: &str| {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(alive(&pid));

    let axon_pid = axon.id().unwrap().to_string();
    std::process::Command::new("kill")
        .args(["-TERM", &axon_pid])
        .status()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), axon.wait())
        .await
        .expect("axon didn't exit")
        .unwrap();

    assert_eq!(status.code(), Some(143));
    // The killed shell may linger as a zombie until it's reaped.
    let gone = tokio::time::timeout(Duration::from_secs(5), async {
        while alive(&pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(gone.is_ok(), "background command {pid} still runs");
}
