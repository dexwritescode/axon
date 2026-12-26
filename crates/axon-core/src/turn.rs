//! The agent loop for one prompt: call the model, run its tool calls, repeat.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
    ChatCompletionRequestAssistantMessageArgs, ChatCompletionRequestSystemMessage,
    ChatCompletionRequestToolMessageArgs, ChatCompletionRequestUserMessage, ChatCompletionTools,
    FunctionCall,
};
use axon_protocol::{Change, Event, Exit, PermissionMode, Step, StopReason, ToolResult, Usage};
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agents::Agents;
use crate::backend::ReasoningHistory;
use crate::background::Background;
use crate::compact::{self, Summary};
use crate::context::Context;
use crate::mcp::Mcp;
use crate::message::Message;
use crate::model::{Delta, ModelClient, RequestPause, ServerError, ToolCall, ToolCalls};
use crate::permissions::{Decision, Permissions, Rule, always, runs_unasked};
use crate::subagents::{self, Ended, SUBAGENT_PROMPT, Shown, Subagents};
use crate::tools::{self, Action, Printed, Seen};
use crate::worktree::Worktree;

const CANCELLED: &str = "cancelled by user";
pub(crate) const REJECTED: &str = "the user rejected this tool call";
/// What a background subagent hears instead, when it may go on.
pub(crate) const REJECTED_GO_ON: &str = "the user rejected this tool call, so don't get the same \
    done another way. Go on with what doesn't depend on it, and say in your report what this left undone";
const SKIPPED: &str = "not run: the user rejected an earlier tool call";
const NO_ANSWER: &str = "The user didn't answer.";
pub(crate) const EMPTY: &str = "Your last reply was empty: no text and no tool call. \
    If you meant to call a tool, call it now; otherwise give your answer.";

/// The user's answer to the `ApprovalRequested` or `QuestionAsked` event of
/// tool call `id`.
pub(crate) struct Answer {
    pub(crate) id: u64,
    pub(crate) reply: UserReply,
}

impl Answer {
    /// The answer in `Command::Approval`'s fields. A reason the user meant is
    /// never blank: a line of spaces rejects as an empty one does.
    pub(crate) fn approval(id: u64, approve: bool, reason: Option<String>, always: bool) -> Self {
        let reply = if approve {
            UserReply::Approve { always }
        } else {
            UserReply::Reject(reason.filter(|reason| !reason.trim().is_empty()))
        };
        Self { id, reply }
    }

    /// The answer in `Command::Answer`'s fields.
    pub(crate) fn text(id: u64, text: Option<String>) -> Self {
        let reply = UserReply::Text(text);
        Self { id, reply }
    }
}

pub(crate) enum UserReply {
    /// The change may run; with `always`, the rules the request offered
    /// are added to the session.
    Approve { always: bool },
    /// The user said no; `reason` is why, for the model.
    Reject(Option<String>),
    /// `None`: no answer.
    Text(Option<String>),
}

/// What a turn needs besides the history.
/// The waits before retrying a request refused for a passing reason, such
/// as a rate limit: about a minute in all before the turn gives up.
pub(crate) const RETRY_WAITS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(45),
];

pub(crate) struct Agent {
    /// Its name among the profile's agents; None for the session's own and
    /// for copies of it.
    pub(crate) name: Option<String>,
    /// The git worktree it works in, for a named agent that has one.
    pub(crate) worktree: Option<Arc<Worktree>>,
    /// The agents `run_subagent` can start by name.
    pub(crate) agents: Arc<Agents>,
    pub(crate) client: ModelClient,
    /// Canonical; tools can't reach outside it.
    pub(crate) cwd: PathBuf,
    /// Sent before the history on every request.
    pub(crate) system: String,
    /// The tools offered to the model; it can't run any other.
    pub(crate) tools: Vec<ChatCompletionTools>,
    /// Runs the offered tools that come from MCP servers; shared with the
    /// session's subagents.
    pub(crate) mcp: Arc<Mcp>,
    /// Which file writes and commands run or are refused without asking.
    pub(crate) permissions: Permissions,
    /// What calls no rule decides do; starts as `permissions.mode`. Shared
    /// with the session's subagents, so a switch applies to them too.
    pub(crate) mode: Arc<Mutex<PermissionMode>>,
    /// Allow rules the user added with "always", after `permissions.allow`;
    /// shared like `mode`.
    pub(crate) added: Arc<Mutex<Vec<Rule>>>,
    /// Model requests per prompt before the turn stops; `None` means no
    /// limit.
    pub(crate) max_requests: Option<usize>,
    /// Wait between a turn's model requests.
    pub(crate) request_pause: RequestPause,
    /// The waits before each retry of a request refused for a passing
    /// reason; none, and the refusal ends the turn.
    pub(crate) retry_waits: &'static [Duration],
    /// The rejections without a reason, in a row, that end the turn; one the
    /// user approves in between starts the count over.
    pub(crate) max_rejections: usize,
    /// Each file's content hash as the model last read or wrote it.
    pub(crate) seen: Mutex<HashMap<PathBuf, u64>>,
    /// Commands started in the background, running on across turns.
    pub(crate) background: Background,
    /// The last request's size, as the server measured it; None before one
    /// does, or after compaction.
    pub(crate) used: Mutex<Option<Used>>,
    /// Exchanges at the end of the history that compaction keeps word for
    /// word, at most.
    pub(crate) keep_exchanges: usize,
    /// Which of the model's reasoning goes back to it.
    pub(crate) reasoning_history: ReasoningHistory,
    /// The model's context size; shared with the session's subagents.
    pub(crate) context: Arc<Context>,
    /// The model's plan as it last set it; empty without one.
    pub(crate) plan: Mutex<Vec<Step>>,
    /// Subagents started in the background, running on across turns.
    pub(crate) subagents: Subagents,
    /// The last tool call's id; shared with the session's subagents, so a
    /// subagent's approval requests never take an id the session used.
    pub(crate) calls: Arc<AtomicU64>,
}

/// A request's size in tokens, its prompt and reply, as the server measured
/// it, less the reasoning in both: which reasoning goes back is chosen per
/// request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Used {
    pub(crate) tokens: u64,
    /// The history messages it covers: those it sent, and the reply.
    pub(crate) messages: usize,
}

