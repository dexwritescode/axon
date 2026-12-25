//! MCP servers a session connects to: their tools are offered next to the
//! built-in ones and run on the server that offered them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_openai::types::chat::ChatCompletionTools;
use axon_protocol::{McpServer, McpTransport};
use futures::future::join_all;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, Tool};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService};
use rmcp::transport::common::client_side_sse::ExponentialBackoff;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::Value;

use crate::{Scope, tools};

/// How long a server gets to start, and then to list its tools.
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one tool call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How many times an HTTP server's event stream reconnects before giving up.
const RECONNECTS: usize = 5;

/// The longest a server's start error is shown; an HTTP server that
/// isn't an MCP endpoint can answer with a whole web page.
const MAX_ERROR_CHARS: usize = 200;

/// Headers the HTTP transport sets itself; rmcp refuses them as custom
/// headers, so they're caught before connecting.
const RESERVED_HEADERS: [&str; 3] = ["accept", "mcp-session-id", "last-event-id"];

/// A connected server.
pub(crate) type Client = RunningService<RoleClient, ()>;

/// A connected server with the tools it lists, or why it couldn't connect.
type Listed = Result<(Client, Vec<Tool>), String>;

/// The MCP tools a session offers and the servers that run them.
/// Dropping it disconnects from the servers and stops the stdio ones.
#[derive(Default)]
pub(crate) struct Mcp {
    servers: Vec<Client>,
    /// The index in `servers` of each offered tool's server, by tool name.
    tools: HashMap<String, usize>,
    /// Offered tools that run without asking: their server allows them.
    allow: HashSet<String>,
}

/// What starting a session's MCP servers gave.
#[derive(Default)]
pub(crate) struct Started {
    pub(crate) mcp: Mcp,
    /// The schemas of the tools to offer.
    pub(crate) schemas: Vec<ChatCompletionTools>,
    /// What went wrong, a message each; the session goes on without it.
    pub(crate) errors: Vec<String>,
}

/// A server's name and allow list, with the tools it lists or why it
/// couldn't connect.
type Outcome = (String, Vec<String>, Listed);

/// Connect to the servers a client `sent` and the `configured` ones, stdio
/// ones started in `cwd`, and offer their tools, except those named like a
/// tool in `taken` (the tools already offered). Of the servers with the
/// same name only the narrowest is used, saying so.
pub(crate) async fn start(
    sent: Vec<McpServer>,
    configured: Vec<(Scope, McpServer)>,
    cwd: PathBuf,
    taken: Vec<String>,
) -> Started {
    let (servers, shadowed) = merge(sent, configured);
    let outcomes = join_all(servers.into_iter().map(|server| {
        let cwd = &cwd;
        async move {
            let name = server.name.clone();
            let allow = server.allow.clone();
            let listed = match tokio::time::timeout(START_TIMEOUT, connect(server, cwd)).await {
                Ok(Ok(client)) => list(client).await,
                Ok(Err(e)) => Err(e),
                Err(_) => Err(timed_out(START_TIMEOUT)),
            };
            (name, allow, listed)
        }
    }))
    .await;
    let mut started = offer(outcomes, taken);
    started.errors.splice(0..0, shadowed);
    started
}

/// The `sent` servers, then the `configured` ones, narrowest scope first,
/// whose names aren't taken by one before them; and a message for each one
/// left out.
fn merge(
    sent: Vec<McpServer>,
    mut configured: Vec<(Scope, McpServer)>,
) -> (Vec<McpServer>, Vec<String>) {
    configured.sort_by_key(|(scope, _)| *scope);
    let mut used: Vec<(Option<Scope>, McpServer)> =
        sent.into_iter().map(|server| (None, server)).collect();
    let mut shadowed = Vec::new();
    for (scope, server) in configured {
        match used.iter().find(|(_, used)| used.name == server.name) {
            Some((None, _)) => shadowed.push(format!(
                "MCP server {}: the client sent one with this name, so the {} one is left out",
                server.name,
                scope.name()
            )),
            Some((Some(winner), _)) => shadowed.push(format!(
                "MCP server {}: the {} one is used, so the {} one is left out",
                server.name,
                winner.name(),
                scope.name()
            )),
            None => used.push((Some(scope), server)),
        }
    }
    (
        used.into_iter().map(|(_, server)| server).collect(),
        shadowed,
    )
}

