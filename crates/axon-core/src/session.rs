//! One conversation: a task that owns the history and runs a turn per prompt.

use std::collections::VecDeque;
use std::pin::pin;

use anyhow::Result;
use async_openai::types::chat::ChatCompletionRequestMessage;
use axon_protocol::{Command, Event, Past, SessionHandle, StopReason};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::compact::{Plan, Summary, has_exchange};
use crate::mcp::Started;
use crate::message::Message;
use crate::restart::{self, Restart};
use crate::store::{Saved, Store, Turn};
use crate::subagents::{Ask, News};
use crate::turn::{Agent, Answer};

const COMMAND_BUFFER: usize = 16;
pub(crate) const EVENT_BUFFER: usize = 64;

/// Start a session task that saves to `store`, going on from `saved`, and
/// return the frontend's end of it. The task first asks for the context
/// limit and waits for `mcp`, the MCP servers starting.
pub(crate) fn spawn(
    agent: Agent,
    mcp: impl Future<Output = Started> + Send + 'static,
    store: Store,
    saved: Saved,
) -> SessionHandle {
    let (commands, command_rx) = mpsc::channel(COMMAND_BUFFER);
    let (event_tx, events) = mpsc::channel(EVENT_BUFFER);
    let id = store.id();
    tokio::spawn(run(agent, mcp, store, saved, command_rx, event_tx));
    SessionHandle {
        id,
        commands,
        events,
    }
}

/// Runs until the frontend drops its command sender or its event receiver.
async fn run(
    mut agent: Agent,
    mcp: impl Future<Output = Started> + Send,
    mut store: Store,
    mut saved: Saved,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) {
    let (_, started) = tokio::join!(agent.context.ask(), mcp);
    agent.tools.extend(started.schemas);
    agent.mcp = std::sync::Arc::new(started.mcp);
    let tokens = agent.context.limit();
    if events.send(Event::ContextLimit { tokens }).await.is_err() {
        return;
    }
    let tokens = agent.size(&saved.history);
    if events.send(Event::ContextUsed { tokens }).await.is_err() {
        return;
    }
    let mode = *agent.mode.lock().expect("mode lock");
    if events.send(Event::ModeChanged { mode }).await.is_err() {
        return;
    }
    // A resumed session goes on with the plan it last had.
    let steps = saved.past.iter().rev().find_map(|item| match item {
        Past::Event(Event::Plan { steps }) => Some(steps.clone()),
        _ => None,
    });
    if let Some(steps) = steps {
        *agent.plan.lock().expect("plan lock") = steps;
    }
    // And with the rules the user added with "always".
    for item in &saved.past {
        if let Past::Event(Event::RuleAdded { rule, agent: name }) = item
            && let Ok(rule) = rule.parse()
        {
            match name {
                Some(name) => agent.agents.allow(name, rule),
                None => agent.added.lock().expect("added lock").push(rule),
            }
        }
    }
    // Its background commands and subagents were stopped when axon closed.
    // Saved, so they're told once.
    let found = Restart::of(&saved.past);
    agent.background.number_after(found.last_command);
    agent.subagents.number_after(found.last_subagent);
    agent.subagents.show_steps(&events);
    let mut unsaved = None;
    if !found.lost.is_empty() {
        unsaved = save(&mut store, found.lost.clone());
        saved.past.extend(found.lost.into_iter().map(Past::Event));
    }
    // Background commands and subagents that ended since the last prompt,
    // for the model.
    let mut notices = restart::unheard(&saved.past);
    if !saved.past.is_empty() {
        let items = saved.past;
        if events.send(Event::History { items }).await.is_err() {
            return;
        }
    }
    if let Some(error) = unsaved
        && events.send(error).await.is_err()
    {
        return;
    }
    for message in started.errors {
        if events.send(Event::Error { message }).await.is_err() {
            return;
        }
    }

    let mut history = saved.history;
    let mut finished = agent.background.receiver().expect("the session's receiver");
    let mut subagents = agent.subagents.receiver().expect("the session's receiver");
    // What background subagents ask the user, oldest first. The first one is
    // `out` once the frontend has it; a turn withdraws it, and it's sent
    // again after.
    let mut asks: VecDeque<Ask> = VecDeque::new();
    let mut out = false;

    loop {
        if !out {
            asks.retain(Ask::waits);
        }
        // Between turns only: what comes during a turn is told after it.
        let command = tokio::select! {
            biased;
            Some(id) = finished.recv() => {
                if let Some(finished) = agent.background.finished(id) {
                    notices.extend(finished.notice());
                    if !tell(&mut store, &events, finished.event()).await {
                        return;
                    }
                }
                continue;
            }
            Some(news) = subagents.recv() => {
                let event = match news {
                    News::Asks(ask) => {
                        asks.push_back(ask);
                        continue;
                    }
                    News::Rule(event) => event,
                    News::Finished(finished) => {
                        notices.extend(finished.notice());
                        finished.event()
                    }
                };
                if !tell(&mut store, &events, event).await {
                    return;
                }
                continue;
            }
            command = commands.recv() => match command {
                Some(command) => command,
                None => return,
            },
            _ = std::future::ready(()), if !out && !asks.is_empty() => {
                out = true;
                if events.send(asks[0].event.clone()).await.is_err() {
                    return;
                }
                continue;
            }
        };
        if matches!(command, Command::Prompt { .. } | Command::Compact { .. }) {
            out = false;
        }
        match command {
            Command::Prompt { text } => {
                // The model may have been reloaded at another size since.
                if let Some(tokens) = agent.context.ask().await {
                    let tokens = Some(tokens);
                    if events.send(Event::ContextLimit { tokens }).await.is_err() {
                        return;
                    }
                }
                let mut record = Turn::new(text.clone());
                let before = history.len();
                let told = std::mem::take(&mut notices);
                let input = with_notices(&told, text);
                history.push(ChatCompletionRequestMessage::User(input.into()).into());
                let (result, compacted) = turn(
                    &agent,
                    agent.context.limit(),
                    &mut history,
                    &mut commands,
                    &events,
                    &mut record,
                )
                .await;
                // Compacted, the history is the summary pair, the messages
                // kept, then the prompt.
                let before = compacted
                    .as_ref()
                    .map_or(before, |summary| 2 + summary.kept);
                record.compacted = compacted;
                let mut ending = Vec::new();
                let stop = match result {
                    Ok(stop) => stop,
                    Err(e) => {
                        // What the turn did stays. With no reply at all, the
                        // prompt's message goes, so two user messages never
                        // follow each other, and with it the notices: keep
                        // them for the next prompt.
                        if history.len() == before + 1 {
                            history.truncate(before);
                            agent.forget_past(before);
                            notices = told;
                        }
                        ending.push(Event::Error {
                            message: format!("{e:#}"),
                        });
                        StopReason::EndTurn
                    }
                };
                record.messages = history[before..].to_vec();
                let tokens = agent.size(&history);
                ending.push(Event::ContextUsed { tokens });
                ending.push(Event::TurnEnded { stop });
                for event in &ending {
                    record.record(event);
                }
                if let Err(e) = store.append(record) {
                    let message = format!("could not save the session: {e:#}");
                    ending.insert(0, Event::Error { message });
                }
                for event in ending {
                    if events.send(event).await.is_err() {
                        return;
                    }
                }
            }
            Command::Compact { focus } => {
                if let Some(tokens) = agent.context.ask().await {
                    let tokens = Some(tokens);
                    if events.send(Event::ContextLimit { tokens }).await.is_err() {
                        return;
                    }
                }
                let cancel = CancellationToken::new();
                let mut frontend_open = true;
                let ending = {
                    let mut work = pin!(compact_now(
                        &agent,
                        &mut history,
                        focus,
                        &mut store,
                        &cancel
                    ));
                    // Served meanwhile as during a turn: Cancel stops it.
                    loop {
                        tokio::select! {
                            biased;
                            ending = &mut work => break ending,
                            command = commands.recv(), if frontend_open => match command {
                                Some(Command::Cancel) => cancel.cancel(),
                                Some(Command::Prompt { .. } | Command::Compact { .. }) => {
                                    let message = "a turn is already running".to_string();
                                    let _ = events.send(Event::Error { message }).await;
                                }
                                Some(Command::SetMode { mode }) => {
                                    let _ = events.send(agent.set_mode(mode)).await;
                                }
                                Some(Command::Approval { .. } | Command::Answer { .. }) => {}
                                None => {
                                    frontend_open = false;
                                    cancel.cancel();
                                }
                            },
                        }
                    }
                };
                if !frontend_open {
                    return;
                }
                for event in ending {
                    if events.send(event).await.is_err() {
                        return;
                    }
                }
            }
            Command::SetMode { mode } => {
                if events.send(agent.set_mode(mode)).await.is_err() {
                    return;
                }
            }
            Command::Approval {
                id,
                approve,
                reason,
                always,
            } => {
                let answer = Answer::approval(id, approve, reason, always);
                give(&mut asks, &mut out, answer);
            }
            Command::Answer { id, answer } => {
                give(&mut asks, &mut out, Answer::text(id, answer));
            }
            Command::Cancel => {}
        }
    }
}