impl Agent {
    /// Run one turn, adding its messages to `history`.
    ///
    /// When `cancel` fires, the turn stops at the next safe point and leaves
    /// `history` valid: a partial reply is kept without its tool calls, and
    /// tool calls not yet run are answered with "cancelled by user".
    /// File changes, commands and questions wait for an answer on `answers`; a
    /// rejection ends the turn, so the user can say what they want instead,
    /// or, for a background subagent, only the last of `max_rejections`.
    /// A reply with neither text nor tool calls is answered once, telling the
    /// model so, before the next request; a second one in a row ends the turn.
    /// Each tool call takes the next id after `calls`, which the session
    /// keeps across turns so an old answer can't match a new call.
    pub(crate) async fn turn(
        &self,
        history: &mut Vec<Message>,
        events: &mpsc::Sender<Event>,
        answers: &mut mpsc::UnboundedReceiver<Answer>,
        cancel: &CancellationToken,
        compacted: &mut Option<Summary>,
    ) -> Result<StopReason> {
        let system = ChatCompletionRequestSystemMessage::from(self.system.clone());
        // Where this turn's messages start: its prompt, last for now.
        let mut start = history.len().saturating_sub(1);
        // Compacted at most once a turn, even if that fails.
        let mut tried = false;
        // Pushed only once the next request goes, so a turn stopping first
        // doesn't leave it for the next prompt to follow.
        let mut nudge = false;
        let mut took = None;
        // Asked once a turn: a server that can't say would cost a probe per request.
        let mut asked = false;
        let mut requests = 0;
        let mut rejections = 0;
        while self.max_requests.is_none_or(|max| requests < max) {
            requests += 1;
            if let Some(took) = took
                && !self
                    .pause(self.request_pause.after(took), events, cancel)
                    .await?
            {
                return Ok(StopReason::Cancelled);
            }
            // The turn's first request went after compacting before the prompt.
            if took.is_some() && !tried {
                let limit = self.context.limit();
                if let Some(attempt) = self
                    .compact_turn_if_full(history, start, limit, events, cancel)
                    .await?
                {
                    tried = true;
                    if let Some(summary) = attempt {
                        start = 2;
                        *compacted = Some(summary);
                    }
                }
                if cancel.is_cancelled() {
                    return Ok(StopReason::Cancelled);
                }
            }
            if nudge {
                history.push(ChatCompletionRequestUserMessage::from(EMPTY).into());
            }
            if let Some(limit) = self.context.limit()
                && self.too_big(history, limit)
            {
                bail!(
                    "the conversation (about {} tokens) is bigger than the model's context \
                     ({limit}): load the model with more context, or start a new session",
                    self.size(history)
                );
            }
            let from = match self.reasoning_history {
                ReasoningHistory::Turn => start,
                ReasoningHistory::All => 0,
            };
            let keep = self.reasoning_from(history, from);
            let messages = std::iter::once(system.clone().into())
                .chain(history.iter().enumerate().map(|(i, m)| {
                    if i >= keep {
                        m.clone()
                    } else {
                        m.message.clone().into()
                    }
                }))
                .collect();
            let began = Instant::now();
            let sent = history.len();
            let thought = compact::reasoning(&history[keep..]);
            let reply = self
                .stream_reply(messages, sent, thought, events, cancel)
                .await?;
            took = Some(began.elapsed());
            // A server loading the model on demand has it loaded now, so it
            // can say its size. Not after a timeout: that server may hang again.
            if !asked
                && !reply.cancelled
                && reply.timed_out.is_none()
                && self.context.limit().is_none()
            {
                asked = true;
                let found = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    found = self.context.ask() => found,
                };
                if let Some(tokens) = found {
                    let tokens = Some(tokens);
                    events.send(Event::ContextLimit { tokens }).await?;
                }
            }
            if reply.cancelled || reply.truncated || reply.timed_out.is_some() {
                // Even when empty, so the next prompt doesn't follow a user message.
                // Thinking cut off at the token limit is unfinished: it isn't sent
                // back (its deltas stay in the session file).
                let reasoning = if reply.truncated {
                    String::new()
                } else {
                    reply.reasoning
                };
                history.push(assistant_message(reply.text, &[], reasoning)?);
                // Cut off at the token limit, then timed out waiting for the
                // stream's end: it's the token limit that stopped it.
                let stop = if reply.cancelled {
                    StopReason::Cancelled
                } else if reply.truncated {
                    StopReason::MaxTokens
                } else if let Some(limit) = reply.timed_out {
                    let message = format!(
                        "stopped: the model's reply took over {} s (AXON_REQUEST_TIMEOUT_SECS)",
                        limit.as_secs()
                    );
                    events.send(Event::Error { message }).await?;
                    StopReason::EndTurn
                } else {
                    unreachable!("one of the three ended the reply")
                };
                return Ok(stop);
            }
            // Reasoning alone isn't an answer: often a tool call the server
            // left in it.
            let empty = reply.calls.is_empty() && reply.text.trim().is_empty();
            history.push(assistant_message(
                reply.text,
                &reply.calls,
                reply.reasoning,
            )?);
            if empty && !nudge {
                nudge = true;
                continue;
            }
            nudge = false;
            if reply.calls.is_empty() {
                return Ok(StopReason::EndTurn);
            }
            // A rejection without a reason ends the turn, so the user can say
            // what they want instead; one with a reason goes on, the model
            // being told why. A background subagent goes on after either, until
            // `max_rejections`. In every case the rest of the calls are skipped.
            let mut rejected = false;
            let mut go_on = false;
            for call in reply.calls {
                let output = if cancel.is_cancelled() {
                    CANCELLED.to_string()
                } else if rejected {
                    SKIPPED.to_string()
                } else {
                    let asking = Asking {
                        id: self.calls.fetch_add(1, Ordering::Relaxed) + 1,
                        answers: &mut *answers,
                        cancel,
                        rejections: &mut rejections,
                    };
                    let mut outcome = self.run_tool(&call, events, asking).await?;
                    if outcome.result == ToolResult::Rejected {
                        rejected = true;
                        if outcome.reason.is_some() {
                            rejections = 0;
                            go_on = true;
                        } else {
                            rejections += 1;
                            go_on = rejections < self.max_rejections;
                            if go_on {
                                outcome.for_model = REJECTED_GO_ON.into();
                            }
                        }
                    }
                    outcome.for_model
                };
                history.push(
                    ChatCompletionRequestToolMessageArgs::default()
                        .content(output)
                        .tool_call_id(call.id)
                        .build()?
                        .into(),
                );
            }
            if cancel.is_cancelled() {
                return Ok(StopReason::Cancelled);
            }
            if rejected && !go_on {
                return Ok(StopReason::EndTurn);
            }
        }
        Ok(StopReason::MaxTurnRequests)
    }

    /// Where in `history` the reasoning sent back starts: at `from`, or
    /// later if all of it wouldn't fit in the context, dropping the oldest
    /// first. A history too big without any is refused before this.
    fn reasoning_from(&self, history: &[Message], from: usize) -> usize {
        let from = from.min(history.len());
        let Some(limit) = self.context.limit() else {
            return from;
        };
        let room = limit.saturating_sub(self.size(history));
        let mut thought = compact::reasoning(&history[from..]);
        let mut cut = from;
        while thought > room && cut < history.len() {
            thought -= compact::reasoning(&history[cut..=cut]);
            cut += 1;
        }
        cut
    }

    fn saw(&self, seen: Seen) {
        let mut files = self.seen.lock().expect("seen lock");
        files.insert(seen.target, seen.hash);
    }

    /// Wait `pause`, saying so; false if cancelled meanwhile.
    async fn pause(
        &self,
        pause: Duration,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if pause.is_zero() {
            return Ok(true);
        }
        // Rounded up, so the wait is never shown as over before it is.
        let secs = pause.as_secs_f64().ceil() as u64;
        events.send(Event::Paused { secs }).await?;
        Ok(tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            _ = tokio::time::sleep(pause) => true,
        })
    }

    /// Stream one model reply, forwarding its text. On cancel, the request is
    /// dropped (which closes the connection) and the text so far is returned.
    async fn stream_reply(
        &self,
        messages: Vec<Message>,
        sent: usize,
        thought: u64,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<Reply> {
        let mut reply = Reply::default();
        let mut waits = self.retry_waits.iter();
        let stream = loop {
            let sent = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // The request may have gone, so it's counted, its counts
                    // unknown.
                    events.send(Event::Usage(Usage::default())).await?;
                    reply.cancelled = true;
                    return Ok(reply);
                }
                sent = self.client.stream_chat(messages.clone(), self.tools.clone()) => sent,
            };
            let passing = sent
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<ServerError>())
                .is_some_and(|e| e.passing);
            if !passing {
                break sent?;
            }
            let Some(&wait) = waits.next() else {
                let tries = self.retry_waits.len() + 1;
                return Err(sent
                    .err()
                    .expect("refused")
                    .context(format!("refused {tries} times")));
            };
            if !self.pause(wait, events, cancel).await? {
                reply.cancelled = true;
                return Ok(reply);
            }
        };
        let mut stream = pin!(stream);
        let mut calls = ToolCalls::default();
        // Sent after every reply, even with nothing reported, so each
        // request is counted.
        let mut usage = Usage::default();
        loop {
            let delta = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // The request went, so it's counted; its counts come
                    // last, and so are unknown.
                    events.send(Event::Usage(usage)).await?;
                    reply.cancelled = true;
                    return Ok(reply);
                }
                delta = stream.next() => match delta {
                    Some(delta) => delta?,
                    None => break,
                },
            };
            match delta {
                Delta::Text(delta) => {
                    reply.text.push_str(&delta);
                    events.send(Event::TextDelta { text: delta }).await?;
                }
                Delta::Reasoning(text) => {
                    reply.reasoning.push_str(&text);
                    events.send(Event::ReasoningDelta { text }).await?;
                }
                Delta::ToolCall(chunk) => {
                    if let Some((name, bytes)) = calls.push(chunk) {
                        let name = name.to_string();
                        events
                            .send(Event::ToolCallStreaming { name, bytes })
                            .await?;
                    }
                }
                Delta::Truncated => reply.truncated = true,
                Delta::TimedOut(limit) => reply.timed_out = Some(limit),
                Delta::Usage(counts) => {
                    usage = counts;
                    let tokens =
                        counts.prompt_tokens.unwrap_or(0) + counts.completion_tokens.unwrap_or(0);
                    // What this request filled, as the server counted it, the
                    // reasoning sent back included; a failed request tells nothing.
                    if counts.prompt_tokens.is_some() {
                        events.send(Event::ContextUsed { tokens }).await?;
                    }
                    // The reasoning sent, and the reply's, estimated on the
                    // low side (4 bytes a token), so the size left reads high.
                    let reasoning = thought + reply.reasoning.len() as u64 / 4;
                    let used = Used {
                        tokens: tokens.saturating_sub(reasoning),
                        messages: sent + 1,
                    };
                    *self.used.lock().expect("used lock") = Some(used);
                }
            }
        }
        events.send(Event::Usage(usage)).await?;
        reply.calls = calls.finish();
        Ok(reply)
    }

    /// Whether the model was offered the tool `name`.
    fn offers(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tools::name(tool) == name)
    }

    /// Run tool call `id`, reporting it to the frontend and asking before
    /// any file change or command; returns how it ended for the model.
    async fn run_tool(
        &self,
        call: &ToolCall,
        events: &mpsc::Sender<Event>,
        mut asking: Asking<'_>,
    ) -> Result<Outcome> {
        let id = asking.id;
        events
            .send(Event::ToolCallStarted {
                id,
                name: call.name.clone(),
                args: call.args.clone(),
            })
            .await?;
        let outcome = if self.mcp.runs(&call.name) {
            self.run_mcp(call, events, &mut asking).await?
        } else {
            let action = if self.offers(&call.name) {
                let (cwd, name, args) = (self.cwd.clone(), call.name.clone(), call.args.clone());
                tokio::task::spawn_blocking(move || tools::run(&cwd, &name, &args)).await?
            } else {
                Err(format!("unknown tool: {}", call.name))
            };
            match action {
                Ok(Action::Output(output)) => Outcome::output(output),
                Ok(Action::Read { output, seen }) => {
                    self.saw(seen);
                    Outcome::output(output)
                }
                Ok(Action::Write(write)) => {
                    let checked = write.check(&self.seen.lock().expect("seen lock"));
                    match checked {
                        Err(error) => Outcome::failed(error),
                        Ok(()) => match self
                            .permit(&call.name, write.change(), &mut asking, events)
                            .await?
                        {
                            Ok(()) => {
                                let seen = write.seen_after();
                                match tokio::task::spawn_blocking(move || write.apply()).await? {
                                    Ok(output) => {
                                        self.saw(seen);
                                        Outcome::output(output)
                                    }
                                    Err(error) => Outcome::failed(error),
                                }
                            }
                            Err(outcome) => outcome,
                        },
                    }
                }
                Ok(Action::Run(run)) if run.background() && !self.offers("command_output") => {
                    Outcome::failed(
                        "background commands can't be started here; run it without background"
                            .into(),
                    )
                }
                Ok(Action::Run(run)) if run.background() => {
                    match self
                        .permit(&call.name, run.change(), &mut asking, events)
                        .await?
                    {
                        Ok(()) => match self.background.start(&run, &self.cwd, id) {
                            Ok(number) => {
                                let started = Event::CommandStarted {
                                    id: number,
                                    call: id,
                                    command: run.command().to_string(),
                                };
                                events.send(started).await?;
                                Outcome::output(format!(
                                    "Started in the background as command {number}. See its \
                                     output with command_output; you'll be told when it ends, \
                                     unless you stop it with stop_command."
                                ))
                            }
                            Err(error) => Outcome::failed(error),
                        },
                        Err(outcome) => outcome,
                    }
                }
                Ok(Action::Run(run)) => {
                    match self
                        .permit(&call.name, run.change(), &mut asking, events)
                        .await?
                    {
                        Ok(()) => match run.execute(&self.cwd, asking.cancel).await {
                            Ok((printed, exit)) => Outcome::command(printed, exit),
                            Err(error) => Outcome::failed(error),
                        },
                        Err(outcome) => outcome,
                    }
                }
                Ok(Action::CommandOutput { id, from }) => match self.background.output(id, from) {
                    Ok(output) => Outcome::output(output),
                    Err(error) => Outcome::failed(error),
                },
                // On cancel the command still dies: its stop token is cancelled.
                Ok(Action::StopCommand { id }) => tokio::select! {
                    stopped = self.background.stop(id) => match stopped {
                        Ok(output) => Outcome::output(output),
                        Err(error) => Outcome::failed(error),
                    },
                    _ = asking.cancel.cancelled() => Outcome::cancelled(),
                },
                Ok(Action::Plan(steps)) => {
                    *self.plan.lock().expect("plan lock") = steps.clone();
                    events.send(Event::Plan { steps }).await?;
                    Outcome::output("Plan updated.".into())
                }
                Ok(Action::Subagent {
                    task,
                    background,
                    agent: name,
                    worktree,
                }) => {
                    let background = background
                        || name
                            .as_ref()
                            .is_some_and(|name| self.agents.background(name));
                    let agent = match &name {
                        None if worktree.is_some() => {
                            Err("worktree goes with agent; leave it out or name one".into())
                        }
                        None => Ok(self.for_subagent()),
                        Some(name) => self.agents.start(name, worktree, self).await,
                    };
                    match agent {
                        Err(error) => Outcome::failed(error),
                        Ok(agent) if background => {
                            let worktree = agent.worktree.clone();
                            let number = self.subagents.start(agent, task.clone(), id);
                            let started = Event::SubagentStarted {
                                id: number,
                                call: id,
                                task,
                                agent: name,
                                worktree: worktree.as_ref().map(|tree| tree.name.clone()),
                            };
                            events.send(started).await?;
                            let place = worktree.map(|tree| tree.place()).unwrap_or_default();
                            Outcome::output(format!(
                                "Started background subagent {number}{place}. You'll be told its \
                                 report before the user's next message after it ends."
                            ))
                        }
                        Ok(agent) => {
                            let shown = Shown::Turn { call: id, events };
                            let (cancel, answers) = (asking.cancel, &mut *asking.answers);
                            let ended = subagents::run(&agent, &task, cancel, answers, shown).await;
                            let work = match subagents::work(&agent).await {
                                Some(work) => format!("\n\n{work}"),
                                None => String::new(),
                            };
                            match ended {
                                _ if cancel.is_cancelled() => Outcome::cancelled(),
                                Ended::Report(report) => Outcome::output(report + &work),
                                Ended::Failed(error) => {
                                    Outcome::failed(format!("the subagent {error}{work}"))
                                }
                                Ended::Rejected => Outcome::rejected(),
                            }
                        }
                    }
                }
                Ok(Action::SubagentStatus { id }) => match self.subagents.status(id) {
                    Ok(status) => Outcome::output(status),
                    Err(error) => Outcome::failed(error),
                },
                // On cancel the subagent still stops: its stop token is cancelled.
                Ok(Action::StopSubagent { id }) => tokio::select! {
                    stopped = self.subagents.stop(id) => match stopped {
                        Ok(output) => Outcome::output(output),
                        Err(error) => Outcome::failed(error),
                    },
                    _ = asking.cancel.cancelled() => Outcome::cancelled(),
                },
                Ok(Action::Ask { question }) => match asking.question(question, events).await? {
                    Some(Some(answer)) => Outcome::output(answer),
                    Some(None) => Outcome::output(NO_ANSWER.into()),
                    None => Outcome::not_approved(None),
                },
                Err(error) => Outcome::failed(error),
            }
        };
        events
            .send(Event::ToolCallFinished {
                id,
                result: outcome.result.clone(),
            })
            .await?;
        Ok(outcome)
    }

    /// An agent for a subagent: the same model, folder, MCP servers,
    /// rules and mode, with the subagent line added to the system prompt and
    /// its own tools (`tools::for_subagent`), files seen, plan and size.
    pub(crate) fn for_subagent(&self) -> Agent {
        Agent {
            name: None,
            worktree: None,
            agents: Arc::default(),
            client: self.client.clone(),
            cwd: self.cwd.clone(),
            system: format!("{}\n\n{SUBAGENT_PROMPT}", self.system),
            tools: tools::for_subagent(&self.tools),
            mcp: Arc::clone(&self.mcp),
            permissions: self.permissions.clone(),
            mode: Arc::clone(&self.mode),
            added: Arc::clone(&self.added),
            max_requests: self.max_requests,
            request_pause: self.request_pause,
            retry_waits: self.retry_waits,
            max_rejections: 1,
            seen: Mutex::default(),
            background: Background::default(),
            used: Mutex::default(),
            keep_exchanges: self.keep_exchanges,
            reasoning_history: self.reasoning_history,
            context: Arc::clone(&self.context),
            plan: Mutex::default(),
            subagents: Subagents::default(),
            calls: Arc::clone(&self.calls),
        }
    }

    /// Switch to `mode` for the calls decided from now on; the event that
    /// tells the frontend.
    pub(crate) fn set_mode(&self, mode: PermissionMode) -> Event {
        *self.mode.lock().expect("mode lock") = mode;
        Event::ModeChanged { mode }
    }

    /// Whether the call to `tool` making `change` may run: the deny rules
    /// refuse it, the allow rules (and an MCP server's `allow`) let it run,
    /// and otherwise the session's mode runs it or asks the user, as it is
    /// when the call comes up. Not running, how it ended.
    async fn permit(
        &self,
        tool: &str,
        change: Change,
        asking: &mut Asking<'_>,
        events: &mpsc::Sender<Event>,
    ) -> Result<Result<(), Outcome>> {
        let mode = *self.mode.lock().expect("mode lock");
        let (decision, offered) = {
            let added = self.added.lock().expect("added lock");
            let decision = self.permissions.decide(tool, &change, &added);
            let offered = match decision {
                Decision::Ask => always(&self.permissions, tool, &change, &added),
                _ => Vec::new(),
            };
            (decision, offered)
        };
        Ok(match decision {
            Decision::Deny(rule) => Err(Outcome::denied(&rule)),
            Decision::Allow => Ok(()),
            Decision::Ask if self.mcp.allows(tool) || runs_unasked(mode, &change) => Ok(()),
            Decision::Ask => {
                let texts = offered.iter().map(Rule::to_string).collect();
                match asking.ask(change, texts, events).await? {
                    Some(UserReply::Approve { always }) => {
                        *asking.rejections = 0;
                        if always {
                            self.add_rules(offered, events).await?;
                        }
                        Ok(())
                    }
                    answer => Err(Outcome::not_approved(answer)),
                }
            }
        })
    }

    /// Let the calls `rules` allow run without asking, for the rest of the
    /// session.
    async fn add_rules(&self, rules: Vec<Rule>, events: &mpsc::Sender<Event>) -> Result<()> {
        for rule in rules {
            let text = rule.to_string();
            self.added.lock().expect("added lock").push(rule);
            let agent = self.name.clone();
            events.send(Event::RuleAdded { rule: text, agent }).await?;
        }
        Ok(())
    }

    /// Run a call to an MCP tool, once `permit` lets it.
    async fn run_mcp(
        &self,
        call: &ToolCall,
        events: &mpsc::Sender<Event>,
        asking: &mut Asking<'_>,
    ) -> Result<Outcome> {
        let change = Change::CallTool {
            tool: call.name.clone(),
            args: call.args.clone(),
        };
        if let Err(outcome) = self.permit(&call.name, change, asking, events).await? {
            return Ok(outcome);
        }
        Ok(tokio::select! {
            biased;
            _ = asking.cancel.cancelled() => Outcome::cancelled(),
            result = self.mcp.call(&call.name, &call.args) => match result {
                Ok(output) => Outcome::output(output),
                Err(error) => Outcome::failed(error),
            },
        })
    }
}