/// Connect to `server` and initialise it; a stdio one is started in `cwd`.
async fn connect(server: McpServer, cwd: &Path) -> Result<Client, String> {
    match server.transport {
        McpTransport::Stdio { command, args, env } => {
            let mut child = tokio::process::Command::new(&command);
            child
                .args(args)
                .envs(env)
                .current_dir(cwd)
                // Also when Axon exits without stopping the session first.
                .kill_on_drop(true);
            // Its stderr would draw over the TUI, so it's dropped.
            let (transport, _) = TokioChildProcess::builder(child)
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("{}: {e}", command.display()))?;
            ().serve(transport).await.map_err(|e| e.to_string())
        }
        McpTransport::Http { url, headers } => {
            let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                .custom_headers(http_headers(headers)?);
            config.retry_config = Arc::new(reconnects());
            let transport = StreamableHttpClientTransport::from_config(config);
            ().serve(transport).await.map_err(|e| http_error(&e))
        }
    }
}

/// `headers` as HTTP headers, refusing those the transport sets itself.
fn http_headers(
    headers: Vec<(String, String)>,
) -> Result<HashMap<HeaderName, HeaderValue>, String> {
    headers
        .into_iter()
        .map(|(name, value)| {
            let parsed_name = HeaderName::try_from(name.as_str())
                .map_err(|_| format!("header {name}: not a valid header name"))?;
            if RESERVED_HEADERS.contains(&parsed_name.as_str()) {
                return Err(format!(
                    "header {name}: set by Axon, so it can't be configured"
                ));
            }
            let parsed_value = HeaderValue::try_from(value)
                .map_err(|_| format!("header {name}: not a valid header value"))?;
            Ok((parsed_name, parsed_value))
        })
        .collect()
}

/// How an HTTP server's event stream reconnects after it drops: a few
/// times, a minute apart at most, then the server is left disconnected.
fn reconnects() -> ExponentialBackoff {
    let mut backoff = ExponentialBackoff::default();
    backoff.max_times = Some(RECONNECTS);
    backoff.max_delay = Some(Duration::from_secs(60));
    backoff
}

/// Why connecting over HTTP failed, in short: the innermost cause (e.g.
/// "Connection refused"), on one line and cut to `MAX_ERROR_CHARS`.
fn http_error(error: &ClientInitializeError) -> String {
    let mut cause: &dyn std::error::Error = error;
    if let ClientInitializeError::TransportError { error, .. } = error {
        cause = &*error.error;
        // rmcp doesn't give reqwest's error as the source, so it's taken out.
        if let Some(StreamableHttpError::Client(client)) =
            cause.downcast_ref::<StreamableHttpError<reqwest::Error>>()
        {
            cause = client;
        }
        while let Some(source) = cause.source() {
            cause = source;
        }
    }
    let text = cause.to_string();
    let line = text.lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX_ERROR_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_string(),
    }
}

/// `client` with the tools its server lists.
async fn list(client: Client) -> Listed {
    match tokio::time::timeout(START_TIMEOUT, client.list_all_tools()).await {
        Ok(Ok(tools)) => Ok((client, tools)),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(timed_out(START_TIMEOUT)),
    }
}

