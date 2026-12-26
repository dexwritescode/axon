//! ACP (Agent Client Protocol) frontend: serves core sessions to an ACP
//! client, such as Zed, over stdio.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{
    AgentCapabilities, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate,
    CancelNotification, ContentBlock, ContentChunk, CreateElicitationRequest, Diff,
    ElicitationAction, ElicitationContentValue, ElicitationFormMode, ElicitationSchema,
    ElicitationSessionScope, InitializeRequest, InitializeResponse, McpCapabilities,
    McpServer as AcpMcpServer, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, PromptRequest,
    PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, SessionNotification,
    SessionUpdate, StopReason as AcpStop, StringPropertySchema, ToolCall, ToolCallContent,
    ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    UnstructuredCommandInput, UsageUpdate,
};
use agent_client_protocol::{Agent, Client, ConnectTo, ConnectionTo, Error, Stdio};
use axon_protocol::{
    Change, Command, Event, Exit, McpServer, McpTransport, Resume, SessionFactory, Step,
    StepStatus, StopReason, ToolResult,
};
use tokio::sync::{mpsc, oneshot};

/// The permission option that approves a change.
const ALLOW: &str = "allow";
/// The permission option that rejects a change.
const REJECT: &str = "reject";
/// The one field of the form that asks the user a question.
const ANSWER: &str = "answer";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why serving ACP stopped.
#[derive(Debug, thiserror::Error)]
#[error("ACP: {0}")]
pub struct AcpError(#[from] Error);

/// Serve ACP on stdin/stdout until the client disconnects; each
/// `session/new` starts a session from `factory`.
pub async fn serve(factory: Arc<dyn SessionFactory>) -> Result<(), AcpError> {
    Ok(serve_on(factory, Stdio::new()).await?)
}

/// What the connection keeps per session.
struct Session {
    /// The client's working directory; tool paths are relative to it.
    cwd: PathBuf,
    commands: mpsc::Sender<Command>,
    /// Reads the session's events between turns; taken by the running
    /// prompt, so None while a turn runs.
    idle: Option<Idle>,
}

/// A session's events, and those read between turns for the next prompt.
struct Events {
    receiver: mpsc::Receiver<Event>,
    early: VecDeque<Event>,
    /// The model's context size, once the session told it.
    limit: Option<u64>,
    /// The names of the background subagents that are named agents, by
    /// number.
    agents: HashMap<u64, String>,
}

impl Events {
    /// How background subagent `id` is called: "Subagent 1", or "Subagent 1
    /// (coder)" for a named agent.
    fn subagent(&self, id: u64) -> String {
        match self.agents.get(&id) {
            Some(name) => format!("Subagent {id} ({name})"),
            None => format!("Subagent {id}"),
        }
    }

    async fn next(&mut self) -> Option<Event> {
        match self.early.pop_front() {
            Some(event) => Some(event),
            None => self.receiver.recv().await,
        }
    }
}

/// Reads a session's events while no prompt runs: tells the client about
/// background commands and subagents that end, asks it what background
/// subagents ask, and keeps any other event for the next prompt (such as an
/// MCP server's error when the session starts).
struct Idle {
    stop: oneshot::Sender<()>,
    events: oneshot::Receiver<Events>,
}

impl Idle {
    fn start(
        connection: &ConnectionTo<Client>,
        id: String,
        cwd: PathBuf,
        commands: mpsc::Sender<Command>,
        forms: bool,
        mut events: Events,
    ) -> Self {
        let (stop, mut stopped) = oneshot::channel();
        let (give, given) = oneshot::channel();
        let task_connection = connection.clone();
        let task = async move {
            let asker = Asker {
                connection: &task_connection,
                id: &id,
                cwd: &cwd,
                forms,
            };
            // A background subagent's request at the client; the session
            // sends one at a time. The next prompt stops waiting for it: the
            // session sends it again after that turn.
            let mut asking: Option<BoxFuture<'_, Option<Command>>> = None;
            loop {
                tokio::select! {
                    // An answer already here counts, even with a prompt waiting.
                    biased;
                    answer = async { asking.as_mut().expect("checked").await },
                        if asking.is_some() =>
                    {
                        asking = None;
                        // Cancelled, it isn't answered: it comes again after
                        // the next turn.
                        if let Some(answer) = answer {
                            let _ = commands.send(answer).await;
                        }
                    }
                    _ = &mut stopped => break,
                    event = events.receiver.recv() => match event {
                        Some(Event::CommandFinished { call, exit, output, .. }) => {
                            let update = command_finished(call, exit, output);
                            let _ = task_connection
                                .send_notification(SessionNotification::new(id.clone(), update));
                        }
                        Some(Event::SubagentFinished { call, result, failed, stopped, .. }) => {
                            let update = subagent_finished(call, result, failed, stopped);
                            let _ = task_connection
                                .send_notification(SessionNotification::new(id.clone(), update));
                        }
                        Some(Event::ApprovalRequested { id, change, subagent: Some(by), .. }) => {
                            let by = events.subagent(by);
                            asking = Some(Box::pin(async move {
                                let approve = asker.approve(id, change, Some(by)).await?;
                                Some(approval(id, approve))
                            }));
                        }
                        Some(Event::QuestionAsked { id, question, subagent: Some(by) }) => {
                            let question = format!("{}: {question}", events.subagent(by));
                            asking = Some(Box::pin(async move {
                                let answer = asker.question(id, question).await?;
                                Some(Command::Answer { id, answer })
                            }));
                        }
                        // Not shown: ACP has no place for it.
                        Some(Event::SubagentStep { .. }) => {}
                        Some(event) => events.early.push_back(event),
                        None => break,
                    },
                }
            }
            let _ = give.send(events);
            Ok(())
        };
        // If it can't run, the next prompt finds the events gone and fails.
        let _ = connection.spawn(task);
        Self {
            stop,
            events: given,
        }
    }

    /// Stop reading; the events, unless the session is gone.
    async fn take(self) -> Option<Events> {
        let _ = self.stop.send(());
        self.events.await.ok()
    }
}

type Sessions = Arc<Mutex<HashMap<String, Session>>>;

/// Serve ACP on `transport` until the client disconnects.
async fn serve_on(
    factory: Arc<dyn SessionFactory>,
    transport: impl ConnectTo<Agent>,
) -> Result<(), Error> {
    let sessions: Sessions = Arc::default();
    let (for_new, for_prompt, for_cancel) = (sessions.clone(), sessions.clone(), sessions);
    // Whether the client can show a form, so the model's questions reach the user.
    let forms = Arc::new(AtomicBool::new(false));
    let (for_new_forms, for_prompt_forms) = (forms.clone(), forms.clone());
    Agent
        .builder()
        .name("Axon")
        .on_receive_request(
            async move |initialize: InitializeRequest, responder, _connection| {
                let elicitation = &initialize.client_capabilities.elicitation;
                let can = elicitation.as_ref().is_some_and(|e| e.supports_form());
                forms.store(can, Ordering::Relaxed);
                // The client's version if we speak it, else our latest.
                let version = initialize.protocol_version.min(ProtocolVersion::LATEST);
                responder.respond(InitializeResponse::new(version).agent_capabilities(
                    AgentCapabilities::new().mcp_capabilities(McpCapabilities::new().http(true)),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, connection| {
                let servers = session_servers(request.mcp_servers);
                match factory.new_session(request.cwd.clone(), Resume::New, servers) {
                    Ok(handle) => {
                        let id = handle.id.clone();
                        let events = Events {
                            receiver: handle.events,
                            early: VecDeque::new(),
                            limit: None,
                            agents: HashMap::new(),
                        };
                        let idle = Idle::start(
                            &connection,
                            id.clone(),
                            request.cwd.clone(),
                            handle.commands.clone(),
                            for_new_forms.load(Ordering::Relaxed),
                            events,
                        );
                        let session = Session {
                            cwd: request.cwd,
                            commands: handle.commands,
                            idle: Some(idle),
                        };
                        lock(&for_new).insert(id.clone(), session);
                        responder.respond(NewSessionResponse::new(id.clone()))?;
                        connection.send_notification(SessionNotification::new(
                            id,
                            SessionUpdate::AvailableCommandsUpdate(commands()),
                        ))
                    }
                    Err(e) => responder.respond_with_error(internal(e)),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, connection| {
                let id = request.session_id.to_string();
                let text = match prompt_text(request.prompt) {
                    Ok(text) => text,
                    Err(e) => return responder.respond_with_error(e),
                };
                let taken = match lock(&for_prompt).get_mut(&id) {
                    None => Err(Error::session_not_found(id.clone())),
                    Some(session) => match session.idle.take() {
                        None => Err(invalid("a turn is already running")),
                        Some(idle) => Ok((session.cwd.clone(), session.commands.clone(), idle)),
                    },
                };
                let (cwd, commands, idle) = match taken {
                    Ok(taken) => taken,
                    Err(e) => return responder.respond_with_error(e),
                };
                // The turn runs outside the dispatch loop, so the connection
                // keeps serving `session/cancel` and permission answers.
                let sessions = for_prompt.clone();
                let task_connection = connection.clone();
                let forms = for_prompt_forms.load(Ordering::Relaxed);
                connection.spawn(async move {
                    let prompt = Prompt {
                        asker: Asker {
                            connection: &task_connection,
                            id: &id,
                            cwd: &cwd,
                            forms,
                        },
                        commands: &commands,
                    };
                    let Some(mut events) = idle.take().await else {
                        drop(lock(&sessions).remove(&id));
                        return responder.respond_with_error(internal("the session ended"));
                    };
                    let stop = prompt.run(text, &mut events).await;
                    // After an error the turn may still be running, so its
                    // events can't go to the next prompt: drop the session,
                    // which cancels the turn. Otherwise read its events again
                    // until the next prompt. The response goes first, so the
                    // client hears the turn end before a subagent asks; the
                    // lock keeps the next prompt out until then.
                    let mut sessions = lock(&sessions);
                    match stop {
                        Ok(stop) => {
                            let responded = responder.respond(PromptResponse::new(stop));
                            if let Some(session) = sessions.get_mut(&id) {
                                let connection = &task_connection;
                                session.idle = Some(Idle::start(
                                    connection,
                                    id.clone(),
                                    cwd.clone(),
                                    commands.clone(),
                                    forms,
                                    events,
                                ));
                            }
                            responded
                        }
                        Err(e) => {
                            drop(sessions.remove(&id));
                            responder.respond_with_error(e)
                        }
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |cancel: CancelNotification, _connection| {
                let commands = lock(&for_cancel)
                    .get(&cancel.session_id.to_string())
                    .map(|session| session.commands.clone());
                if let Some(commands) = commands {
                    // Not `send().await`: that could hold the dispatch loop.
                    let _ = commands.try_send(Command::Cancel);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await
}

/// One `session/prompt` in flight.
struct Prompt<'a> {
    asker: Asker<'a>,
    commands: &'a mpsc::Sender<Command>,
}

impl Prompt<'_> {
    /// Send `text` as a prompt and relay the turn's events until it ends.
    async fn run(&self, text: String, events: &mut Events) -> Result<AcpStop, Error> {
        let ended = || internal("the session ended");
        let command = Command::from_input(text);
        // Asked for, a compaction says what it did; otherwise ACP has no
        // message for it.
        let asked = matches!(command, Command::Compact { .. });
        self.commands.send(command).await.map_err(|_| ended())?;
        // An event that came while a question waited, handled next.
        let mut next = None;
        loop {
            let event = match next.take() {
                Some(event) => event,
                None => events.next().await.ok_or_else(ended)?,
            };
            match event {
                Event::TurnEnded { stop } => return Ok(stop_reason(stop)),
                Event::Compacted { before, after } if asked => self.update(message(format!(
                    "Context compacted: about {before} → {after} tokens.\n"
                )))?,
                Event::TextDelta { text } => self.update(message(text))?,
                Event::Plan { steps } => self.update(SessionUpdate::Plan(plan(steps)))?,
                Event::ReasoningDelta { text } => self.update(SessionUpdate::AgentThoughtChunk(
                    ContentChunk::new(text.into()),
                ))?,
                Event::Error { message: text } => {
                    self.update(message(format!("Error: {text}\n")))?
                }
                Event::ToolCallStarted { id, name, args } => {
                    let call = ToolCall::new(id.to_string(), name.clone())
                        .kind(kind(&name))
                        .status(ToolCallStatus::InProgress)
                        .raw_input(serde_json::from_str(&args).ok());
                    self.update(SessionUpdate::ToolCall(call))?
                }
                Event::ToolCallFinished { id, result } => {
                    let (status, text) = finished(result);
                    let fields = ToolCallUpdateFields::new()
                        .status(status)
                        .content(vec![ToolCallContent::from(text)]);
                    self.update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                        id.to_string(),
                        fields,
                    )))?
                }
                // A background subagent asked just before this prompt, which
                // withdrew it: it comes again after the turn.
                Event::ApprovalRequested {
                    subagent: Some(_), ..
                }
                | Event::QuestionAsked {
                    subagent: Some(_), ..
                } => {}
                Event::ApprovalRequested { id, change, .. } => {
                    let approve = self.asker.approve(id, change, None).await;
                    self.commands
                        .send(approval(id, approve.unwrap_or(false)))
                        .await
                        .map_err(|_| ended())?;
                }
                Event::QuestionAsked { id, question, .. } => {
                    // The core sends nothing while it waits for the answer,
                    // unless the turn was cancelled: then the form is left
                    // to the client and the turn's end is relayed.
                    let answer = tokio::select! {
                        biased;
                        answer = self.asker.question(id, question) => answer.flatten(),
                        event = events.next() => {
                            next = Some(event.ok_or_else(ended)?);
                            continue;
                        }
                    };
                    self.commands
                        .send(Command::Answer { id, answer })
                        .await
                        .map_err(|_| ended())?;
                }
                // Sent between turns, but it can come just before this
                // prompt's turn starts.
                Event::CommandFinished {
                    call, exit, output, ..
                } => self.update(command_finished(call, exit, output))?,
                Event::SubagentFinished {
                    call,
                    result,
                    failed,
                    stopped,
                    ..
                } => self.update(subagent_finished(call, result, failed, stopped))?,
                Event::ContextLimit { tokens } => events.limit = tokens,
                // ACP's usage update needs the context size too.
                Event::ContextUsed { tokens } => {
                    if let Some(size) = events.limit {
                        self.update(SessionUpdate::UsageUpdate(UsageUpdate::new(tokens, size)))?
                    }
                }
                // Nothing to show for it in ACP.
                Event::Compacted { .. }
                | Event::History { .. }
                | Event::ToolCallStreaming { .. }
                | Event::Usage(_)
                | Event::Paused { .. }
                | Event::CommandStarted { .. }
                | Event::SubagentStep { .. }
                | Event::CommandLost { .. }
                | Event::SubagentLost { .. } => {}
                Event::SubagentStarted {
                    id, call, agent, ..
                } => {
                    events.agents.extend(agent.map(|name| (id, name)));
                    // For clients to follow it: the call's arguments don't
                    // say, for an agent that always runs in the background.
                    let fields = ToolCallUpdateFields::new()
                        .raw_output(serde_json::json!({ "subagent": id }));
                    self.update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                        call.to_string(),
                        fields,
                    )))?
                }
                // ACP session modes and "always" options come later.
                Event::ModeChanged { .. } | Event::RuleAdded { .. } => {}
            }
        }
    }

    fn update(&self, update: SessionUpdate) -> Result<(), Error> {
        let id = self.asker.id.to_string();
        self.asker
            .connection
            .send_notification(SessionNotification::new(id, update))
    }
}

/// The answer to the approval request of tool call `id`. ACP's permission
/// options carry no text, so the user says why with the next prompt.
fn approval(id: u64, approve: bool) -> Command {
    Command::Approval {
        id,
        approve,
        reason: None,
        always: false,
    }
}

/// Asks the client of session `id` for approvals and answers.
#[derive(Clone, Copy)]
struct Asker<'a> {
    connection: &'a ConnectionTo<Client>,
    id: &'a str,
    cwd: &'a Path,
    /// The client can show a form: questions go to the user.
    forms: bool,
}

impl Asker<'_> {
    /// Ask the client to approve `change` for tool call `id`, of the
    /// background subagent called `subagent` if given; `None` when the client cancelled the
    /// request. Anything but the allow option, an error too, rejects it.
    /// On `session/cancel` the client must answer a pending request with
    /// cancelled (ACP requires it); until it does, this waits.
    async fn approve(&self, id: u64, change: Change, subagent: Option<String>) -> Option<bool> {
        let title = |what: String| match &subagent {
            Some(by) => format!("{by}: {what}"),
            None => what,
        };
        let fields = match change {
            Change::WriteFile {
                path,
                old_text,
                new_text,
            } => ToolCallUpdateFields::new()
                .title(title(format!("Write {path}")))
                .content(vec![ToolCallContent::Diff(
                    Diff::new(self.cwd.join(&path), new_text).old_text(old_text),
                )]),
            Change::RunCommand {
                command,
                background,
            } => {
                let what = match background {
                    true => format!("Run {command} (in the background)"),
                    false => format!("Run {command}"),
                };
                ToolCallUpdateFields::new().title(title(what))
            }
            Change::CallTool { tool, args } => ToolCallUpdateFields::new()
                .title(title(format!("Call {tool}")))
                .raw_input(serde_json::from_str(&args).ok()),
        };
        let options = vec![
            PermissionOption::new(ALLOW, "Allow", PermissionOptionKind::AllowOnce),
            PermissionOption::new(REJECT, "Reject", PermissionOptionKind::RejectOnce),
        ];
        let request = RequestPermissionRequest::new(
            self.id.to_string(),
            ToolCallUpdate::new(id.to_string(), fields),
            options,
        );
        match self.connection.send_request(request).block_task().await {
            Ok(response) => match response.outcome {
                RequestPermissionOutcome::Selected(selected) => {
                    Some(selected.option_id.to_string() == ALLOW)
                }
                RequestPermissionOutcome::Cancelled => None,
                _ => Some(false),
            },
            Err(_) => Some(false),
        }
    }

    /// Ask the user `question` for tool call `id` with a one-field form
    /// (`elicitation/create`): their answer, `Some(None)` when they declined,
    /// left it empty, the request failed or the client can't show forms, or
    /// `None` when they cancelled it. Like a permission request, this waits
    /// until the client answers.
    async fn question(&self, id: u64, question: String) -> Option<Option<String>> {
        if !self.forms {
            return Some(None);
        }
        let scope = ElicitationSessionScope::new(self.id.to_string())
            .tool_call_id(ToolCallId::from(id.to_string()));
        let field = StringPropertySchema::new().title("Answer".to_string());
        let schema = ElicitationSchema::new().property(ANSWER, field, true);
        let request =
            CreateElicitationRequest::new(ElicitationFormMode::new(scope, schema), question);
        let Ok(response) = self.connection.send_request(request).block_task().await else {
            return Some(None);
        };
        let content = match response.action {
            ElicitationAction::Accept(accepted) => accepted.content,
            ElicitationAction::Cancel => return None,
            _ => None,
        };
        Some(match content.and_then(|mut fields| fields.remove(ANSWER)) {
            Some(ElicitationContentValue::String(answer)) if !answer.trim().is_empty() => {
                Some(answer)
            }
            _ => None,
        })
    }
}

/// The stdio and HTTP servers among `servers`; SSE ones are left out,
/// saying so on stderr.
fn session_servers(servers: Vec<AcpMcpServer>) -> Vec<McpServer> {
    servers
        .into_iter()
        .filter_map(|server| {
            let (name, transport) = match server {
                AcpMcpServer::Stdio(server) => (
                    server.name,
                    McpTransport::Stdio {
                        command: server.command,
                        args: server.args,
                        env: server
                            .env
                            .into_iter()
                            .map(|variable| (variable.name, variable.value))
                            .collect(),
                    },
                ),
                AcpMcpServer::Http(server) => (
                    server.name,
                    McpTransport::Http {
                        url: server.url,
                        headers: server
                            .headers
                            .into_iter()
                            .map(|header| (header.name, header.value))
                            .collect(),
                    },
                ),
                _ => {
                    eprintln!("axon: SSE MCP servers aren't supported; ignoring one");
                    return None;
                }
            };
            // ACP has no way to send an allow list, so every tool asks.
            Some(McpServer {
                name,
                transport,
                allow: vec![],
            })
        })
        .collect()
}

fn lock(sessions: &Sessions) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
    sessions.lock().expect("sessions lock")
}

fn invalid(message: impl ToString) -> Error {
    Error::invalid_params().data(message.to_string())
}

fn internal(message: impl ToString) -> Error {
    Error::internal_error().data(message.to_string())
}

fn message(text: String) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(text.into()))
}

