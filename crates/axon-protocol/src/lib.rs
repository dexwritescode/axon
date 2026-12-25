//! Commands and events exchanged between the Axon core and its frontends.
//!
//! Everything here is frontend-agnostic: no model-provider, ACP or UI types.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Sent by a frontend to a session.
#[derive(Debug)]
pub enum Command {
    /// Run a turn for this user message.
    Prompt { text: String },
    /// Stop the running turn; it ends with `StopReason::Cancelled`.
    /// Does nothing while idle.
    Cancel,
    /// Answer the `ApprovalRequested` event for the tool call with this `id`.
    /// `reason` says why the call was rejected, for the model; it is used only
    /// with `approve: false`, and ignored with `approve: true`. `always`
    /// with `approve: true` also adds the event's `always` rules to the
    /// session; it's ignored otherwise.
    Approval {
        id: u64,
        approve: bool,
        reason: Option<String>,
        always: bool,
    },
    /// Answer the `QuestionAsked` event for the tool call with this `id`;
    /// `None` when the user gave no answer or the frontend can't ask.
    Answer { id: u64, answer: Option<String> },
    /// Compact the conversation now, whatever its size, the summary paying
    /// particular attention to `focus` if given. Runs like a turn: `Compacted`
    /// or an `Error`, then `ContextUsed` and `TurnEnded`. Refused during a turn.
    Compact { focus: Option<String> },
    /// Switch the session to `mode`, between turns or during one: calls
    /// decided from now on use it, while a call already asking the user
    /// keeps waiting. Answered with `ModeChanged`.
    SetMode { mode: PermissionMode },
}

impl Command {
    /// The command for what the user typed: `/compact [focus]` compacts,
    /// anything else is a prompt.
    pub fn from_input(text: String) -> Self {
        let trimmed = text.trim();
        match trimmed.strip_prefix("/compact") {
            Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
                let focus = rest.trim();
                Command::Compact {
                    focus: (!focus.is_empty()).then(|| focus.to_string()),
                }
            }
            _ => Command::Prompt { text },
        }
    }
}

