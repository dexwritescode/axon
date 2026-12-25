//! Subagents: an instruction run by an agent of its own, with a fresh
//! context. The calling turn waits for its report, or, in the background,
//! the conversation goes on and the report reaches the session when it ends.

use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use async_openai::types::chat::ChatCompletionRequestMessage;
use axon_protocol::{Event, StopReason};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::message::Message;
use crate::session::EVENT_BUFFER;
use crate::turn::{Agent, Answer, REJECTED};

/// The characters of a subagent's instruction a notice repeats.
const TASK_CHARS: usize = 80;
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

/// A background subagent that ended.
#[derive(Debug, PartialEq)]
pub(crate) struct Finished {
    id: u64,
    call: u64,
    task: String,
    result: String,
    failed: bool,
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
        }
    }

    /// What the model is told, before the next prompt.
    pub(crate) fn notice(&self) -> String {
        let ended = if self.failed { "failed" } else { "finished" };
        format!(
            "[Background subagent {} (\"{}\") {ended}: {}]",
            self.id,
            short(&self.task),
            cut(&self.result)
        )
    }
}

impl Subagents {
    /// Run `task` with `agent` in the background, for tool call `call`; its
    /// number. When it ends, it goes to the receiver. Nobody can answer its
    /// approvals, so a call that would ask is refused.
    pub(crate) fn start(&self, agent: Agent, task: String, call: u64) -> u64 {
        let id = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        let (stop, finished) = (self.stop.clone(), self.finished.clone());
        tokio::spawn(async move {
            let (result, failed) = match run(&agent, &task, &stop, None, None).await {
                Ended::Report(report) => (report, false),
                Ended::Failed(error) => (error, true),
                Ended::Rejected => unreachable!("nobody is asked"),
            };
            if stop.is_cancelled() {
                return; // the session ended; nobody to tell
            }
            let _ = finished.send(Finished {
                id,
                call,
                task,
                result,
                failed,
            });
        });
        id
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
/// call that would ask is refused. Its other steps aren't shown.
///
/// Boxed, with its type spelled out: it runs a turn, which can run it again
/// from a tool call.
pub(crate) fn run<'a>(
    agent: &'a Agent,
    task: &'a str,
    cancel: &'a CancellationToken,
    answers: Option<&'a mut mpsc::UnboundedReceiver<Answer>>,
    shown: Option<&'a mpsc::Sender<Event>>,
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
        };
        assert_eq!(
            finished.notice(),
            "[Background subagent 2 (\"Check the memory.…\") finished: 9 of 32 GB free]"
        );
        let failed = Finished {
            result: "server down".into(),
            failed: true,
            ..finished
        };
        assert!(failed.notice().ends_with("failed: server down]"));

        let long = "x".repeat(200);
        assert_eq!(short(&long), format!("{}…", "x".repeat(TASK_CHARS)));
        let result = "é".repeat(RESULT_HEAD);
        let cut = cut(&result);
        assert!(cut.contains("bytes cut"));
        assert!(cut.len() < result.len());
    }
}
