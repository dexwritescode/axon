//! Subagents: an instruction run by an agent of its own, with a fresh
//! context. The calling turn waits for its report, or, in the background,
//! the conversation goes on and the report reaches the session when it ends.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use async_openai::types::chat::ChatCompletionRequestMessage;
use axon_protocol::{Event, Step, StepStatus, StopReason, ToolResult};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::background::{LOST, duration};
use crate::message::Message;
use crate::session::EVENT_BUFFER;
use crate::turn::{Agent, Answer, REJECTED};

/// The characters of a subagent's instruction a notice repeats.
const TASK_CHARS: usize = 80;
/// The characters of a tool call's argument the latest step shows.
const ARG_CHARS: usize = 60;
/// The bytes of a report kept, from its start and from its end.
const RESULT_HEAD: usize = 8 * 1024;
const RESULT_TAIL: usize = 4 * 1024;

/// The rejections in a row that end a background subagent: one would throw a
/// long job away over one command.
const MAX_REJECTIONS: usize = 3;

/// The line added to a subagent's system prompt.
pub(crate) const SUBAGENT_PROMPT: &str = "You are a subagent: another agent handed you this \
    task, and your last reply goes back to it, not to the user. Work it out on your own; ask the \
    user only what you can't find out, if you have a tool for it. End with a report of what you \
    found or did, in full, with file paths and line numbers where they help, \
    and what went wrong if anything did.";

/// A session's subagents running in the background. Dropping it stops them.
pub(crate) struct Subagents {
    last: AtomicU64,
    started: Mutex<BTreeMap<u64, Arc<Running>>>,
    news: mpsc::UnboundedSender<News>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<News>>>,
    /// Where their steps go. Weak, so a subagent never keeps an ended
    /// session's events open.
    steps: OnceLock<mpsc::WeakSender<Event>>,
    /// Fires when the session ends.
    stop: CancellationToken,
}

impl Default for Subagents {
    fn default() -> Self {
        let (news, receiver) = mpsc::unbounded_channel();
        Self {
            last: AtomicU64::new(0),
            started: Mutex::default(),
            news,
            receiver: Mutex::new(Some(receiver)),
            steps: OnceLock::new(),
            stop: CancellationToken::new(),
        }
    }
}

impl Drop for Subagents {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// What the session hears from its background subagents.
pub(crate) enum News {
    /// One asks the user.
    Asks(Ask),
    /// The user approved a call of one's with "always": the `RuleAdded` event.
    Rule(Event),
    /// One ended.
    Finished(Finished),
}

/// An approval request or question of a background subagent, which waits
/// until the user answers it.
pub(crate) struct Ask {
    /// The tool call asking.
    pub(crate) id: u64,
    /// What the frontend is sent.
    pub(crate) event: Event,
    answers: mpsc::UnboundedSender<Answer>,
    running: Arc<Running>,
}

impl Ask {
    /// Whether the subagent still waits: not once it was stopped.
    pub(crate) fn waits(&self) -> bool {
        !self.answers.is_closed()
    }

    /// Give the subagent the user's answer; it goes on.
    pub(crate) fn answer(self, answer: Answer) {
        let mut progress = self.running.progress.lock().expect("progress lock");
        progress.answered();
        drop(progress);
        let _ = self.answers.send(answer);
    }
}

/// A background subagent the session started, running or ended.
pub(crate) struct Running {
    task: String,
    started: Instant,
    /// What it's doing, from its own events.
    progress: Mutex<Progress>,
    /// Stops it (`stop_subagent`); cancelled with the session's too.
    stop: CancellationToken,
    /// Cancelled once it ended and `ended` is set, or the session ended.
    done: CancellationToken,
    ended: Mutex<Option<End>>,
}

/// How a background subagent ended, and after how long.
struct End {
    how: How,
    /// Where its work is, for one with a worktree.
    work: Option<String>,
    took: std::time::Duration,
}

enum How {
    Report(String),
    Failed(String),
    Stopped,
}

/// A subagent's plan and latest step, as its events tell them.
#[derive(Default)]
struct Progress {
    plan: Vec<Step>,
    latest: Option<Latest>,
}

enum Latest {
    /// A tool call: what it is, what it waits for the user to give, when it
    /// started (once approved, if it asked), and how it ended.
    Tool {
        what: String,
        waits_for: Option<&'static str>,
        since: Instant,
        ended: Option<&'static str>,
    },
    /// Writing its reply.
    Writing,
}

impl Progress {
    /// Note `event` of the subagent's.
    fn saw(&mut self, event: &Event) {
        match event {
            Event::Plan { steps } => self.plan = steps.clone(),
            Event::ToolCallStarted { name, args, .. } => {
                self.latest = Some(Latest::Tool {
                    what: call(name, args),
                    waits_for: None,
                    since: Instant::now(),
                    ended: None,
                })
            }
            Event::ApprovalRequested { .. } => self.waits_for("approval"),
            Event::QuestionAsked { .. } => self.waits_for("answer"),
            Event::ToolCallFinished { result, .. } => {
                if let Some(Latest::Tool { ended, .. }) = &mut self.latest {
                    *ended = Some(match result {
                        ToolResult::Output(_) => "done",
                        ToolResult::Command { exit, .. }
                            if *exit == axon_protocol::Exit::Code(0) =>
                        {
                            "done"
                        }
                        ToolResult::Command { .. } | ToolResult::Failed(_) => "failed",
                        ToolResult::Rejected | ToolResult::Denied(_) => "refused",
                    });
                }
            }
            Event::TextDelta { .. } => self.latest = Some(Latest::Writing),
            _ => {}
        }
    }

    /// The latest call asks the user for `answer`.
    fn waits_for(&mut self, answer: &'static str) {
        if let Some(Latest::Tool { waits_for, .. }) = &mut self.latest {
            *waits_for = Some(answer);
        }
    }

    /// The user answered the latest call.
    fn answered(&mut self) {
        if let Some(Latest::Tool {
            waits_for, since, ..
        }) = &mut self.latest
        {
            *waits_for = None;
            *since = Instant::now();
        }
    }

    /// The plan and the latest step, a line each (the plan a line per step).
    fn lines(&self) -> String {
        let mut text = String::new();
        if !self.plan.is_empty() {
            text.push_str("Plan:");
            for step in &self.plan {
                let mark = match step.status {
                    StepStatus::Completed => "[x]",
                    StepStatus::InProgress => "[~]",
                    StepStatus::Pending => "[ ]",
                };
                text.push_str(&format!("\n{mark} {}", step.step));
            }
            text.push('\n');
        }
        text.push_str(&match &self.latest {
            None => "No steps yet.".to_string(),
            Some(Latest::Writing) => "Latest step: writing its report.".to_string(),
            Some(Latest::Tool {
                what,
                waits_for: Some(answer),
                ended: None,
                ..
            }) => format!("Latest step: {what} · waiting for the user's {answer}."),
            Some(Latest::Tool {
                what,
                since,
                ended: None,
                ..
            }) => format!(
                "Latest step: {what} · running for {}.",
                duration(since.elapsed())
            ),
            Some(Latest::Tool {
                what,
                ended: Some(ended),
                ..
            }) => format!("Latest step: {what} · {ended}."),
        });
        text
    }
}

/// A tool call as the latest step shows it: the tool and its first text
/// argument, cut short, like "run_command `make flash`".
fn call(name: &str, args: &str) -> String {
    let first = serde_json::from_str::<Value>(args).ok().and_then(|args| {
        args.as_object()?
            .values()
            .find_map(|value| value.as_str().map(str::to_string))
    });
    match first {
        None => name.to_string(),
        Some(arg) => {
            let line = arg.lines().next().unwrap_or_default();
            let arg = match line.char_indices().nth(ARG_CHARS) {
                Some((end, _)) => format!("{}…", &line[..end]),
                None if line.len() < arg.len() => format!("{line}…"),
                None => line.to_string(),
            };
            format!("{name} `{arg}`")
        }
    }
}

/// A background subagent that ended.
#[derive(Debug, PartialEq)]
pub(crate) struct Finished {
    id: u64,
    call: u64,
    task: String,
    result: String,
    failed: bool,
    /// The model stopped it.
    stopped: bool,
}

impl Finished {
    /// What the frontend is told.
    pub(crate) fn event(&self) -> Event {
        Event::SubagentFinished {
            id: self.id,
            call: self.call,
            task: self.task.clone(),
            result: self.result.clone(),
            failed: self.failed,
            stopped: self.stopped,
        }
    }