/// Sent by a session to its frontend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The model's context size in tokens, as the server reports it; None when it doesn't. Always the session's first event, and sent again when the server reports a new size (the model loaded on the first request, or reloaded).
    ContextLimit { tokens: Option<u64> },
    /// About how many tokens the next request takes before its prompt: what
    /// compaction compares with the limit. Sent after the session's first
    /// `ContextLimit`, and just before each `TurnEnded`.
    ContextUsed { tokens: u64 },
    /// The history was replaced by the model's summary of it, before the
    /// turn: about `before` tokens, then `after` (estimated).
    Compacted { before: u64, after: u64 },
    /// The session's permission mode is now `mode`: sent after
    /// `ContextUsed` when the session starts, and for each `SetMode`.
    ModeChanged { mode: PermissionMode },
    /// A piece of the model's reply, in order.
    TextDelta { text: String },
    /// A piece of the model's reasoning before it replies; not part of the reply.
    ReasoningDelta { text: String },
    /// The model is streaming the arguments of a call to tool `name`; `bytes`
    /// of them so far.
    ToolCallStreaming { name: String, bytes: usize },
    /// The model called a tool; `args` is the JSON text it sent. `id` is
    /// unique within the session and names this call in later events.
    ToolCallStarted { id: u64, name: String, args: String },
    /// The tool call `id` wants to make `change`; it waits for a
    /// `Command::Approval` with the same `id`, or for `Command::Cancel`.
    /// `always` holds the rules an approval with `always` adds, which let
    /// calls like it run without asking; empty when none can be made.
    ///
    /// `subagent` is the background subagent asking. Its requests are sent
    /// only between turns, one at a time. A prompt sent instead of an answer
    /// withdraws the request: it's sent again after that turn, so a frontend
    /// drops one that waits when it sends a prompt, and ignores one that
    /// arrives during a turn.
    ApprovalRequested {
        id: u64,
        change: Change,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        always: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent: Option<u64>,
    },
    /// The rule `rule` lets calls run without asking for the rest of the
    /// session, a resumed one too: the user approved a call with `always`.
    /// `agent` is the named agent whose calls it's for, None for the
    /// session's own.
    RuleAdded {
        rule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
    /// The tool call `id` asks the user `question` (the `ask_user` tool); it
    /// waits for a `Command::Answer` with the same `id`, or for
    /// `Command::Cancel`. `subagent` is as for `ApprovalRequested`.
    QuestionAsked {
        id: u64,
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent: Option<u64>,
    },
    /// The tool call `id` has finished.
    ToolCallFinished { id: u64, result: ToolResult },
    /// The model's plan for the work, as it last set it with the
    /// `update_plan` tool: the whole list each time. Empty clears it.
    Plan { steps: Vec<Step> },
    /// A model request's token counts, as the server reported them, with the
    /// counts it didn't report left out. Sent once for every request: after
    /// its reply, when it's cancelled (with no counts, as servers report
    /// them last), and for a compaction's summary request.
    Usage(Usage),
    /// The turn waits up to `secs` seconds (rounded up) before its next
    /// model request.
    Paused { secs: u64 },
    /// Something went wrong; the session stays usable.
    Error { message: String },
    /// The turn started by the last `Prompt` is over.
    TurnEnded { stop: StopReason },
    /// Tool call `call` started background command `id`; numbers go on from
    /// one run of a session to the next.
    CommandStarted { id: u64, call: u64, command: String },
    /// Background command `id`, started by tool call `call`, has ended:
    /// `command` exited with `exit`, and `output` holds its last lines. Sent
    /// only between turns; the model hears of it with the next prompt.
    CommandFinished {
        id: u64,
        call: u64,
        command: String,
        exit: Exit,
        output: String,
    },
    /// Background subagent `id`, started by tool call `call` (`run_subagent`
    /// with `background`) with the instruction `task`, has ended: `result` is its last reply,
    /// or the error that stopped it when `failed`. Sent only between turns;
    /// the model hears of it with the next prompt.
    SubagentFinished {
        id: u64,
        call: u64,
        task: String,
        result: String,
        failed: bool,
        /// The model stopped it (`stop_subagent`); `failed` too.
        #[serde(default)]
        stopped: bool,
    },
    /// Tool call `call` started background subagent `id`; numbers go on from
    /// one run of a session to the next. `agent` is the named agent it is,
    /// None for a copy of the session's; `worktree` the name of the git
    /// worktree it works in, if any.
    SubagentStarted {
        id: u64,
        call: u64,
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
    },
    /// The subagent of tool call `call` calls tool `name` with `args`, the
    /// JSON text it sent: what it does now. `id` is its number when it runs
    /// in the background, None when the turn waits for it. Sent at once,
    /// during turns and between them, and not part of `History`.
    SubagentStep {
        call: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        name: String,
        args: String,
    },
    /// Background command `id` was still running when axon closed, which
    /// stopped it. Found out when the session is resumed, and part of its
    /// `History`; the model hears of it with the next prompt.
    CommandLost { id: u64, command: String },
    /// The same for background subagent `id`; what it did is still in its
    /// `worktree`, if it had one.
    SubagentLost {
        id: u64,
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
    },
    /// What a resumed session showed before, in order; sent after
    /// `ContextLimit` and `ContextUsed`, only when there is something.
    #[serde(skip)]
    History { items: Vec<Past> },
}

/// A step of the model's plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub step: String,
    pub status: StepStatus,
}

/// Where a step of the plan stands.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Completed,
}

/// Token counts, as the server reported them; each `None` when it didn't,
/// so a server that doesn't say isn't taken for zero use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    /// The part of `completion_tokens` spent reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// The part of `prompt_tokens` the server had cached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
}

impl Usage {
    /// Add `other`'s counts; a count stays `None` until one is reported.
    pub fn add(&mut self, other: &Usage) {
        let add = |sum: &mut Option<u64>, count: Option<u64>| {
            if let Some(count) = count {
                *sum = Some(sum.unwrap_or(0) + count);
            }
        };
        add(&mut self.prompt_tokens, other.prompt_tokens);
        add(&mut self.completion_tokens, other.completion_tokens);
        add(&mut self.reasoning_tokens, other.reasoning_tokens);
        add(&mut self.cached_tokens, other.cached_tokens);
    }
}