/// How a tool call ended: for the frontend, and for the model.
struct Outcome {
    result: ToolResult,
    for_model: String,
    /// Why the user rejected the call, when they gave a reason and the turn
    /// goes on for it; `None` otherwise.
    reason: Option<String>,
}

impl Outcome {
    fn output(output: String) -> Self {
        Self {
            for_model: output.clone(),
            result: ToolResult::Output(output),
            reason: None,
        }
    }

    fn failed(error: String) -> Self {
        Self {
            for_model: format!("error: {error}"),
            result: ToolResult::Failed(error),
            reason: None,
        }
    }

    /// A deny rule refused the call: it didn't run, and the model hears which
    /// rule.
    fn denied(rule: &Rule) -> Self {
        Self {
            for_model: format!(
                "error: denied by the rule {rule}; it won't run, so do it another way or ask the user"
            ),
            result: ToolResult::Denied(rule.to_string()),
            reason: None,
        }
    }

    /// The turn was cancelled while the tool ran.
    fn cancelled() -> Self {
        Self {
            result: ToolResult::Failed(CANCELLED.into()),
            for_model: CANCELLED.into(),
            reason: None,
        }
    }

    /// The user said no without a reason, or the turn was cancelled while
    /// asked: the turn ends for it.
    fn not_approved(reply: Option<UserReply>) -> Self {
        match reply {
            None => Self {
                result: ToolResult::Rejected,
                for_model: CANCELLED.into(),
                reason: None,
            },
            Some(UserReply::Reject(None)) => Self::rejected(),
            Some(UserReply::Reject(Some(reason))) => Self::rejected_with(&reason),
            // Approved, or answered some other way: the change didn't run.
            Some(_) => Self::rejected(),
        }
    }

    /// The user said no without a reason: the turn ends for it.
    fn rejected() -> Self {
        Self {
            result: ToolResult::Rejected,
            for_model: REJECTED.into(),
            reason: None,
        }
    }

    /// The user said no, telling why: the tool didn't run, and the model hears
    /// the reason so it can put it right in the turn that goes on.
    fn rejected_with(reason: &str) -> Self {
        Self {
            result: ToolResult::Rejected,
            for_model: format!("{REJECTED}: {reason}"),
            reason: Some(reason.to_string()),
        }
    }

    fn command(Printed { head, cut, tail }: Printed, exit: Exit) -> Self {
        let ending = match exit {
            Exit::Code(code) => format!("exit code {code}"),
            Exit::Killed => "killed by a signal".into(),
            Exit::TimedOut { secs } => format!("timed out after {secs} s and was killed"),
            Exit::Cancelled => CANCELLED.into(),
        };
        let printed = match cut {
            0 => head.clone(),
            cut => format!("{head}\n[… {cut} bytes cut …]\n{tail}"),
        };
        let printed = match printed.trim_end_matches('\n') {
            "" => "(no output)",
            printed => printed,
        };
        Self {
            for_model: format!("{printed}\n[{ending}]"),
            result: ToolResult::Command {
                head,
                cut,
                tail,
                exit,
            },
            reason: None,
        }
    }
}

/// One tool call that may ask the user: its id and where answers come from.
struct Asking<'a> {
    id: u64,
    answers: &'a mut mpsc::UnboundedReceiver<Answer>,
    cancel: &'a CancellationToken,
    /// The turn's rejections in a row, for an approval to start over.
    rejections: &'a mut usize,
}

impl Asking<'_> {
    /// Show `change`, with the rules `always` would add, and wait for the
    /// user: their answer, or `None` if the turn is cancelled first. Answers to other calls are ignored.
    async fn ask(
        &mut self,
        change: Change,
        always: Vec<String>,
        events: &mpsc::Sender<Event>,
    ) -> Result<Option<UserReply>> {
        let event = Event::ApprovalRequested {
            id: self.id,
            change,
            always,
            subagent: None,
        };
        self.wait(event, events).await
    }

    /// Ask the user `question` and wait: their answer (`None` inside when
    /// they gave none), or `None` if the turn is cancelled first.
    async fn question(
        &mut self,
        question: String,
        events: &mpsc::Sender<Event>,
    ) -> Result<Option<Option<String>>> {
        let event = Event::QuestionAsked {
            id: self.id,
            question,
            subagent: None,
        };
        Ok(self.wait(event, events).await?.map(|reply| match reply {
            UserReply::Text(text) => text.filter(|text| !text.trim().is_empty()),
            UserReply::Approve { .. } | UserReply::Reject(_) => None,
        }))
    }

    /// Send `event` and wait for the reply to this call, or `None` if the
    /// turn is cancelled first. Replies to other calls are ignored.
    async fn wait(
        &mut self,
        event: Event,
        events: &mpsc::Sender<Event>,
    ) -> Result<Option<UserReply>> {
        events.send(event).await?;
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Ok(None),
                answer = self.answers.recv() => match answer {
                    Some(answer) if answer.id == self.id => return Ok(Some(answer.reply)),
                    Some(_) => {}
                    None => return Ok(None),
                },
            }
        }
    }
}

