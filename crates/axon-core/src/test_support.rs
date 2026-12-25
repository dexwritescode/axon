//! A mock OpenAI-compatible server for the tests.

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use std::path::Path;
use std::time::Duration;

use axon_protocol::{Command, Event, SessionHandle, StopReason};
use tokio::sync::mpsc;

use crate::backend::Backend;
use crate::context::Context;
use crate::mcp::Started;
use crate::model::{ModelClient, ModelConfig, RequestPause};
use crate::store::{Saved, Store};
use crate::turn::Agent;

pub(crate) fn config(base_url: String) -> ModelConfig {
    ModelConfig {
        backend: Backend::LmStudio,
        base_url,
        api_key: "test".into(),
        model: "test-model".into(),
        request_pause: RequestPause::Fixed(Duration::ZERO),
        max_tokens: 4096,
        reasoning_effort: None,
        reasoning_history: Default::default(),
        request_timeout: None,
        compact_keep_exchanges: 1,
        max_turn_requests: None,
    }
}

/// The API base URL of `server`.
pub(crate) fn api_url(server: &MockServer) -> String {
    format!("{}/v1", server.uri())
}

/// One streamed chat completion chunk.
pub(crate) fn chunk(delta: Value, finish_reason: Option<&str>) -> String {
    json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "test-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    })
    .to_string()
}

/// A 200 SSE response streaming these chunks, then `[DONE]`.
pub(crate) fn sse(chunks: &[String]) -> ResponseTemplate {
    let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

/// A 200 SSE response streaming these text deltas.
pub(crate) fn reply(deltas: &[&str]) -> ResponseTemplate {
    let chunks: Vec<String> = deltas
        .iter()
        .map(|delta| chunk(json!({"content": delta}), None))
        .collect();
    sse(&chunks)
}

/// A 400. Not a 5xx: async-openai's default retry layer retries those with backoff.
pub(crate) fn client_error() -> ResponseTemplate {
    ResponseTemplate::new(400)
}

/// Answer the next chat completion request with `response`.
pub(crate) async fn respond(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(response)
        .up_to_n_times(1)
        .mount(server)
        .await;
}

/// A 200 SSE response in which the model makes these `(id, name, args)` tool
/// calls, each one's arguments split across two chunks.
pub(crate) fn tool_calls(calls: &[(&str, &str, &str)]) -> ResponseTemplate {
    let mut chunks = Vec::new();
    for (index, (id, name, args)) in calls.iter().enumerate() {
        let (head, tail) = args.split_at(args.len() / 2);
        chunks.push(chunk(
            json!({"tool_calls": [{"index": index, "id": id, "type": "function",
                "function": {"name": name, "arguments": head}}]}),
            None,
        ));
        chunks.push(chunk(
            json!({"tool_calls": [{"index": index, "function": {"arguments": tail}}]}),
            None,
        ));
    }
    chunks.push(chunk(json!({}), Some("tool_calls")));
    sse(&chunks)
}

/// Like `agent`, its requests limited to `limit` each.
pub(crate) fn agent_timed(server: &MockServer, cwd: &Path, limit: Duration) -> Agent {
    Agent {
        client: ModelClient::new(&ModelConfig {
            request_timeout: Some(limit),
            ..config(api_url(server))
        }),
        ..agent(server, cwd)
    }
}

/// An agent talking to `server`, working in `cwd`.
pub(crate) fn agent(server: &MockServer, cwd: &Path) -> Agent {
    let cwd = cwd.canonicalize().unwrap();
    Agent {
        name: None,
        worktree: None,
        agents: Default::default(),
        client: ModelClient::new(&config(api_url(server))),
        system: crate::prompt::system(&cwd),
        tools: crate::tools::schemas(),
        mcp: Default::default(),
        cwd,
        permissions: Default::default(),
        mode: Default::default(),
        added: Default::default(),
        max_requests: Some(25),
        request_pause: RequestPause::Fixed(Duration::ZERO),
        retry_waits: &[],
        max_rejections: 1,
        seen: Default::default(),
        background: Default::default(),
        used: Default::default(),
        plan: Default::default(),
        subagents: Default::default(),
        calls: Default::default(),
        keep_exchanges: 1,
        reasoning_history: Default::default(),
        context: Context::fixed(None).into(),
    }
}

/// Start a session with no context limit, saved in a temporary folder, past
/// its first event and the mode it starts in, and without tool-call progress events, which only
/// `turn`'s progress test checks.
pub(crate) async fn spawn_started(agent: Agent) -> SessionHandle {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path(), &agent.cwd, "test-model");
    spawn_saving(agent, store, Saved::default(), root).await
}

/// Like `spawn_started`, saving to `store` and going on from `saved`;
/// `keep` lives as long as the session.
pub(crate) async fn spawn_saving(
    agent: Agent,
    store: Store,
    saved: Saved,
    keep: impl Send + 'static,
) -> SessionHandle {
    spawn_mcp_saving(
        agent,
        Context::fixed(None),
        None,
        async { Started::default() },
        store,
        saved,
        keep,
    )
    .await
}