/// A change a tool call wants to make, shown to the user for approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Change {
    /// Create or replace the file at `path` (relative to the working
    /// directory); `old_text` is `None` when the file doesn't exist yet.
    WriteFile {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
    /// Run `command` in the platform shell, in the working directory; in
    /// the background, so the turn goes on without waiting for it, when
    /// `background` is set.
    RunCommand {
        command: String,
        #[serde(default, skip_serializing_if = "is_false")]
        background: bool,
    },
    /// Call the MCP tool `tool` with `args`, the JSON text the model sent.
    CallTool { tool: String, args: String },
}

fn is_false(value: &bool) -> bool {
    !value
}

/// How a tool call ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum ToolResult {
    /// What a file tool returned.
    Output(String),
    /// The tool couldn't do it; says why.
    Failed(String),
    /// The user rejected the change, or cancelled the turn while asked.
    Rejected,
    /// A deny rule refused the call, so it didn't run; `value` is the rule.
    Denied(String),
    /// A command ran: what it printed (stdout and stderr together) and how
    /// it ended. Long output keeps its start and end: `cut` bytes between
    /// `head` and `tail` were left out. When `cut` is 0, `head` holds
    /// everything and `tail` is empty.
    Command {
        head: String,
        cut: usize,
        tail: String,
        exit: Exit,
    },
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Exit {
    Code(i32),
    /// Ended without an exit code, e.g. killed by a signal on Unix.
    Killed,
    /// Killed after running this long.
    TimedOut {
        secs: u64,
    },
    /// Killed because the turn was cancelled.
    Cancelled,
}

/// What a tool call that no rule decides does: run, or ask the user first.
/// Deny rules refuse a call in every mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Every file edit, command and MCP call asks, unless allowed.
    #[default]
    Ask,
    /// File edits run; commands and MCP calls ask, unless allowed.
    AcceptEdits,
    /// Everything runs, unless denied.
    Auto,
}

impl PermissionMode {
    /// The names `from_str` accepts, which `Display` shows.
    pub const NAMES: [&str; 3] = ["ask", "accept-edits", "auto"];
    const ALL: [Self; 3] = [Self::Ask, Self::AcceptEdits, Self::Auto];
}

impl std::fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let index = Self::ALL
            .iter()
            .position(|mode| mode == self)
            .expect("every mode");
        f.write_str(Self::NAMES[index])
    }
}

/// A permission mode that isn't one of `PermissionMode::NAMES`.
#[derive(Debug, thiserror::Error)]
#[error("unknown permission mode {0:?}; expected one of {names}", names = PermissionMode::NAMES.join(", "))]
pub struct UnknownPermissionMode(String);

impl std::str::FromStr for PermissionMode {
    type Err = UnknownPermissionMode;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::NAMES
            .iter()
            .position(|known| *known == name)
            .map(|index| Self::ALL[index])
            .ok_or_else(|| UnknownPermissionMode(name.into()))
    }
}

/// Why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model answered without calling more tools, or the turn failed.
    EndTurn,
    /// The model kept calling tools until the per-turn request limit.
    MaxTurnRequests,
    /// The frontend sent `Command::Cancel`.
    Cancelled,
    /// A model reply reached the per-request token limit and was cut off.
    MaxTokens,
}

/// Something a saved session showed, in order: what the user sent, or an
/// event the session sent back.
#[derive(Debug, Clone, PartialEq)]
pub enum Past {
    Prompt(String),
    Event(Event),
}

/// Which session `SessionFactory::new_session` starts.
#[derive(Debug, Clone, PartialEq)]
pub enum Resume {
    /// A new, empty session.
    New,
    /// The newest saved session in the working directory.
    Latest,
    /// The saved session in the working directory whose id starts with this.
    Id(String),
}