#[derive(Default)]
struct Reply {
    text: String,
    /// What the model thought before replying.
    reasoning: String,
    calls: Vec<ToolCall>,
    cancelled: bool,
    /// Cut off at the token limit; its tool calls are incomplete.
    truncated: bool,
    /// Dropped at the time limit, given; its tool calls are incomplete.
    timed_out: Option<Duration>,
}

fn assistant_message(text: String, calls: &[ToolCall], reasoning: String) -> Result<Message> {
    let mut message = ChatCompletionRequestAssistantMessageArgs::default();
    if !text.is_empty() || calls.is_empty() {
        message.content(text);
    }
    if !calls.is_empty() {
        message.tool_calls(
            calls
                .iter()
                .map(|call| {
                    ChatCompletionMessageToolCalls::Function(ChatCompletionMessageToolCall {
                        id: call.id.clone(),
                        function: FunctionCall {
                            name: call.name.clone(),
                            arguments: call.args.clone(),
                        },
                    })
                })
                .collect::<Vec<_>>(),
        );
    }
    Ok(Message {
        message: message.build()?.into(),
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        agent, chunk, client_error, delta, end, prompt, prompt_answering, prompt_replying, reply,
        reply_using, respond, sent_messages, spawn_limited, spawn_started, sse, tool_calls,
    };
    use axon_protocol::SessionHandle;
    use axon_protocol::{Change, Command};
    use serde_json::json;
    use std::fs;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use wiremock::{MockServer, ResponseTemplate};

    /// A reply that thinks `reasoning`, then lists `.` if `list`, or else
    /// says "ok"; with `tokens`, the server measures the request at that.
    fn thinking(reasoning: &str, list: bool, tokens: Option<u64>) -> wiremock::ResponseTemplate {
        let mut chunks = vec![chunk(json!({"reasoning_content": reasoning}), None)];
        if list {
            chunks.push(chunk(
                json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                    "function": {"name": "list_dir", "arguments": r#"{"path":"."}"#}}]}),
                Some("tool_calls"),
            ));
        } else {
            chunks.push(chunk(json!({"content": "ok"}), Some("stop")));
        }
        if let Some(tokens) = tokens {
            let usage = json!({
                "id": "chatcmpl-test", "object": "chat.completion.chunk", "created": 0,
                "model": "test-model", "choices": [],
                "usage": {"prompt_tokens": tokens - 1, "completion_tokens": 1, "total_tokens": tokens}
            });
            chunks.push(usage.to_string());
        }
        sse(&chunks)
    }

    /// The reasoning each request sent with the assistant messages, as
    /// `reasoning_content`, checking `reasoning` carries the same.
    async fn sent_reasoning(server: &MockServer) -> Vec<Vec<Option<String>>> {
        sent_messages(server)
            .await
            .iter()
            .map(|messages| {
                messages
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["role"] == "assistant")
                    .map(|m| {
                        assert_eq!(m["reasoning"], m["reasoning_content"], "{m}");
                        m["reasoning_content"].as_str().map(String::from)
                    })
                    .collect()
            })
            .collect()
    }

    /// Two turns: the first thinks before listing `.` and before its
    /// answer, the second answers.
    async fn two_turns(reasoning_history: ReasoningHistory) -> Vec<Vec<Option<String>>> {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(Agent {
            reasoning_history,
            ..agent(&server, dir.path())
        })
        .await;
        respond(&server, thinking("Plan A", true, None)).await;
        respond(&server, thinking("Done", false, None)).await;
        respond(&server, reply(&["fine"])).await;

        prompt(&mut handle, "go").await;
        prompt(&mut handle, "again").await;

        sent_reasoning(&server).await
    }

    #[tokio::test]
    async fn the_turns_reasoning_goes_back_and_an_earlier_turns_does_not() {
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            two_turns(ReasoningHistory::Turn).await,
            [vec![], vec![some("Plan A")], vec![None, None]]
        );
    }

    #[tokio::test]
    async fn with_all_every_turns_reasoning_goes_back() {
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            two_turns(ReasoningHistory::All).await,
            [
                vec![],
                vec![some("Plan A")],
                vec![some("Plan A"), some("Done")]
            ]
        );
    }

    #[tokio::test]
    async fn the_reasoning_of_a_reply_cut_off_at_the_limit_is_not_sent_back() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(Agent {
            reasoning_history: ReasoningHistory::All,
            ..agent(&server, dir.path())
        })
        .await;
        respond(&server, thinking("Plan A", false, None)).await;
        let cut = [chunk(
            json!({"reasoning_content": "Hmm, but"}),
            Some("length"),
        )];
        respond(&server, sse(&cut)).await;
        respond(&server, reply(&["fine"])).await;

        prompt(&mut handle, "go").await;
        assert_eq!(
            prompt(&mut handle, "again").await.last(),
            Some(&end(StopReason::MaxTokens))
        );
        prompt(&mut handle, "once more").await;

        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            sent_reasoning(&server).await,
            [vec![], vec![some("Plan A")], vec![some("Plan A"), None]]
        );
    }

    #[tokio::test]
    async fn reasoning_that_would_not_fit_goes_oldest_first() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let sessions = TempDir::new().unwrap();
        let store = crate::store::Store::new(sessions.path(), dir.path(), "test-model");
        // About 1000 tokens of reasoning each: one fits in what's left of
        // 1500, two don't. The sizes measured count the reasoning sent and
        // thought, which the room left mustn't count twice.
        let (first, second) = ("a".repeat(3000), "b".repeat(3000));
        let mut handle = spawn_limited(agent(&server, dir.path()), 1500, store, sessions).await;
        respond(&server, thinking(&first, true, Some(1100))).await;
        respond(&server, thinking(&second, true, Some(2200))).await;
        respond(&server, reply(&["done"])).await;

        let events = prompt(&mut handle, "go").await;

        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)), "{events:?}");
        assert_eq!(
            sent_reasoning(&server).await,
            [vec![], vec![Some(first)], vec![None, Some(second)]]
        );
    }

    /// A session in a directory holding notes.txt, which the model has read.
    async fn session_with_notes(max_requests: usize) -> (MockServer, TempDir, SessionHandle) {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("notes.txt"), "remember the milk\n").unwrap();
        let agent = Agent {
            max_requests: Some(max_requests),
            ..agent(&server, dir.path())
        };
        has_read(&agent, "notes.txt");
        let handle = spawn_started(agent).await;
        (server, dir, handle)
    }

    fn has_read(agent: &Agent, path: &str) {
        let args = json!({ "path": path }).to_string();
        let Ok(Action::Read { seen, .. }) = tools::run(&agent.cwd, "read_file", &args) else {
            panic!("couldn't read {path}");
        };
        agent.saw(seen);
    }

    #[tokio::test]
    async fn changing_a_file_the_model_has_not_read_fails_without_asking() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("notes.txt"), "remember the milk\n").unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        let args = r#"{"path":"notes.txt","content":"tea\n"}"#;
        respond(&server, tool_calls(&[("c1", "write_file", args)])).await;
        respond(&server, reply(&["Ok."])).await;

        let events = prompt(&mut handle, "write").await;

        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::ApprovalRequested { .. })),
            "{events:?}"
        );
        assert_eq!(
            sent_messages(&server).await[1][2]["content"],
            "error: notes.txt: read it before changing it"
        );
    }

    #[tokio::test]
    async fn changing_a_file_that_changed_since_it_was_read_fails_without_asking() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        fs::write(dir.path().join("notes.txt"), "remember the bread\n").unwrap();
        let args = r#"{"path":"notes.txt","old_string":"bread","new_string":"eggs"}"#;
        respond(&server, tool_calls(&[("c1", "edit_file", args)])).await;
        respond(&server, reply(&["Ok."])).await;

        let events = prompt(&mut handle, "edit").await;

        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::ApprovalRequested { .. })),
            "{events:?}"
        );
        assert_eq!(
            sent_messages(&server).await[1][2]["content"],
            "error: notes.txt: changed since you last read it; read it again before changing it"
        );
    }

    #[tokio::test]
    async fn a_file_the_model_wrote_can_be_changed_again() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        let first = r#"{"path":"notes.txt","old_string":"milk","new_string":"eggs"}"#;
        let second = r#"{"path":"notes.txt","old_string":"eggs","new_string":"tea"}"#;
        respond(
            &server,
            tool_calls(&[("c1", "edit_file", first), ("c2", "edit_file", second)]),
        )
        .await;
        respond(&server, reply(&["Done."])).await;

        prompt_answering(&mut handle, "edit twice", Some(true)).await;

        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "remember the tea\n"
        );
    }

    #[tokio::test]
    async fn tool_result_goes_back_to_the_model_which_then_answers() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"path":"notes.txt"}"#;
        respond(&server, tool_calls(&[("call_1", "read_file", args)])).await;
        respond(&server, reply(&["Milk."])).await;

        assert_eq!(
            prompt(&mut handle, "what's in my notes?").await,
            [
                Event::ToolCallStarted {
                    id: 1,
                    name: "read_file".into(),
                    args: args.into()
                },
                finished(1, ToolResult::Output("remember the milk\n".into())),
                delta("Milk."),
                end(StopReason::EndTurn),
            ]
        );
        assert_eq!(
            sent_messages(&server).await[1],
            json!([
                {"role": "user", "content": "what's in my notes?"},
                {"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function",
                    "function": {"name": "read_file", "arguments": args}}]},
                {"role": "tool", "content": "remember the milk\n", "tool_call_id": "call_1"}
            ])
        );
    }

    #[tokio::test]
    async fn every_request_starts_with_a_system_prompt_naming_the_cwd() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        respond(&server, reply(&["Hi"])).await;

        prompt(&mut handle, "hi").await;

        let request = &server.received_requests().await.unwrap()[0];
        let body: serde_json::Value = request.body_json().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(cwd.to_str().unwrap())
        );
        assert_eq!(
            body["tools"].as_array().unwrap().len(),
            tools::schemas().len()
        );
    }

    #[tokio::test]
    async fn failing_tool_reports_the_error_to_frontend_and_model() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        respond(&server, tool_calls(&[("c1", "read_file", "{not json}")])).await;
        respond(&server, reply(&["Sorry."])).await;

        let events = prompt(&mut handle, "read").await;

        let Event::ToolCallFinished {
            result: ToolResult::Failed(output),
            ..
        } = &events[1]
        else {
            panic!("{events:?}");
        };
        assert!(
            output.starts_with("arguments were not valid JSON"),
            "{output}"
        );
        assert_eq!(
            sent_messages(&server).await[1][2]["content"],
            format!("error: {output}")
        );
    }

    #[tokio::test]
    async fn a_tool_the_model_was_not_offered_is_refused_without_asking() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(Agent {
            tools: tools::enabled(Some(&["grep".into()])),
            ..agent(&server, dir.path())
        })
        .await;
        let args = r#"{"command":"touch ran"}"#;
        respond(&server, tool_calls(&[("c1", "run_command", args)])).await;
        respond(&server, reply(&["Sorry."])).await;

        let events = prompt_answering(&mut handle, "run", Some(true)).await;

        assert_eq!(
            events[1],
            Event::ToolCallFinished {
                id: 1,
                result: ToolResult::Failed("unknown tool: run_command".into()),
            }
        );
        assert!(!dir.path().join("ran").exists());
        assert_eq!(
            sent_messages(&server).await[1][2]["content"],
            "error: unknown tool: run_command"
        );
    }

    #[tokio::test]
    async fn turn_stops_at_the_request_limit() {
        let (server, _dir, mut handle) = session_with_notes(2).await;
        for _ in 0..3 {
            respond(&server, tool_calls(&[("c", "list_dir", "{}")])).await;
        }

        let events = prompt(&mut handle, "loop").await;

        assert_eq!(events.last(), Some(&end(StopReason::MaxTurnRequests)));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn with_no_request_limit_the_turn_runs_until_the_model_is_done() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = Agent {
            max_requests: None,
            ..agent(&server, dir.path())
        };
        let mut handle = spawn_started(agent).await;
        for _ in 0..60 {
            respond(&server, tool_calls(&[("c", "list_dir", "{}")])).await;
        }
        respond(&server, reply(&["Done."])).await;

        let events = prompt(&mut handle, "loop").await;

        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert_eq!(server.received_requests().await.unwrap().len(), 61);
    }

    #[tokio::test]
    async fn a_ratio_pause_lasts_in_proportion_to_the_request_before() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(Agent {
            request_pause: RequestPause::Ratio {
                ratio: 2.0,
                max: None,
            },
            ..agent(&server, dir.path())
        })
        .await;
        let slow = tool_calls(&[("c", "list_dir", "{}")]).set_delay(Duration::from_millis(600));
        respond(&server, slow).await;
        respond(&server, reply(&["done"])).await;

        let events = prompt(&mut handle, "list").await;

        assert!(events.contains(&Event::Paused { secs: 2 }), "{events:?}");
    }

    #[tokio::test]
    async fn requests_after_the_first_wait_for_the_pause() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(Agent {
            request_pause: RequestPause::Fixed(Duration::from_millis(300)),
            ..agent(&server, dir.path())
        })
        .await;
        respond(&server, tool_calls(&[("c", "list_dir", "{}")])).await;
        respond(&server, reply(&["done"])).await;

        let started = std::time::Instant::now();
        let events = prompt(&mut handle, "list").await;

        assert!(started.elapsed() >= Duration::from_millis(300));
        let pauses = events.iter().filter(|e| matches!(e, Event::Paused { .. }));
        assert_eq!(pauses.collect::<Vec<_>>(), [&Event::Paused { secs: 1 }]);
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
    }

    #[tokio::test]
    async fn a_reply_cut_at_the_token_limit_ends_the_turn_without_its_tool_calls() {
        let server = MockServer::start().await;
        let chunks = [
            chunk(json!({"content": "Let me look."}), None),
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "c", "type": "function", "function": {"name": "list_dir", "arguments": "{\"pa"}}]}),
                Some("length"),
            ),
        ];
        respond(&server, sse(&chunks)).await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;

        assert_eq!(
            prompt(&mut handle, "hi").await,
            [delta("Let me look."), end(StopReason::MaxTokens)]
        );
    }

    #[tokio::test]
    async fn a_reply_past_the_time_limit_ends_the_turn_and_keeps_its_tool_calls() {
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c", "list_dir", "{}")])).await;
        respond(&server, reply(&["late"]).set_delay(Duration::from_secs(10))).await;
        respond(&server, reply(&["ok"])).await;
        let dir = TempDir::new().unwrap();
        let limit = Duration::from_secs(1);
        let mut handle =
            spawn_started(crate::test_support::agent_timed(&server, dir.path(), limit)).await;

        let started = std::time::Instant::now();
        let events = prompt(&mut handle, "list").await;

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let [.., Event::Error { message }, ended] = &events[..] else {
            panic!("no error at the end: {events:?}");
        };
        assert!(
            message.starts_with("stopped: the model's reply took over 1 s"),
            "{message}"
        );
        assert_eq!(ended, &end(StopReason::EndTurn));
        prompt(&mut handle, "again").await;
        let sent = server.received_requests().await.unwrap();
        let messages = sent[2].body_json::<serde_json::Value>().unwrap()["messages"].clone();
        let roles: Vec<_> = messages
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "tool", "assistant", "user"]
        );
    }

    #[tokio::test]
    async fn reasoning_and_tool_call_progress_reach_the_frontend() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        respond(
            &server,
            sse(&[
                chunk(json!({"reasoning_content": "Let me list."}), None),
                chunk(json!({"content": "Listed."}), None),
            ]),
        )
        .await;
        let sessions = TempDir::new().unwrap();
        let store = crate::store::Store::new(sessions.path(), dir.path(), "test-model");
        let mut handle = crate::session::spawn(
            agent(&server, dir.path()),
            async { Default::default() },
            store,
            Default::default(),
        );
        // ContextLimit, ContextUsed and ModeChanged.
        handle.events.recv().await;
        handle.events.recv().await;
        handle.events.recv().await;
        handle
            .commands
            .send(Command::Prompt { text: "hi".into() })
            .await
            .unwrap();
        assert_eq!(
            handle.events.recv().await,
            Some(Event::ReasoningDelta {
                text: "Let me list.".into()
            })
        );

        respond(&server, tool_calls(&[("c", "list_dir", "{}")])).await;
        handle
            .commands
            .send(Command::Prompt {
                text: "list".into(),
            })
            .await
            .unwrap();
        let mut streaming = Vec::new();
        while let Some(event) = handle.events.recv().await {
            match event {
                Event::ToolCallStreaming { name, bytes } => streaming.push((name, bytes)),
                Event::ToolCallStarted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(
            streaming,
            [("list_dir".to_string(), 1), ("list_dir".to_string(), 2)]
        );
    }

    /// The roles and contents of the messages in the `n`th request.
    async fn sent(server: &MockServer, n: usize) -> Vec<(String, String)> {
        sent_messages(server).await[n]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let content = m["content"].as_str().unwrap_or_default();
                (m["role"].as_str().unwrap().into(), content.into())
            })
            .collect()
    }

    fn msgs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(r, c)| (r.to_string(), c.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn an_empty_reply_is_answered_once_instead_of_ending_the_turn() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let thinking = [chunk(json!({"reasoning_content": "<tool_call>"}), None)];
        respond(&server, sse(&thinking)).await;
        respond(&server, reply(&["Done."])).await;
        let mut handle = spawn_started(agent(&server, dir.path())).await;

        let events = prompt(&mut handle, "go").await;

        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert_eq!(
            sent(&server, 1).await,
            msgs(&[("user", "go"), ("assistant", ""), ("user", EMPTY)])
        );
    }

    #[tokio::test]
    async fn a_second_empty_reply_in_a_row_ends_the_turn() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        respond(&server, reply(&["  "])).await;
        respond(&server, reply(&[])).await;
        respond(&server, reply(&["ok"])).await;
        let mut handle = spawn_started(agent(&server, dir.path())).await;

        let events = prompt(&mut handle, "go").await;
        prompt(&mut handle, "again").await;

        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert_eq!(
            sent(&server, 2).await,
            msgs(&[
                ("user", "go"),
                ("assistant", "  "),
                ("user", EMPTY),
                ("assistant", ""),
                ("user", "again"),
            ])
        );
    }

    #[tokio::test]
    async fn a_turn_out_of_requests_after_an_empty_reply_leaves_no_answer_to_it() {
        let (server, _dir, mut handle) = session_with_notes(1).await;
        respond(&server, reply(&[])).await;
        respond(&server, reply(&["ok"])).await;

        let events = prompt(&mut handle, "go").await;
        prompt(&mut handle, "again").await;

        assert_eq!(events.last(), Some(&end(StopReason::MaxTurnRequests)));
        assert_eq!(
            sent(&server, 1).await,
            msgs(&[("user", "go"), ("assistant", ""), ("user", "again")])
        );
    }

    #[tokio::test]
    async fn a_turn_cancelled_in_the_pause_after_an_empty_reply_leaves_no_answer_to_it() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(Agent {
            request_pause: RequestPause::Fixed(Duration::from_secs(60)),
            ..agent(&server, dir.path())
        })
        .await;
        respond(&server, reply(&[])).await;
        handle
            .commands
            .send(Command::Prompt { text: "go".into() })
            .await
            .unwrap();
        while let Some(event) = handle.events.recv().await {
            if event == (Event::Paused { secs: 60 }) {
                break;
            }
        }
        handle.commands.send(Command::Cancel).await.unwrap();
        while let Some(event) = handle.events.recv().await {
            if matches!(event, Event::TurnEnded { .. }) {
                break;
            }
        }
        respond(&server, reply(&["ok"])).await;

        prompt(&mut handle, "again").await;

        assert_eq!(
            sent(&server, 1).await,
            msgs(&[("user", "go"), ("assistant", ""), ("user", "again")])
        );
    }

    #[tokio::test]
    async fn a_reply_cut_before_any_text_still_answers_the_prompt() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let chunks = [chunk(json!({"reasoning_content": "Hmm"}), Some("length"))];
        respond(&server, sse(&chunks)).await;
        respond(&server, reply(&["ok"])).await;
        let mut handle = spawn_started(agent(&server, dir.path())).await;

        prompt(&mut handle, "think hard").await;
        prompt(&mut handle, "again").await;

        let roles: Vec<_> = sent_messages(&server).await[1]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].clone())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
    }

    #[tokio::test]
    async fn cancel_cuts_a_pause_short() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(Agent {
            request_pause: RequestPause::Fixed(Duration::from_secs(60)),
            ..agent(&server, dir.path())
        })
        .await;
        respond(&server, tool_calls(&[("c", "list_dir", "{}")])).await;
        handle
            .commands
            .send(Command::Prompt {
                text: "list".into(),
            })
            .await
            .unwrap();

        while let Some(event) = handle.events.recv().await {
            if event == (Event::Paused { secs: 60 }) {
                break;
            }
        }
        handle.commands.send(Command::Cancel).await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), handle.events.recv()).await;

        assert_eq!(ended.unwrap(), Some(end(StopReason::Cancelled)));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_turn_keeps_what_it_did_but_not_a_prompt_that_got_no_reply() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        respond(&server, tool_calls(&[("c", "list_dir", "{}")])).await;
        respond(&server, client_error()).await;
        respond(&server, client_error()).await;
        respond(&server, reply(&["ok"])).await;

        let events = prompt(&mut handle, "first").await;
        assert!(matches!(events[2], Event::Error { .. }), "{events:?}");
        assert_eq!(events[3..], [end(StopReason::EndTurn)]);
        prompt(&mut handle, "second").await;
        prompt(&mut handle, "third").await;

        let sent = sent_messages(&server).await;
        let did = sent[1].as_array().unwrap();
        assert_eq!(did.len(), 3, "the prompt, the call and its result: {did:?}");
        let then = |text: &str| {
            let mut messages = did.clone();
            messages.push(json!({"role": "user", "content": text}));
            serde_json::Value::Array(messages)
        };
        assert_eq!(sent[2], then("second"));
        // "second" got no reply, so it went.
        assert_eq!(sent[3], then("third"));
    }

    const SHORT: Duration = Duration::from_millis(10);

    /// OpenRouter's refusal when the provider behind it is rate-limited:
    /// its `code` is a number, which isn't OpenAI's shape.
    fn rate_limited() -> ResponseTemplate {
        ResponseTemplate::new(429).set_body_json(json!({"error": {
            "message": "Provider returned error",
            "code": 429,
            "metadata": {"raw": "rate-limited upstream"}
        }}))
    }

    #[tokio::test]
    async fn a_request_refused_for_a_passing_reason_is_sent_again_after_a_wait() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        // async-openai retries a 5xx three times itself, quickly; then the
        // turn waits. It doesn't retry OpenRouter's 429, whose body it can't
        // read.
        for _ in 0..4 {
            respond(&server, ResponseTemplate::new(503)).await;
        }
        respond(&server, rate_limited()).await;
        respond(&server, reply(&["ok"])).await;
        let mut handle = spawn_started(Agent {
            retry_waits: &[SHORT, SHORT],
            ..agent(&server, dir.path())
        })
        .await;
        assert_eq!(
            prompt(&mut handle, "hi").await,
            [
                Event::Paused { secs: 1 },
                Event::Paused { secs: 1 },
                delta("ok"),
                end(StopReason::EndTurn)
            ]
        );
    }

    #[tokio::test]
    async fn a_lasting_refusal_ends_the_turn_saying_why_and_others_are_not_retried() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        for _ in 0..2 {
            respond(&server, rate_limited()).await;
        }
        respond(&server, client_error()).await;
        let mut handle = spawn_started(Agent {
            retry_waits: &[SHORT],
            ..agent(&server, dir.path())
        })
        .await;

        assert_eq!(
            prompt(&mut handle, "hi").await,
            [
                Event::Paused { secs: 1 },
                Event::Error {
                    message: "refused 2 times: server error: Provider returned error: \
                              rate-limited upstream"
                        .into()
                },
                end(StopReason::EndTurn)
            ]
        );
        let events = prompt(&mut handle, "again").await;
        assert!(matches!(events[..], [Event::Error { .. }, _]), "{events:?}");
    }

    /// Run a turn directly, returning the `ContextUsed` sizes it sent.
    async fn context_used_in_a_turn(agent: &Agent) -> Vec<u64> {
        let (events, mut received) = mpsc::channel(256);
        let mut history = vec![ChatCompletionRequestUserMessage::from("go").into()];
        let (_answer, mut answers) = mpsc::unbounded_channel();
        let _ = agent
            .turn(
                &mut history,
                &events,
                &mut answers,
                &CancellationToken::new(),
                &mut None,
            )
            .await;
        drop(events);
        let mut sizes = Vec::new();
        while let Some(event) = received.recv().await {
            if let Event::ContextUsed { tokens } = event {
                sizes.push(tokens);
            }
        }
        sizes
    }

    #[tokio::test]
    async fn each_reply_tells_the_context_it_filled_as_the_server_counted_it() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        respond(&server, thinking("Look first.", true, Some(1200))).await;
        respond(&server, reply_using(&["Done."], 1500)).await;

        let sizes = context_used_in_a_turn(&agent(&server, dir.path())).await;

        assert_eq!(sizes, [1200, 1500]);
    }

    #[tokio::test]
    async fn a_failed_request_or_one_without_counts_tells_no_context_size() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        respond(&server, reply(&["Hi"])).await;
        assert!(
            context_used_in_a_turn(&agent(&server, dir.path()))
                .await
                .is_empty()
        );

        let server = MockServer::start().await;
        respond(&server, client_error()).await;
        assert!(
            context_used_in_a_turn(&agent(&server, dir.path()))
                .await
                .is_empty()
        );
    }

    /// Run a turn directly with a one-slot event channel, cancelling as soon
    /// as the first event arrives. Returns the stop reason, the events and
    /// the history.
    async fn cancel_after_first_event(agent: &Agent) -> (StopReason, Vec<Event>, Vec<Message>) {
        let (events, mut received) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let mut history = vec![ChatCompletionRequestUserMessage::from("go").into()];
        let (_approve, mut approvals) = mpsc::unbounded_channel();
        let mut compacted = None;
        let mut seen = Vec::new();
        let stop = {
            let mut turn = pin!(agent.turn(
                &mut history,
                &events,
                &mut approvals,
                &cancel,
                &mut compacted,
            ));
            loop {
                tokio::select! {
                    stop = &mut turn => break stop.unwrap(),
                    Some(event) = received.recv() => {
                        if !matches!(event, Event::ToolCallStreaming { .. }) {
                            seen.push(event);
                            cancel.cancel();
                        }
                    }
                }
            }
        };
        while let Ok(event) = received.try_recv() {
            if !matches!(event, Event::ToolCallStreaming { .. }) {
                seen.push(event);
            }
        }
        (stop, seen, history)
    }

    #[tokio::test]
    async fn cancel_mid_stream_keeps_the_text_shown_so_far() {
        let server = MockServer::start().await;
        let deltas: Vec<String> = (0..10).map(|n| format!("{n} ")).collect();
        let deltas: Vec<&str> = deltas.iter().map(String::as_str).collect();
        respond(&server, reply(&deltas)).await;
        let dir = TempDir::new().unwrap();

        let (stop, seen, history) = cancel_after_first_event(&agent(&server, dir.path())).await;

        assert_eq!(stop, StopReason::Cancelled);
        // The cancelled request is still counted, with no counts.
        let (usage, seen) = seen.split_last().unwrap();
        assert_eq!(usage, &Event::Usage(Usage::default()));
        let shown: String = seen
            .iter()
            .map(|event| match event {
                Event::TextDelta { text } => text.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert!(seen.len() < deltas.len(), "{seen:?}");
        let last = serde_json::to_value(history.last().unwrap()).unwrap();
        assert_eq!(last, json!({"role": "assistant", "content": shown}));
    }

    #[tokio::test]
    async fn cancel_between_tool_calls_answers_the_rest_as_cancelled() {
        let (server, dir, _handle) = session_with_notes(25).await;
        respond(
            &server,
            tool_calls(&[
                ("c1", "read_file", r#"{"path":"notes.txt"}"#),
                ("c2", "list_dir", "{}"),
            ]),
        )
        .await;

        let (stop, _seen, history) = cancel_after_first_event(&agent(&server, dir.path())).await;

        assert_eq!(stop, StopReason::Cancelled);
        let tool_results: Vec<_> = history[2..]
            .iter()
            .map(|message| serde_json::to_value(message).unwrap())
            .map(|message| (message["tool_call_id"].clone(), message["content"].clone()))
            .collect();
        assert_eq!(
            tool_results,
            [
                (json!("c1"), json!("remember the milk\n")),
                (json!("c2"), json!("cancelled by user"))
            ]
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    fn finished(id: u64, result: ToolResult) -> Event {
        Event::ToolCallFinished { id, result }
    }

    #[tokio::test]
    async fn approved_write_creates_the_file_and_tells_the_model() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"path":"sub/new.txt","content":"hi\n"}"#;
        respond(&server, tool_calls(&[("c1", "write_file", args)])).await;
        respond(&server, reply(&["Done."])).await;

        let events = prompt_answering(&mut handle, "write", Some(true)).await;

        assert_eq!(
            events[1..3],
            [
                Event::ApprovalRequested {
                    id: 1,
                    change: Change::WriteFile {
                        path: "sub/new.txt".into(),
                        old_text: None,
                        new_text: "hi\n".into()
                    },
                    always: rules(&["write_file(sub/new.txt)"]),
                    subagent: None,
                },
                finished(1, ToolResult::Output("wrote sub/new.txt".into())),
            ]
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/new.txt")).unwrap(),
            "hi\n"
        );
        assert_eq!(
            sent_messages(&server).await[1][2]["content"],
            "wrote sub/new.txt"
        );
    }

    #[tokio::test]
    async fn approved_edit_changes_the_file() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"path":"notes.txt","old_string":"milk","new_string":"eggs"}"#;
        respond(&server, tool_calls(&[("c1", "edit_file", args)])).await;
        respond(&server, reply(&["Done."])).await;

        let events = prompt_answering(&mut handle, "edit", Some(true)).await;

        assert_eq!(
            events[1],
            Event::ApprovalRequested {
                id: 1,
                change: Change::WriteFile {
                    path: "notes.txt".into(),
                    old_text: Some("remember the milk\n".into()),
                    new_text: "remember the eggs\n".into()
                },
                always: rules(&["edit_file(notes.txt)"]),
                subagent: None,
            }
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "remember the eggs\n"
        );
    }

    #[tokio::test]
    async fn rejection_leaves_the_file_skips_the_rest_and_ends_the_turn() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"path":"notes.txt","old_string":"milk","new_string":"eggs"}"#;
        respond(
            &server,
            tool_calls(&[("c1", "edit_file", args), ("c2", "list_dir", "{}")]),
        )
        .await;
        respond(&server, reply(&["Ok."])).await;

        let events = prompt_answering(&mut handle, "edit", Some(false)).await;

        assert_eq!(
            events[2..],
            [finished(1, ToolResult::Rejected), end(StopReason::EndTurn)]
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "remember the milk\n"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        prompt(&mut handle, "use bread instead").await;
        let sent = &sent_messages(&server).await[1];
        assert_eq!(sent[2]["content"], REJECTED);
        assert_eq!(sent[3]["content"], SKIPPED);
        assert_eq!(sent[4]["content"], "use bread instead");
    }

    #[tokio::test]
    async fn a_reason_says_why_the_model_hears_it_and_the_turn_goes_on() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"path":"notes.txt","old_string":"milk","new_string":"eggs"}"#;
        respond(
            &server,
            tool_calls(&[("c1", "edit_file", args), ("c2", "list_dir", "{}")]),
        )
        .await;
        respond(&server, reply(&["Fixed."])).await;

        let events = prompt_replying(&mut handle, "edit", |event| match event {
            Event::ApprovalRequested { id, .. } => vec![Command::Approval {
                id: *id,
                approve: false,
                reason: Some("use the shorter name".into()),
                always: false,
            }],
            _ => vec![],
        })
        .await;

        // The turn went on: the second reply ends it.
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "remember the milk\n"
        );
        // The model was asked twice, and the second time it hears why.
        let sent = &sent_messages(&server).await;
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[1][2]["content"],
            format!("{REJECTED}: use the shorter name")
        );
        assert_eq!(sent[1][3]["content"], SKIPPED);
    }

    #[tokio::test]
    async fn rules_write_or_refuse_a_file_without_asking() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let rule = |text: &str| text.parse().unwrap();
        let agent = Agent {
            permissions: Permissions {
                allow: vec![rule("write_file(docs/**)")],
                deny: vec![rule("write_file(.env)")],
                ..Permissions::default()
            },
            ..agent(&server, dir.path())
        };
        let mut handle = spawn_started(agent).await;
        respond(
            &server,
            tool_calls(&[
                ("c1", "write_file", r#"{"path":"docs/a.md","content":"A"}"#),
                ("c2", "write_file", r#"{"path":".env","content":"KEY=1"}"#),
            ]),
        )
        .await;
        respond(&server, reply(&["Done."])).await;

        let events = prompt_answering(&mut handle, "go", Some(true)).await;

        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::ApprovalRequested { .. })),
            "{events:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("docs/a.md")).unwrap(),
            "A"
        );
        assert!(!dir.path().join(".env").exists());
    }

    /// Rule texts, as an approval request offers them.
    fn rules(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| text.to_string()).collect()
    }

    /// The tool calls that asked, by name.
    fn asked_for(events: &[Event]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::ApprovalRequested { change, .. } => Some(match change {
                    Change::WriteFile { .. } => "write",
                    Change::RunCommand { .. } => "command",
                    Change::CallTool { .. } => "mcp",
                }),
                _ => None,
            })
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn each_mode_runs_or_asks_edits_and_commands_and_deny_wins_in_auto() {
        let cases = [
            (PermissionMode::Ask, vec!["write", "command"]),
            (PermissionMode::AcceptEdits, vec!["command"]),
            (PermissionMode::Auto, vec![]),
        ];
        for (mode, expected) in cases {
            let server = MockServer::start().await;
            let dir = TempDir::new().unwrap();
            let agent = Agent {
                permissions: Permissions {
                    deny: vec!["run_command(git push*)".parse().unwrap()],
                    ..Permissions::default()
                },
                mode: Arc::new(mode.into()),
                ..agent(&server, dir.path())
            };
            let mut handle = spawn_started(agent).await;
            respond(
                &server,
                tool_calls(&[
                    ("c1", "write_file", r#"{"path":"a.txt","content":"A"}"#),
                    ("c2", "run_command", r#"{"command":"touch ran"}"#),
                    ("c3", "run_command", r#"{"command":"git push"}"#),
                ]),
            )
            .await;
            respond(&server, reply(&["Done."])).await;

            let events = prompt_answering(&mut handle, "go", Some(true)).await;

            assert_eq!(asked_for(&events), expected, "{mode}: {events:?}");
            assert!(dir.path().join("a.txt").exists(), "{mode}");
            assert!(dir.path().join("ran").exists(), "{mode}");
            let denied = Event::ToolCallFinished {
                id: 3,
                result: ToolResult::Denied("run_command(git push*)".into()),
            };
            assert!(events.contains(&denied), "{mode}: {events:?}");
            // The model hears which rule refused it.
            let sent = sent_messages(&server).await;
            assert_eq!(
                sent[1][4]["content"],
                "error: denied by the rule run_command(git push*); it won't run, \
                 so do it another way or ask the user"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_mode_switched_mid_turn_leaves_the_asking_call_waiting_and_runs_the_queued_ones() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(
            &server,
            tool_calls(&[
                ("c1", "run_command", r#"{"command":"touch one"}"#),
                ("c2", "run_command", r#"{"command":"touch two"}"#),
            ]),
        )
        .await;
        respond(&server, reply(&["Done."])).await;
        respond(
            &server,
            tool_calls(&[("c3", "run_command", r#"{"command":"touch three"}"#)]),
        )
        .await;
        respond(&server, reply(&["Done again."])).await;

        // On screen: the first call; then the switch; only then the answer.
        let mut waiting = None;
        let events = prompt_replying(&mut handle, "go", |event| match event {
            Event::ApprovalRequested { id, .. } => {
                waiting = Some(*id);
                let mode = PermissionMode::Auto;
                vec![Command::SetMode { mode }]
            }
            Event::ModeChanged { .. } => vec![Command::Approval {
                id: waiting.expect("asked first"),
                approve: true,
                reason: None,
                always: false,
            }],
            _ => vec![],
        })
        .await;

        assert_eq!(asked_for(&events), ["command"], "{events:?}");
        let mode = PermissionMode::Auto;
        assert!(events.contains(&Event::ModeChanged { mode }), "{events:?}");
        assert!(dir.path().join("one").exists());
        assert!(dir.path().join("two").exists());

        // Between turns: back to asking, for the next turn's call.
        let mode = PermissionMode::Ask;
        handle
            .commands
            .send(Command::SetMode { mode })
            .await
            .unwrap();
        assert_eq!(
            handle.events.recv().await,
            Some(Event::ModeChanged { mode })
        );
        let events = prompt_answering(&mut handle, "again", Some(true)).await;
        assert_eq!(asked_for(&events), ["command"], "{events:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rules_run_or_refuse_a_command_without_asking_and_the_rest_asks() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let rule = |text: &str| text.parse().unwrap();
        let agent = Agent {
            permissions: Permissions {
                allow: vec![rule("run_command(echo hi*)")],
                deny: vec![rule("run_command(git push*)")],
                ..Permissions::default()
            },
            ..agent(&server, dir.path())
        };
        let mut handle = spawn_started(agent).await;
        respond(
            &server,
            tool_calls(&[
                ("c1", "run_command", r#"{"command":"echo hi"}"#),
                ("c2", "run_command", r#"{"command":"git push"}"#),
                ("c3", "run_command", r#"{"command":"echo there"}"#),
            ]),
        )
        .await;
        respond(&server, reply(&["Done."])).await;

        let events = prompt_answering(&mut handle, "go", Some(true)).await;

        let asked: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::ApprovalRequested {
                    change: Change::RunCommand { command, .. },
                    ..
                } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(asked, ["echo there"]);
        let sent = &sent_messages(&server).await;
        let results: Vec<&str> = (2..5)
            .map(|i| sent[1][i]["content"].as_str().unwrap())
            .collect();
        assert!(results[0].contains("hi"), "{results:?}");
        assert_eq!(
            results[1],
            "error: denied by the rule run_command(git push*); it won't run, \
             so do it another way or ask the user"
        );
        assert!(results[2].contains("there"), "{results:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approved_command_runs_and_the_model_gets_output_and_exit_code() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"command":"cat notes.txt; exit 2"}"#;
        respond(&server, tool_calls(&[("c1", "run_command", args)])).await;
        respond(&server, reply(&["Done."])).await;

        let events = prompt_answering(&mut handle, "run", Some(true)).await;

        assert_eq!(
            events[1..3],
            [
                Event::ApprovalRequested {
                    id: 1,
                    change: Change::RunCommand {
                        command: "cat notes.txt; exit 2".into(),
                        background: false,
                    },
                    always: rules(&["run_command(cat notes.txt *)", "run_command(exit 2 *)"]),
                    subagent: None,
                },
                finished(
                    1,
                    ToolResult::Command {
                        head: "remember the milk\n".into(),
                        cut: 0,
                        tail: String::new(),
                        exit: Exit::Code(2)
                    }
                ),
            ]
        );
        assert_eq!(
            sent_messages(&server).await[1][2]["content"],
            "remember the milk\n[exit code 2]"
        );
    }

    /// The next event, which must come within 5 s.
    async fn next_event(handle: &mut SessionHandle) -> Event {
        tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
            .await
            .expect("an event")
            .unwrap()
    }

    const STARTED: &str = "Started in the background as command 1. See its output with \
        command_output; you'll be told when it ends, unless you stop it with stop_command.";

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_runs_on_after_the_turn_and_the_next_prompt_hears_of_its_end() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let command = "sleep 0.5; cat notes.txt; exit 1";
        let args = json!({"command": command, "background": true}).to_string();
        respond(&server, tool_calls(&[("c1", "run_command", &args)])).await;
        respond(&server, reply(&["On it."])).await;

        let events = prompt_answering(&mut handle, "build it", Some(true)).await;

        assert_eq!(
            events[1..],
            [
                Event::ApprovalRequested {
                    id: 1,
                    change: Change::RunCommand {
                        command: command.into(),
                        background: true,
                    },
                    always: rules(&[
                        "run_command(sleep 0.5 *)",
                        "run_command(cat notes.txt *)",
                        "run_command(exit 1 *)"
                    ]),
                    subagent: None,
                },
                Event::CommandStarted {
                    id: 1,
                    call: 1,
                    command: command.into(),
                },
                finished(1, ToolResult::Output(STARTED.into())),
                delta("On it."),
                end(StopReason::EndTurn),
            ]
        );
        assert_eq!(
            next_event(&mut handle).await,
            Event::CommandFinished {
                id: 1,
                call: 1,
                command: command.into(),
                exit: Exit::Code(1),
                output: "remember the milk".into(),
            }
        );

        respond(&server, reply(&["It failed."])).await;
        prompt(&mut handle, "and?").await;
        let sent = &sent_messages(&server).await[2];
        let notice = format!(
            "[Background command 1 (`{command}`) exited with code 1 after 0s. Its last lines:\n\
             remember the milk\nSee all of it with command_output.]\n\nand?"
        );
        assert_eq!(sent.as_array().unwrap().last().unwrap()["content"], notice);

        // Told once: the prompt after that has no notice.
        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "thanks").await;
        let sent = &sent_messages(&server).await[3];
        assert_eq!(
            sent.as_array().unwrap().last().unwrap()["content"],
            "thanks"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_that_fails_keeps_the_notice_for_the_next_prompt() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"command":"echo built","background":true}"#;
        respond(&server, tool_calls(&[("c1", "run_command", args)])).await;
        respond(&server, reply(&["On it."])).await;
        prompt_answering(&mut handle, "build", Some(true)).await;
        assert!(matches!(
            next_event(&mut handle).await,
            Event::CommandFinished { .. }
        ));

        respond(&server, client_error()).await;
        let events = prompt(&mut handle, "and?").await;
        assert!(matches!(events[0], Event::Error { .. }), "{events:?}");

        respond(&server, reply(&["Built."])).await;
        prompt(&mut handle, "and now?").await;
        let sent = &sent_messages(&server).await[3];
        let last = sent.as_array().unwrap().last().unwrap()["content"].clone();
        assert!(
            last.as_str()
                .unwrap()
                .starts_with("[Background command 1 (`echo built`) exited with code 0"),
            "{last}"
        );
        assert!(last.as_str().unwrap().ends_with("\n\nand now?"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_that_ends_during_a_turn_is_reported_after_it() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"command":"echo quick","background":true}"#;
        respond(&server, tool_calls(&[("c1", "run_command", args)])).await;
        respond(
            &server,
            reply(&["Started."]).set_delay(Duration::from_millis(500)),
        )
        .await;

        let events = prompt_answering(&mut handle, "go", Some(true)).await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::CommandFinished { .. })),
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert!(matches!(
            next_event(&mut handle).await,
            Event::CommandFinished { id: 1, .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_model_sees_a_running_background_commands_output() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"command":"echo one; sleep 30","background":true}"#;
        respond(&server, tool_calls(&[("c1", "run_command", args)])).await;
        respond(
            &server,
            tool_calls(&[("c2", "command_output", r#"{"id":1}"#)])
                .set_delay(Duration::from_millis(300)),
        )
        .await;
        respond(&server, reply(&["It's running."])).await;

        let events = prompt_answering(&mut handle, "go", Some(true)).await;

        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert_eq!(
            sent_messages(&server).await[2][4]["content"],
            "`echo one; sleep 30`: running for 0s; lines 1-1 of 1. Next, from 2.\none"
        );
        // The session ends (killing it) without reporting it.
        drop(handle.commands);
        let rest = tokio::time::timeout(Duration::from_secs(5), handle.events.recv()).await;
        assert_eq!(rest.unwrap(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_background_commands_end_reaches_the_frontend_not_the_model() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"command":"echo one; sleep 30","background":true}"#;
        respond(&server, tool_calls(&[("c1", "run_command", args)])).await;
        respond(
            &server,
            tool_calls(&[("c2", "stop_command", r#"{"id":1}"#)])
                .set_delay(Duration::from_millis(300)),
        )
        .await;
        respond(&server, reply(&["Stopped it."])).await;

        let events = prompt_answering(&mut handle, "go, then stop", Some(true)).await;

        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        let stopped = sent_messages(&server).await[2][4]["content"].clone();
        let stopped = stopped.as_str().unwrap();
        assert!(
            stopped.starts_with("Stopped background command 1 (`echo one; sleep 30`) after "),
            "{stopped}"
        );
        assert!(stopped.ends_with("s. Its last lines:\none"), "{stopped}");
        // The frontend hears of its end; the model doesn't.
        assert!(matches!(
            next_event(&mut handle).await,
            Event::CommandFinished {
                id: 1,
                exit: Exit::Cancelled,
                ..
            }
        ));
        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "thanks").await;
        let sent = &sent_messages(&server).await[3];
        assert_eq!(
            sent.as_array().unwrap().last().unwrap()["content"],
            "thanks"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_kills_a_running_command_and_ends_the_turn() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"command":"sleep 30"}"#;
        respond(&server, tool_calls(&[("c1", "run_command", args)])).await;
        handle
            .commands
            .send(Command::Prompt { text: "run".into() })
            .await
            .unwrap();

        let events = tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();
            loop {
                let event = handle.events.recv().await.unwrap();
                if let Event::ApprovalRequested { id, .. } = event {
                    let approve = Command::Approval {
                        id,
                        approve: true,
                        reason: None,
                        always: false,
                    };
                    handle.commands.send(approve).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    handle.commands.send(Command::Cancel).await.unwrap();
                }
                let done = matches!(event, Event::TurnEnded { .. });
                events.push(event);
                if done {
                    break events;
                }
            }
        })
        .await
        .expect("cancel should kill the command");
        assert_eq!(
            events[2..],
            [
                finished(
                    1,
                    ToolResult::Command {
                        head: String::new(),
                        cut: 0,
                        tail: String::new(),
                        exit: Exit::Cancelled
                    }
                ),
                end(StopReason::Cancelled)
            ]
        );
    }

    #[test]
    fn the_model_hears_how_a_command_ended() {
        let whole = |head: &str| Printed {
            head: head.into(),
            cut: 0,
            tail: String::new(),
        };
        let heard = |head: &str, exit| Outcome::command(whole(head), exit).for_model;

        assert_eq!(heard("ok\n", Exit::Code(0)), "ok\n[exit code 0]");
        assert_eq!(heard("", Exit::Killed), "(no output)\n[killed by a signal]");
        assert_eq!(
            heard("x", Exit::TimedOut { secs: 5 }),
            "x\n[timed out after 5 s and was killed]"
        );
        assert_eq!(
            heard("", Exit::Cancelled),
            format!("(no output)\n[{CANCELLED}]")
        );
        let long = Printed {
            head: "start\n".into(),
            cut: 100,
            tail: "end\n".into(),
        };
        assert_eq!(
            Outcome::command(long, Exit::Code(0)).for_model,
            "start\n\n[… 100 bytes cut …]\nend\n[exit code 0]"
        );
    }

    #[tokio::test]
    async fn invalid_change_fails_without_asking() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"path":"../escape.txt","content":"x"}"#;
        respond(&server, tool_calls(&[("c1", "write_file", args)])).await;
        respond(&server, reply(&["Ok."])).await;

        let events = prompt(&mut handle, "write").await;

        assert!(
            matches!(&events[1], Event::ToolCallFinished { result: ToolResult::Failed(error), .. } if error.contains("outside")),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn tool_call_ids_keep_counting_across_turns() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        for path in ["a.txt", "b.txt"] {
            let args = format!(r#"{{"path":"{path}","content":"x"}}"#);
            respond(&server, tool_calls(&[("c1", "write_file", &args)])).await;
            respond(&server, reply(&["Done."])).await;
        }

        let first = prompt_answering(&mut handle, "write a", Some(true)).await;
        let second = prompt_answering(&mut handle, "write b", Some(true)).await;

        let id = |events: &[Event]| {
            events.iter().find_map(|event| match event {
                Event::ApprovalRequested { id, .. } => Some(*id),
                _ => None,
            })
        };
        assert_eq!((id(&first), id(&second)), (Some(1), Some(2)));
    }

    #[tokio::test]
    async fn answers_to_other_requests_are_ignored_and_cancel_rejects() {
        let (server, dir, mut handle) = session_with_notes(25).await;
        let args = r#"{"path":"new.txt","content":"x"}"#;
        respond(&server, tool_calls(&[("c1", "write_file", args)])).await;
        let commands = handle.commands.clone();
        commands
            .send(Command::Prompt {
                text: "write".into(),
            })
            .await
            .unwrap();
        commands
            .send(Command::Approval {
                id: 99,
                approve: true,
                reason: None,
                always: false,
            })
            .await
            .unwrap();

        let events = tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();
            loop {
                let event = handle.events.recv().await.unwrap();
                if matches!(event, Event::ApprovalRequested { .. }) {
                    handle.commands.send(Command::Cancel).await.unwrap();
                }
                let done = matches!(event, Event::TurnEnded { .. });
                events.push(event);
                if done {
                    break events;
                }
            }
        })
        .await
        .expect("cancel should end the wait");
        assert!(
            matches!(events[1], Event::ApprovalRequested { id: 1, .. }),
            "{events:?}"
        );
        assert_eq!(
            events[2..],
            [
                finished(1, ToolResult::Rejected),
                end(StopReason::Cancelled)
            ]
        );
        assert!(!dir.path().join("new.txt").exists());

        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "never mind").await;
        let sent = &sent_messages(&server).await[1];
        assert_eq!(sent[2]["content"], CANCELLED);
    }

    const ASK: &str = r#"{"question":"Which colour?"}"#;

    /// Prompt "ask", replying `answer` to every question.
    async fn asked(handle: &mut SessionHandle, answer: Option<&str>) -> Vec<Event> {
        let answer = answer.map(str::to_string);
        prompt_replying(handle, "ask", |event| match event {
            Event::QuestionAsked { id, .. } => vec![Command::Answer {
                id: *id,
                answer: answer.clone(),
            }],
            _ => vec![],
        })
        .await
    }

    #[tokio::test]
    async fn the_answer_to_a_question_is_the_tool_result() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        respond(&server, tool_calls(&[("c1", "ask_user", ASK)])).await;
        respond(&server, reply(&["Blue it is."])).await;

        let events = asked(&mut handle, Some("blue")).await;

        assert_eq!(
            events[1..3],
            [
                Event::QuestionAsked {
                    id: 1,
                    question: "Which colour?".into(),
                    subagent: None,
                },
                finished(1, ToolResult::Output("blue".into())),
            ]
        );
        assert_eq!(sent_messages(&server).await[1][2]["content"], "blue");
        assert_eq!(*events.last().unwrap(), end(StopReason::EndTurn));
    }

    #[tokio::test]
    async fn no_answer_or_a_blank_one_tells_the_model_and_the_turn_goes_on() {
        for answer in [None, Some("  ")] {
            let (server, _dir, mut handle) = session_with_notes(25).await;
            respond(&server, tool_calls(&[("c1", "ask_user", ASK)])).await;
            respond(&server, reply(&["I'll pick."])).await;

            let events = asked(&mut handle, answer).await;

            assert_eq!(events[2], finished(1, ToolResult::Output(NO_ANSWER.into())));
            assert_eq!(sent_messages(&server).await[1][2]["content"], NO_ANSWER);
            assert_eq!(*events.last().unwrap(), end(StopReason::EndTurn));
        }
    }

    #[tokio::test]
    async fn an_answer_to_another_call_is_ignored() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        respond(&server, tool_calls(&[("c1", "ask_user", ASK)])).await;
        respond(&server, reply(&["Ok."])).await;

        let answer = |id, text: &str| Command::Answer {
            id,
            answer: Some(text.into()),
        };
        let events = prompt_replying(&mut handle, "ask", |event| match event {
            Event::QuestionAsked { id, .. } => vec![answer(id + 1, "red"), answer(*id, "green")],
            _ => vec![],
        })
        .await;

        assert_eq!(events[2], finished(1, ToolResult::Output("green".into())));
    }

    #[tokio::test]
    async fn cancel_while_asked_ends_the_turn_and_the_model_hears_it() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        respond(&server, tool_calls(&[("c1", "ask_user", ASK)])).await;

        let events = prompt_replying(&mut handle, "ask", |event| match event {
            Event::QuestionAsked { .. } => vec![Command::Cancel],
            _ => vec![],
        })
        .await;

        assert_eq!(
            events[2..],
            [
                finished(1, ToolResult::Rejected),
                end(StopReason::Cancelled)
            ]
        );
        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "never mind").await;
        assert_eq!(sent_messages(&server).await[1][2]["content"], CANCELLED);
    }

    #[tokio::test]
    async fn a_plan_is_shown_and_kept_and_a_bad_one_is_refused() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        let plan = r#"{"steps":[{"step":"lock","status":"in_progress"}]}"#;
        let bad = r#"{"steps":[{"step":"lock","status":"done"}]}"#;
        respond(&server, tool_calls(&[("c1", "update_plan", plan)])).await;
        respond(&server, tool_calls(&[("c2", "update_plan", bad)])).await;
        respond(&server, reply(&["Ok."])).await;

        let events = prompt(&mut handle, "go").await;

        let steps = vec![Step {
            step: "lock".into(),
            status: axon_protocol::StepStatus::InProgress,
        }];
        let plans: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, Event::Plan { .. }))
            .collect();
        assert_eq!(plans, [&Event::Plan { steps }]);
        assert!(events.contains(&finished(1, ToolResult::Output("Plan updated.".into()))));
        assert!(events.contains(&finished(
            2,
            ToolResult::Failed(
                "each step's status must be pending, in_progress or completed".into()
            )
        )));
    }

    #[tokio::test]
    async fn a_question_without_text_fails_without_asking() {
        let (server, _dir, mut handle) = session_with_notes(25).await;
        respond(
            &server,
            tool_calls(&[("c1", "ask_user", r#"{"question":" "}"#)]),
        )
        .await;
        respond(&server, reply(&["Ok."])).await;

        let events = asked(&mut handle, Some("blue")).await;

        assert_eq!(
            events[1],
            finished(
                1,
                ToolResult::Failed("question must be a non-empty string".into())
            )
        );
    }
}
