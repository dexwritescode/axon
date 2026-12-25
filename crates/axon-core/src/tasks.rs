//! Background tasks: an instruction run by an agent of its own while the
//! conversation goes on; its result reaches the session when it ends.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use axon_protocol::{Event, StopReason};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::message::Message;
use crate::session::EVENT_BUFFER;
use crate::turn::Agent;

/// The characters of a task's instruction a notice repeats.
const TASK_CHARS: usize = 80;
/// The bytes of a result a notice keeps, from its start and from its end.
const RESULT_HEAD: usize = 8 * 1024;
const RESULT_TAIL: usize = 4 * 1024;

/// The line added to a task's system prompt.
pub(crate) const TASK_PROMPT: &str = "You are running a background task the user handed off. \
    The user doesn't see your steps and you can't ask them anything, so work it out on your own. \
    Your last reply is your result: say briefly what you found or did, and what went wrong if \
    anything did.";

/// A session's background tasks. Dropping it stops those still running.
pub(crate) struct Tasks {
    last: AtomicU64,
    finished: mpsc::UnboundedSender<Finished>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<Finished>>>,
    /// Fires when the session ends.
    stop: CancellationToken,
}

impl Default for Tasks {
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

impl Drop for Tasks {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// A background task that ended.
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
        Event::TaskFinished {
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
            "[Background task {} (\"{}\") {ended}: {}]",
            self.id,
            short(&self.task),
            cut(&self.result)
        )
    }
}

