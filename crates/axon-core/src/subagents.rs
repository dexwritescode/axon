//! Subagents: an instruction run by an agent of its own, with a fresh
//! context. The calling turn waits for its report, or, in the background,
//! the conversation goes on and the report reaches the session when it ends.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_openai::types::chat::ChatCompletionRequestMessage;
use axon_protocol::{Event, Step, StepStatus, StopReason, ToolResult};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::background::duration;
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

/// The line added to a subagent's system prompt.
pub(crate) const SUBAGENT_PROMPT: &str = "You are a subagent: another agent handed you this \
    task, and your last reply goes back to it, not to the user. You can't ask the user anything, \
    so work it out on your own. End with a report of what you found or did, in full, with file \
    paths and line numbers where they help, and what went wrong if anything did.";

/// A session's subagents running in the background. Dropping it stops them.
pub(crate) struct Subagents {
    last: AtomicU64,
    started: Mutex<BTreeMap<u64, Arc<Running>>>,
    finished: mpsc::UnboundedSender<Finished>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<Finished>>>,
    /// Fires when the session ends.
    stop: CancellationToken,
}

impl Default for Subagents {
    fn default() -> Self {
        let (finished, receiver) = mpsc::unbounded_channel();
        Self {
            last: AtomicU64::new(0),
            started: Mutex::default(),
            finished,
            receiver: Mutex::new(Some(receiver)),
            stop: CancellationToken::new(),
        }
    }
}

impl Drop for Subagents {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// A background subagent the session started, running or ended.
struct Running {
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
    took: std::time::Duration,
}

enum How {
    Report(String),
    Failed(String),
    Stopped,
}

/// A subagent's plan and latest step, as its events tell them.
#[derive(Default)]
pub(crate) struct Progress {
    plan: Vec<Step>,
    latest: Option<Latest>,
}

enum Latest {
    /// A tool call: what it is, when it started, and how it ended.
    Tool {
        what: String,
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
                    since: Instant::now(),
                    ended: None,
                })
            }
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
                since,
                ended: None,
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
        if self.stopped {
            return None;
        }
        let ended = if self.failed { "failed" } else { "finished" };
        Some(format!(
            "[Background subagent {} (\"{}\") {ended}: {}]",
            self.id,
            short(&self.task),
            cut(&self.result)
        ))
    }
}