/// Offer the tools of each server, in order; see `start`. A server's
/// allow entry is checked against the tools that server lists.
fn offer(outcomes: Vec<Outcome>, taken: Vec<String>) -> Started {
    let mut started = Started::default();
    for (name, allow, listed) in outcomes {
        let (client, tools) = match listed {
            Ok(listed) => listed,
            Err(e) => {
                started.errors.push(format!("MCP server {name}: {e}"));
                continue;
            }
        };
        for entry in &allow {
            if !tools.iter().any(|tool| tool.name == entry.as_str()) {
                started.errors.push(format!(
                    "MCP server {name}: allow names {entry}, but the server has no tool by that name"
                ));
            }
        }
        let index = started.mcp.servers.len();
        for tool in tools {
            let tool_name = tool.name.to_string();
            if taken.contains(&tool_name) || started.mcp.tools.contains_key(&tool_name) {
                started.errors.push(format!(
                    "MCP server {name}: skipped its tool {tool_name}: another tool has that name"
                ));
                continue;
            }
            started.schemas.push(tools::schema(
                &tool_name,
                tool.description.as_deref().unwrap_or_default(),
                Value::Object((*tool.input_schema).clone()),
            ));
            if allow.contains(&tool_name) {
                started.mcp.allow.insert(tool_name.clone());
            }
            started.mcp.tools.insert(tool_name, index);
        }
        started.mcp.servers.push(client);
    }
    started
}

impl Mcp {
    /// Whether an MCP server runs the tool `name`.
    pub(crate) fn runs(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Whether the tool `name` runs without asking.
    pub(crate) fn allows(&self, name: &str) -> bool {
        self.allow.contains(name)
    }

    /// Call the tool `name` with `args`, the JSON text the model sent: its
    /// text, or why it failed.
    pub(crate) async fn call(&self, name: &str, args: &str) -> Result<String, String> {
        let server = &self.servers[self.tools[name]];
        let mut params = CallToolRequestParams::new(name.to_string());
        if let Some(arguments) = arguments(args)? {
            params = params.with_arguments(arguments);
        }
        match tokio::time::timeout(CALL_TIMEOUT, server.call_tool(params)).await {
            Err(_) => Err(timed_out(CALL_TIMEOUT)),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok(result)) => output(result),
        }
    }
}

/// The model's arguments as a JSON object; none when it sent nothing.
fn arguments(args: &str) -> Result<Option<serde_json::Map<String, Value>>, String> {
    if args.trim().is_empty() {
        return Ok(None);
    }
    match serde_json::from_str(args) {
        Ok(Value::Object(arguments)) => Ok(Some(arguments)),
        _ => Err("the arguments must be a JSON object".into()),
    }
}

/// A result's text content joined, other content as a placeholder; an
/// error result is the error.
fn output(result: CallToolResult) -> Result<String, String> {
    let parts: Vec<String> = result
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(_) => "[image]".into(),
            ContentBlock::Audio(_) => "[audio]".into(),
            _ => "[resource]".into(),
        })
        .collect();
    let text = parts.join("\n");
    if result.is_error == Some(true) {
        Err(text)
    } else {
        Ok(text)
    }
}