/// The slash commands a client can offer: what `Command::from_input` reads.
fn commands() -> AvailableCommandsUpdate {
    AvailableCommandsUpdate::new(vec![
        AvailableCommand::new(
            "compact",
            "Summarize the conversation so far, to free context",
        )
        .input(AvailableCommandInput::Unstructured(
            UnstructuredCommandInput::new("what the summary should keep"),
        )),
    ])
}

/// The prompt's text blocks joined; any other kind of block is an error.
fn prompt_text(prompt: Vec<ContentBlock>) -> Result<String, Error> {
    let mut texts = Vec::new();
    for block in prompt {
        match block {
            ContentBlock::Text(text) => texts.push(text.text),
            _ => return Err(invalid("only text prompts are supported")),
        }
    }
    Ok(texts.join("\n"))
}

/// What kind of tool the client shows, from its name.
fn kind(name: &str) -> ToolKind {
    match name {
        "read_file" => ToolKind::Read,
        "list_dir" | "grep" | "find" => ToolKind::Search,
        "write_file" | "edit_file" => ToolKind::Edit,
        "run_command" | "stop_command" => ToolKind::Execute,
        _ => ToolKind::Other,
    }
}

/// The status and text the client shows for a finished tool call.
fn finished(result: ToolResult) -> (ToolCallStatus, String) {
    match result {
        ToolResult::Output(output) => (ToolCallStatus::Completed, output),
        ToolResult::Failed(error) => (ToolCallStatus::Failed, error),
        ToolResult::Rejected => (ToolCallStatus::Failed, "Rejected".into()),
        ToolResult::Denied(rule) => (ToolCallStatus::Failed, format!("Denied by the rule {rule}")),
        ToolResult::Command {
            head,
            cut,
            tail,
            exit,
        } => {
            let mut text = head;
            if cut > 0 {
                text.push_str(&format!("\n[{cut} bytes cut]\n"));
                text.push_str(&tail);
            }
            let (status, ended) = match exit {
                Exit::Code(0) => (ToolCallStatus::Completed, "exit code 0".to_string()),
                Exit::Code(code) => (ToolCallStatus::Failed, format!("exit code {code}")),
                Exit::Killed => (ToolCallStatus::Failed, "killed".into()),
                Exit::TimedOut { secs } => {
                    (ToolCallStatus::Failed, format!("timed out after {secs} s"))
                }
                Exit::Cancelled => (ToolCallStatus::Failed, "cancelled".into()),
            };
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("[{ended}]"));
            (status, text)
        }
    }
}