/// An MCP server a session connects to; its tools are offered to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct McpServer {
    /// Names the server in messages.
    pub name: String,
    pub transport: McpTransport,
    /// Its tools that run without asking; every other tool asks first.
    pub allow: Vec<String>,
}

/// How a session talks to an MCP server.
#[derive(Debug, Clone, PartialEq)]
pub enum McpTransport {
    /// A child process, over its stdin and stdout.
    Stdio {
        command: PathBuf,
        args: Vec<String>,
        /// Set on top of Axon's own environment.
        env: Vec<(String, String)>,
    },
    /// MCP's streamable HTTP, at `url`.
    Http {
        url: String,
        /// Sent with every request.
        headers: Vec<(String, String)>,
    },
}

/// What a frontend holds: a session's command sender and event receiver.
pub struct SessionHandle {
    /// Names the saved session, for `Resume::Id`.
    pub id: String,
    pub commands: mpsc::Sender<Command>,
    pub events: mpsc::Receiver<Event>,
}

/// Why a `SessionFactory` could not create a session.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The session could not be started; the message says why.
    #[error("could not start a session: {0}")]
    Start(String),
    /// There is no saved session to resume.
    #[error("no saved session to resume here")]
    NotFound,
}

/// Creates sessions. Frontends get one from the binary, so they never
/// depend on the core directly.
pub trait SessionFactory: Send + Sync {
    /// Start the session `resume` names, whose tools work inside `cwd`,
    /// with the tools of `mcp_servers` too.
    fn new_session(
        &self,
        cwd: PathBuf,
        resume: Resume,
        mcp_servers: Vec<McpServer>,
    ) -> Result<SessionHandle, SessionError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use std::fmt::Debug;