impl Tasks {
    /// Run `task` with `agent`, for tool call `call`; its number. When it
    /// ends, it goes to the receiver.
    pub(crate) fn start(&self, agent: Agent, task: String, call: u64) -> u64 {
        let id = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        let (stop, finished) = (self.stop.clone(), self.finished.clone());
        tokio::spawn(async move {
            let (result, failed) = run(&agent, &task, &stop).await;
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

    /// Where tasks that ended arrive; there is one, for the session to take.
    pub(crate) fn receiver(&self) -> Option<mpsc::UnboundedReceiver<Finished>> {
        self.receiver.lock().expect("receiver lock").take()
    }
}

/// Run `task` to its end: the result, and whether it failed.
async fn run(agent: &Agent, task: &str, stop: &CancellationToken) -> (String, bool) {
    let mut history: Vec<Message> = vec![
        async_openai::types::chat::ChatCompletionRequestMessage::User(task.to_string().into())
            .into(),
    ];
    // Its steps aren't shown: the events go nowhere.
    let (events, mut shown) = mpsc::channel(EVENT_BUFFER);
    let turn = async {
        let mut last_call = 0;
        let mut compacted = None;
        let stop_reason = agent
            .turn(
                &mut history,
                &events,
                None,
                &mut last_call,
                stop,
                &mut compacted,
            )
            .await;
        drop(events);
        stop_reason
    };
    let drain = async { while shown.recv().await.is_some() {} };
    let (stop_reason, ()) = tokio::join!(turn, drain);
    let reply = history.last().and_then(Message::assistant_text);
    match stop_reason {
        Ok(StopReason::EndTurn) => match reply {
            Some(text) if !text.trim().is_empty() => (text.trim().to_string(), false),
            _ => ("it ended without a reply".into(), true),
        },
        Ok(StopReason::MaxTurnRequests) => (
            "it reached the limit of model requests per prompt before finishing".into(),
            true,
        ),
        Ok(StopReason::MaxTokens) => (
            "the model's reply was cut off at the token limit".into(),
            true,
        ),
        Ok(StopReason::Cancelled) => ("cancelled".into(), true),
        Err(e) => (format!("{e:#}"), true),
    }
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
        agent, client_error, delta, end, prompt, reply, respond, sent_messages, spawn_started,
        tool_calls,
    };
    use axon_protocol::{PermissionMode, SessionHandle, ToolResult};
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TASK: &str = "Check the system memory.";

    /// Answer the next request of a background task with `response`, ahead
    /// of the conversation's.
    async fn respond_to_task(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("background task the user handed off"))
            .respond_with(response)
            .up_to_n_times(1)
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// The requests a background task sent, their messages after the system
    /// prompt, and the tools offered in the first.
    async fn task_requests(server: &MockServer) -> (Vec<Value>, Vec<String>) {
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
                    .contains(TASK_PROMPT)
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

    fn start_task() -> ResponseTemplate {
        let args = json!({ "task": TASK }).to_string();
        tool_calls(&[("c1", "start_task", &args)])
    }

    const STARTED: &str = "Started background task 1. You'll be told its result before \
        the user's next message after it ends.";

    #[tokio::test]
    async fn a_task_runs_on_its_own_and_the_next_prompt_hears_its_result_once() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_task()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_task(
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
            Event::TaskFinished {
                id: 1,
                call: 1,
                task: TASK.into(),
                result: "9 of 32 GB free.".into(),
                failed: false,
            }
        );
        // Its request: the profile's prompt with the task's line, the task,
        // and no tasks of its own or questions.
        let (messages, tools) = task_requests(&server).await;
        assert_eq!(messages[0], json!([{"role": "user", "content": TASK}]));
        for gone in ["start_task", "ask_user", "command_output", "stop_command"] {
            assert!(!tools.contains(&gone.to_string()), "{gone}");
        }
        assert!(tools.contains(&"read_file".to_string()));

        respond(&server, reply(&["9 GB free."])).await;
        prompt(&mut handle, "and?").await;
        let sent = sent_messages(&server).await;
        let last = |sent: &Value| sent.as_array().unwrap().last().unwrap()["content"].clone();
        assert_eq!(
            last(&sent[3]),
            format!("[Background task 1 (\"{TASK}\") finished: 9 of 32 GB free.]\n\nand?")
        );

        respond(&server, reply(&["Ok."])).await;
        prompt(&mut handle, "thanks").await;
        assert_eq!(last(&sent_messages(&server).await[4]), "thanks");
    }

    #[tokio::test]
    async fn a_task_that_ends_during_a_turn_is_reported_after_it() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_task()).await;
        respond(
            &server,
            reply(&["On it."]).set_delay(Duration::from_millis(500)),
        )
        .await;
        respond_to_task(&server, reply(&["Done."])).await;

        let events = prompt(&mut handle, "go").await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::TaskFinished { .. })),
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert!(matches!(
            next_event(&mut handle).await,
            Event::TaskFinished {
                id: 1,
                failed: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_task_runs_what_needs_no_asking_and_is_refused_the_rest() {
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
        respond(&server, start_task()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_task(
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
        respond_to_task(&server, reply(&["Read it; couldn't write."])).await;

        let events = prompt(&mut handle, "go").await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ApprovalRequested { .. })),
            "{events:?}"
        );
        let Event::TaskFinished { result, .. } = next_event(&mut handle).await else {
            panic!("not the task's end");
        };
        assert_eq!(result, "Read it; couldn't write.");

        let (messages, _) = task_requests(&server).await;
        let outputs: Vec<&str> = messages[1].as_array().unwrap()[2..]
            .iter()
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert!(outputs[0].contains("remember the milk"), "{outputs:?}");
        assert_eq!(
            outputs[1..],
            [
                "error: needs approval, which a background task can't ask for; do it another \
                 way or say so in your result",
                "error: denied by the rule run_command(git push*); it won't run, so do it \
                 another way or ask the user",
                "error: background commands can't be started here; run it without background",
            ]
        );
        assert!(!dir.path().join("new.txt").exists());
    }

    #[tokio::test]
    async fn a_mode_switched_to_auto_lets_a_task_write() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        let mut handle = spawn_started(agent).await;
        respond(&server, start_task()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_task(
            &server,
            tool_calls(&[("t1", "write_file", r#"{"path":"new.txt","content":"x"}"#)]),
        )
        .await;
        respond_to_task(&server, reply(&["Wrote it."])).await;

        prompt(&mut handle, "go").await;

        let Event::TaskFinished { result, failed, .. } = next_event(&mut handle).await else {
            panic!("not the task's end");
        };
        assert_eq!((result.as_str(), failed), ("Wrote it.", false));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn a_task_whose_model_fails_reports_the_error() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let mut handle = spawn_started(agent(&server, dir.path())).await;
        respond(&server, start_task()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_task(&server, client_error()).await;

        prompt(&mut handle, "go").await;

        let Event::TaskFinished { result, failed, .. } = next_event(&mut handle).await else {
            panic!("not the task's end");
        };
        assert!(failed);
        assert!(!result.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ending_the_session_stops_its_tasks() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        let mut handle = spawn_started(agent).await;
        respond(&server, start_task()).await;
        respond(&server, reply(&["On it."])).await;
        respond_to_task(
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

    #[tokio::test]
    async fn a_task_shares_the_sessions_mode_and_rules() {
        let server = MockServer::start().await;
        let dir = TempDir::new().unwrap();
        let agent = agent(&server, dir.path());
        let task = agent.for_task();
        *agent.mode.lock().unwrap() = PermissionMode::Auto;
        assert_eq!(*task.mode.lock().unwrap(), PermissionMode::Auto);
        assert!(Arc::ptr_eq(&agent.added, &task.added));
        assert!(task.system.ends_with(TASK_PROMPT));
    }

    #[test]
    fn a_notice_shows_the_tasks_first_line_and_cuts_a_long_result() {
        let finished = Finished {
            id: 2,
            call: 7,
            task: "Check the memory.\nUse system_info.".into(),
            result: "9 of 32 GB free".into(),
            failed: false,
        };
        assert_eq!(
            finished.notice(),
            "[Background task 2 (\"Check the memory.…\") finished: 9 of 32 GB free]"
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