impl Subagents {
    /// Run `task` with `agent` in the background, for tool call `call`; its
    /// number. When it ends, it goes to the receiver. Nobody can answer its
    /// approvals, so a call that would ask is refused.
    pub(crate) fn start(&self, agent: Agent, task: String, call: u64) -> u64 {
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
        let (session, finished) = (self.stop.clone(), self.finished.clone());
        tokio::spawn(async move {
            let _done = running.done.clone().drop_guard();
            let ended = run(
                &agent,
                &task,
                &running.stop,
                None,
                None,
                Some(&running.progress),
            )
            .await;
            if session.is_cancelled() {
                return; // the session ended; nobody to tell
            }
            let stopped = running.stop.is_cancelled();
            let (how, result, failed) = match ended {
                _ if stopped => (How::Stopped, "stopped".to_string(), true),
                Ended::Report(report) => (How::Report(report.clone()), report, false),
                Ended::Failed(error) => (How::Failed(error.clone()), error, true),
                Ended::Rejected => unreachable!("nobody is asked"),
            };
            let took = running.started.elapsed();
            *running.ended.lock().expect("ended lock") = Some(End { how, took });
            let _ = finished.send(Finished {
                id,
                call,
                task,
                result,
                failed,
                stopped,
            });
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
            Some(End { how, took }) => ended(&name, how, *took, &progress),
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
        let End { how, took } = ended.as_ref().ok_or("the session is ending")?;
        Ok(match how {
            How::Stopped if !before => format!(
                "Stopped background subagent {id} (\"{}\") after {}.\n{progress}",
                short(&running.task),
                duration(*took)
            ),
            how => format!(
                "{} It had ended before it could be stopped.",
                self::ended(&name, how, *took, &progress)
            ),
        })
    }

    /// Where background subagents that ended arrive; there is one, for the
    /// session to take.
    pub(crate) fn receiver(&self) -> Option<mpsc::UnboundedReceiver<Finished>> {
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
    /// The user rejected one of its calls without a reason: they want to
    /// step in, so the calling turn ends too.
    Rejected,
}

/// Run `task` with `agent` to its end. Its approval requests (and the rules
/// "always" adds) go to `shown`, answered on `answers`; without `answers`, a
/// call that would ask is refused. Its other steps aren't shown, but go to
/// `progress` if given.
///
/// Boxed, with its type spelled out: it runs a turn, which can run it again
/// from a tool call.
pub(crate) fn run<'a>(
    agent: &'a Agent,
    task: &'a str,
    cancel: &'a CancellationToken,
    answers: Option<&'a mut mpsc::UnboundedReceiver<Answer>>,
    shown: Option<&'a mpsc::Sender<Event>>,
    progress: Option<&'a Mutex<Progress>>,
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
                if let Some(progress) = progress {
                    progress.lock().expect("progress lock").saw(&event);
                }
                if let Some(shown) = shown
                    && matches!(
                        event,
                        Event::ApprovalRequested { .. } | Event::RuleAdded { .. }
                    )
                {
                    let _ = shown.send(event).await;
                }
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

/// How a background subagent named `name` ended, after `took`, with its
/// progress for one that was stopped.
fn ended(name: &str, how: &How, took: std::time::Duration, progress: &str) -> String {
    let took = duration(took);
    match how {
        How::Report(report) => format!("{name} finished after {took}. Its report:\n{report}"),
        How::Failed(why) => format!("{name} failed after {took}: {why}"),
        How::Stopped => format!("{name} was stopped after {took}.\n{progress}"),
    }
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
    use crate::permissions::Permissions;
    use crate::test_support::{
        agent, client_error, delta, end, prompt, prompt_answering, prompt_replying, reply, respond,
        sent_messages, spawn_started, tool_calls,
    };
    use axon_protocol::{Change, Command, PermissionMode, SessionHandle, ToolResult};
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
        // and no tasks of its own or questions.
        let (messages, tools) = subagent_requests(&server).await;
        assert_eq!(messages[0], json!([{"role": "user", "content": TASK}]));
        for gone in ["run_subagent", "ask_user", "command_output", "stop_command"] {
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

    #[tokio::test]
    async fn a_background_subagent_runs_what_needs_no_asking_and_is_refused_the_rest() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "remember the milk\n").unwrap();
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
                ("t1", "read_file", r#"{"path":"notes.txt"}"#),
                ("t2", "write_file", r#"{"path":"new.txt","content":"x"}"#),
                ("t3", "run_command", r#"{"command":"git push"}"#),
                (
                    "t4",
                    "run_command",
                    r#"{"command":"echo hi","background":true}"#,
                ),
            ]),
        )
        .await;
        respond_to_subagent(&server, reply(&["Read it; couldn't write."])).await;

        let events = prompt(&mut handle, "go").await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ApprovalRequested { .. })),
            "{events:?}"
        );
        let Event::SubagentFinished { result, .. } = next_event(&mut handle).await else {
            panic!("not the task's end");
        };
        assert_eq!(result, "Read it; couldn't write.");

        let (messages, _) = subagent_requests(&server).await;
        let outputs: Vec<&str> = messages[1].as_array().unwrap()[2..]
            .iter()
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert!(outputs[0].contains("remember the milk"), "{outputs:?}");
        assert_eq!(
            outputs[1..],
            [
                "error: needs approval, which a background subagent can't ask for; do it \
                 another way or say so in your report",
                "error: denied by the rule run_command(git push*); it won't run, so do it \
                 another way or ask the user",
                "error: background commands can't be started here; run it without background",
            ]
        );
        assert!(!dir.path().join("new.txt").exists());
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