fn timed_out(after: Duration) -> String {
    format!("timed out after {} s", after.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        agent, end, prompt, prompt_answering, reply, respond, sent_messages, spawn_mcp, tool_calls,
    };
    use axon_protocol::{
        Change, Command, Event, PermissionMode, SessionHandle, StopReason, ToolResult,
    };
    use rmcp::ServerHandler;
    use rmcp::model::{
        CallToolResponse, ErrorData, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
        ServerConfig,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use serde_json::json;
    use std::sync::Arc;
    use wiremock::MockServer;

    /// An MCP server with a tool for each case; `read_file` clashes with
    /// the built-in tool.
    #[derive(Clone)]
    struct Tools;

    fn tool(name: &'static str, schema: Value) -> Tool {
        let Value::Object(schema) = schema else {
            panic!("a schema is an object")
        };
        Tool::new(name, format!("The {name} tool"), Arc::new(schema))
    }

    impl ServerHandler for Tools {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            _: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let none = || json!({"type": "object", "properties": {}});
            Ok(ListToolsResult::with_all_items(vec![
                tool("get_time", none()),
                tool(
                    "open_app",
                    json!({"type": "object", "properties": {"name": {"type": "string"}}}),
                ),
                tool("broken", none()),
                tool("hang", none()),
                tool("read_file", none()),
            ]))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            let text = |text: String| vec![ContentBlock::text(text)];
            let result = match request.name.as_ref() {
                "get_time" => CallToolResult::success(text("12:00".into())),
                "open_app" => {
                    let name = &request.arguments.unwrap_or_default()["name"];
                    CallToolResult::success(text(format!("opened {name}")))
                }
                "broken" => CallToolResult::error(text("no such app".into())),
                _ => {
                    context.ct.cancelled().await;
                    return Err(ErrorData::internal_error("cancelled", None));
                }
            };
            Ok(result.into())
        }
    }

    /// A client connected to a `Tools` server running in this process.
    async fn connected() -> Client {
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let running = Tools.serve(server).await.unwrap();
            let _ = running.waiting().await;
        });
        ().serve(client).await.unwrap()
    }

    /// A session with the tools of the servers in `outcomes`.
    async fn session(server: &MockServer, outcomes: Vec<Outcome>) -> SessionHandle {
        let agent = agent(server, Path::new("."));
        let taken = agent
            .tools
            .iter()
            .map(|tool| tools::name(tool).to_string())
            .collect();
        spawn_mcp(agent, async move { offer(outcomes, taken) }).await
    }

    /// A session with one `Tools` server, of whose tools `allow` run
    /// without asking.
    async fn with_tools(server: &MockServer, allow: &[&str]) -> SessionHandle {
        let listed = list(connected().await).await;
        let allow = allow.iter().map(|name| name.to_string()).collect();
        session(server, vec![("test".into(), allow, listed)]).await
    }

    /// A server started with `command`, named `name`, allowing `allow`.
    fn stdio(name: &str, command: &str, allow: &[&str]) -> McpServer {
        McpServer {
            name: name.into(),
            transport: McpTransport::Stdio {
                command: command.into(),
                args: vec![],
                env: vec![],
            },
            allow: allow.iter().map(|name| name.to_string()).collect(),
        }
    }

    fn error(message: &str) -> Event {
        Event::Error {
            message: message.into(),
        }
    }

    fn finished(events: &[Event]) -> Vec<&ToolResult> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::ToolCallFinished { result, .. } => Some(result),
                _ => None,
            })
            .collect()
    }

    /// What the model was told about its last tool call.
    async fn tool_message(server: &MockServer) -> Value {
        let sent = sent_messages(server).await;
        let messages = sent.last().unwrap().as_array().unwrap();
        messages.last().unwrap()["content"].clone()
    }

    #[tokio::test]
    async fn the_servers_tools_are_offered_after_the_built_ins_skipping_a_clash() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let mut handle = with_tools(&server, &[]).await;

        let events = prompt(&mut handle, "hi").await;

        assert_eq!(
            events[0],
            error("MCP server test: skipped its tool read_file: another tool has that name")
        );
        let requests = server.received_requests().await.unwrap();
        let body: Value = requests[0].body_json().unwrap();
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        let built_in = crate::tools::schemas().len();
        assert_eq!(
            names[built_in..],
            ["get_time", "open_app", "broken", "hang"]
        );
        assert_eq!(names.iter().filter(|name| **name == "read_file").count(), 1);
        assert_eq!(
            body["tools"][built_in]["function"]["description"],
            "The get_time tool"
        );
    }

    #[tokio::test]
    async fn an_allowed_tool_runs_without_asking_and_the_model_gets_its_text() {
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c1", "get_time", "{}")])).await;
        respond(&server, reply(&["Noon."])).await;
        let mut handle = with_tools(&server, &["get_time"]).await;
        handle.events.recv().await; // the clash

        let events = prompt(&mut handle, "time?").await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ApprovalRequested { .. })),
            "{events:?}"
        );
        assert_eq!(finished(&events), [&ToolResult::Output("12:00".into())]);
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert_eq!(tool_message(&server).await, "12:00");
    }

    #[tokio::test]
    async fn a_tool_not_allowed_asks_first() {
        let server = MockServer::start().await;
        let args = r#"{"name": "Safari"}"#;
        respond(&server, tool_calls(&[("c1", "open_app", args)])).await;
        respond(&server, reply(&["Opened."])).await;
        respond(&server, tool_calls(&[("c2", "open_app", args)])).await;
        let mut handle = with_tools(&server, &["get_time"]).await;
        handle.events.recv().await;

        let approved = prompt_answering(&mut handle, "open safari", Some(true)).await;
        let rejected = prompt_answering(&mut handle, "again", Some(false)).await;

        let asked = Change::CallTool {
            tool: "open_app".into(),
            args: args.into(),
        };
        assert!(
            approved.contains(&Event::ApprovalRequested {
                id: 1,
                change: asked,
                always: vec![],
                subagent: None,
            }),
            "{approved:?}"
        );
        assert_eq!(
            finished(&approved),
            [&ToolResult::Output(r#"opened "Safari""#.into())]
        );
        assert_eq!(finished(&rejected), [&ToolResult::Rejected]);
        assert_eq!(rejected.last(), Some(&end(StopReason::EndTurn)));
    }

    #[tokio::test]
    async fn a_tool_not_allowed_asks_in_accept_edits_and_runs_in_auto() {
        let server = MockServer::start().await;
        let args = r#"{"name": "Safari"}"#;
        respond(&server, tool_calls(&[("c1", "open_app", args)])).await;
        respond(&server, reply(&["Opened."])).await;
        respond(&server, tool_calls(&[("c2", "open_app", args)])).await;
        respond(&server, reply(&["Opened again."])).await;
        let mut handle = with_tools(&server, &[]).await;
        handle.events.recv().await;
        async fn switch(handle: &mut SessionHandle, mode: PermissionMode) {
            handle
                .commands
                .send(Command::SetMode { mode })
                .await
                .unwrap();
            assert_eq!(
                handle.events.recv().await,
                Some(Event::ModeChanged { mode })
            );
        }

        switch(&mut handle, PermissionMode::AcceptEdits).await;
        let edits = prompt_answering(&mut handle, "open safari", Some(true)).await;
        switch(&mut handle, PermissionMode::Auto).await;
        let auto = prompt_answering(&mut handle, "again", None).await;

        let asked = |events: &[Event]| {
            events
                .iter()
                .any(|event| matches!(event, Event::ApprovalRequested { .. }))
        };
        assert!(asked(&edits), "{edits:?}");
        assert!(!asked(&auto), "{auto:?}");
        assert_eq!(
            finished(&auto),
            [&ToolResult::Output(r#"opened "Safari""#.into())]
        );
    }

    #[tokio::test]
    async fn an_error_result_fails_the_call() {
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c1", "broken", "")])).await;
        respond(&server, reply(&["Sorry."])).await;
        let mut handle = with_tools(&server, &["broken"]).await;
        handle.events.recv().await;

        let events = prompt(&mut handle, "go").await;

        assert_eq!(
            finished(&events),
            [&ToolResult::Failed("no such app".into())]
        );
        assert_eq!(tool_message(&server).await, "error: no such app");
    }

    #[tokio::test]
    async fn arguments_that_are_not_an_object_fail_without_calling() {
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c1", "get_time", "[1]")])).await;
        respond(&server, reply(&["Hm."])).await;
        let mut handle = with_tools(&server, &["get_time"]).await;
        handle.events.recv().await;

        let events = prompt(&mut handle, "go").await;

        assert_eq!(
            finished(&events),
            [&ToolResult::Failed(
                "the arguments must be a JSON object".into()
            )]
        );
    }

    #[tokio::test]
    async fn cancel_stops_a_running_call() {
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c1", "hang", "{}")])).await;
        let mut handle = with_tools(&server, &["hang"]).await;
        handle.events.recv().await;
        handle
            .commands
            .send(Command::Prompt { text: "go".into() })
            .await
            .unwrap();
        let started = handle.events.recv().await;
        assert!(
            matches!(started, Some(Event::ToolCallStarted { .. })),
            "{started:?}"
        );

        handle.commands.send(Command::Cancel).await.unwrap();

        let events = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            [handle.events.recv().await, handle.events.recv().await]
        })
        .await
        .expect("the call should stop at once");
        assert_eq!(
            events,
            [
                Some(Event::ToolCallFinished {
                    id: 1,
                    result: ToolResult::Failed("cancelled by user".into())
                }),
                Some(end(StopReason::Cancelled))
            ]
        );
    }

    /// An MCP server whose one tool, `header`, answers with the values of
    /// the `X-Lab` and `Authorization` headers its request came with.
    #[derive(Clone)]
    struct Headers;

    impl ServerHandler for Headers {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            _: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let none = json!({"type": "object", "properties": {}});
            Ok(ListToolsResult::with_all_items(vec![tool("header", none)]))
        }

        async fn call_tool(
            &self,
            _: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            let parts = context.extensions.get::<http::request::Parts>().unwrap();
            let value = |name| match parts.headers.get(name) {
                Some(value) => value.to_str().unwrap().to_string(),
                None => "none".into(),
            };
            let text = format!("{}; {}", value("x-lab"), value("authorization"));
            Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
        }
    }

    /// The URL of a `Headers` server serving streamable HTTP in this process.
    async fn http_server() -> String {
        use rmcp::transport::streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        };
        let service: StreamableHttpService<Headers, LocalSessionManager> =
            StreamableHttpService::new(
                || Ok(Headers),
                Default::default(),
                StreamableHttpServerConfig::default(),
            );
        let router = axum::Router::new().nest_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{addr}/mcp")
    }

    fn http(name: &str, url: &str, headers: &[(&str, &str)]) -> McpServer {
        McpServer {
            name: name.into(),
            transport: McpTransport::Http {
                url: url.into(),
                headers: headers
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
            },
            allow: vec!["header".into()],
        }
    }

    #[tokio::test]
    async fn an_http_servers_tools_are_offered_and_called_with_its_headers() {
        let url = http_server().await;
        let headers = [("X-Lab", "bench-2"), ("Authorization", "Bearer t0k")];
        let server = http("lab", &url, &headers);

        let started = start(vec![], vec![(Scope::Profile, server)], ".".into(), vec![]).await;

        assert_eq!(started.errors, Vec::<String>::new());
        assert_eq!(started.schemas.len(), 1);
        assert!(started.mcp.allows("header"));
        assert_eq!(
            started.mcp.call("header", "").await.unwrap(),
            "bench-2; Bearer t0k"
        );
    }

    #[tokio::test]
    async fn an_http_server_that_cant_be_reached_is_reported_in_short() {
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/mcp", listener.local_addr().unwrap())
        };

        let started = start(vec![http("down", &closed, &[])], vec![], ".".into(), vec![]).await;

        // The OS error number differs between systems.
        let [error] = &started.errors[..] else {
            panic!("{:?}", started.errors)
        };
        assert!(
            error.starts_with("MCP server down: Connection refused (os error "),
            "{error}"
        );
        assert!(started.schemas.is_empty());
    }

    #[tokio::test]
    async fn a_bad_or_reserved_header_is_reported_before_connecting() {
        let server =
            |header: (&'static str, &'static str)| http("bad", "http://127.0.0.1:1/mcp", &[header]);
        let servers = vec![
            server(("X Lab", "1")),
            server(("X-Lab", "a\nb")),
            server(("Accept", "text/html")),
        ];

        let started = start(servers, vec![], ".".into(), vec![]).await;

        assert_eq!(
            started.errors,
            [
                "MCP server bad: header X Lab: not a valid header name",
                "MCP server bad: header X-Lab: not a valid header value",
                "MCP server bad: header Accept: set by Axon, so it can't be configured",
            ]
        );
    }

    #[tokio::test]
    async fn a_server_that_fails_to_start_is_reported() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let agent = agent(&server, Path::new("."));
        let missing = stdio("gone", "/no/such/server", &["get_time"]);
        let cwd = agent.cwd.clone();
        let started = start(vec![missing], vec![], cwd, vec![]);
        let mut handle = spawn_mcp(agent, started).await;

        let events = prompt(&mut handle, "hi").await;

        let Event::Error { message } = &events[0] else {
            panic!("{events:?}")
        };
        assert!(
            message.starts_with("MCP server gone: /no/such/server: "),
            "{message}"
        );
        assert_eq!(events[1], Event::TextDelta { text: "Hi".into() });
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
    }

    #[tokio::test]
    async fn an_allow_entry_its_server_does_not_list_is_reported() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let mut handle = with_tools(&server, &["get_time", "set_time"]).await;

        let events = prompt(&mut handle, "hi").await;

        assert_eq!(
            events[0],
            error("MCP server test: allow names set_time, but the server has no tool by that name")
        );
    }

    #[tokio::test]
    async fn a_server_allows_only_its_own_tools() {
        // The second server lists the same tools, so they're skipped; its
        // allow entry doesn't make the first server's get_time run unasked.
        let started = offer(
            vec![
                ("first".into(), vec![], list(connected().await).await),
                (
                    "second".into(),
                    vec!["get_time".into()],
                    list(connected().await).await,
                ),
            ],
            vec![],
        );

        assert!(started.mcp.runs("get_time"));
        assert!(!started.mcp.allows("get_time"));
    }

    #[test]
    fn of_servers_with_the_same_name_the_sent_one_then_the_narrowest_scope_is_used() {
        let sent = vec![stdio("tools", "/bin/sent", &[])];
        let configured = vec![
            (Scope::User, stdio("tools", "/bin/user", &[])),
            (Scope::User, stdio("scope", "/bin/user-scope", &[])),
            (Scope::Profile, stdio("lab", "/bin/profile-lab", &[])),
            (Scope::Local, stdio("scope", "/bin/local-scope", &[])),
            (Scope::User, stdio("lab", "/bin/user-lab", &[])),
        ];

        let (servers, shadowed) = merge(sent, configured);

        assert_eq!(
            servers,
            [
                stdio("tools", "/bin/sent", &[]),
                stdio("scope", "/bin/local-scope", &[]),
                stdio("lab", "/bin/profile-lab", &[]),
            ]
        );
        assert_eq!(
            shadowed,
            [
                "MCP server tools: the client sent one with this name, so the user one is left out",
                "MCP server scope: the local one is used, so the user one is left out",
                "MCP server lab: the profile one is used, so the user one is left out",
            ]
        );
    }

    #[tokio::test]
    async fn the_left_out_server_is_reported_first() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let agent = agent(&server, Path::new("."));
        let cwd = agent.cwd.clone();
        let started = start(
            vec![stdio("gone", "/no/such/server", &[])],
            vec![(Scope::Profile, stdio("gone", "/no/such/other", &[]))],
            cwd,
            vec![],
        );
        let mut handle = spawn_mcp(agent, started).await;

        let events = prompt(&mut handle, "hi").await;

        assert_eq!(
            events[0],
            error(
                "MCP server gone: the client sent one with this name, so the profile one is left out"
            )
        );
        let Event::Error { message } = &events[1] else {
            panic!("{events:?}")
        };
        assert!(
            message.starts_with("MCP server gone: /no/such/server: "),
            "{message}"
        );
    }

    #[test]
    fn content_other_than_text_becomes_a_placeholder() {
        let result = CallToolResult::success(vec![
            ContentBlock::text("a"),
            ContentBlock::image("AAAA", "image/png"),
        ]);

        assert_eq!(output(result), Ok("a\n[image]".into()));
    }
}