/// Save `events`, which came between turns; the error to show if it fails.
fn save(store: &mut Store, events: Vec<Event>) -> Option<Event> {
    let e = store.append(Turn::between(events)).err()?;
    let message = format!("could not save the session: {e:#}");
    Some(Event::Error { message })
}

/// Save `event`, which came between turns, and send it to the frontend;
/// false if the frontend is gone.
async fn tell(store: &mut Store, events: &mpsc::Sender<Event>, event: Event) -> bool {
    let error = save(store, vec![event.clone()]);
    for event in std::iter::once(event).chain(error) {
        if events.send(event).await.is_err() {
            return false;
        }
    }
    true
}

/// Give `answer` to the first of `asks` if it's `out` and the one answered;
/// any other answer is an old one.
fn give(asks: &mut VecDeque<Ask>, out: &mut bool, answer: Answer) {
    if *out && let Some(ask) = asks.pop_front_if(|ask| ask.id == answer.id) {
        ask.answer(answer);
        *out = false;
    }
}

/// `/compact`: compact `history` now, keeping the last exchanges, and save
/// it. Returns the events to send: `Compacted` or an error, then
/// `ContextUsed` and `TurnEnded`, `Cancelled` if `cancel` stopped it.
async fn compact_now(
    agent: &Agent,
    history: &mut Vec<Message>,
    focus: Option<String>,
    store: &mut Store,
    cancel: &CancellationToken,
) -> Vec<Event> {
    let mut ending = Vec::new();
    if has_exchange(history) {
        let (sender, mut told) = mpsc::channel(EVENT_BUFFER);
        let plan = Plan {
            tail: 0,
            keep: agent.keep_exchanges,
            focus: focus.as_deref(),
        };
        let limit = agent.context.limit();
        let result = agent.compact(history, plan, limit, &sender, cancel).await;
        drop(sender);
        while let Ok(event) = told.try_recv() {
            ending.push(event);
        }
        match result {
            Ok(Some(summary)) => {
                if let Err(e) = store.append(Turn::compaction(summary, ending.clone())) {
                    let message = format!("could not save the session: {e:#}");
                    ending.push(Event::Error { message });
                }
            }
            // The failure is told already.
            Ok(None) => {}
            Err(e) => ending.push(Event::Error {
                message: format!("{e:#}"),
            }),
        }
    } else {
        let message = "nothing to compact yet".to_string();
        ending.push(Event::Error { message });
    }
    let tokens = agent.size(history);
    ending.push(Event::ContextUsed { tokens });
    let stop = if cancel.is_cancelled() {
        StopReason::Cancelled
    } else {
        StopReason::EndTurn
    };
    ending.push(Event::TurnEnded { stop });
    ending
}

/// The user message for prompt `text`: the notices of background commands
/// and tasks that ended first, then the prompt.
fn with_notices(notices: &[String], text: String) -> String {
    if notices.is_empty() {
        return text;
    }
    let mut input = notices.join("\n\n");
    input.push_str("\n\n");
    input.push_str(&text);
    input
}