/// The late update to the `run_command` call `call`, whose background
/// command ended with `exit` after printing `output` (its last lines).
fn command_finished(call: u64, exit: Exit, output: String) -> SessionUpdate {
    let (status, text) = finished(ToolResult::Command {
        head: output,
        cut: 0,
        tail: String::new(),
        exit,
    });
    // How it ended, for clients to tell one the model stopped from one
    // that failed: {"exit": {"type": "cancelled"}}.
    let fields = ToolCallUpdateFields::new()
        .status(status)
        .content(vec![ToolCallContent::from(text)])
        .raw_output(serde_json::json!({ "exit": exit }));
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(call.to_string(), fields))
}

/// A background subagent's end, as an update of its `run_subagent` call.
fn subagent_finished(call: u64, result: String, failed: bool, stopped: bool) -> SessionUpdate {
    let status = if failed {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    };
    let text = if stopped {
        "Stopped".to_string()
    } else {
        result
    };
    // For clients to tell one the model stopped from one that failed.
    let fields = ToolCallUpdateFields::new()
        .status(status)
        .content(vec![ToolCallContent::from(text)])
        .raw_output(serde_json::json!({ "stopped": stopped }));
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(call.to_string(), fields))
}

fn stop_reason(stop: StopReason) -> AcpStop {
    match stop {
        StopReason::EndTurn => AcpStop::EndTurn,
        StopReason::Cancelled => AcpStop::Cancelled,
        StopReason::MaxTurnRequests => AcpStop::MaxTurnRequests,
        StopReason::MaxTokens => AcpStop::MaxTokens,
    }
}