/// Like `spawn_saving`, with a context limit of `limit` tokens.
pub(crate) async fn spawn_limited(
    agent: Agent,
    limit: u64,
    store: Store,
    keep: impl Send + 'static,
) -> SessionHandle {
    let mcp = async { Started::default() };
    let context = Context::fixed(Some(limit));
    spawn_mcp_saving(
        agent,
        context,
        Some(limit),
        mcp,
        store,
        Saved::default(),
        keep,
    )
    .await
}

/// Like `spawn_saving`, the server giving `answers` for the context size in
/// turn: at the start, before each turn, and after a request while unknown.
pub(crate) async fn spawn_asking(
    agent: Agent,
    answers: &[Option<u64>],
    store: Store,
    keep: impl Send + 'static,
) -> SessionHandle {
    let mcp = async { Started::default() };
    let context = Context::answering(answers);
    let first = answers.first().copied().flatten();
    spawn_mcp_saving(agent, context, first, mcp, store, Saved::default(), keep).await
}

/// A 200 SSE response streaming these text deltas, then the request's
/// usage: `tokens` in all.
pub(crate) fn reply_using(deltas: &[&str], tokens: u64) -> ResponseTemplate {
    let mut chunks: Vec<String> = deltas
        .iter()
        .map(|delta| chunk(json!({"content": delta}), None))
        .collect();
    let usage = json!({
        "id": "chatcmpl-test", "object": "chat.completion.chunk", "created": 0,
        "model": "test-model", "choices": [],
        "usage": {"prompt_tokens": tokens - 1, "completion_tokens": 1, "total_tokens": tokens}
    });
    chunks.push(usage.to_string());
    sse(&chunks)
}

/// Like `spawn_started`, with the MCP tools `mcp` starts.
pub(crate) async fn spawn_mcp(
    agent: Agent,
    mcp: impl Future<Output = Started> + Send + 'static,
) -> SessionHandle {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path(), &agent.cwd, "test-model");
    spawn_mcp_saving(
        agent,
        Context::fixed(None),
        None,
        mcp,
        store,
        Saved::default(),
        root,
    )
    .await
}

async fn spawn_mcp_saving(
    mut agent: Agent,
    context: Context,
    first: Option<u64>,
    mcp: impl Future<Output = Started> + Send + 'static,
    store: Store,
    saved: Saved,
    keep: impl Send + 'static,
) -> SessionHandle {
    let SessionHandle {
        id,
        commands,
        events: mut all,
    } = {
        agent.context = context.into();
        crate::session::spawn(agent, mcp, store, saved)
    };
    assert_eq!(
        all.recv().await,
        Some(Event::ContextLimit { tokens: first })
    );
    let (tx, events) = mpsc::channel(crate::session::EVENT_BUFFER);
    tokio::spawn(async move {
        let _keep = keep;
        // The mode the session starts in, told once at the start.
        let mut mode_told = false;
        loop {
            let event = tokio::select! {
                _ = tx.closed() => break,
                event = all.recv() => event,
            };
            match event {
                Some(
                    Event::ToolCallStreaming { .. }
                    | Event::ContextUsed { .. }
                    | Event::SubagentStep { .. }
                    | Event::Usage(_),
                ) => {}
                Some(Event::ModeChanged { .. }) if !mode_told => mode_told = true,
                Some(event) => {
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
                None => break,
            }
        }
    });
    SessionHandle {
        id,
        commands,
        events,
    }
}

pub(crate) fn end(stop: StopReason) -> Event {
    Event::TurnEnded { stop }
}

pub(crate) fn delta(text: &str) -> Event {
    Event::TextDelta { text: text.into() }
}

/// Send a prompt and collect events up to and including `TurnEnded`, but
/// for `ContextUsed`.
pub(crate) async fn prompt(handle: &mut SessionHandle, text: &str) -> Vec<Event> {
    prompt_answering(handle, text, None).await
}

/// Like `prompt`, answering every `ApprovalRequested` with `approve`, if given.
pub(crate) async fn prompt_answering(
    handle: &mut SessionHandle,
    text: &str,
    approve: Option<bool>,
) -> Vec<Event> {
    prompt_replying(handle, text, |event| match (event, approve) {
        (Event::ApprovalRequested { id, .. }, Some(approve)) => {
            vec![Command::Approval {
                id: *id,
                approve,
                reason: None,
                always: false,
            }]
        }
        _ => vec![],
    })
    .await
}

/// Like `prompt`, sending the commands `reply` gives for each event.
pub(crate) async fn prompt_replying(
    handle: &mut SessionHandle,
    text: &str,
    mut reply: impl FnMut(&Event) -> Vec<Command>,
) -> Vec<Event> {
    handle
        .commands
        .send(Command::Prompt { text: text.into() })
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = handle.events.recv().await {
        if matches!(event, Event::ContextUsed { .. } | Event::Usage(_)) {
            continue;
        }
        for command in reply(&event) {
            handle.commands.send(command).await.unwrap();
        }
        let done = matches!(event, Event::TurnEnded { .. });
        events.push(event);
        if done {
            break;
        }
    }
    events
}

/// The `messages` of each request the server received, after the system prompt.
pub(crate) async fn sent_messages(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            let body: Value = request.body_json().unwrap();
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages[0]["role"], "system");
            Value::Array(messages[1..].to_vec())
        })
        .collect()
}