/// Run a turn while still serving commands: `Cancel` stops it, approvals and
/// answers go to it, `SetMode` applies to its next calls, and a second
/// `Prompt` is refused. Its events go to the frontend
/// and into `record`. If the frontend goes away, the turn is cancelled.
/// First, a history near the context `limit` is compacted; the summary
/// comes back with how the turn ended.
async fn turn(
    agent: &Agent,
    limit: Option<u64>,
    history: &mut Vec<Message>,
    commands: &mut mpsc::Receiver<Command>,
    events: &mpsc::Sender<Event>,
    record: &mut Turn,
) -> (Result<StopReason>, Option<Summary>) {
    let cancel = CancellationToken::new();
    let (answer, mut answers) = mpsc::unbounded_channel();
    let (turn_events, mut from_turn) = mpsc::channel(EVENT_BUFFER);
    let mut turn = pin!(async {
        let mut compacted = match agent
            .compact_if_full(history, limit, &turn_events, &cancel)
            .await
        {
            Ok(compacted) => compacted,
            Err(e) => return (Err(e), None),
        };
        let stop = agent
            .turn(history, &turn_events, &mut answers, &cancel, &mut compacted)
            .await;
        (stop, compacted)
    });
    let mut frontend_open = true;
    loop {
        tokio::select! {
            biased;
            Some(event) = from_turn.recv() => {
                record.record(&event);
                if events.send(event).await.is_err() {
                    frontend_open = false;
                    cancel.cancel();
                }
            }
            result = &mut turn => {
                while let Ok(event) = from_turn.try_recv() {
                    record.record(&event);
                    let _ = events.send(event).await;
                }
                return result;
            }
            command = commands.recv(), if frontend_open => match command {
                Some(Command::Cancel) => cancel.cancel(),
                Some(Command::Approval {
                    id,
                    approve,
                    reason,
                    always,
                }) => {
                    let _ = answer.send(Answer::approval(id, approve, reason, always));
                }
                Some(Command::Answer { id, answer: text }) => {
                    let _ = answer.send(Answer::text(id, text));
                }
                // Not kept in the turn's record: a resumed session starts
                // in the configured mode.
                Some(Command::SetMode { mode }) => {
                    let _ = events.send(agent.set_mode(mode)).await;
                }
                Some(Command::Prompt { .. } | Command::Compact { .. }) => {
                    let message = "a turn is already running".to_string();
                    let _ = events.send(Event::Error { message }).await;
                }
                None => {
                    frontend_open = false;
                    cancel.cancel();
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::test_support::{
        agent, client_error, delta, end, prompt, prompt_answering, prompt_replying, reply,
        reply_using, respond, sent_messages, spawn_limited, spawn_saving, spawn_started,
        tool_calls,
    };
    use axon_protocol::{Past, PermissionMode, Resume};
    use serde_json::json;
    use std::path::Path;
    use std::time::Duration;
    use wiremock::matchers::body_string_contains;
    use wiremock::{Mock, MockServer};

    async fn session(server: &MockServer) -> SessionHandle {
        spawn_started(agent(server, Path::new("."))).await
    }

    #[tokio::test]
    async fn prompt_streams_deltas_then_ends_the_turn() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hello", ", world"])).await;
        let mut handle = session(&server).await;

        assert_eq!(
            prompt(&mut handle, "hi").await,
            [delta("Hello"), delta(", world"), end(StopReason::EndTurn)]
        );
    }

    #[tokio::test]
    async fn next_prompt_sends_the_previous_exchange() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hel", "lo"])).await;
        respond(&server, reply(&["Bye"])).await;
        let mut handle = session(&server).await;

        prompt(&mut handle, "hi").await;
        prompt(&mut handle, "bye").await;

        assert_eq!(
            sent_messages(&server).await[1],
            json!([
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "Hello"},
                {"role": "user", "content": "bye"}
            ])
        );
    }

    #[tokio::test]
    async fn session_stops_when_the_event_receiver_is_dropped() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hello"])).await;
        let SessionHandle {
            commands, events, ..
        } = session(&server).await;
        drop(events);

        commands
            .send(Command::Prompt { text: "hi".into() })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), commands.closed())
            .await
            .expect("session should stop");
    }

    #[tokio::test]
    async fn cancel_stops_a_turn_waiting_on_the_model_and_refuses_a_second_prompt() {
        let server = MockServer::start().await;
        respond(&server, reply(&["late"]).set_delay(Duration::from_secs(30))).await;
        // A cancelled request isn't counted as answered, so match the next one by its prompt.
        Mock::given(body_string_contains("after"))
            .respond_with(reply(&["next"]))
            .with_priority(1)
            .mount(&server)
            .await;
        let mut handle = session(&server).await;
        let send = |command| handle.commands.send(command);

        send(Command::Prompt {
            text: "slow".into(),
        })
        .await
        .unwrap();
        send(Command::Prompt {
            text: "again".into(),
        })
        .await
        .unwrap();
        send(Command::Cancel).await.unwrap();

        let events = tokio::time::timeout(Duration::from_secs(5), async {
            [handle.events.recv().await, handle.events.recv().await]
        })
        .await
        .expect("turn should stop without waiting for the model");
        assert_eq!(
            events,
            [
                Some(Event::Error {
                    message: "a turn is already running".into()
                }),
                Some(end(StopReason::Cancelled))
            ]
        );

        assert_eq!(
            prompt(&mut handle, "after").await,
            [delta("next"), end(StopReason::EndTurn)]
        );
        assert_eq!(
            sent_messages(&server).await.last().unwrap(),
            &json!([
                {"role": "user", "content": "slow"},
                {"role": "assistant", "content": ""},
                {"role": "user", "content": "after"}
            ])
        );
    }

    #[tokio::test]
    async fn dropping_the_command_sender_mid_turn_cancels_it_and_stops_the_session() {
        let server = MockServer::start().await;
        respond(&server, reply(&["late"]).set_delay(Duration::from_secs(30))).await;
        let SessionHandle {
            commands,
            mut events,
            ..
        } = session(&server).await;

        commands
            .send(Command::Prompt { text: "hi".into() })
            .await
            .unwrap();
        drop(commands);

        let events = tokio::time::timeout(Duration::from_secs(5), async {
            [events.recv().await, events.recv().await]
        })
        .await
        .expect("turn should stop without waiting for the model");
        assert_eq!(events, [Some(end(StopReason::Cancelled)), None]);
    }

    #[tokio::test]
    async fn cancel_while_idle_does_nothing() {
        let server = MockServer::start().await;
        respond(&server, reply(&["ok"])).await;
        let mut handle = session(&server).await;

        handle.commands.send(Command::Cancel).await.unwrap();

        assert_eq!(
            prompt(&mut handle, "hi").await,
            [delta("ok"), end(StopReason::EndTurn)]
        );
    }

    /// The summary request: the history, then the instruction, no tools.
    fn is_summary_request(request: &serde_json::Value) -> bool {
        let messages = request["messages"].as_array().unwrap();
        let last = messages.last().unwrap()["content"]
            .as_str()
            .unwrap_or_default();
        last.starts_with("Summarize this conversation") && request.get("tools").is_none()
    }

    async fn requests(server: &MockServer) -> Vec<serde_json::Value> {
        let requests = server.received_requests().await.unwrap();
        requests.iter().map(|r| r.body_json().unwrap()).collect()
    }

    #[tokio::test]
    async fn a_history_near_the_limit_is_replaced_by_its_summary_before_the_prompt() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Buy milk."], 800)).await;
        respond(&server, reply(&["The user keeps a shopping list: milk."])).await;
        respond(&server, reply(&["Milk."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 1000, store, ()).await;

        prompt(&mut handle, "what do I need?").await;
        let events = prompt(&mut handle, "remind me").await;

        // Before: the 800 measured, and the prompt.
        let after = match events[0] {
            Event::Compacted { before, after } if before > 800 => after,
            ref other => panic!("not compacted first: {other:?}"),
        };
        // Estimated, with the system prompt and the tools.
        assert!(after > 0, "{after}");
        assert_eq!(events[1..], [delta("Milk."), end(StopReason::EndTurn)]);
        let sent = requests(&server).await;
        assert_eq!(sent.len(), 3);
        assert!(is_summary_request(&sent[1]));
        assert_eq!(
            sent[1]["messages"].as_array().unwrap()[1..3],
            *json!([
                {"role": "user", "content": "what do I need?"},
                {"role": "assistant", "content": "Buy milk."},
            ])
            .as_array()
            .unwrap()
        );
        assert_eq!(
            sent_messages(&server).await[2],
            json!([
                {"role": "user", "content": "[Summary of the conversation so far]\n\
                    The user keeps a shopping list: milk."},
                {"role": "assistant", "content": "Ok."},
                {"role": "user", "content": "remind me"},
            ])
        );

        // Saved: a resumed session starts from the summary.
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (_, saved) = open(root.path(), cwd.path());
        let mut expected = sent_messages(&server).await[2].as_array().unwrap().clone();
        expected.push(json!({"role": "assistant", "content": "Milk."}));
        assert_eq!(
            serde_json::to_value(&saved.history).unwrap(),
            json!(expected)
        );
    }

    #[tokio::test]
    async fn a_history_under_three_quarters_of_the_limit_or_with_no_limit_is_kept() {
        let server = MockServer::start().await;
        // Under 75 % with the next prompt.
        respond(&server, reply_using(&["Buy milk."], 700)).await;
        respond(&server, reply(&["Milk."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 1000, store, ()).await;
        prompt(&mut handle, "what do I need?").await;
        prompt(&mut handle, "remind me").await;

        let other = MockServer::start().await;
        respond(&other, reply_using(&["Buy milk."], 100_000)).await;
        respond(&other, reply(&["Milk."])).await;
        let mut unlimited = session(&other).await;
        prompt(&mut unlimited, "what do I need?").await;
        prompt(&mut unlimited, "remind me").await;

        for server in [&server, &other] {
            let sent = requests(server).await;
            assert_eq!(sent.len(), 2);
            assert!(!sent.iter().any(is_summary_request));
        }
    }

    #[tokio::test]
    async fn without_usage_the_size_is_estimated_from_the_history() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Ok."])).await;
        respond(&server, reply(&["Summary."])).await;
        respond(&server, reply(&["Done."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        // The system prompt alone is over 75 of 100 tokens.
        let mut handle = spawn_limited(agent(&server, cwd.path()), 100, store, ()).await;

        prompt(&mut handle, &"note this ".repeat(30)).await;
        let events = prompt(&mut handle, "go on").await;

        assert!(matches!(events[0], Event::Compacted { .. }), "{events:?}");
        assert!(is_summary_request(&requests(&server).await[1]));
    }

    #[tokio::test]
    async fn messages_added_after_the_last_measured_request_count_too() {
        let server = MockServer::start().await;
        let call = tool_calls(&[("c1", "read_file", r#"{"path":"notes.txt"}"#)]);
        respond(&server, call).await;
        respond(&server, reply(&["Summary."])).await;
        respond(&server, reply(&["Done."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(
            cwd.path().join("notes.txt"),
            "a long line of notes\n".repeat(400),
        )
        .unwrap();
        let mut agent = agent(&server, cwd.path());
        // The turn ends after the tool, with no request measuring its output.
        agent.max_requests = Some(1);
        *agent.used.lock().unwrap() = Some(crate::turn::Used {
            tokens: 10,
            messages: 0,
        });
        let store = Store::new(root.path(), cwd.path(), "test-model");
        // 10 measured is far under 75 %; with the notes read, over it.
        let mut handle = spawn_limited(agent, 3600, store, ()).await;

        prompt(&mut handle, "read my notes").await;
        let events = prompt(&mut handle, "go on").await;

        assert!(matches!(events[0], Event::Compacted { .. }), "{events:?}");
    }

    #[tokio::test]
    async fn the_context_in_use_is_told_at_the_start_after_each_reply_and_as_each_turn_ends() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Hi"], 800)).await;
        let root = tempfile::tempdir().unwrap();
        let agent = agent(&server, Path::new("."));
        let empty = agent.size(&[]);
        let store = Store::new(root.path(), &agent.cwd, "test-model");
        let mcp = async { Started::default() };
        let mut handle = super::spawn(agent, mcp, store, Saved::default());

        handle.events.recv().await;
        assert_eq!(
            handle.events.recv().await,
            Some(Event::ContextUsed { tokens: empty })
        );
        let mode = PermissionMode::Ask;
        assert_eq!(
            handle.events.recv().await,
            Some(Event::ModeChanged { mode })
        );
        let text = "hi".into();
        handle
            .commands
            .send(Command::Prompt { text })
            .await
            .unwrap();
        assert_eq!(handle.events.recv().await, Some(delta("Hi")));
        // What the request filled, as soon as the server counted it.
        assert_eq!(
            handle.events.recv().await,
            Some(Event::ContextUsed { tokens: 800 })
        );
        // The reply's counts, as the server reported them.
        assert_eq!(
            handle.events.recv().await,
            Some(Event::Usage(axon_protocol::Usage {
                prompt_tokens: Some(799),
                completion_tokens: Some(1),
                ..Default::default()
            }))
        );
        assert_eq!(
            handle.events.recv().await,
            Some(Event::ContextUsed { tokens: 800 })
        );
        assert_eq!(handle.events.recv().await, Some(end(StopReason::EndTurn)));
    }

    #[tokio::test]
    async fn a_compactions_summary_request_is_counted() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Hi"], 800)).await;
        respond(&server, reply_using(&["Said hi."], 300)).await;
        let root = tempfile::tempdir().unwrap();
        let agent = agent(&server, Path::new("."));
        let store = Store::new(root.path(), &agent.cwd, "test-model");
        let mcp = async { Started::default() };
        let mut handle = super::spawn(agent, mcp, store, Saved::default());
        let usages = |events: Vec<Event>| -> Vec<Event> {
            events
                .into_iter()
                .filter(|e| matches!(e, Event::Usage(_)))
                .collect()
        };
        let until_end = async |handle: &mut SessionHandle| {
            let mut events = Vec::new();
            while let Some(event) = handle.events.recv().await {
                let end = matches!(event, Event::TurnEnded { .. });
                events.push(event);
                if end {
                    break;
                }
            }
            events
        };
        let text = "hi".into();
        handle
            .commands
            .send(Command::Prompt { text })
            .await
            .unwrap();
        until_end(&mut handle).await;

        let focus = None;
        handle
            .commands
            .send(Command::Compact { focus })
            .await
            .unwrap();
        let events = until_end(&mut handle).await;

        let counted = axon_protocol::Usage {
            prompt_tokens: Some(299),
            completion_tokens: Some(1),
            ..Default::default()
        };
        assert_eq!(usages(events), [Event::Usage(counted)]);
    }

    #[tokio::test]
    async fn a_size_measured_in_a_failed_turn_is_not_used_once_the_history_grows_back() {
        let server = MockServer::start().await;
        respond(&server, client_error()).await;
        respond(&server, reply(&["Hi"])).await;
        let root = tempfile::tempdir().unwrap();
        let agent = agent(&server, Path::new("."));
        // As a request of the failing turn would have left it.
        *agent.used.lock().unwrap() = Some(crate::turn::Used {
            tokens: 1_000_000,
            messages: 2,
        });
        let store = Store::new(root.path(), &agent.cwd, "test-model");
        let mcp = async { Started::default() };
        let mut handle = super::spawn(agent, mcp, store, Saved::default());

        prompt(&mut handle, "fails").await;
        let text = "hi".into();
        handle
            .commands
            .send(Command::Prompt { text })
            .await
            .unwrap();
        let mut used = None;
        loop {
            match handle.events.recv().await.unwrap() {
                Event::ContextUsed { tokens } => used = Some(tokens),
                Event::TurnEnded { .. } => break,
                _ => {}
            }
        }

        assert!(used.unwrap() < 1_000_000, "{used:?}");
    }

    fn limit(tokens: u64) -> Event {
        Event::ContextLimit {
            tokens: Some(tokens),
        }
    }

    #[tokio::test]
    async fn a_limit_unknown_at_the_start_is_asked_for_after_the_first_reply() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Buy milk."], 900)).await;
        respond(&server, reply(&["The user needs milk."])).await;
        respond(&server, reply(&["Milk."])).await;
        let (root, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::new(root.path(), cwd.path(), "test-model");
        // Unknown at the start and before the turn; loaded by its request.
        let answers = [None, None, Some(1000)];
        let mut handle =
            crate::test_support::spawn_asking(agent(&server, cwd.path()), &answers, store, ())
                .await;

        let first = prompt(&mut handle, "what do I need?").await;
        let second = prompt(&mut handle, "remind me").await;

        assert_eq!(
            first,
            [delta("Buy milk."), limit(1000), end(StopReason::EndTurn)]
        );
        assert!(matches!(second[0], Event::Compacted { .. }), "{second:?}");
    }

    #[tokio::test]
    async fn a_new_size_is_told_before_the_next_turn() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let (root, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let answers = [Some(8192), Some(65536)];
        let mut handle =
            crate::test_support::spawn_asking(agent(&server, cwd.path()), &answers, store, ())
                .await;

        assert_eq!(
            prompt(&mut handle, "hi").await,
            [limit(65536), delta("Hi"), end(StopReason::EndTurn)]
        );
    }

    #[tokio::test]
    async fn a_server_saying_nothing_keeps_the_last_size() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Buy milk."], 900)).await;
        respond(&server, reply(&["The user needs milk."])).await;
        respond(&server, reply(&["Milk."])).await;
        let (root, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let answers = [Some(1000), None];
        let mut handle =
            crate::test_support::spawn_asking(agent(&server, cwd.path()), &answers, store, ())
                .await;

        let first = prompt(&mut handle, "what do I need?").await;
        let second = prompt(&mut handle, "remind me").await;

        assert_eq!(first, [delta("Buy milk."), end(StopReason::EndTurn)]);
        assert!(matches!(second[0], Event::Compacted { .. }), "{second:?}");
    }

    #[tokio::test]
    async fn a_summary_cut_off_at_the_token_limit_is_not_used() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Buy milk."], 900)).await;
        let cut = crate::test_support::chunk(json!({"content": "The user"}), Some("length"));
        respond(&server, crate::test_support::sse(&[cut])).await;
        respond(&server, reply(&["Milk."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 1000, store, ()).await;
        prompt(&mut handle, "what do I need?").await;

        let events = prompt(&mut handle, "remind me").await;

        let Event::Error { message } = &events[0] else {
            panic!("no error first: {events:?}");
        };
        assert!(
            message.ends_with("the summary was cut off at the token limit"),
            "{message}"
        );
        assert_eq!(sent_messages(&server).await[2].as_array().unwrap().len(), 3);
    }

    fn user(text: &str) -> serde_json::Value {
        json!({"role": "user", "content": text})
    }

    fn assistant(text: &str) -> serde_json::Value {
        json!({"role": "assistant", "content": text})
    }

    fn summary(text: &str) -> serde_json::Value {
        user(&format!("[Summary of the conversation so far]\n{text}"))
    }

    /// The messages of a summary request between the system prompt and the
    /// instruction.
    fn summarized(request: &serde_json::Value) -> Vec<serde_json::Value> {
        assert!(is_summary_request(request), "{request}");
        let messages = request["messages"].as_array().unwrap();
        messages[1..messages.len() - 1].to_vec()
    }

    /// Prompts with these replies, under a limit of 1000 tokens, keeping
    /// `keep` exchanges: the requests sent, and the history saved.
    async fn compacting(
        keep: usize,
        replies: Vec<wiremock::ResponseTemplate>,
        prompts: &[&str],
    ) -> (Vec<serde_json::Value>, serde_json::Value) {
        let server = MockServer::start().await;
        for reply in replies {
            respond(&server, reply).await;
        }
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut agent = agent(&server, cwd.path());
        agent.keep_exchanges = keep;
        let mut handle = spawn_limited(agent, 1000, store, ()).await;
        for text in prompts {
            prompt(&mut handle, text).await;
        }
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (_, saved) = open(root.path(), cwd.path());
        let saved = serde_json::to_value(&saved.history).unwrap();
        (requests(&server).await, saved)
    }

    /// Two exchanges, the second taking the history over 75 %, then a
    /// third prompt.
    fn two_exchanges(second: &str) -> Vec<wiremock::ResponseTemplate> {
        vec![
            reply_using(&["Paris or Rome?"], 100),
            reply_using(&[second], 800),
            reply(&["Planning a trip to Paris or Rome."]),
            reply(&["Booked."]),
        ]
    }

    #[tokio::test]
    async fn the_last_exchange_is_kept_word_for_word_after_the_summary() {
        let prompts = ["plan a trip", "which is cheaper?", "book it"];
        // Asking for more than there are keeps all but the one summarized.
        for keep in [1, 5] {
            let (sent, saved) = compacting(keep, two_exchanges("Rome."), &prompts).await;

            assert_eq!(sent.len(), 4);
            assert_eq!(
                summarized(&sent[2]),
                [user("plan a trip"), assistant("Paris or Rome?")]
            );
            let compacted = json!([
                summary("Planning a trip to Paris or Rome."),
                assistant("Ok."),
                user("which is cheaper?"),
                assistant("Rome."),
                user("book it"),
            ]);
            assert_eq!(
                sent[3]["messages"].as_array().unwrap()[1..],
                *compacted.as_array().unwrap()
            );
            // A resumed session starts from the same history.
            let mut expected = compacted.as_array().unwrap().clone();
            expected.push(assistant("Booked."));
            assert_eq!(saved, json!(expected), "keep {keep}");
        }
    }

    #[tokio::test]
    async fn keeping_no_exchanges_summarizes_them_all() {
        let prompts = ["plan a trip", "which is cheaper?", "book it"];
        let (sent, _) = compacting(0, two_exchanges("Rome."), &prompts).await;

        assert_eq!(
            summarized(&sent[2]),
            [
                user("plan a trip"),
                assistant("Paris or Rome?"),
                user("which is cheaper?"),
                assistant("Rome."),
            ]
        );
        assert_eq!(
            sent[3]["messages"].as_array().unwrap()[1..],
            [
                summary("Planning a trip to Paris or Rome."),
                assistant("Ok."),
                user("book it"),
            ]
        );
    }

    #[tokio::test]
    async fn an_exchange_over_a_quarter_of_the_limit_is_summarized_too() {
        let prompts = ["plan a trip", "which is cheaper?", "book it"];
        // About 340 tokens estimated, over 250.
        let long = "Rome. ".repeat(170);
        let (sent, _) = compacting(1, two_exchanges(&long), &prompts).await;

        assert_eq!(summarized(&sent[2]).len(), 4);
        assert_eq!(sent[3]["messages"].as_array().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn a_second_compaction_sums_up_the_first_summary_with_what_followed() {
        let mut replies = two_exchanges("Rome.");
        replies.pop();
        replies.extend([
            reply_using(&["Booked."], 800),
            reply(&["Trip to Rome booked."]),
            reply(&["You're welcome."]),
        ]);
        let prompts = ["plan a trip", "which is cheaper?", "book it", "thanks"];
        // The first summary isn't an exchange: keeping 2 still summarizes one.
        for keep in [1, 2] {
            let (sent, saved) = compacting(keep, replies.clone(), &prompts).await;

            assert_eq!(sent.len(), 6);
            assert_eq!(
                summarized(&sent[4]),
                [
                    summary("Planning a trip to Paris or Rome."),
                    assistant("Ok."),
                    user("which is cheaper?"),
                    assistant("Rome."),
                ]
            );
            assert_eq!(
                saved,
                json!([
                    summary("Trip to Rome booked."),
                    assistant("Ok."),
                    user("book it"),
                    assistant("Booked."),
                    user("thanks"),
                    assistant("You're welcome."),
                ]),
                "keep {keep}"
            );
        }
    }

    #[tokio::test]
    async fn a_conversation_measured_over_the_limit_is_refused_and_the_prompt_not_kept() {
        let server = MockServer::start().await;
        // As if the model were reloaded smaller since.
        respond(&server, reply_using(&["Hi."], 1500)).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 1000, store, ()).await;
        prompt(&mut handle, "hi").await;

        let events = prompt(&mut handle, "again").await;

        let Event::Error { message } = &events[0] else {
            panic!("no error first: {events:?}");
        };
        assert!(
            message.contains("bigger than the model's context (1000)"),
            "{message}"
        );
        assert_eq!(events[1..], [end(StopReason::EndTurn)]);
        assert_eq!(requests(&server).await.len(), 1);
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (_, saved) = open(root.path(), cwd.path());
        assert_eq!(
            serde_json::to_value(&saved.history).unwrap(),
            json!([user("hi"), assistant("Hi.")])
        );
    }

    #[tokio::test]
    async fn a_turn_over_three_quarters_compacts_what_came_before_it_once_and_goes_on() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Noted."], 2500)).await;
        let read =
            |id, path: &str| tool_calls(&[(id, "read_file", &format!(r#"{{"path":"{path}"}}"#))]);
        respond(&server, read("c1", "a.txt")).await;
        respond(&server, reply(&["The user keeps notes."])).await;
        respond(&server, read("c2", "b.txt")).await;
        respond(&server, reply(&["Done."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(cwd.path().join(name), "a line of notes\n".repeat(150)).unwrap();
        }
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 4000, store, ()).await;
        prompt(&mut handle, "remember my notes").await;

        let events = prompt(&mut handle, "read them").await;

        // Compacted after the first read, before the request that follows it.
        let kinds: Vec<_> = events
            .iter()
            .map(|event| match event {
                Event::ToolCallStarted { .. } => "started",
                Event::ToolCallFinished { .. } => "finished",
                Event::Compacted { .. } => "compacted",
                Event::TextDelta { .. } => "text",
                Event::TurnEnded { .. } => "end",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "started",
                "finished",
                "compacted",
                "started",
                "finished",
                "text",
                "end"
            ]
        );
        let sent = requests(&server).await;
        assert_eq!(sent.len(), 5);
        // Only what came before the turn is summed up, and only once.
        assert_eq!(
            summarized(&sent[2]),
            [user("remember my notes"), assistant("Noted.")]
        );
        assert_eq!(sent.iter().filter(|r| is_summary_request(r)).count(), 1);
        let after = sent[3]["messages"].as_array().unwrap();
        assert_eq!(
            after[1..4],
            [
                summary("The user keeps notes."),
                assistant("Ok."),
                user("read them")
            ]
        );
        assert_eq!(after[5]["role"], "tool");
        // Saved: a resumed session starts from the summary, then the turn.
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (_, saved) = open(root.path(), cwd.path());
        let saved = serde_json::to_value(&saved.history).unwrap();
        let saved = saved.as_array().unwrap();
        assert_eq!(saved[..3], after[1..4]);
        assert_eq!(saved.len(), 8, "{saved:#?}");
        assert_eq!(saved[7], assistant("Done."));
    }

    #[tokio::test]
    async fn a_summary_failing_during_a_turn_is_not_tried_again_in_it() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Noted."], 2500)).await;
        let read =
            |id, path: &str| tool_calls(&[(id, "read_file", &format!(r#"{{"path":"{path}"}}"#))]);
        respond(&server, read("c1", "a.txt")).await;
        respond(&server, client_error()).await;
        respond(&server, read("c2", "b.txt")).await;
        respond(&server, reply(&["Done."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("a.txt"), "a line of notes\n".repeat(150)).unwrap();
        // Still over 75 % after it, not over the limit.
        std::fs::write(cwd.path().join("b.txt"), "a line of notes\n").unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 4000, store, ()).await;
        prompt(&mut handle, "remember my notes").await;

        let events = prompt(&mut handle, "read them").await;

        let errors = events
            .iter()
            .filter(|event| matches!(event, Event::Error { .. }))
            .count();
        assert_eq!(errors, 1, "{events:?}");
        assert_eq!(events.last(), Some(&end(StopReason::EndTurn)));
        assert_eq!(requests(&server).await.len(), 5);
    }

    #[tokio::test]
    async fn slash_compact_can_be_cancelled_and_keeps_the_history() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Buy milk."])).await;
        respond(&server, reply(&["And eggs."])).await;
        let slow = reply(&["Shopping."]).set_delay(Duration::from_secs(2));
        respond(&server, slow).await;
        respond(&server, reply(&["Milk and eggs."])).await;
        let mut handle = session(&server).await;
        prompt(&mut handle, "what do I need?").await;
        prompt(&mut handle, "anything else?").await;

        handle
            .commands
            .send(Command::Compact { focus: None })
            .await
            .unwrap();
        handle.commands.send(Command::Cancel).await.unwrap();
        let mut events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            let done = matches!(event, Event::TurnEnded { .. });
            if !matches!(event, Event::ContextUsed { .. } | Event::Usage(_)) {
                events.push(event);
            }
            if done {
                break;
            }
        }
        prompt(&mut handle, "so?").await;

        assert_eq!(events, [end(StopReason::Cancelled)]);
        let last = sent_messages(&server).await.pop().unwrap();
        assert_eq!(last.as_array().unwrap().len(), 5, "{last}");
    }

    /// Send `/compact` with `focus`: the events up to `TurnEnded`, but
    /// `ContextUsed`.
    async fn compact(handle: &mut SessionHandle, focus: Option<&str>) -> Vec<Event> {
        let focus = focus.map(String::from);
        handle
            .commands
            .send(Command::Compact { focus })
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            let done = matches!(event, Event::TurnEnded { .. });
            if !matches!(event, Event::ContextUsed { .. } | Event::Usage(_)) {
                events.push(event);
            }
            if done {
                break;
            }
        }
        events
    }

    #[tokio::test]
    async fn slash_compact_compacts_now_with_its_focus_and_keeps_the_last_exchange() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Buy milk."])).await;
        respond(&server, reply(&["And eggs."])).await;
        respond(&server, reply(&["Shopping: milk."])).await;
        respond(&server, reply(&["Milk and eggs."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle =
            spawn_saving(agent(&server, cwd.path()), store, Saved::default(), ()).await;
        prompt(&mut handle, "what do I need?").await;
        prompt(&mut handle, "anything else?").await;

        let events = compact(&mut handle, Some("the shopping list")).await;
        prompt(&mut handle, "so?").await;

        assert!(matches!(events[0], Event::Compacted { .. }), "{events:?}");
        assert_eq!(events[1..], [end(StopReason::EndTurn)]);
        let sent = requests(&server).await;
        assert_eq!(
            summarized(&sent[2]),
            [user("what do I need?"), assistant("Buy milk.")]
        );
        let instruction = sent[2]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            instruction.ends_with("Pay particular attention to: the shopping list"),
            "{instruction}"
        );
        let compacted = [
            summary("Shopping: milk."),
            assistant("Ok."),
            user("anything else?"),
            assistant("And eggs."),
            user("so?"),
        ];
        assert_eq!(sent[3]["messages"].as_array().unwrap()[1..], compacted);
        // Saved, with the line it showed.
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
        let (_, saved) = open(root.path(), cwd.path());
        let mut expected = compacted.to_vec();
        expected.push(assistant("Milk and eggs."));
        assert_eq!(
            serde_json::to_value(&saved.history).unwrap(),
            json!(expected)
        );
        assert!(
            saved
                .past
                .iter()
                .any(|item| matches!(item, Past::Event(Event::Compacted { .. })))
        );
    }

    #[tokio::test]
    async fn slash_compact_with_nothing_to_sum_up_says_so() {
        let server = MockServer::start().await;
        let mut handle = session(&server).await;

        let events = compact(&mut handle, None).await;

        assert_eq!(
            events,
            [
                Event::Error {
                    message: "nothing to compact yet".into()
                },
                end(StopReason::EndTurn)
            ]
        );
        assert!(requests(&server).await.is_empty());
    }

    /// A file read, its turn measured at `tokens` of a 1000-token limit,
    /// then a prompt: the summary request.
    async fn summarizing_a_read(tokens: u64) -> serde_json::Value {
        let server = MockServer::start().await;
        let call = tool_calls(&[("c1", "read_file", r#"{"path":"notes.txt"}"#)]);
        respond(&server, call).await;
        respond(&server, reply_using(&["Noted."], tokens)).await;
        respond(&server, reply(&["Summary."])).await;
        respond(&server, reply(&["Done."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(
            cwd.path().join("notes.txt"),
            "a line of notes\n".repeat(100),
        )
        .unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 1000, store, ()).await;
        prompt(&mut handle, "read my notes").await;
        prompt(&mut handle, "go on").await;
        requests(&server).await.remove(2)
    }

    #[tokio::test]
    async fn tool_output_is_shortened_in_a_summary_request_over_nine_tenths_of_the_limit() {
        let roomy = summarizing_a_read(800).await;
        let full = summarizing_a_read(950).await;

        let output = |request: &serde_json::Value| {
            summarized(request)[2]["content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(output(&roomy).contains("a line of notes"), "{roomy}");
        assert_eq!(output(&full), "[output of read_file removed]");
    }

    #[tokio::test]
    async fn a_summary_past_the_time_limit_is_not_used() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Buy milk."], 900)).await;
        respond(
            &server,
            reply(&["The user"]).set_delay(Duration::from_secs(10)),
        )
        .await;
        respond(&server, reply(&["Milk."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let agent = crate::test_support::agent_timed(&server, cwd.path(), Duration::from_secs(1));
        let mut handle = spawn_limited(agent, 1000, store, ()).await;
        prompt(&mut handle, "what do I need?").await;

        let events = prompt(&mut handle, "remind me").await;

        let Event::Error { message } = &events[0] else {
            panic!("no error first: {events:?}");
        };
        assert!(
            message.ends_with("the summary took over 1 s (AXON_REQUEST_TIMEOUT_SECS)"),
            "{message}"
        );
        assert_eq!(events[1..], [delta("Milk."), end(StopReason::EndTurn)]);
        assert_eq!(sent_messages(&server).await[2].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_failed_summary_is_reported_and_the_history_kept() {
        let server = MockServer::start().await;
        respond(&server, reply_using(&["Buy milk."], 900)).await;
        respond(&server, client_error()).await;
        respond(&server, reply(&["Milk."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle = spawn_limited(agent(&server, cwd.path()), 1000, store, ()).await;
        prompt(&mut handle, "what do I need?").await;

        let events = prompt(&mut handle, "remind me").await;

        let Event::Error { message } = &events[0] else {
            panic!("no error first: {events:?}");
        };
        assert!(
            message.starts_with("could not compact the conversation"),
            "{message}"
        );
        assert_eq!(events[1..], [delta("Milk."), end(StopReason::EndTurn)]);
        assert_eq!(
            sent_messages(&server).await[2],
            json!([
                {"role": "user", "content": "what do I need?"},
                {"role": "assistant", "content": "Buy milk."},
                {"role": "user", "content": "remind me"},
            ])
        );
    }

    const PLAN: &str = r#"{"steps":[{"step":"read the store","status":"completed"},{"step":"add the lock","status":"in_progress"}]}"#;
    const PLAN_TEXT: &str =
        "[Your plan, as you last set it with update_plan]\n[x] read the store\n[>] add the lock";

    /// The session saved in `root`, resumed, with its first events read up
    /// to `History`.
    async fn resume(server: &MockServer, root: &Path, cwd: &Path) -> SessionHandle {
        let (store, saved) = open(root, cwd);
        let mut handle = super::spawn(
            agent(server, cwd),
            async { Started::default() },
            store,
            saved,
        );
        while let Some(event) = handle.events.recv().await {
            if matches!(event, Event::History { .. }) {
                break;
            }
        }
        handle
    }

    async fn close(mut handle: SessionHandle) {
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}
    }

    #[tokio::test]
    async fn the_plan_is_kept_through_resuming_and_compaction() {
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c1", "update_plan", PLAN)])).await;
        respond(&server, reply(&["Started."])).await;
        respond(&server, reply(&["Locking sessions."])).await;
        respond(&server, reply(&["Going on."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle =
            spawn_saving(agent(&server, cwd.path()), store, Saved::default(), ()).await;
        let events = prompt(&mut handle, "lock the sessions").await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Plan { steps } if steps.len() == 2)),
            "{events:?}"
        );
        close(handle).await;

        // Resumed, then compacted: the summary carries the plan.
        let mut handle = resume(&server, root.path(), cwd.path()).await;
        let events = compact(&mut handle, None).await;
        assert!(matches!(events[0], Event::Compacted { .. }), "{events:?}");
        prompt(&mut handle, "go on").await;
        let sent = requests(&server).await;
        assert_eq!(
            sent[3]["messages"][1],
            summary(&format!("Locking sessions.\n\n{PLAN_TEXT}"))
        );
        close(handle).await;

        // Resumed again after the compaction: the saved summary still has it.
        let (_, saved) = open(root.path(), cwd.path());
        assert_eq!(
            serde_json::to_value(&saved.history[0]).unwrap(),
            summary(&format!("Locking sessions.\n\n{PLAN_TEXT}"))
        );
    }

    #[tokio::test]
    async fn a_later_summary_gets_no_old_plan_and_a_finished_plan_is_left_out() {
        let done = r#"{"steps":[{"step":"read the store","status":"completed"},{"step":"add the lock","status":"completed"}]}"#;
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c1", "update_plan", PLAN)])).await;
        respond(&server, reply(&["Started."])).await;
        respond(&server, reply(&["Locking sessions."])).await;
        respond(&server, tool_calls(&[("c2", "update_plan", done)])).await;
        respond(&server, reply(&["Done."])).await;
        respond(&server, reply(&["Sessions locked."])).await;
        respond(&server, reply(&["Hi."])).await;
        let cwd = tempfile::tempdir().unwrap();
        let mut handle = spawn_started(agent(&server, cwd.path())).await;
        prompt(&mut handle, "lock the sessions").await;
        compact(&mut handle, None).await;
        prompt(&mut handle, "finish it").await;

        compact(&mut handle, None).await;
        prompt(&mut handle, "hello").await;

        let sent = requests(&server).await;
        // The second summary request sees the first summary without its plan.
        assert_eq!(sent[5]["messages"][1], summary("Locking sessions."));
        // Every step done: the new summary has no plan.
        assert_eq!(sent[6]["messages"][1], summary("Sessions locked."));
    }

    fn open(root: &Path, cwd: &Path) -> (Store, crate::store::Saved) {
        Store::open(root, cwd, "test-model", &Resume::Latest)
            .unwrap()
            .expect("a saved session")
    }

    #[tokio::test]
    async fn an_always_approval_lets_the_next_calls_run_and_lasts_when_resumed() {
        let server = MockServer::start().await;
        respond(
            &server,
            tool_calls(&[
                ("c1", "run_command", r#"{"command":"ls -a"}"#),
                ("c2", "run_command", r#"{"command":"ls -l"}"#),
            ]),
        )
        .await;
        respond(&server, reply(&["Listed."])).await;
        respond(
            &server,
            tool_calls(&[("c3", "run_command", r#"{"command":"ls"}"#)]),
        )
        .await;
        respond(&server, reply(&["Listed again."])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle =
            spawn_saving(agent(&server, cwd.path()), store, Default::default(), ()).await;

        let events = prompt_replying(&mut handle, "list", |event| match event {
            Event::ApprovalRequested { id, .. } => vec![Command::Approval {
                id: *id,
                approve: true,
                reason: None,
                always: true,
            }],
            _ => vec![],
        })
        .await;

        let rule = "run_command(ls *)".to_string();
        let asked: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::ApprovalRequested { always, .. } => Some(always.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(asked, [vec![rule.clone()]], "{events:?}");
        assert!(events.contains(&Event::RuleAdded {
            rule: rule.clone(),
            agent: None
        }));
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}

        let (store, saved) = open(root.path(), cwd.path());
        let mut handle = spawn_saving(agent(&server, cwd.path()), store, saved, ()).await;
        let Some(Event::History { .. }) = handle.events.recv().await else {
            panic!("the history first");
        };
        // Rejecting, so a call that asks fails the test instead of waiting.
        let events = prompt_answering(&mut handle, "again", Some(false)).await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ApprovalRequested { .. })),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_resumed_session_shows_what_it_showed_and_sends_the_saved_history() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hel", "lo"])).await;
        respond(&server, client_error()).await;
        respond(&server, reply(&["Again"])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle =
            spawn_saving(agent(&server, cwd.path()), store, Default::default(), ()).await;
        prompt(&mut handle, "hi").await;
        prompt(&mut handle, "fails").await;
        let id = handle.id.clone();
        // The session closes its events once it has ended and let go of the file.
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}

        let (store, saved) = open(root.path(), cwd.path());
        assert_eq!(store.id(), id);
        let SessionHandle {
            commands,
            events: mut all,
            ..
        } = super::spawn(
            agent(&server, cwd.path()),
            async { Started::default() },
            store,
            saved,
        );
        assert_eq!(all.recv().await, Some(Event::ContextLimit { tokens: None }));
        let Some(Event::ContextUsed { tokens }) = all.recv().await else {
            panic!("ContextUsed should follow ContextLimit");
        };
        // The resumed history counts, on top of the system prompt and tools.
        assert!(tokens > agent(&server, cwd.path()).size(&[]), "{tokens}");
        let mode = PermissionMode::Ask;
        assert_eq!(all.recv().await, Some(Event::ModeChanged { mode }));
        let Some(Event::History { items }) = all.recv().await else {
            panic!("History should follow ModeChanged");
        };
        // Each reply's usage is saved too, for measuring afterwards.
        assert_eq!(
            items[..4],
            [
                Past::Prompt("hi".into()),
                Past::Event(delta("Hello")),
                Past::Event(Event::Usage(Default::default())),
                Past::Event(end(StopReason::EndTurn)),
            ]
        );
        assert_eq!(items[4], Past::Prompt("fails".into()));
        assert!(matches!(&items[5], Past::Event(Event::Error { .. })));
        assert_eq!(items[6], Past::Event(end(StopReason::EndTurn)));

        let mut handle = SessionHandle {
            id,
            commands,
            events: all,
        };
        prompt(&mut handle, "more").await;
        assert_eq!(
            sent_messages(&server).await.last().unwrap(),
            &json!([
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "Hello"},
                {"role": "user", "content": "more"}
            ])
        );
    }

    #[tokio::test]
    async fn a_turn_that_fails_midway_is_saved_with_what_it_did() {
        let server = MockServer::start().await;
        respond(&server, tool_calls(&[("c1", "list_dir", "{}")])).await;
        respond(&server, client_error()).await;
        respond(&server, reply(&["ok"])).await;
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle =
            spawn_saving(agent(&server, cwd.path()), store, Default::default(), ()).await;
        prompt(&mut handle, "look").await;
        drop(handle.commands);
        while handle.events.recv().await.is_some() {}

        let mut handle = resume(&server, root.path(), cwd.path()).await;
        prompt(&mut handle, "go on").await;

        let sent = sent_messages(&server).await;
        let mut expected = sent[1].as_array().unwrap().clone();
        assert_eq!(expected.len(), 3, "the prompt, the call and its result");
        expected.push(json!({"role": "user", "content": "go on"}));
        assert_eq!(sent[2], serde_json::Value::Array(expected));
    }

    #[tokio::test]
    async fn a_new_session_sends_no_history_event() {
        let server = MockServer::start().await;
        respond(&server, reply(&["ok"])).await;
        let mut handle = session(&server).await;

        assert_eq!(
            prompt(&mut handle, "hi").await,
            [delta("ok"), end(StopReason::EndTurn)]
        );
    }

    #[tokio::test]
    async fn a_turn_that_cannot_be_saved_says_so_and_the_session_goes_on() {
        let server = MockServer::start().await;
        respond(&server, reply(&["one"])).await;
        respond(&server, reply(&["two"])).await;
        let root = tempfile::NamedTempFile::new().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = Store::new(root.path(), cwd.path(), "test-model");
        let mut handle =
            spawn_saving(agent(&server, cwd.path()), store, Default::default(), ()).await;

        let events = prompt(&mut handle, "hi").await;
        assert_eq!(events[0], delta("one"));
        assert!(
            matches!(&events[1], Event::Error { message } if message.starts_with("could not save the session")),
            "{events:?}"
        );
        assert_eq!(events[2], end(StopReason::EndTurn));
        assert_eq!(
            prompt(&mut handle, "again").await.first(),
            Some(&delta("two"))
        );
    }
}