/// The model's plan as ACP shows it; Axon's steps have no priority.
fn plan(steps: Vec<Step>) -> Plan {
    let entries = steps
        .into_iter()
        .map(|step| {
            let status = match step.status {
                StepStatus::Pending => PlanEntryStatus::Pending,
                StepStatus::InProgress => PlanEntryStatus::InProgress,
                StepStatus::Completed => PlanEntryStatus::Completed,
            };
            PlanEntry::new(step.step, PlanEntryPriority::Medium, status)
        })
        .collect();
    Plan::new(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::Channel;
    use agent_client_protocol::schema::ProtocolVersion;
    use agent_client_protocol::schema::v1::{
        ClientCapabilities, CreateElicitationResponse, ElicitationAcceptAction,
        ElicitationCapabilities, ElicitationFormCapabilities, ElicitationMode, ElicitationScope,
        EnvVariable, HttpHeader, McpServerHttp, McpServerSse, McpServerStdio,
        RequestPermissionResponse, SelectedPermissionOutcome, TextContent,
    };
    use axon_protocol::{SessionError, SessionHandle};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio::sync::oneshot;

    /// The core's end of a stub session, which the test plays.
    struct Core {
        cwd: PathBuf,
        mcp_servers: Vec<McpServer>,
        commands: mpsc::Receiver<Command>,
        events: mpsc::Sender<Event>,
    }

    impl Core {
        async fn next(&mut self) -> Command {
            tokio::time::timeout(Duration::from_secs(5), self.commands.recv())
                .await
                .expect("no command")
                .expect("commands closed")
        }

        async fn send(&self, event: Event) {
            self.events.send(event).await.unwrap();
        }
    }

    /// Hands each new session's core end to the test; fails to start
    /// sessions in a cwd named "/broken".
    #[derive(Default)]
    struct Stub {
        cores: Mutex<Vec<Core>>,
    }

    impl SessionFactory for Stub {
        fn new_session(
            &self,
            cwd: PathBuf,
            resume: Resume,
            mcp_servers: Vec<McpServer>,
        ) -> Result<SessionHandle, SessionError> {
            assert_eq!(resume, Resume::New);
            if cwd == Path::new("/broken") {
                return Err(SessionError::Start("no such folder".into()));
            }
            let (commands, command_rx) = mpsc::channel(16);
            let (event_tx, events) = mpsc::channel(64);
            let mut cores = self.cores.lock().unwrap();
            let id = format!("s{}", cores.len() + 1);
            cores.push(Core {
                cwd,
                mcp_servers,
                commands: command_rx,
                events: event_tx,
            });
            Ok(SessionHandle {
                id,
                commands,
                events,
            })
        }
    }

    /// A client connected in process to `serve_on`, with one session open.
    struct Test {
        connection: ConnectionTo<Agent>,
        updates: mpsc::UnboundedReceiver<SessionUpdate>,
        asked: mpsc::UnboundedReceiver<RequestPermissionRequest>,
        /// The questions the client was sent (`elicitation/create`).
        questioned: mpsc::UnboundedReceiver<CreateElicitationRequest>,
        session: String,
        core: Core,
        stub: Arc<Stub>,
    }

    /// How the test client answers permission requests.
    #[derive(Clone, Copy)]
    enum Answer {
        Allow,
        Reject,
        Cancel,
        /// Answer with a JSON-RPC error.
        Fail,
    }

    /// How the test client answers a question; a client started without
    /// one doesn't say it can show forms.
    #[derive(Clone)]
    enum Reply {
        /// Accept with this content.
        Accept(BTreeMap<String, ElicitationContentValue>),
        Decline,
        Cancel,
        /// Answer with a JSON-RPC error.
        Fail,
        /// Never answer.
        Hang,
    }

    fn accept(answer: &str) -> Reply {
        Reply::Accept(BTreeMap::from([(ANSWER.to_string(), answer.into())]))
    }

    async fn start(answer: Answer) -> Test {
        start_with(answer, None).await
    }

    async fn start_with(answer: Answer, reply: Option<Reply>) -> Test {
        let stub = Arc::new(Stub::default());
        let (agent_end, client_end) = Channel::duplex();
        tokio::spawn(serve_on(stub.clone(), agent_end));
        let (update_tx, updates) = mpsc::unbounded_channel();
        let (ask_tx, asked) = mpsc::unbounded_channel();
        let (question_tx, questioned) = mpsc::unbounded_channel();
        let forms = reply.is_some();
        let (connected, connection) = oneshot::channel();
        tokio::spawn(
            Client
                .builder()
                .on_receive_notification(
                    async move |notification: SessionNotification, _connection| {
                        let _ = update_tx.send(notification.update);
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest, responder, _connection| {
                        let _ = ask_tx.send(request);
                        if let Answer::Fail = answer {
                            return responder.respond_with_error(Error::internal_error());
                        }
                        let outcome = match answer {
                            Answer::Allow => RequestPermissionOutcome::Selected(
                                SelectedPermissionOutcome::new(ALLOW),
                            ),
                            Answer::Reject => RequestPermissionOutcome::Selected(
                                SelectedPermissionOutcome::new(REJECT),
                            ),
                            Answer::Cancel | Answer::Fail => RequestPermissionOutcome::Cancelled,
                        };
                        responder.respond(RequestPermissionResponse::new(outcome))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: CreateElicitationRequest, responder, connection| {
                        let _ = question_tx.send(request);
                        let action = match reply.clone().expect("asked without forms") {
                            Reply::Accept(content) => ElicitationAction::Accept(
                                ElicitationAcceptAction::new().content(content),
                            ),
                            Reply::Decline => ElicitationAction::Decline,
                            Reply::Cancel => ElicitationAction::Cancel,
                            Reply::Fail => {
                                return responder.respond_with_error(Error::internal_error());
                            }
                            // Kept open off the dispatch loop, as a client
                            // showing a form would.
                            Reply::Hang => {
                                return connection.spawn(async move {
                                    let _open = responder;
                                    std::future::pending::<()>().await;
                                    Ok(())
                                });
                            }
                        };
                        responder.respond(CreateElicitationResponse::new(action))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(client_end, async move |connection| {
                    let _ = connected.send(connection);
                    std::future::pending::<Result<(), Error>>().await
                }),
        );
        let connection = connection.await.unwrap();
        let mut capabilities = ClientCapabilities::new();
        if forms {
            capabilities = capabilities.elicitation(
                ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()),
            );
        }
        connection
            .send_request(
                InitializeRequest::new(ProtocolVersion::V1).client_capabilities(capabilities),
            )
            .block_task()
            .await
            .unwrap();
        let session = connection
            .send_request(NewSessionRequest::new("/work"))
            .block_task()
            .await
            .unwrap()
            .session_id
            .to_string();
        // Every new session first lists the slash commands.
        let mut updates = updates;
        let first = tokio::time::timeout(Duration::from_secs(5), updates.recv()).await;
        let Ok(Some(SessionUpdate::AvailableCommandsUpdate(listed))) = first else {
            panic!("no commands listed first: {first:?}");
        };
        let names: Vec<_> = listed.available_commands.iter().map(|c| &c.name).collect();
        assert_eq!(names, ["compact"]);
        let core = stub.cores.lock().unwrap().pop().unwrap();
        Test {
            connection,
            updates,
            asked,
            questioned,
            session,
            core,
            stub,
        }
    }

    impl Test {
        /// Send `session/prompt` with these text blocks; the response comes on the receiver.
        fn prompt(&self, texts: &[&str]) -> oneshot::Receiver<Result<PromptResponse, Error>> {
            let blocks = texts
                .iter()
                .map(|text| ContentBlock::Text(TextContent::new(*text)))
                .collect();
            self.send_prompt(blocks)
        }

        fn send_prompt(
            &self,
            blocks: Vec<ContentBlock>,
        ) -> oneshot::Receiver<Result<PromptResponse, Error>> {
            let (tx, rx) = oneshot::channel();
            let request = PromptRequest::new(self.session.clone(), blocks);
            let connection = self.connection.clone();
            tokio::spawn(async move {
                let response = connection.send_request(request).block_task().await;
                let _ = tx.send(response);
            });
            rx
        }

        /// The updates received so far.
        fn updates(&mut self) -> Vec<SessionUpdate> {
            let mut updates = Vec::new();
            while let Ok(update) = self.updates.try_recv() {
                updates.push(update);
            }
            updates
        }
    }

    async fn response(
        rx: oneshot::Receiver<Result<PromptResponse, Error>>,
    ) -> Result<PromptResponse, Error> {
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("no prompt response")
            .unwrap()
    }

    fn text_of(update: &SessionUpdate) -> Option<(&'static str, String)> {
        let (kind, chunk) = match update {
            SessionUpdate::AgentMessageChunk(chunk) => ("message", chunk),
            SessionUpdate::AgentThoughtChunk(chunk) => ("thought", chunk),
            _ => return None,
        };
        match &chunk.content {
            ContentBlock::Text(text) => Some((kind, text.text.clone())),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_new_session_starts_in_the_clients_cwd() {
        let test = start(Answer::Allow).await;

        assert_eq!(test.core.cwd, PathBuf::from("/work"));
        assert_eq!(test.session, "s1");
    }

    #[tokio::test]
    async fn stdio_and_http_mcp_servers_reach_the_new_session_and_sse_is_left_out() {
        let test = start(Answer::Allow).await;
        assert_eq!(test.core.mcp_servers, []);
        let servers = vec![
            AcpMcpServer::Stdio(
                McpServerStdio::new("buddy", "/bin/buddy-tools")
                    .args(vec!["--quiet".into()])
                    .env(vec![EnvVariable::new("TZ", "UTC")]),
            ),
            AcpMcpServer::Http(
                McpServerHttp::new("web", "http://localhost:1/mcp")
                    .headers(vec![HttpHeader::new("Authorization", "Bearer t")]),
            ),
            AcpMcpServer::Sse(McpServerSse::new("old", "http://localhost:2/sse")),
        ];

        test.connection
            .send_request(NewSessionRequest::new("/work").mcp_servers(servers))
            .block_task()
            .await
            .unwrap();

        let core = test.stub.cores.lock().unwrap().pop().unwrap();
        assert_eq!(
            core.mcp_servers,
            [
                McpServer {
                    name: "buddy".into(),
                    transport: McpTransport::Stdio {
                        command: "/bin/buddy-tools".into(),
                        args: vec!["--quiet".into()],
                        env: vec![("TZ".into(), "UTC".into())],
                    },
                    allow: vec![],
                },
                McpServer {
                    name: "web".into(),
                    transport: McpTransport::Http {
                        url: "http://localhost:1/mcp".into(),
                        headers: vec![("Authorization".into(), "Bearer t".into())],
                    },
                    allow: vec![],
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_prompt_streams_the_reply_and_ends_with_the_stop_reason() {
        let mut test = start(Answer::Allow).await;

        let pending = test.prompt(&["hello", "world"]);
        assert!(matches!(
            test.core.next().await,
            Command::Prompt { text } if text == "hello\nworld"
        ));
        for event in [
            Event::ReasoningDelta { text: "hmm".into() },
            Event::TextDelta { text: "Hi ".into() },
            Event::TextDelta {
                text: "there".into(),
            },
            Event::Error {
                message: "slow server".into(),
            },
            Event::TurnEnded {
                stop: StopReason::EndTurn,
            },
        ] {
            test.core.send(event).await;
        }

        let response = response(pending).await.unwrap();
        assert_eq!(response.stop_reason, AcpStop::EndTurn);
        let texts: Vec<_> = test.updates().iter().filter_map(text_of).collect();
        assert_eq!(
            texts,
            [
                ("thought", "hmm".into()),
                ("message", "Hi ".into()),
                ("message", "there".into()),
                ("message", "Error: slow server\n".into()),
            ]
        );
    }

    #[tokio::test]
    async fn initialize_offers_the_clients_version_only_if_we_speak_it() {
        let test = start(Answer::Allow).await;
        for (asked, offered) in [(1, 1), (2, 1)] {
            let response = test
                .connection
                .send_request(InitializeRequest::new(ProtocolVersion::from(asked)))
                .block_task()
                .await
                .unwrap();
            assert_eq!(response.protocol_version, ProtocolVersion::from(offered));
            // Editors send HTTP servers only to an agent that says it takes them.
            assert!(response.agent_capabilities.mcp_capabilities.http);
        }
    }

    #[tokio::test]
    async fn a_session_that_fails_to_start_is_an_error() {
        let test = start(Answer::Allow).await;

        let error = test
            .connection
            .send_request(NewSessionRequest::new("/broken"))
            .block_task()
            .await
            .unwrap_err();

        let data = error.data.unwrap().to_string();
        assert!(data.contains("no such folder"), "{data}");
    }

    #[test]
    fn tool_kinds_follow_the_tool_names() {
        let kinds: Vec<_> = [
            "read_file",
            "list_dir",
            "grep",
            "find",
            "write_file",
            "edit_file",
            "run_command",
            "get_time",
        ]
        .into_iter()
        .map(kind)
        .collect();
        assert_eq!(
            kinds,
            [
                ToolKind::Read,
                ToolKind::Search,
                ToolKind::Search,
                ToolKind::Search,
                ToolKind::Edit,
                ToolKind::Edit,
                ToolKind::Execute,
                ToolKind::Other,
            ]
        );
    }

    #[tokio::test]
    async fn the_plan_goes_to_the_client_as_a_plan_update() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["hi"]);
        test.core.next().await;
        let step = |step: &str, status| Step {
            step: step.into(),
            status,
        };
        test.core
            .send(Event::Plan {
                steps: vec![
                    step("read", StepStatus::Completed),
                    step("lock", StepStatus::InProgress),
                    step("test", StepStatus::Pending),
                ],
            })
            .await;
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(pending).await.unwrap();

        let entry =
            |content: &str, status| PlanEntry::new(content, PlanEntryPriority::Medium, status);
        assert_eq!(
            test.updates(),
            [SessionUpdate::Plan(Plan::new(vec![
                entry("read", PlanEntryStatus::Completed),
                entry("lock", PlanEntryStatus::InProgress),
                entry("test", PlanEntryStatus::Pending),
            ]))]
        );
    }

    #[tokio::test]
    async fn the_context_in_use_goes_to_the_client_once_its_size_is_known() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["hi"]);
        test.core.next().await;
        for event in [
            // Without the size, ACP's usage update can't be sent.
            Event::ContextUsed { tokens: 500 },
            Event::ContextLimit {
                tokens: Some(262_144),
            },
            Event::ContextUsed { tokens: 1200 },
            Event::ContextUsed { tokens: 1500 },
            Event::TurnEnded {
                stop: StopReason::EndTurn,
            },
        ] {
            test.core.send(event).await;
        }
        response(pending).await.unwrap();

        assert_eq!(
            test.updates(),
            [
                SessionUpdate::UsageUpdate(UsageUpdate::new(1200, 262_144)),
                SessionUpdate::UsageUpdate(UsageUpdate::new(1500, 262_144)),
            ]
        );
    }

    #[tokio::test]
    async fn slash_compact_compacts_and_says_so_but_an_automatic_one_says_nothing() {
        let mut test = start(Answer::Allow).await;
        let compacted = Event::Compacted {
            before: 9000,
            after: 2000,
        };
        let pending = test.prompt(&["/compact the I2C findings"]);
        let Command::Compact { focus } = test.core.next().await else {
            panic!("not a compaction");
        };
        assert_eq!(focus.as_deref(), Some("the I2C findings"));
        test.core.send(compacted.clone()).await;
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(pending).await.unwrap();
        let pending = test.prompt(&["hi"]);
        test.core.next().await;
        test.core.send(compacted).await;
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(pending).await.unwrap();

        let texts: Vec<_> = test.updates().iter().filter_map(text_of).collect();
        assert_eq!(
            texts,
            [(
                "message",
                "Context compacted: about 9000 → 2000 tokens.\n".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn tool_calls_become_tool_call_updates() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["look"]);
        test.core.next().await;
        test.core
            .send(Event::ToolCallStarted {
                id: 1,
                name: "grep".into(),
                args: r#"{"pattern":"x"}"#.into(),
            })
            .await;
        test.core
            .send(Event::ToolCallFinished {
                id: 1,
                result: ToolResult::Output("a.rs:1: x".into()),
            })
            .await;
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(pending).await.unwrap();

        let updates = test.updates();
        let SessionUpdate::ToolCall(call) = &updates[0] else {
            panic!("{updates:?}");
        };
        assert_eq!(call.tool_call_id.to_string(), "1");
        assert_eq!(call.title, "grep");
        assert_eq!(call.kind, ToolKind::Search);
        assert_eq!(call.status, ToolCallStatus::InProgress);
        assert_eq!(call.raw_input, Some(serde_json::json!({"pattern": "x"})));
        let SessionUpdate::ToolCallUpdate(update) = &updates[1] else {
            panic!("{updates:?}");
        };
        assert_eq!(update.tool_call_id.to_string(), "1");
        assert_eq!(update.fields.status, Some(ToolCallStatus::Completed));
        assert_eq!(
            update.fields.content,
            Some(vec![ToolCallContent::from("a.rs:1: x".to_string())])
        );
    }

    #[test]
    fn a_finished_command_shows_its_output_and_how_it_ended() {
        let command = |cut, exit| ToolResult::Command {
            head: "start".into(),
            cut,
            tail: "end\n".into(),
            exit,
        };

        assert_eq!(
            finished(command(0, Exit::Code(0))),
            (ToolCallStatus::Completed, "start\n[exit code 0]".into())
        );
        assert_eq!(
            finished(command(5, Exit::Code(2))),
            (
                ToolCallStatus::Failed,
                "start\n[5 bytes cut]\nend\n[exit code 2]".into()
            )
        );
        assert_eq!(
            finished(command(0, Exit::TimedOut { secs: 9 })).1,
            "start\n[timed out after 9 s]"
        );
        assert_eq!(
            finished(ToolResult::Rejected),
            (ToolCallStatus::Failed, "Rejected".into())
        );
    }

    fn write() -> Change {
        Change::WriteFile {
            path: "a.txt".into(),
            old_text: Some("old".into()),
            new_text: "new".into(),
        }
    }

    /// Run a turn whose one tool call asks for `change`; returns the
    /// approval the core got and the permission request the client saw.
    async fn approval(answer: Answer, change: Change) -> (bool, RequestPermissionRequest) {
        let mut test = start(answer).await;
        let pending = test.prompt(&["change"]);
        test.core.next().await;
        test.core
            .send(Event::ApprovalRequested {
                id: 3,
                change,
                always: vec![],
                subagent: None,
            })
            .await;
        let Command::Approval {
            id,
            reason,
            approve,
            always: false,
        } = test.core.next().await
        else {
            panic!("expected an approval");
        };
        assert_eq!((id, reason), (3, None));
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(pending).await.unwrap();
        (approve, test.asked.try_recv().unwrap())
    }

    #[tokio::test]
    async fn a_change_asks_the_client_with_a_diff() {
        let (approve, asked) = approval(Answer::Allow, write()).await;

        assert!(approve);
        assert_eq!(asked.session_id.to_string(), "s1");
        assert_eq!(asked.tool_call.tool_call_id.to_string(), "3");
        assert_eq!(asked.tool_call.fields.title.as_deref(), Some("Write a.txt"));
        assert_eq!(
            asked.tool_call.fields.content,
            Some(vec![ToolCallContent::Diff(
                Diff::new("/work/a.txt", "new").old_text("old".to_string())
            )])
        );
        let options: Vec<_> = asked
            .options
            .iter()
            .map(|option| (option.option_id.to_string(), option.kind))
            .collect();
        assert_eq!(
            options,
            [
                (ALLOW.into(), PermissionOptionKind::AllowOnce),
                (REJECT.into(), PermissionOptionKind::RejectOnce),
            ]
        );
    }

    #[tokio::test]
    async fn a_rejected_cancelled_or_failed_permission_rejects_the_change() {
        for answer in [Answer::Reject, Answer::Cancel, Answer::Fail] {
            assert!(!approval(answer, write()).await.0);
        }
    }

    #[tokio::test]
    async fn a_command_asks_with_its_command_line() {
        let command = Change::RunCommand {
            command: "date".into(),
            background: false,
        };
        let (approve, asked) = approval(Answer::Allow, command).await;

        assert!(approve);
        assert_eq!(asked.tool_call.fields.title.as_deref(), Some("Run date"));
        assert_eq!(asked.tool_call.fields.content, None);
    }

    #[tokio::test]
    async fn a_background_command_asks_saying_so() {
        let command = Change::RunCommand {
            command: "make".into(),
            background: true,
        };
        let (_, asked) = approval(Answer::Allow, command).await;

        assert_eq!(
            asked.tool_call.fields.title.as_deref(),
            Some("Run make (in the background)")
        );
    }

    /// The next update, which must come within 5 s.
    async fn next_update(test: &mut Test) -> SessionUpdate {
        tokio::time::timeout(Duration::from_secs(5), test.updates.recv())
            .await
            .expect("no update")
            .unwrap()
    }

    fn command_finished_event(exit: Exit) -> Event {
        Event::CommandFinished {
            id: 1,
            call: 4,
            command: "make".into(),
            exit,
            output: "built".into(),
        }
    }

    #[tokio::test]
    async fn a_background_command_ending_between_turns_updates_its_tool_call() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["build"]);
        test.core.next().await;
        let end = Event::TurnEnded {
            stop: StopReason::EndTurn,
        };
        test.core.send(end.clone()).await;
        response(pending).await.unwrap();

        test.core.send(command_finished_event(Exit::Code(2))).await;

        let SessionUpdate::ToolCallUpdate(update) = next_update(&mut test).await else {
            panic!("not a tool call update");
        };
        assert_eq!(update.tool_call_id.to_string(), "4");
        assert_eq!(update.fields.status, Some(ToolCallStatus::Failed));
        assert_eq!(
            update.fields.content,
            Some(vec![ToolCallContent::from("built\n[exit code 2]")])
        );
        assert_eq!(
            update.fields.raw_output,
            Some(serde_json::json!({"exit": {"type": "code", "value": 2}}))
        );

        // The next prompt still works.
        let pending = test.prompt(&["and?"]);
        assert!(matches!(test.core.next().await, Command::Prompt { .. }));
        test.core.send(end).await;
        assert_eq!(
            response(pending).await.unwrap().stop_reason,
            AcpStop::EndTurn
        );
    }

    #[tokio::test]
    async fn a_background_subagent_ending_between_turns_updates_its_call() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["check"]);
        test.core.next().await;
        let end = Event::TurnEnded {
            stop: StopReason::EndTurn,
        };
        test.core.send(end).await;
        response(pending).await.unwrap();

        for (failed, stopped, status, text) in [
            (false, false, ToolCallStatus::Completed, "9 GB free"),
            (true, false, ToolCallStatus::Failed, "9 GB free"),
            (true, true, ToolCallStatus::Failed, "Stopped"),
        ] {
            let finished = Event::SubagentFinished {
                id: 1,
                call: 4,
                task: "check the memory".into(),
                result: "9 GB free".into(),
                failed,
                stopped,
            };
            test.core.send(finished).await;

            let SessionUpdate::ToolCallUpdate(update) = next_update(&mut test).await else {
                panic!("not a tool call update");
            };
            assert_eq!(update.tool_call_id.to_string(), "4");
            assert_eq!(update.fields.status, Some(status));
            assert_eq!(
                update.fields.content,
                Some(vec![ToolCallContent::from(text)])
            );
            assert_eq!(
                update.fields.raw_output,
                Some(serde_json::json!({ "stopped": stopped }))
            );
        }
    }

    /// Background subagent 1 asks to run `make flash`, as tool call `id`.
    fn subagent_asks(id: u64) -> Event {
        Event::ApprovalRequested {
            id,
            change: Change::RunCommand {
                command: "make flash".into(),
                background: false,
            },
            always: vec![],
            subagent: Some(1),
        }
    }

    /// Whether the core gets no command for a while.
    async fn nothing_sent(core: &mut Core) -> bool {
        tokio::time::timeout(Duration::from_millis(100), core.commands.recv())
            .await
            .is_err()
    }

    async fn received<T>(from: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), from.recv())
            .await
            .expect("nothing came")
            .unwrap()
    }

    #[tokio::test]
    async fn a_background_subagent_asks_for_approval_between_turns() {
        for (answer, approved) in [
            (Answer::Allow, true),
            (Answer::Reject, false),
            (Answer::Fail, false),
        ] {
            let mut test = start(answer).await;
            test.core.send(subagent_asks(7)).await;

            let Command::Approval { id, approve, .. } = test.core.next().await else {
                panic!("expected an approval");
            };
            assert_eq!((id, approve), (7, approved));
            let asked = received(&mut test.asked).await;
            assert_eq!(asked.tool_call.tool_call_id.to_string(), "7");
            assert_eq!(
                asked.tool_call.fields.title.as_deref(),
                Some("Subagent 1: Run make flash")
            );
        }
    }

    #[tokio::test]
    async fn a_named_agents_request_says_its_name() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["go"]);
        test.core.next().await;
        let started = Event::SubagentStarted {
            id: 1,
            call: 4,
            task: "Fix it.".into(),
            agent: Some("coder".into()),
            worktree: None,
        };
        test.core.send(started).await;
        let end = Event::TurnEnded {
            stop: StopReason::EndTurn,
        };
        test.core.send(end).await;
        response(pending).await.unwrap();
        // The client hears which call it is.
        let SessionUpdate::ToolCallUpdate(update) = next_update(&mut test).await else {
            panic!("not a tool call's update");
        };
        assert_eq!(update.tool_call_id.to_string(), "4");
        assert_eq!(
            update.fields.raw_output,
            Some(serde_json::json!({"subagent": 1}))
        );
        assert_eq!(update.fields.status, None);

        test.core.send(subagent_asks(7)).await;
        let asked = received(&mut test.asked).await;
        assert_eq!(
            asked.tool_call.fields.title.as_deref(),
            Some("Subagent 1 (coder): Run make flash")
        );
    }

    #[tokio::test]
    async fn a_cancelled_request_between_turns_isnt_answered_and_one_crossing_a_prompt_isnt_sent() {
        let mut test = start(Answer::Cancel).await;
        test.core.send(subagent_asks(7)).await;
        received(&mut test.asked).await;
        assert!(nothing_sent(&mut test.core).await);

        // It crossed the prompt, which withdrew it.
        let pending = test.prompt(&["hi"]);
        assert!(matches!(test.core.next().await, Command::Prompt { .. }));
        test.core.send(subagent_asks(7)).await;
        let end = Event::TurnEnded {
            stop: StopReason::EndTurn,
        };
        test.core.send(end).await;
        response(pending).await.unwrap();
        assert!(test.asked.try_recv().is_err());

        // Sent again after the turn, it's asked again.
        test.core.send(subagent_asks(7)).await;
        received(&mut test.asked).await;
    }

    #[tokio::test]
    async fn a_background_subagents_question_is_a_form_between_turns() {
        let question = Event::QuestionAsked {
            id: 7,
            question: "Which port?".into(),
            subagent: Some(1),
        };
        for (reply, expected) in [
            (Some(accept("ttyUSB0")), Some("ttyUSB0")),
            (Some(Reply::Decline), None),
            (None, None),
        ] {
            let forms = reply.is_some();
            let mut test = start_with(Answer::Allow, reply).await;
            test.core.send(question.clone()).await;
            let Command::Answer { id: 7, answer } = test.core.next().await else {
                panic!("expected an answer");
            };
            assert_eq!(answer.as_deref(), expected);
            if forms {
                let asked = received(&mut test.questioned).await;
                assert_eq!(asked.message, "Subagent 1: Which port?");
            }
        }

        let mut test = start_with(Answer::Allow, Some(Reply::Cancel)).await;
        test.core.send(question.clone()).await;
        received(&mut test.questioned).await;
        assert!(nothing_sent(&mut test.core).await);
    }

    #[tokio::test]
    async fn a_prompt_goes_through_while_a_subagents_form_is_open() {
        let mut test = start_with(Answer::Allow, Some(Reply::Hang)).await;
        let question = Event::QuestionAsked {
            id: 7,
            question: "Which port?".into(),
            subagent: Some(1),
        };
        test.core.send(question).await;
        received(&mut test.questioned).await;
        // Other news still comes while it's open; a step isn't shown.
        let step = Event::SubagentStep {
            call: 1,
            id: Some(1),
            name: "grep".into(),
            args: "{}".into(),
        };
        test.core.send(step).await;
        test.core.send(command_finished_event(Exit::Code(0))).await;
        next_update(&mut test).await;

        let pending = test.prompt(&["hi"]);
        assert!(matches!(test.core.next().await, Command::Prompt { .. }));
        let end = Event::TurnEnded {
            stop: StopReason::EndTurn,
        };
        test.core.send(end).await;
        response(pending).await.unwrap();
    }

    #[tokio::test]
    async fn events_sent_before_a_prompt_reach_it_and_a_command_ending_meanwhile_too() {
        let mut test = start(Answer::Allow).await;
        let error = Event::Error {
            message: "server down".into(),
        };
        test.core.send(error).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(test.updates().is_empty(), "kept for the next prompt");

        let pending = test.prompt(&["hi"]);
        test.core.next().await;
        test.core.send(command_finished_event(Exit::Code(0))).await;
        let end = Event::TurnEnded {
            stop: StopReason::EndTurn,
        };
        test.core.send(end).await;
        response(pending).await.unwrap();

        let updates = test.updates();
        assert_eq!(
            text_of(&updates[0]),
            Some(("message", "Error: server down\n".into()))
        );
        let SessionUpdate::ToolCallUpdate(update) = &updates[1] else {
            panic!("not a tool call update: {updates:?}");
        };
        assert_eq!(update.fields.status, Some(ToolCallStatus::Completed));
    }

    #[tokio::test]
    async fn an_mcp_tool_call_asks_with_its_name_and_arguments() {
        let call = Change::CallTool {
            tool: "open_app".into(),
            args: r#"{"name": "Safari"}"#.into(),
        };
        let (approve, asked) = approval(Answer::Allow, call).await;

        assert!(approve);
        assert_eq!(
            asked.tool_call.fields.title.as_deref(),
            Some("Call open_app")
        );
        assert_eq!(
            asked.tool_call.fields.raw_input,
            Some(serde_json::json!({"name": "Safari"}))
        );
    }

    #[tokio::test]
    async fn cancel_reaches_the_session_and_the_prompt_ends_cancelled() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["long"]);
        test.core.next().await;

        let cancel = CancelNotification::new(test.session.clone());
        test.connection.send_notification(cancel).unwrap();
        assert!(matches!(test.core.next().await, Command::Cancel));
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::Cancelled,
            })
            .await;

        assert_eq!(
            response(pending).await.unwrap().stop_reason,
            AcpStop::Cancelled
        );
    }

    #[tokio::test]
    async fn a_second_prompt_during_a_turn_is_an_error_and_the_next_one_works() {
        let mut test = start(Answer::Allow).await;
        let first = test.prompt(&["one"]);
        test.core.next().await;

        let second = response(test.prompt(&["two"])).await.unwrap_err();
        assert_eq!(second.data, Some("a turn is already running".into()));

        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(first).await.unwrap();
        let third = test.prompt(&["three"]);
        assert!(matches!(
            test.core.next().await,
            Command::Prompt { text } if text == "three"
        ));
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(third).await.unwrap();
    }

    #[tokio::test]
    async fn an_unknown_session_or_a_non_text_prompt_is_an_error() {
        let mut test = start(Answer::Allow).await;

        test.session = "nope".into();
        let unknown = response(test.prompt(&["hi"])).await.unwrap_err();
        assert_eq!(unknown.code, Error::session_not_found("nope").code);

        test.session = "s1".into();
        let image = ContentBlock::Image(agent_client_protocol::schema::v1::ImageContent::new(
            "AAAA",
            "image/png",
        ));
        let error = response(test.send_prompt(vec![image])).await.unwrap_err();
        assert_eq!(error.data, Some("only text prompts are supported".into()));
    }

    #[tokio::test]
    async fn a_prompt_whose_session_ended_is_an_error_and_drops_the_session() {
        let mut test = start(Answer::Allow).await;
        let pending = test.prompt(&["hi"]);
        test.core.next().await;
        // The core goes away mid-turn: its event sender is dropped.
        let (gone, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut test.core.events, gone));

        let error = response(pending).await.unwrap_err();
        assert_eq!(error.data, Some("the session ended".into()));
        let next = response(test.prompt(&["again"])).await.unwrap_err();
        assert_eq!(next.code, Error::session_not_found("s1").code);
    }

    /// Run a turn whose one tool call asks "Which colour?" of a client that
    /// answers with `reply` (`None`: a client without forms); returns the
    /// answer the core got and the question the client saw, if any.
    async fn question(reply: Option<Reply>) -> (Option<String>, Option<CreateElicitationRequest>) {
        let mut test = start_with(Answer::Allow, reply).await;
        let pending = test.prompt(&["ask"]);
        test.core.next().await;
        test.core
            .send(Event::QuestionAsked {
                id: 4,
                question: "Which colour?".into(),
                subagent: None,
            })
            .await;
        let Command::Answer { id, answer } = test.core.next().await else {
            panic!("expected an answer");
        };
        assert_eq!(id, 4);
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::EndTurn,
            })
            .await;
        response(pending).await.unwrap();
        (answer, test.questioned.try_recv().ok())
    }

    #[tokio::test]
    async fn a_question_asks_the_client_with_a_one_field_form() {
        let (answer, asked) = question(Some(accept("blue"))).await;

        assert_eq!(answer.as_deref(), Some("blue"));
        let asked = asked.unwrap();
        assert_eq!(asked.message, "Which colour?");
        let ElicitationMode::Form(form) = &asked.mode else {
            panic!("not a form: {asked:?}");
        };
        let ElicitationScope::Session(scope) = &form.scope else {
            panic!("not session scoped: {form:?}");
        };
        assert_eq!(scope.session_id.to_string(), "s1");
        assert_eq!(
            scope
                .tool_call_id
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("4")
        );
        let schema = serde_json::to_value(&form.requested_schema).unwrap();
        assert_eq!(schema["required"], serde_json::json!([ANSWER]));
        assert_eq!(schema["properties"][ANSWER]["type"], "string");
    }

    #[tokio::test]
    async fn a_declined_cancelled_failed_empty_or_odd_reply_is_no_answer() {
        let odd = Reply::Accept(BTreeMap::from([(ANSWER.to_string(), 7i64.into())]));
        let other_field = Reply::Accept(BTreeMap::from([("x".to_string(), "blue".into())]));
        for reply in [
            Reply::Decline,
            Reply::Cancel,
            Reply::Fail,
            accept("  "),
            odd,
            other_field,
        ] {
            let (answer, asked) = question(Some(reply)).await;
            assert_eq!(answer, None);
            assert!(asked.is_some());
        }
    }

    #[tokio::test]
    async fn a_client_without_forms_isnt_asked() {
        let (answer, asked) = question(None).await;

        assert_eq!(answer, None);
        assert!(asked.is_none());
    }

    #[tokio::test]
    async fn a_turn_cancelled_while_the_form_is_open_ends_without_its_answer() {
        let mut test = start_with(Answer::Allow, Some(Reply::Hang)).await;
        let pending = test.prompt(&["ask"]);
        test.core.next().await;
        test.core
            .send(Event::QuestionAsked {
                id: 4,
                question: "Which colour?".into(),
                subagent: None,
            })
            .await;
        // The client cancels but leaves its form open.
        tokio::time::timeout(Duration::from_secs(5), async {
            while test.questioned.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the form was sent");
        test.connection
            .send_notification(CancelNotification::new(test.session.clone()))
            .unwrap();
        assert!(matches!(test.core.next().await, Command::Cancel));
        test.core
            .send(finished_event(4, ToolResult::Rejected))
            .await;
        test.core
            .send(Event::TurnEnded {
                stop: StopReason::Cancelled,
            })
            .await;

        let response = response(pending).await.unwrap();
        assert_eq!(response.stop_reason, AcpStop::Cancelled);
    }

    fn finished_event(id: u64, result: ToolResult) -> Event {
        Event::ToolCallFinished { id, result }
    }
}