    /// Saved sessions depend on these names; a change here breaks them.
    fn same<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T, expected: Value) {
        assert_eq!(serde_json::to_value(&value).unwrap(), expected);
        assert_eq!(serde_json::from_value::<T>(expected).unwrap(), value);
    }

    #[test]
    fn slash_compact_is_a_command_and_anything_else_a_prompt() {
        let compact = |text: &str| match Command::from_input(text.into()) {
            Command::Compact { focus } => Some(focus),
            Command::Prompt { .. } => None,
            other => panic!("{other:?}"),
        };
        assert_eq!(compact("/compact"), Some(None));
        assert_eq!(compact(" /compact \n"), Some(None));
        assert_eq!(
            compact("/compact  keep the I2C findings "),
            Some(Some("keep the I2C findings".into()))
        );
        assert_eq!(compact("/compacted"), None);
        assert_eq!(compact("please /compact"), None);
        assert_eq!(compact("hi"), None);
    }

    #[test]
    fn a_permission_mode_reads_and_shows_as_its_name() {
        for name in PermissionMode::NAMES {
            let mode: PermissionMode = name.parse().unwrap();
            assert_eq!(mode.to_string(), name);
            same(mode, json!(name));
        }
        let err = "yolo".parse::<PermissionMode>().unwrap_err().to_string();
        assert_eq!(
            err,
            "unknown permission mode \"yolo\"; expected one of ask, accept-edits, auto"
        );
    }

    #[test]
    fn events_serialize_with_explicit_names() {
        let text = || "hi".to_string();
        same(
            Event::ContextLimit { tokens: Some(8) },
            json!({"type": "context_limit", "tokens": 8}),
        );
        same(
            Event::ContextUsed { tokens: 8 },
            json!({"type": "context_used", "tokens": 8}),
        );
        same(
            Event::Compacted {
                before: 6000,
                after: 400,
            },
            json!({"type": "compacted", "before": 6000, "after": 400}),
        );
        same(
            Event::ModeChanged {
                mode: PermissionMode::AcceptEdits,
            },
            json!({"type": "mode_changed", "mode": "accept-edits"}),
        );
        same(
            Event::TextDelta { text: text() },
            json!({"type": "text_delta", "text": "hi"}),
        );
        same(
            Event::ReasoningDelta { text: text() },
            json!({"type": "reasoning_delta", "text": "hi"}),
        );
        same(
            Event::ToolCallStreaming {
                name: text(),
                bytes: 3,
            },
            json!({"type": "tool_call_streaming", "name": "hi", "bytes": 3}),
        );
        same(
            Event::ToolCallStarted {
                id: 1,
                name: text(),
                args: "{}".into(),
            },
            json!({"type": "tool_call_started", "id": 1, "name": "hi", "args": "{}"}),
        );
        same(
            Event::ApprovalRequested {
                id: 1,
                change: Change::RunCommand {
                    command: text(),
                    background: false,
                },
                always: vec![],
                subagent: None,
            },
            json!({"type": "approval_requested", "id": 1, "change": {"type": "run_command", "command": "hi"}}),
        );
        same(
            Event::ApprovalRequested {
                id: 1,
                change: Change::RunCommand {
                    command: text(),
                    background: false,
                },
                always: vec!["run_command(hi *)".into()],
                subagent: Some(2),
            },
            json!({"type": "approval_requested", "id": 1, "change": {"type": "run_command", "command": "hi"}, "always": ["run_command(hi *)"], "subagent": 2}),
        );
        same(
            Event::RuleAdded {
                rule: "run_command(hi *)".into(),
                agent: None,
            },
            json!({"type": "rule_added", "rule": "run_command(hi *)"}),
        );
        same(
            Event::RuleAdded {
                rule: "run_command(hi *)".into(),
                agent: Some("coder".into()),
            },
            json!({"type": "rule_added", "rule": "run_command(hi *)", "agent": "coder"}),
        );
        same(
            Event::QuestionAsked {
                id: 1,
                question: text(),
                subagent: None,
            },
            json!({"type": "question_asked", "id": 1, "question": "hi"}),
        );
        same(
            Event::QuestionAsked {
                id: 1,
                question: text(),
                subagent: Some(2),
            },
            json!({"type": "question_asked", "id": 1, "question": "hi", "subagent": 2}),
        );
        same(
            Event::ToolCallFinished {
                id: 1,
                result: ToolResult::Rejected,
            },
            json!({"type": "tool_call_finished", "id": 1, "result": {"type": "rejected"}}),
        );
        same(
            Event::Plan {
                steps: vec![Step {
                    step: text(),
                    status: StepStatus::InProgress,
                }],
            },
            json!({"type": "plan", "steps": [{"step": "hi", "status": "in_progress"}]}),
        );
        same(
            Event::Usage(Usage {
                prompt_tokens: Some(15),
                completion_tokens: Some(10),
                reasoning_tokens: Some(4),
                cached_tokens: None,
            }),
            json!({"type": "usage", "prompt_tokens": 15, "completion_tokens": 10, "reasoning_tokens": 4}),
        );
        same(Event::Usage(Usage::default()), json!({"type": "usage"}));
        same(
            Event::Paused { secs: 30 },
            json!({"type": "paused", "secs": 30}),
        );
        same(
            Event::Error { message: text() },
            json!({"type": "error", "message": "hi"}),
        );
        same(
            Event::TurnEnded {
                stop: StopReason::EndTurn,
            },
            json!({"type": "turn_ended", "stop": "end_turn"}),
        );
        same(
            Event::CommandFinished {
                id: 1,
                call: 4,
                command: "make".into(),
                exit: Exit::Code(0),
                output: "ok".into(),
            },
            json!({"type": "command_finished", "id": 1, "call": 4, "command": "make",
                "exit": {"type": "code", "value": 0}, "output": "ok"}),
        );
        same(
            Event::SubagentFinished {
                id: 1,
                call: 4,
                task: "check".into(),
                result: "fine".into(),
                failed: false,
                stopped: false,
            },
            json!({"type": "subagent_finished", "id": 1, "call": 4, "task": "check",
                "result": "fine", "failed": false, "stopped": false}),
        );
        same(
            Event::CommandStarted {
                id: 1,
                call: 4,
                command: "make".into(),
            },
            json!({"type": "command_started", "id": 1, "call": 4, "command": "make"}),
        );
        same(
            Event::SubagentStarted {
                id: 1,
                call: 4,
                task: "check".into(),
                agent: None,
                worktree: None,
            },
            json!({"type": "subagent_started", "id": 1, "call": 4, "task": "check"}),
        );
        same(
            Event::SubagentStarted {
                id: 1,
                call: 4,
                task: "check".into(),
                agent: Some("coder".into()),
                worktree: Some("coder-1".into()),
            },
            json!({"type": "subagent_started", "id": 1, "call": 4, "task": "check", "agent": "coder", "worktree": "coder-1"}),
        );
        same(
            Event::SubagentStep {
                call: 4,
                id: None,
                name: "grep".into(),
                args: "{}".into(),
            },
            json!({"type": "subagent_step", "call": 4, "name": "grep", "args": "{}"}),
        );
        same(
            Event::CommandLost {
                id: 1,
                command: "make".into(),
            },
            json!({"type": "command_lost", "id": 1, "command": "make"}),
        );
        same(
            Event::SubagentLost {
                id: 1,
                task: "check".into(),
                worktree: None,
            },
            json!({"type": "subagent_lost", "id": 1, "task": "check"}),
        );
    }

    #[test]
    fn changes_serialize_with_explicit_names() {
        same(
            Change::WriteFile {
                path: "a.txt".into(),
                old_text: None,
                new_text: "new".into(),
            },
            json!({"type": "write_file", "path": "a.txt", "old_text": null, "new_text": "new"}),
        );
        same(
            Change::RunCommand {
                command: "ls".into(),
                background: false,
            },
            json!({"type": "run_command", "command": "ls"}),
        );
        same(
            Change::RunCommand {
                command: "make".into(),
                background: true,
            },
            json!({"type": "run_command", "command": "make", "background": true}),
        );
        same(
            Change::CallTool {
                tool: "get_time".into(),
                args: "{}".into(),
            },
            json!({"type": "call_tool", "tool": "get_time", "args": "{}"}),
        );
    }

    #[test]
    fn tool_results_serialize_with_explicit_names() {
        same(
            ToolResult::Output("out".into()),
            json!({"type": "output", "value": "out"}),
        );
        same(
            ToolResult::Failed("why".into()),
            json!({"type": "failed", "value": "why"}),
        );
        same(ToolResult::Rejected, json!({"type": "rejected"}));
        same(
            ToolResult::Denied("run_command(git push *)".into()),
            json!({"type": "denied", "value": "run_command(git push *)"}),
        );
        same(
            ToolResult::Command {
                head: "a".into(),
                cut: 2,
                tail: "b".into(),
                exit: Exit::Code(1),
            },
            json!({"type": "command", "value": {
                "head": "a", "cut": 2, "tail": "b", "exit": {"type": "code", "value": 1}
            }}),
        );
    }

    #[test]
    fn exits_and_stop_reasons_serialize_with_explicit_names() {
        same(Exit::Code(0), json!({"type": "code", "value": 0}));
        same(Exit::Killed, json!({"type": "killed"}));
        same(
            Exit::TimedOut { secs: 2 },
            json!({"type": "timed_out", "value": {"secs": 2}}),
        );
        same(Exit::Cancelled, json!({"type": "cancelled"}));
        same(StopReason::EndTurn, json!("end_turn"));
        same(StopReason::MaxTurnRequests, json!("max_turn_requests"));
        same(StopReason::Cancelled, json!("cancelled"));
        same(StopReason::MaxTokens, json!("max_tokens"));
    }

    #[test]
    fn usage_adds_up_what_was_reported_and_leaves_the_rest_unknown() {
        let mut sum = Usage::default();
        sum.add(&Usage {
            prompt_tokens: Some(100),
            completion_tokens: Some(20),
            reasoning_tokens: None,
            cached_tokens: None,
        });
        sum.add(&Usage {
            prompt_tokens: Some(150),
            completion_tokens: Some(30),
            reasoning_tokens: Some(12),
            cached_tokens: None,
        });

        assert_eq!(
            sum,
            Usage {
                prompt_tokens: Some(250),
                completion_tokens: Some(50),
                reasoning_tokens: Some(12),
                cached_tokens: None,
            }
        );
    }
}