    /// What the model is told, before the next prompt; nothing for one it
    /// stopped, since it knows.
    pub(crate) fn notice(&self) -> Option<String> {
        past_notice(&self.event())
    }
}

/// What the model is told of a subagent's end or loss in `event`; nothing
/// for one it stopped.
pub(crate) fn past_notice(event: &Event) -> Option<String> {
    match event {
        Event::SubagentFinished { stopped: true, .. } => None,
        Event::SubagentFinished {
            id,
            task,
            result,
            failed,
            ..
        } => {
            let ended = if *failed { "failed" } else { "finished" };
            Some(format!(
                "[Background subagent {id} (\"{}\") {ended}: {}]",
                short(task),
                cut(result)
            ))
        }
        Event::SubagentLost { id, task, worktree } => {
            let work = match worktree {
                Some(name) => format!(" What it did is in the worktree {name}."),
                None => String::new(),
            };
            Some(format!(
                "[Background subagent {id} (\"{}\") {LOST}{work}]",
                short(task)
            ))
        }
        _ => None,
    }
}

impl Subagents {
    /// Number the subagents from after `last`, the last of an earlier run.
    pub(crate) fn number_after(&self, last: u64) {
        self.last.store(last, Ordering::Relaxed);
    }

    /// Send the subagents' steps to `events`, the frontend's, as they come.
    pub(crate) fn show_steps(&self, events: &mpsc::Sender<Event>) {
        let _ = self.steps.set(events.downgrade());
    }

    /// Run `task` with `agent` in the background, for tool call `call`; its
    /// number. What it asks the user, and its end, go to the receiver.
    pub(crate) fn start(&self, mut agent: Agent, task: String, call: u64) -> u64 {
        agent.max_rejections = MAX_REJECTIONS;
        let id = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        let running = Arc::new(Running {
            task: task.clone(),
            started: Instant::now(),
            progress: Mutex::default(),
            stop: self.stop.child_token(),
            done: CancellationToken::new(),
            ended: Mutex::default(),
        });
        self.started
            .lock()
            .expect("started lock")
            .insert(id, Arc::clone(&running));
        let (session, news) = (self.stop.clone(), self.news.clone());
        let steps = self.steps.get().cloned();
        tokio::spawn(async move {
            let _done = running.done.clone().drop_guard();
            let (answer, mut answers) = mpsc::unbounded_channel();
            let shown = Shown::Session {
                id,
                call,
                steps,
                running: &running,
                answers: answer,
                news: &news,
            };
            let ended = run(&agent, &task, &running.stop, &mut answers, shown).await;
            if session.is_cancelled() {
                return; // the session ended; nobody to tell
            }
            let stopped = running.stop.is_cancelled();
            let work = work(&agent).await;
            let (how, mut result, failed) = match ended {
                _ if stopped => (How::Stopped, "stopped".to_string(), true),
                Ended::Report(report) => (How::Report(report.clone()), report, false),
                Ended::Failed(error) => (How::Failed(error.clone()), error, true),
                Ended::Rejected => {
                    let progress = running.progress.lock().expect("progress lock");
                    let what = match &progress.latest {
                        Some(Latest::Tool { what, .. }) => what,
                        _ => "a tool call",
                    };
                    let why = format!(
                        "the user rejected {MAX_REJECTIONS} requests in a row, the last {what}"
                    );
                    (How::Failed(why.clone()), why, true)
                }
            };
            let took = running.started.elapsed();
            if let Some(work) = &work {
                result = format!("{result}\n\n{work}");
            }
            *running.ended.lock().expect("ended lock") = Some(End { how, work, took });
            let _ = news.send(News::Finished(Finished {
                id,
                call,
                task,
                result,
                failed,
                stopped,
            }));
        });
        id
    }

    fn get(&self, id: u64) -> Result<Arc<Running>, String> {
        let started = self.started.lock().expect("started lock");
        started
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("no background subagent {id}"))
    }

    /// How background subagent `id` is doing: running (its plan and latest
    /// step) or how it ended.
    pub(crate) fn status(&self, id: u64) -> Result<String, String> {
        let running = self.get(id)?;
        let name = format!("Background subagent {id} (\"{}\")", short(&running.task));
        let progress = running.progress.lock().expect("progress lock").lines();
        Ok(match &*running.ended.lock().expect("ended lock") {
            None => format!(
                "{name} running for {}.\n{progress}",
                duration(running.started.elapsed())
            ),
            Some(end) => ended(&name, end, &progress),
        })
    }

    /// Stop background subagent `id` and wait for it to end; how far it got.
    pub(crate) async fn stop(&self, id: u64) -> Result<String, String> {
        let running = self.get(id)?;
        let before = running.ended.lock().expect("ended lock").is_some();
        running.stop.cancel();
        running.done.cancelled().await;
        let name = format!("Background subagent {id} (\"{}\")", short(&running.task));
        let progress = running.progress.lock().expect("progress lock").lines();
        let ended = running.ended.lock().expect("ended lock");
        let end = ended.as_ref().ok_or("the session is ending")?;
        Ok(match end.how {
            How::Stopped if !before => format!(
                "Stopped background subagent {id} (\"{}\") after {}.\n{progress}{}",
                short(&running.task),
                duration(end.took),
                end.work()
            ),
            _ => format!(
                "{} It had ended before it could be stopped.",
                self::ended(&name, end, &progress)
            ),
        })
    }

    /// Where the background subagents' news arrives; there is one, for the
    /// session to take.
    pub(crate) fn receiver(&self) -> Option<mpsc::UnboundedReceiver<News>> {
        self.receiver.lock().expect("receiver lock").take()
    }
}

/// How a subagent ended.
#[derive(Debug, PartialEq)]
pub(crate) enum Ended {
    /// Its last reply, cut when long.
    Report(String),
    /// Why it stopped short.
    Failed(String),
    /// The user rejected one of its calls without a reason, or, in the
    /// background, `MAX_REJECTIONS` in a row: they want to step in, so a
    /// turn waiting for it ends too.
    Rejected,
}

/// Where a subagent's approval requests and questions, the rules "always"
/// adds, and its steps go. `call` is the tool call that started it.
pub(crate) enum Shown<'a> {
    /// The events of the turn waiting for it.
    Turn {
        call: u64,
        events: &'a mpsc::Sender<Event>,
    },
    /// The session, which sends them between turns: background subagent
    /// `id`, answered on `answers`. Its steps go to the frontend at once,
    /// through `steps`, and to its progress.
    Session {
        id: u64,
        call: u64,
        steps: Option<mpsc::WeakSender<Event>>,
        running: &'a Arc<Running>,
        answers: mpsc::UnboundedSender<Answer>,
        news: &'a mpsc::UnboundedSender<News>,
    },
}

impl Shown<'_> {
    async fn show(&self, mut event: Event) {
        match self {
            Shown::Turn { call, events } => {
                let event = match event {
                    Event::ApprovalRequested { .. }
                    | Event::QuestionAsked { .. }
                    | Event::RuleAdded { .. } => event,
                    Event::ToolCallStarted { name, args, .. } => step(*call, None, name, args),
                    _ => return,
                };
                let _ = events.send(event).await;
            }
            Shown::Session {
                id: number,
                call,
                steps,
                running,
                answers,
                news,
            } => {
                running.progress.lock().expect("progress lock").saw(&event);
                let told = match &mut event {
                    Event::ApprovalRequested { id, subagent, .. }
                    | Event::QuestionAsked { id, subagent, .. } => {
                        *subagent = Some(*number);
                        News::Asks(Ask {
                            id: *id,
                            event,
                            answers: answers.clone(),
                            running: Arc::clone(running),
                        })
                    }
                    Event::RuleAdded { .. } => News::Rule(event),
                    Event::ToolCallStarted { name, args, .. } => {
                        let step = step(*call, Some(*number), name.clone(), args.clone());
                        // One a busy frontend has no room for is left out:
                        // the next one replaces it anyway.
                        if let Some(steps) = steps.as_ref().and_then(|steps| steps.upgrade()) {
                            let _ = steps.try_send(step);
                        }
                        return;
                    }
                    _ => return,
                };
                let _ = news.send(told);
            }
        }
    }
}

fn step(call: u64, id: Option<u64>, name: String, args: String) -> Event {
    Event::SubagentStep {
        call,
        id,
        name,
        args,
    }
}

/// Run `task` with `agent` to its end. What it asks goes to `shown`,
/// answered on `answers`.
///
/// Boxed, with its type spelled out: it runs a turn, which can run it again
/// from a tool call.
pub(crate) fn run<'a>(
    agent: &'a Agent,
    task: &'a str,
    cancel: &'a CancellationToken,
    answers: &'a mut mpsc::UnboundedReceiver<Answer>,
    shown: Shown<'a>,
) -> Pin<Box<dyn Future<Output = Ended> + Send + 'a>> {
    Box::pin(async move {
        let mut history: Vec<Message> =
            vec![ChatCompletionRequestMessage::User(task.to_string().into()).into()];
        let (events, mut steps) = mpsc::channel(EVENT_BUFFER);
        let turn = async {
            let mut compacted = None;
            let stop = agent
                .turn(&mut history, &events, answers, cancel, &mut compacted)
                .await;
            drop(events);
            stop
        };
        let show = async {
            while let Some(event) = steps.recv().await {
                shown.show(event).await;
            }
        };
        let (stop, ()) = tokio::join!(turn, show);
        let last = history.last();
        match stop {
            Ok(StopReason::EndTurn) => match last.and_then(Message::assistant_text) {
                Some(text) if !text.trim().is_empty() => Ended::Report(cut(text.trim())),
                _ if rejected(&history) => Ended::Rejected,
                _ => Ended::Failed("it ended without a reply".into()),
            },
            Ok(StopReason::MaxTurnRequests) => Ended::Failed(
                "it reached the limit of model requests per prompt before finishing".into(),
            ),
            Ok(StopReason::MaxTokens) => {
                Ended::Failed("the model's reply was cut off at the token limit".into())
            }
            Ok(StopReason::Cancelled) => Ended::Failed("cancelled".into()),
            Err(e) => Ended::Failed(format!("{e:#}")),
        }
    })
}

impl End {
    /// Where its work is, on a line of its own; empty without a worktree.
    fn work(&self) -> String {
        match &self.work {
            Some(work) => format!("\n{work}"),
            None => String::new(),
        }
    }
}

/// How a background subagent named `name` ended, with its progress for one
/// that was stopped.
fn ended(name: &str, end: &End, progress: &str) -> String {
    let (took, work) = (duration(end.took), end.work());
    match &end.how {
        How::Report(report) => {
            format!("{name} finished after {took}. Its report:\n{report}{work}")
        }
        How::Failed(why) => format!("{name} failed after {took}: {why}{work}"),
        How::Stopped => format!("{name} was stopped after {took}.\n{progress}{work}"),
    }
}

/// `agent`'s job ended: where its work is, for one with a worktree. One
/// without changes is removed.
pub(crate) async fn work(agent: &Agent) -> Option<String> {
    let worktree = Arc::clone(agent.worktree.as_ref()?);
    tokio::task::spawn_blocking(move || worktree.finish())
        .await
        .ok()
}

/// Whether the turn in `history` ended on a call the user rejected without
/// a reason: its last tool results hold the rejection.
fn rejected(history: &[Message]) -> bool {
    history
        .iter()
        .rev()
        .map_while(|message| match &message.message {
            ChatCompletionRequestMessage::Tool(tool) => Some(tool),
            _ => None,
        })
        .any(|tool| {
            serde_json::to_value(&tool.content)
                .is_ok_and(|content| content.as_str() == Some(REJECTED))
        })
}

/// The task's first line, at most `TASK_CHARS` characters.
fn short(task: &str) -> String {
    let line = task.trim().lines().next().unwrap_or_default();
    match line.char_indices().nth(TASK_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None if line.len() < task.trim().len() => format!("{line}…"),
        None => line.to_string(),
    }
}

/// `result`, its middle cut out when it is long.
fn cut(result: &str) -> String {
    if result.len() <= RESULT_HEAD + RESULT_TAIL {
        return result.to_string();
    }
    let mut head = RESULT_HEAD;
    while !result.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = result.len() - RESULT_TAIL;
    while !result.is_char_boundary(tail) {
        tail += 1;
    }
    let gone = tail - head;
    format!(
        "{}\n[… {gone} bytes cut …]\n{}",
        &result[..head],
        &result[tail..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{Agents, NamedAgent};
    use crate::permissions::Permissions;
    use crate::store::{Saved, Store};
    use crate::test_support::{
        agent, client_error, delta, end, prompt, prompt_answering, prompt_replying, reply, respond,
        sent_messages, spawn_saving, spawn_started, tool_calls,
    };
    use crate::turn::REJECTED_GO_ON;
    use crate::worktree::tests::repo as worktree_repo;
    use axon_protocol::{Change, Command, Past, PermissionMode, Resume, SessionHandle, ToolResult};
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TASK: &str = "Check the system memory.";

    /// Answer the next request of a background task with `response`, ahead
    /// of the conversation's.
    async fn respond_to_subagent(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("You are a subagent:"))
            .respond_with(response)
            .up_to_n_times(1)
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// The requests a background task sent, their messages after the system
    /// prompt, and the tools offered in the first.
    async fn subagent_requests(server: &MockServer) -> (Vec<Value>, Vec<String>) {
        let bodies: Vec<Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.body_json().unwrap())
            .filter(|body: &Value| {
                body["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains(SUBAGENT_PROMPT)
            })
            .collect();
        let tools = bodies[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
            .collect();
        let messages = bodies
            .iter()
            .map(|body| Value::Array(body["messages"].as_array().unwrap()[1..].to_vec()))
            .collect();
        (messages, tools)
    }

    /// The next event, which must come within 5 s.
    async fn next_event(handle: &mut SessionHandle) -> Event {
        tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
            .await
            .expect("an event")
            .unwrap()
    }

    /// The model starts a subagent in the background.
    fn start_in_background() -> ResponseTemplate {
        let args = json!({ "task": TASK, "background": true }).to_string();
        tool_calls(&[("c1", "run_subagent", &args)])
    }

    /// The model runs a subagent and waits for its report.
    fn run_subagent() -> ResponseTemplate {
        let args = json!({ "task": TASK }).to_string();
        tool_calls(&[("c1", "run_subagent", &args)])
    }

    const STARTED: &str = "Started background subagent 1. You'll be told its report before \
        the user's next message after it ends.";

    #[tokio::test]
    async fn a_background_subagent_runs_on_and_the_next_prompt_hears_its_report_once() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(
            &server,
            reply(&["9 of 32 GB free."]).set_delay(Duration::from_millis(300)),
        )
        .await;

        let events = prompt(&mut handle, "check the memory in the background").await;

        assert_eq!(
            events[1..],
            [
                Event::SubagentStarted {
                    id: 1,
                    call: 1,
                    task: TASK.into(),
                    agent: None,
                    worktree: None,
                },
                Event::ToolCallFinished {
                    id: 1,
                    result: ToolResult::Output(STARTED.into()),
                },
                delta("On it."),
                end(StopReason::EndTurn),
            ]
        );
        assert_eq!(
            next_event(&mut handle).await,
            Event::SubagentFinished {
                id: 1,
                call: 1,
                task: TASK.into(),
                result: "9 of 32 GB free.".into(),
                failed: false,
                stopped: false,
            }
        );
        // Its request: the profile's prompt with the task's line, the task,
        // and no subagents of its own.
        let (messages, tools) = subagent_requests(&server).await;
        assert_eq!(messages[0], json!([{"role": "user", "content": TASK}]));
        for gone in ["run_subagent", "command_output", "stop_command"] {
            assert!(!tools.contains(&gone.to_string()), "{gone}");
        }
        assert!(tools.contains(&"read_file".to_string()));

        respond(&server, reply(&["9 GB free."])).await;
        prompt(&mut handle, "and?").await;
        let sent = sent_messages(&server).await;
        let last = |sent: &Value| sent.as_array().unwrap().last().unwrap()["content"].clone();
        assert_eq!(
            last(&sent[3]),
            format!("[Background subagent 1 (\"{TASK}\") finished: 9 of 32 GB free.]\n\nand?")
        );

        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "thanks").await;
        assert_eq!(last(&sent_messages(&server).await[4]), "thanks");
    }

    #[tokio::test]
    async fn a_background_subagent_that_ends_during_a_turn_is_reported_after_it() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_in_background()).await;
        respond(
            &server,
            reply(&["On it."]).set_delay(Duration::from_millis(500)),
        )
        .await;
        respond_to_subagent(&server, reply(&["Done."])).await;

        let events = prompt(&mut handle, "go").await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::SubagentFinished { .. })),
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert!(matches!(
            next_event(&mut handle).await,
            Event::SubagentFinished {
                id: 1,
                failed: false,
                ..
            }
        ));
    }

    /// Subagent 1's request to run `command`, as tool call `id`.
    fn asks_to_run(id: u64, command: &str) -> Event {
        Event::ApprovalRequested {
            id,
            change: Change::RunCommand {
                command: command.into(),
                background: false,
            },
            always: vec![format!("run_command({command} *)")],
            subagent: Some(1),
        }
    }

    fn run_command(command: &str) -> ResponseTemplate {
        let args = json!({ "command": command }).to_string();
        tool_calls(&[("t1", "run_command", &args)])
    }

    fn approval(id: u64, approve: bool, reason: Option<&str>, always: bool) -> Command {
        Command::Approval {
            id,
            approve,
            reason: reason.map(str::to_string),
            always,
        }
    }

    /// The next event, a subagent's end: its result and whether it failed.
    async fn finished(handle: &mut SessionHandle) -> (String, bool) {
        match next_event(handle).await {
            Event::SubagentFinished { result, failed, .. } => (result, failed),
            event => panic!("not a subagent's end: {event:?}"),
        }
    }

    /// Whether no event comes for a while.
    async fn quiet(handle: &mut SessionHandle) -> bool {
        tokio::time::timeout(Duration::from_millis(200), handle.events.recv())
            .await
            .is_err()
    }

    /// A session whose background subagent asks to run `command` after the
    /// first turn.
    async fn asking(server: &MockServer, dir: &TempDir, command: &str) -> SessionHandle {
        let mut handle = spawn_started(agent(server, dir.path())).await;
        respond(server, start_in_background()).await;
        respond(server, reply(&["On it."])).await;
        respond_to_subagent(server, run_command(command)).await;
        prompt(&mut handle, "go").await;
        handle
    }

    #[tokio::test]
    async fn a_background_subagents_call_asks_between_turns_and_runs_once_approved() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_in_background()).await;
        // The turn outlasts the request, which waits for its end.
        respond(
            &server,
            reply(&["On it."]).set_delay(Duration::from_millis(500)),
        )
        .await;
        respond_to_subagent(&server, run_command("touch flashed")).await;
        respond_to_subagent(&server, reply(&["Flashed."])).await;

        let events = prompt(&mut handle, "go").await;
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ApprovalRequested { .. })),
            "{events:?}"
        );

        assert_eq!(
            next_event(&mut handle).await,
            asks_to_run(2, "touch flashed")
        );
        // An answer to another call does nothing.
        handle
            .commands
            .send(approval(1, true, None, false))
            .await
            .unwrap();
        assert!(quiet(&mut handle).await);
        assert!(!dir.path().join("flashed").exists());

        handle
            .commands
            .send(approval(2, true, None, false))
            .await
            .unwrap();
        assert_eq!(finished(&mut handle).await, ("Flashed.".into(), false));
        assert!(dir.path().join("flashed").exists());
    }

    #[tokio::test]
    async fn a_background_subagent_still_hears_what_is_denied() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = Agent {
            permissions: Permissions {
                deny: vec!["run_command(git push*)".parse().unwrap()],
                ..Permissions::default()
            },
            ..agent(&server, dir.path())
        };
        let mut handle = spawn_started(agent).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(
            &server,
            tool_calls(&[
                ("t1", "run_command", r#"{"command":"git push"}"#),
                (
                    "t2",
                    "run_command",
                    r#"{"command":"echo hi","background":true}"#,
                ),
            ]),
        )
        .await;
        respond_to_subagent(&server, reply(&["Couldn't."])).await;

        prompt(&mut handle, "go").await;
        assert_eq!(finished(&mut handle).await, ("Couldn't.".into(), false));

        let (messages, _) = subagent_requests(&server).await;
        let outputs: Vec<&str> = messages[1].as_array().unwrap()[2..]
            .iter()
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            outputs,
            [
                "error: denied by the rule run_command(git push*); it won't run, so do it \
                 another way or ask the user",
                "error: background commands can't be started here; run it without background",
            ]
        );
    }

    /// Answer the next request, call `id` to run `command`.
    async fn answer(handle: &mut SessionHandle, id: u64, command: &str, approve: bool) {
        assert_eq!(next_event(handle).await, asks_to_run(id, command));
        let answer = approval(id, approve, None, false);
        handle.commands.send(answer).await.unwrap();
    }

    #[tokio::test]
    async fn a_background_subagent_hears_a_rejection_and_goes_on() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = asking(&server, &dir, "touch flashed").await;
        respond_to_subagent(&server, reply(&["Not flashed."])).await;
        answer(&mut handle, 2, "touch flashed", false).await;
        assert_eq!(finished(&mut handle).await, ("Not flashed.".into(), false));
        assert!(!dir.path().join("flashed").exists());
        let (messages, _) = subagent_requests(&server).await;
        assert_eq!(messages[1][2]["content"], REJECTED_GO_ON);

        // With a reason, it hears that instead.
        let server = MockServer::start().await;
        let mut handle = asking(&server, &dir, "touch flashed").await;
        respond_to_subagent(&server, reply(&["Not flashed: no board."])).await;
        next_event(&mut handle).await;
        let no = approval(2, false, Some("no board"), false);
        handle.commands.send(no).await.unwrap();
        assert_eq!(
            finished(&mut handle).await,
            ("Not flashed: no board.".into(), false)
        );
        let (messages, _) = subagent_requests(&server).await;
        assert_eq!(messages[1][2]["content"], format!("{REJECTED}: no board"));
    }

    #[tokio::test]
    async fn three_rejections_in_a_row_end_a_background_subagent() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = asking(&server, &dir, "make one").await;
        // One that runs without asking in between doesn't start the count over.
        let look = tool_calls(&[("t1", "read_file", r#"{"path":"Makefile"}"#)]);
        respond_to_subagent(&server, look).await;
        respond_to_subagent(&server, run_command("make two")).await;
        respond_to_subagent(&server, run_command("make three")).await;
        answer(&mut handle, 2, "make one", false).await;
        answer(&mut handle, 4, "make two", false).await;
        answer(&mut handle, 5, "make three", false).await;
        let why = "the user rejected 3 requests in a row, the last run_command `make three`";
        assert_eq!(finished(&mut handle).await, (why.into(), true));

        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "and?").await;
        assert_eq!(
            last_output(&server, 2).await,
            format!("[Background subagent 1 (\"{TASK}\") failed: {why}]\n\nand?")
        );
    }

    #[tokio::test]
    async fn an_approval_or_a_reason_starts_the_count_of_rejections_over() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = asking(&server, &dir, "echo 2").await;
        for id in 3..=9 {
            respond_to_subagent(&server, run_command(&format!("echo {id}"))).await;
        }
        respond_to_subagent(&server, reply(&["Done."])).await;
        for (id, approve) in [(2, false), (3, false), (4, true), (5, false), (6, false)] {
            answer(&mut handle, id, &format!("echo {id}"), approve).await;
        }
        assert_eq!(next_event(&mut handle).await, asks_to_run(7, "echo 7"));
        let no = approval(7, false, Some("not that"), false);
        handle.commands.send(no).await.unwrap();
        answer(&mut handle, 8, "echo 8", false).await;
        answer(&mut handle, 9, "echo 9", false).await;
        assert_eq!(finished(&mut handle).await, ("Done.".into(), false));
    }

    #[tokio::test]
    async fn an_agent_set_to_the_background_never_makes_the_turn_wait() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let named = |name: &str, background| NamedAgent {
            name: name.into(),
            description: "Reads".into(),
            cwd: None,
            system_prompt: None,
            tools: None,
            permissions: Permissions::default(),
            worktree: false,
            background,
        };
        let agents = Agents::new(vec![named("coder", true), named("reader", false)], None);
        let listed = agents.listed();
        assert_eq!(listed[0].1, "Reads (always runs in the background)");
        assert_eq!(listed[1].1, "Reads");
        let agent = Agent {
            agents: Arc::new(agents),
            ..agent(&server, dir.path())
        };
        let mut handle = spawn_started(agent).await;
        // The model leaves background out, then says false.
        for args in [
            json!({ "task": TASK, "agent": "coder" }),
            json!({ "task": TASK, "agent": "coder", "background": false }),
        ] {
            let args = args.to_string();
            respond(&server, tool_calls(&[("c1", "run_subagent", &args)])).await;
            respond(&server, reply(&["On it."])).await;
            let slow = reply(&["Read."]).set_delay(Duration::from_millis(500));
            respond_to_subagent(&server, slow).await;

            let events = prompt(&mut handle, "go").await;

            assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::SubagentStarted { .. })),
                "{events:?}"
            );
            assert_eq!(finished(&mut handle).await, ("Read.".into(), false));
        }

        // Another agent still makes it wait.
        let args = json!({ "task": TASK, "agent": "reader" }).to_string();
        respond(&server, tool_calls(&[("c1", "run_subagent", &args)])).await;
        respond(&server, reply(&["Done."])).await;
        respond_to_subagent(&server, reply(&["Read."])).await;
        let events = prompt(&mut handle, "go").await;
        assert!(events.contains(&Event::ToolCallFinished {
            id: 3,
            result: ToolResult::Output("Read.".into())
        }));
    }

    #[tokio::test]
    async fn a_prompt_withdraws_a_request_and_it_comes_again_after_the_turn() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = asking(&server, &dir, "touch flashed").await;
        assert_eq!(
            next_event(&mut handle).await,
            asks_to_run(2, "touch flashed")
        );

        // Status tells what it waits for, and an answer during the turn is
        // an old one.
        call_then_ok(&server, "subagent_status", r#"{"id":1}"#).await;
        let events = prompt_replying(&mut handle, "how's it going?", |event| match event {
            Event::ToolCallStarted { .. } => vec![approval(2, true, None, false)],
            _ => vec![],
        })
        .await;
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        let status = last_output(&server, 3).await;
        assert!(
            status.as_str().unwrap().ends_with(
                "Latest step: run_command `touch flashed` · waiting for the user's approval."
            ),
            "{status}"
        );
        assert!(!dir.path().join("flashed").exists());

        assert_eq!(
            next_event(&mut handle).await,
            asks_to_run(2, "touch flashed")
        );
        respond_to_subagent(&server, reply(&["Flashed."])).await;
        handle
            .commands
            .send(approval(2, true, None, false))
            .await
            .unwrap();
        assert_eq!(finished(&mut handle).await, ("Flashed.".into(), false));
        assert!(dir.path().join("flashed").exists());
    }

    #[tokio::test]
    async fn two_background_subagents_ask_one_at_a_time() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        let args = json!({ "task": TASK, "background": true }).to_string();
        let both = [
            ("c1", "run_subagent", args.as_str()),
            ("c2", "run_subagent", args.as_str()),
        ];
        respond(&server, tool_calls(&both)).await;
        respond(&server, reply(&["On it."])).await;
        for _ in 0..2 {
            respond_to_subagent(&server, run_command("make flash")).await;
        }
        for _ in 0..2 {
            respond_to_subagent(&server, reply(&["Not now."])).await;
        }
        prompt(&mut handle, "go").await;

        let Event::ApprovalRequested { id, subagent, .. } = next_event(&mut handle).await else {
            panic!("not a request");
        };
        assert!(quiet(&mut handle).await, "the other waits its turn");
        let no = |id| approval(id, false, Some("not now"), false);
        handle.commands.send(no(id)).await.unwrap();

        // The other's request and this one's end come in either order.
        let mut askers = vec![subagent.unwrap()];
        for _ in 0..2 {
            match next_event(&mut handle).await {
                Event::ApprovalRequested { id, subagent, .. } => {
                    askers.push(subagent.unwrap());
                    handle.commands.send(no(id)).await.unwrap();
                }
                Event::SubagentFinished { result, .. } => assert_eq!(result, "Not now."),
                event => panic!("{event:?}"),
            }
        }
        finished(&mut handle).await;
        askers.sort();
        assert_eq!(askers, [1, 2]);
    }

    #[tokio::test]
    async fn always_between_turns_is_saved_at_once() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let store = Store::new(root.path(), dir.path(), "test-model");
        let mut handle =
            spawn_saving(agent(&server, dir.path()), store, Saved::default(), ()).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, run_command("ls")).await;
        respond_to_subagent(&server, reply(&["Listed."])).await;
        prompt(&mut handle, "go").await;
        next_event(&mut handle).await;

        handle
            .commands
            .send(approval(2, true, None, true))
            .await
            .unwrap();
        let rule = Event::RuleAdded {
            rule: "run_command(ls *)".into(),
            agent: None,
        };
        assert_eq!(next_event(&mut handle).await, rule);
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (_, saved) = Store::open(root.path(), dir.path(), "test-model", &Resume::Latest)
            .unwrap()
            .unwrap();
        assert!(saved.past.contains(&Past::Event(rule)));
    }

    /// The session's agent, able to start `coder`, which works in `cwd`.
    fn with_coder(server: &MockServer, dir: &TempDir, cwd: &std::path::Path) -> Agent {
        with_coder_in(PermissionMode::Ask, server, dir, cwd)
    }

    fn with_coder_in(
        mode: PermissionMode,
        server: &MockServer,
        dir: &TempDir,
        cwd: &std::path::Path,
    ) -> Agent {
        let coder = NamedAgent {
            name: "coder".into(),
            description: "Changes code".into(),
            cwd: Some(cwd.into()),
            system_prompt: None,
            tools: Some(vec!["read_file".into(), "run_command".into()]),
            permissions: Permissions {
                allow: vec!["run_command(cat *)".parse().unwrap()],
                deny: vec!["run_command(git push*)".parse().unwrap()],
                mode,
            },
            worktree: false,
            background: false,
        };
        Agent {
            system: "You are BUDDY.".into(),
            agents: Arc::new(Agents::new(vec![coder], None)),
            ..agent(server, dir.path())
        }
    }

    /// The model starts the agent `name` in the background.
    fn start_agent(name: &str) -> ResponseTemplate {
        let args = json!({ "task": TASK, "background": true, "agent": name }).to_string();
        tool_calls(&[("c1", "run_subagent", &args)])
    }

    #[tokio::test]
    async fn a_named_agent_has_its_own_folder_prompt_tools_and_permissions() {
        let server = MockServer::start().await;
        let (dir, project) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        std::fs::write(project.path().join("AGENTS.md"), "Be careful.\n").unwrap();
        std::fs::write(project.path().join("notes.txt"), "milk\n").unwrap();
        let mut handle = spawn_started(with_coder(&server, &dir, project.path())).await;
        // The session's mode isn't the agent's.
        let mode = PermissionMode::Auto;
        handle
            .commands
            .send(Command::SetMode { mode })
            .await
            .unwrap();
        next_event(&mut handle).await;
        respond(&server, start_agent("coder")).await;
        respond(&server, reply(&["On it."])).await;
        // The first is allowed by its rules; the second asks.
        respond_to_subagent(&server, run_command("cat notes.txt")).await;
        respond_to_subagent(&server, run_command("touch made")).await;
        respond_to_subagent(&server, reply(&["Milk."])).await;

        let events = prompt(&mut handle, "go").await;

        assert!(events.contains(&Event::SubagentStarted {
            id: 1,
            call: 1,
            task: TASK.into(),
            agent: Some("coder".into()),
            worktree: None,
        }));
        assert_eq!(next_event(&mut handle).await, asks_to_run(3, "touch made"));
        handle
            .commands
            .send(approval(3, true, None, false))
            .await
            .unwrap();
        assert_eq!(finished(&mut handle).await, ("Milk.".into(), false));
        assert!(project.path().join("made").exists() && !dir.path().join("made").exists());

        let (messages, tools) = subagent_requests(&server).await;
        assert_eq!(tools, ["read_file", "run_command"]);
        let output = messages[1].as_array().unwrap().last().unwrap()["content"].clone();
        assert!(output.as_str().unwrap().contains("milk"), "{output}");
        let bodies = server.received_requests().await.unwrap();
        let systems: Vec<String> = bodies
            .iter()
            .map(|request| request.body_json::<Value>().unwrap())
            .map(|body| body["messages"][0]["content"].as_str().unwrap().to_string())
            .filter(|system| system.contains(SUBAGENT_PROMPT))
            .collect();
        let folder = project.path().canonicalize().unwrap();
        assert!(systems[0].starts_with("You are Axon, a coding agent working in"));
        assert!(
            systems[0].contains(folder.to_str().unwrap()),
            "{}",
            systems[0]
        );
        assert!(systems[0].contains("Be careful.") && !systems[0].contains("BUDDY"));
    }

    #[tokio::test]
    async fn a_named_agent_in_auto_mode_runs_all_but_what_is_denied_while_the_session_asks() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = with_coder_in(PermissionMode::Auto, &server, &dir, dir.path());
        let mut handle = spawn_started(agent).await;
        respond(&server, start_agent("coder")).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, run_command("touch made")).await;
        respond_to_subagent(&server, run_command("git push")).await;
        respond_to_subagent(&server, reply(&["Made it."])).await;

        prompt(&mut handle, "go").await;

        assert_eq!(finished(&mut handle).await, ("Made it.".into(), false));
        assert!(dir.path().join("made").exists());
        let (messages, _) = subagent_requests(&server).await;
        let last = messages[2].as_array().unwrap().last().unwrap()["content"].clone();
        assert!(
            last.as_str().unwrap().contains("denied by the rule"),
            "{last}"
        );
        respond(&server, run_command("touch mine")).await;
        prompt_answering(&mut handle, "you", Some(false)).await;
        assert!(!dir.path().join("mine").exists());
    }

    #[tokio::test]
    async fn always_for_a_named_agent_is_for_its_later_runs_only_a_resumed_session_too() {
        let server = MockServer::start().await;
        let (root, dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let store = Store::new(root.path(), dir.path(), "test-model");
        let agent = || with_coder(&server, &dir, dir.path());
        let mut handle = spawn_saving(agent(), store, Saved::default(), ()).await;
        respond(&server, start_agent("coder")).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, run_command("ls")).await;
        respond_to_subagent(&server, reply(&["Listed."])).await;
        prompt(&mut handle, "go").await;
        next_event(&mut handle).await;
        handle
            .commands
            .send(approval(2, true, None, true))
            .await
            .unwrap();
        assert_eq!(
            next_event(&mut handle).await,
            Event::RuleAdded {
                rule: "run_command(ls *)".into(),
                agent: Some("coder".into()),
            }
        );
        finished(&mut handle).await;
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}

        let (store, saved) = Store::open(root.path(), dir.path(), "test-model", &Resume::Latest)
            .unwrap()
            .unwrap();
        let mut handle = spawn_saving(agent(), store, saved, ()).await;
        next_event(&mut handle).await; // the history
        respond(&server, start_agent("coder")).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, run_command("ls")).await;
        respond_to_subagent(&server, reply(&["Again."])).await;
        prompt(&mut handle, "again").await;
        assert_eq!(finished(&mut handle).await, ("Again.".into(), false));

        // The session's own call still asks.
        respond(&server, run_command("ls")).await;
        let events = prompt_answering(&mut handle, "you", Some(false)).await;
        let asks = |event: &Event| matches!(event, Event::ApprovalRequested { .. });
        assert!(events.iter().any(asks), "{events:?}");
    }

    /// The session's agent, able to start `coder`, in auto mode, which works
    /// in worktrees of `project`.
    fn with_worktrees(server: &MockServer, dir: &TempDir, project: &TempDir) -> Agent {
        let coder = NamedAgent {
            name: "coder".into(),
            description: "Changes code".into(),
            cwd: Some(project.path().into()),
            system_prompt: None,
            tools: None,
            permissions: Permissions {
                mode: PermissionMode::Auto,
                ..Permissions::default()
            },
            worktree: true,
            background: false,
        };
        Agent {
            agents: Arc::new(Agents::new(vec![coder], None)),
            ..agent(server, dir.path())
        }
    }

    fn write_file(path: &str) -> ResponseTemplate {
        let args = json!({ "path": path, "content": "x" }).to_string();
        tool_calls(&[("t1", "write_file", &args)])
    }

    #[tokio::test]
    async fn a_worktree_agents_work_stays_on_its_branch_and_a_later_job_goes_on_in_it() {
        let server = MockServer::start().await;
        let (dir, project) = (TempDir::new().unwrap(), worktree_repo());
        // Not committed, as a user may keep it, and still heard.
        std::fs::write(project.path().join("AGENTS.md"), "Be careful.\n").unwrap();
        let mut handle = spawn_started(with_worktrees(&server, &dir, &project)).await;
        respond(&server, start_agent("coder")).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, write_file("new.txt")).await;
        respond_to_subagent(&server, reply(&["Wrote it."])).await;

        let events = prompt(&mut handle, "go").await;

        let started = |event: &Event| matches!(event, Event::SubagentStarted { worktree: Some(name), .. } if name == "coder-1");
        assert!(events.iter().any(started), "{events:?}");
        let (result, failed) = finished(&mut handle).await;
        assert!(!failed);
        assert!(
            result.starts_with("Wrote it.\n\n[Its work is on the branch coder-1, from ")
                && result.contains("1 file not committed"),
            "{result}"
        );
        let tree = project.path().join(".axon/worktrees/coder-1");
        assert!(tree.join("new.txt").exists() && !project.path().join("new.txt").exists());
        let bodies = server.received_requests().await.unwrap();
        let system = bodies
            .iter()
            .map(|request| request.body_json::<Value>().unwrap()["messages"][0]["content"].clone())
            .map(|system| system.as_str().unwrap().to_string())
            .find(|system| system.contains(SUBAGENT_PROMPT))
            .unwrap();
        assert!(system.contains("Be careful.") && system.contains("on the branch coder-1"));

        // Waiting this time, in the same worktree.
        let args = json!({ "task": TASK, "agent": "coder", "worktree": "coder-1" }).to_string();
        respond(&server, tool_calls(&[("c1", "run_subagent", &args)])).await;
        respond(&server, reply(&["Ok."])).await;
        respond_to_subagent(&server, write_file("more.txt")).await;
        respond_to_subagent(&server, reply(&["Wrote more."])).await;
        let events = prompt(&mut handle, "also").await;
        let more = |event: &Event| {
            matches!(event, Event::ToolCallFinished { result: ToolResult::Output(text), .. }
                if text.starts_with("Wrote more.\n\n[") && text.contains("2 files not committed"))
        };
        assert!(events.iter().any(more), "{events:?}");
        assert!(tree.join("more.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_or_losing_a_worktree_agent_says_where_its_work_is() {
        let server = MockServer::start().await;
        let (root, dir, project) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            worktree_repo(),
        );
        let store = Store::new(root.path(), dir.path(), "test-model");
        let agent = with_worktrees(&server, &dir, &project);
        let mut handle = spawn_saving(agent, store, Saved::default(), ()).await;
        let both = [
            ("t1", "write_file", r#"{"path":"new.txt","content":"x"}"#),
            ("t2", "run_command", r#"{"command":"sleep 30"}"#),
        ];
        respond(&server, start_agent("coder")).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, tool_calls(&both)).await;
        prompt(&mut handle, "go").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        call_then_ok(&server, "stop_subagent", r#"{"id":1}"#).await;
        prompt(&mut handle, "stop it").await;
        let sent = sent_messages(&server).await;
        let told = sent.last().unwrap().as_array().unwrap().last().unwrap()["content"].clone();
        assert!(
            told.as_str()
                .unwrap()
                .contains("[Its work is on the branch coder-1"),
            "{told}"
        );
        finished(&mut handle).await;

        respond(&server, start_agent("coder")).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, tool_calls(&both)).await;
        prompt(&mut handle, "again").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (_, items) = restart(&server, (&root, &dir), handle).await;
        let lost = Event::SubagentLost {
            id: 2,
            task: TASK.into(),
            worktree: Some("coder-2".into()),
        };
        assert_eq!(items.last(), Some(&Past::Event(lost)));
        assert!(
            project
                .path()
                .join(".axon/worktrees/coder-2/new.txt")
                .exists()
        );
    }

    #[tokio::test]
    async fn a_worktree_that_cant_be_used_fails_the_call() {
        let server = MockServer::start().await;
        let (dir, project) = (TempDir::new().unwrap(), worktree_repo());
        let mut handle = spawn_started(with_worktrees(&server, &dir, &project)).await;
        for (args, error) in [
            (
                json!({ "task": TASK, "agent": "coder", "worktree": "coder-9" }),
                "error: could not set up the worktree: no worktree coder-9; there are none",
            ),
            (
                json!({ "task": TASK, "worktree": "coder-1" }),
                "error: worktree goes with agent; leave it out or name one",
            ),
        ] {
            let args = args.to_string();
            respond(&server, tool_calls(&[("c1", "run_subagent", &args)])).await;
            respond(&server, reply(&["Ok."])).await;
            prompt(&mut handle, "go").await;
            let sent = sent_messages(&server).await;
            let last = sent.last().unwrap().as_array().unwrap().last().unwrap();
            assert_eq!(last["content"], error);
        }
    }

    #[tokio::test]
    async fn an_agent_there_isnt_or_whose_folder_is_gone_fails_the_call() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let gone = dir.path().join("gone");
        let mut handle = spawn_started(with_coder(&server, &dir, &gone)).await;
        for (name, error) in [
            (
                "cook",
                "error: no agent cook; the agents are coder".to_string(),
            ),
            ("coder", format!("error: agent coder: {}: ", gone.display())),
        ] {
            respond(&server, start_agent(name)).await;
            respond(&server, reply(&["Ok."])).await;
            prompt(&mut handle, "go").await;
            let sent = sent_messages(&server).await;
            let last = sent.last().unwrap().as_array().unwrap().last().unwrap()["content"].clone();
            assert!(last.as_str().unwrap().starts_with(&error), "{last}");
        }
    }

    #[tokio::test]
    async fn a_subagents_steps_are_shown_as_they_come_and_not_saved() {
        let server = MockServer::start().await;
        let (root, dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        std::fs::write(dir.path().join("notes.txt"), "milk\n").unwrap();
        let store = Store::new(root.path(), dir.path(), "test-model");
        // Straight from the session: the test helpers leave steps out.
        let mcp = async { crate::mcp::Started::default() };
        let agent = agent(&server, dir.path());
        let mut handle = crate::session::spawn(agent, mcp, store, Saved::default());
        let read = tool_calls(&[("t1", "read_file", r#"{"path":"notes.txt"}"#)]);
        let step = |call, id| Event::SubagentStep {
            call,
            id,
            name: "read_file".into(),
            args: r#"{"path":"notes.txt"}"#.into(),
        };

        // Waiting for it.
        respond(&server, run_subagent()).await;
        respond(&server, reply(&["Milk."])).await;
        respond_to_subagent(&server, read.clone()).await;
        respond_to_subagent(&server, reply(&["It says milk."])).await;
        let events = prompt(&mut handle, "go").await;
        assert!(events.contains(&step(1, None)), "{events:?}");

        // In the background, during the turn that started it.
        respond(&server, start_in_background()).await;
        respond(
            &server,
            reply(&["On it."]).set_delay(Duration::from_millis(500)),
        )
        .await;
        respond_to_subagent(&server, read).await;
        respond_to_subagent(&server, reply(&["Milk."])).await;
        let events = prompt(&mut handle, "again").await;
        assert!(events.contains(&step(3, Some(1))), "{events:?}");

        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (_, saved) = Store::open(root.path(), dir.path(), "test-model", &Resume::Latest)
            .unwrap()
            .unwrap();
        let steps = |item: &&Past| matches!(item, Past::Event(Event::SubagentStep { .. }));
        assert_eq!(saved.past.iter().filter(steps).count(), 0);
    }

    /// End the session and start it again from its file; what it shows of
    /// its past.
    async fn restart(
        server: &MockServer,
        (root, dir): (&TempDir, &TempDir),
        mut handle: SessionHandle,
    ) -> (SessionHandle, Vec<Past>) {
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (store, saved) = Store::open(root.path(), dir.path(), "test-model", &Resume::Latest)
            .unwrap()
            .unwrap();
        let agent = agent(server, dir.path());
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        let mut handle = spawn_saving(agent, store, saved, ()).await;
        let Event::History { items } = next_event(&mut handle).await else {
            panic!("the history first");
        };
        (handle, items)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_resumed_session_tells_what_was_lost_and_unheard_once_and_numbers_go_on() {
        let server = MockServer::start().await;
        let (root, dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let store = Store::new(root.path(), dir.path(), "test-model");
        let first = agent(&server, dir.path());
        *first.mode.lock().unwrap() = PermissionMode::Auto;
        let mut handle = spawn_saving(first, store, Saved::default(), ()).await;
        let task = json!({ "task": TASK, "background": true }).to_string();
        let calls = [
            ("c1", "run_subagent", task.as_str()),
            (
                "c2",
                "run_command",
                r#"{"command":"sleep 30","background":true}"#,
            ),
            (
                "c3",
                "run_command",
                r#"{"command":"echo built","background":true}"#,
            ),
        ];
        respond(&server, tool_calls(&calls)).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(
            &server,
            reply(&["Late."]).set_delay(Duration::from_secs(30)),
        )
        .await;
        prompt(&mut handle, "go").await;
        assert!(matches!(
            next_event(&mut handle).await,
            Event::CommandFinished { id: 2, .. }
        ));

        let (mut handle, items) = restart(&server, (&root, &dir), handle).await;
        let lost = [
            Past::Event(Event::CommandLost {
                id: 1,
                command: "sleep 30".into(),
            }),
            Past::Event(Event::SubagentLost {
                id: 1,
                task: TASK.into(),
                worktree: None,
            }),
        ];
        assert_eq!(items[items.len() - 2..], lost);
        assert!(items.iter().any(|item| matches!(
            item,
            Past::Event(Event::CommandFinished { id: 2, output, .. }) if output == "built"
        )));

        // Not answered yet, they're still to be told after another restart.
        let (again, items) = restart(&server, (&root, &dir), handle).await;
        handle = again;
        assert_eq!(items.iter().filter(|item| lost.contains(item)).count(), 2);
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["Again."])).await;
        respond_to_subagent(&server, reply(&["Fine."])).await;
        let events = prompt(&mut handle, "and?").await;
        let gone = "was still running when axon closed, which stopped it. It may have done part \
            of its work.]";
        let notices = format!(
            "[Background command 2 (`echo built`) exited with code 0. Its last lines:\nbuilt]\n\n\
             [Background command 1 (`sleep 30`) {gone}\n\n\
             [Background subagent 1 (\"{TASK}\") {gone}\n\nand?"
        );
        let told = |sent: &[Value]| {
            let has = |messages: &&Value| {
                let messages = messages.as_array().unwrap();
                messages.iter().any(|m| m["content"] == notices.as_str())
            };
            sent.iter().filter(has).count()
        };
        assert_eq!(told(&sent_messages(&server).await), 2, "both its requests");
        assert!(events.contains(&Event::SubagentStarted {
            id: 2,
            call: 1,
            task: TASK.into(),
            agent: None,
            worktree: None,
        }));
        finished(&mut handle).await;

        // Heard, only the new one's report is told after the next restart.
        let (mut handle, _) = restart(&server, (&root, &dir), handle).await;
        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "so?").await;
        let sent = sent_messages(&server).await;
        let last = sent.last().unwrap().as_array().unwrap().last().unwrap();
        assert_eq!(
            last["content"],
            format!("[Background subagent 2 (\"{TASK}\") finished: Fine.]\n\nso?")
        );
    }

    #[tokio::test]
    async fn a_subagents_question_reaches_the_user_waiting_or_in_the_background() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let ask = tool_calls(&[("t1", "ask_user", r#"{"question":"Which port?"}"#)]);
        let answer = |id| Command::Answer {
            id,
            answer: Some("ttyUSB0".into()),
        };
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, ask.clone()).await;
        respond_to_subagent(&server, reply(&["Used ttyUSB0."])).await;
        prompt(&mut handle, "go").await;
        assert_eq!(
            next_event(&mut handle).await,
            Event::QuestionAsked {
                id: 2,
                question: "Which port?".into(),
                subagent: Some(1),
            }
        );
        handle.commands.send(answer(2)).await.unwrap();
        assert_eq!(finished(&mut handle).await, ("Used ttyUSB0.".into(), false));
        let (messages, _) = subagent_requests(&server).await;
        let heard = messages[1].as_array().unwrap().last().unwrap();
        assert_eq!(heard["content"], "ttyUSB0");

        // Waiting for it, the question comes in the turn.
        respond(&server, run_subagent()).await;
        respond(&server, reply(&["Ok."])).await;
        respond_to_subagent(&server, ask).await;
        respond_to_subagent(&server, reply(&["Used it."])).await;
        let events = prompt_replying(&mut handle, "again", |event| match event {
            Event::QuestionAsked {
                id, subagent: None, ..
            } => vec![answer(*id)],
            _ => vec![],
        })
        .await;
        assert!(events.contains(&Event::ToolCallFinished {
            id: 3,
            result: ToolResult::Output("Used it.".into()),
        }));
    }

    #[tokio::test]
    async fn stopping_a_background_subagent_drops_its_request() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = asking(&server, &dir, "make flash").await;
        next_event(&mut handle).await;

        call_then_ok(&server, "stop_subagent", r#"{"id":1}"#).await;
        prompt(&mut handle, "stop it").await;

        assert_eq!(finished(&mut handle).await, ("stopped".into(), true));
        assert!(quiet(&mut handle).await, "not asked again");
    }

    #[tokio::test]
    async fn a_mode_switched_to_auto_lets_a_background_subagent_write() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        let mut handle = spawn_started(agent).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(
            &server,
            tool_calls(&[("t1", "write_file", r#"{"path":"new.txt","content":"x"}"#)]),
        )
        .await;
        respond_to_subagent(&server, reply(&["Wrote it."])).await;

        prompt(&mut handle, "go").await;

        let Event::SubagentFinished { result, failed, .. } = next_event(&mut handle).await else {
            panic!("not the task's end");
        };
        assert_eq!((result.as_str(), failed), ("Wrote it.", false));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn a_background_subagent_whose_model_fails_reports_the_error() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(&server, client_error()).await;

        prompt(&mut handle, "go").await;

        let Event::SubagentFinished { result, failed, .. } = next_event(&mut handle).await else {
            panic!("not the task's end");
        };
        assert!(failed);
        assert!(!result.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ending_the_session_stops_its_background_subagents() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        let mut handle = spawn_started(agent).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(
            &server,
            tool_calls(&[(
                "t1",
                "run_command",
                r#"{"command":"sleep 1 && touch done"}"#,
            )]),
        )
        .await;

        prompt(&mut handle, "go").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(handle);
        tokio::time::sleep(Duration::from_millis(1500)).await;

        assert!(!dir.path().join("done").exists());
    }

    /// The tool output the conversation's request `n` ends with.
    async fn last_output(server: &MockServer, n: usize) -> Value {
        let sent = sent_messages(server).await;
        let conversation: Vec<&Value> = sent
            .iter()
            .filter(|messages| {
                !messages.as_array().unwrap().iter().any(|m| {
                    m["content"]
                        .as_str()
                        .is_some_and(|text| text == TASK && m["role"] == "user")
                })
            })
            .collect();
        conversation[n].as_array().unwrap().last().unwrap()["content"].clone()
    }

    #[tokio::test]
    async fn the_turn_waits_for_a_subagents_report_and_goes_on_with_it() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, run_subagent()).await;
        respond(&server, reply(&["It's 9 GB."])).await;
        respond_to_subagent(
            &server,
            reply(&["9 of 32 GB free."]).set_delay(Duration::from_millis(300)),
        )
        .await;

        let events = prompt(&mut handle, "how much memory is free?").await;

        assert_eq!(
            events[1..],
            [
                Event::ToolCallFinished {
                    id: 1,
                    result: ToolResult::Output("9 of 32 GB free.".into()),
                },
                delta("It's 9 GB."),
                end(StopReason::EndTurn),
            ]
        );
        assert_eq!(last_output(&server, 1).await, "9 of 32 GB free.");
        let (messages, tools) = subagent_requests(&server).await;
        assert_eq!(messages[0], json!([{"role": "user", "content": TASK}]));
        assert!(tools.contains(&"write_file".to_string()));
        assert!(!tools.contains(&"run_subagent".to_string()));
        // No notice comes later: the report came back already.
        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "thanks").await;
        assert_eq!(last_output(&server, 2).await, "thanks");
    }

    #[tokio::test]
    async fn a_subagents_write_asks_the_user_and_runs_once_approved() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, run_subagent()).await;
        respond(&server, reply(&["Done."])).await;
        respond_to_subagent(
            &server,
            tool_calls(&[("t1", "write_file", r#"{"path":"notes.md","content":"x"}"#)]),
        )
        .await;
        respond_to_subagent(&server, reply(&["Wrote notes.md."])).await;

        let events = prompt_answering(&mut handle, "write notes", Some(true)).await;

        assert_eq!(
            events[1],
            Event::ApprovalRequested {
                id: 2, // after the session's call 1: ids are shared
                change: Change::WriteFile {
                    path: "notes.md".into(),
                    old_text: None,
                    new_text: "x".into(),
                },
                always: vec!["write_file(notes.md)".into()],
                subagent: None,
            }
        );
        assert_eq!(
            events[2],
            Event::ToolCallFinished {
                id: 1,
                result: ToolResult::Output("Wrote notes.md.".into()),
            }
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.md")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn rejecting_a_subagents_call_ends_the_turn_and_a_reason_lets_it_go_on() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        let write = tool_calls(&[("t1", "write_file", r#"{"path":"notes.md","content":"x"}"#)]);
        respond(&server, run_subagent()).await;
        respond_to_subagent(&server, write.clone()).await;

        let events = prompt_answering(&mut handle, "write notes", Some(false)).await;

        assert_eq!(
            events[events.len() - 2..],
            [
                Event::ToolCallFinished {
                    id: 1,
                    result: ToolResult::Rejected,
                },
                end(StopReason::EndTurn),
            ]
        );
        assert!(!dir.path().join("notes.md").exists());

        // With a reason, the subagent hears it and goes on.
        respond(&server, run_subagent()).await;
        respond(&server, reply(&["Ok."])).await;
        respond_to_subagent(&server, write).await;
        respond_to_subagent(&server, reply(&["Didn't write it: not wanted."])).await;
        let events = prompt_replying(&mut handle, "write notes", |event| match event {
            Event::ApprovalRequested { id, .. } => vec![Command::Approval {
                id: *id,
                approve: false,
                reason: Some("not wanted".into()),
                always: false,
            }],
            _ => vec![],
        })
        .await;
        assert!(events.contains(&Event::ToolCallFinished {
            id: 3,
            result: ToolResult::Output("Didn't write it: not wanted.".into()),
        }));
    }

    #[tokio::test]
    async fn a_failed_subagent_fails_the_call_and_cancelling_stops_one() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, run_subagent()).await;
        respond(&server, reply(&["It failed."])).await;
        respond_to_subagent(&server, client_error()).await;

        let events = prompt(&mut handle, "go").await;
        let Event::ToolCallFinished {
            result: ToolResult::Failed(error),
            ..
        } = &events[1]
        else {
            panic!("{events:?}");
        };
        assert!(error.starts_with("the subagent "), "{error}");

        respond(&server, run_subagent()).await;
        respond_to_subagent(&server, reply(&["late"]).set_delay(Duration::from_secs(5))).await;
        let started = std::time::Instant::now();
        let events = prompt_replying(&mut handle, "go", |event| match event {
            Event::ToolCallStarted { .. } => vec![Command::Cancel],
            _ => vec![],
        })
        .await;
        assert_eq!(events.last(), Some(&end(StopReason::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_subagent_cant_start_subagents() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        let background = agent.for_subagent();
        let tools: Vec<&str> = background.tools.iter().map(crate::tools::name).collect();
        assert!(!tools.contains(&"run_subagent"), "one level deep");
    }

    /// The model calls `tool` with `args`, then says "Ok." once it has the result.
    async fn call_then_ok(server: &MockServer, tool: &str, args: &str) {
        respond(server, tool_calls(&[("s1", tool, args)])).await;
        respond(server, reply(&["Ok."])).await;
    }

    #[tokio::test]
    async fn status_shows_a_running_subagents_plan_and_latest_step_then_how_it_ended() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "milk\n").unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        let plan = r#"{"steps":[{"step":"look","status":"completed"},{"step":"report","status":"in_progress"}]}"#;
        respond_to_subagent(
            &server,
            tool_calls(&[
                ("t1", "update_plan", plan),
                ("t2", "read_file", r#"{"path":"notes.txt"}"#),
            ]),
        )
        .await;
        respond_to_subagent(
            &server,
            reply(&["Milk."]).set_delay(Duration::from_millis(1500)),
        )
        .await;
        prompt(&mut handle, "go").await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        call_then_ok(&server, "subagent_status", r#"{"id":1}"#).await;
        prompt(&mut handle, "how's it going?").await;
        assert_eq!(
            last_output(&server, 3).await,
            format!(
                "Background subagent 1 (\"{TASK}\") running for 0s.\nPlan:\n[x] look\n\
                 [~] report\nLatest step: read_file `notes.txt` · done."
            )
        );

        assert!(matches!(
            next_event(&mut handle).await,
            Event::SubagentFinished { stopped: false, .. }
        ));
        call_then_ok(&server, "subagent_status", r#"{"id":1}"#).await;
        prompt(&mut handle, "and now?").await;
        assert_eq!(
            last_output(&server, 5).await,
            format!("Background subagent 1 (\"{TASK}\") finished after 1s. Its report:\nMilk.")
        );

        call_then_ok(&server, "subagent_status", r#"{"id":9}"#).await;
        prompt(&mut handle, "and 9?").await;
        assert_eq!(
            last_output(&server, 7).await,
            "error: no background subagent 9"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_a_subagent_ends_it_without_a_notice_and_the_frontend_hears_it() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        let mut handle = spawn_started(agent).await;
        respond(&server, start_in_background()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_subagent(
            &server,
            tool_calls(&[("t1", "run_command", r#"{"command":"sleep 5"}"#)]),
        )
        .await;
        prompt(&mut handle, "go").await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        call_then_ok(&server, "stop_subagent", r#"{"id":1}"#).await;
        let started = std::time::Instant::now();
        prompt(&mut handle, "stop it").await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the command was killed"
        );
        let stopped = last_output(&server, 3).await;
        assert!(
            stopped
                .as_str()
                .unwrap()
                .starts_with(&format!("Stopped background subagent 1 (\"{TASK}\") after 0s.\nLatest step: run_command `sleep 5`")),
            "{stopped}"
        );
        assert_eq!(
            next_event(&mut handle).await,
            Event::SubagentFinished {
                id: 1,
                call: 1,
                task: TASK.into(),
                result: "stopped".into(),
                failed: true,
                stopped: true,
            }
        );

        // No notice: the model stopped it. Stopping it again says it had ended.
        call_then_ok(&server, "stop_subagent", r#"{"id":1}"#).await;
        prompt(&mut handle, "stop it again").await;
        // The prompt goes alone, with no notice before it.
        assert_eq!(last_output(&server, 4).await, "stop it again");
        let again = last_output(&server, 5).await;
        assert!(
            again
                .as_str()
                .unwrap()
                .ends_with("It had ended before it could be stopped."),
            "{again}"
        );
    }

    #[tokio::test]
    async fn a_subagent_shares_the_sessions_mode_and_rules() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        let task = agent.for_subagent();
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        assert_eq!(*task.mode.lock().unwrap(), PermissionMode::Auto);
        assert!(Arc::ptr_eq(&agent.added, &task.added));
        assert!(task.system.ends_with(SUBAGENT_PROMPT));
    }

    #[test]
    fn a_notice_shows_the_instructions_first_line_and_cuts_a_long_result() {
        let finished = Finished {
            id: 2,
            call: 7,
            task: "Check the memory.\nUse system_info.".into(),
            result: "9 of 32 GB free".into(),
            failed: false,
            stopped: false,
        };
        assert_eq!(
            finished.notice().unwrap(),
            "[Background subagent 2 (\"Check the memory.…\") finished: 9 of 32 GB free]"
        );
        let failed = Finished {
            result: "server down".into(),
            failed: true,
            ..finished
        };
        assert!(failed.notice().unwrap().ends_with("failed: server down]"));
        let stopped = Finished {
            stopped: true,
            ..failed
        };
        assert_eq!(stopped.notice(), None, "the model stopped it");

        let long = "x".repeat(200);
        assert_eq!(short(&long), format!("{}…", "x".repeat(TASK_CHARS)));
        let result = "é".repeat(RESULT_HEAD);
        let cut = cut(&result);
        assert!(cut.contains("bytes cut"));
        assert!(cut.len() < result.len());
    }
}
