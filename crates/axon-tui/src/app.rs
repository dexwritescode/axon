//! UI state and how keys and session events change it. No terminal I/O.

use std::collections::{BTreeMap, HashMap};
use std::mem;
use std::time::{Duration, Instant};

use axon_protocol::{
    Change, Command, Event, Exit, Past, PermissionMode, Step, StopReason, ToolResult,
};
use chrono::{DateTime, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};

use crate::prompt::Prompt;
use crate::status::StatusLine;

/// The tool that asks the user a question; its call shows as the question.
const ASK_USER: &str = "ask_user";
/// The characters of a finished task's instruction its line shows.
const TASK_CHARS: usize = 80;
const UPDATE_PLAN: &str = "update_plan";

/// History rows one wheel notch scrolls.
const WHEEL_ROWS: u32 = 3;

#[derive(Default)]
pub(crate) struct App {
    pub(crate) input: Prompt,
    /// The reply streaming in for the current turn.
    pub(crate) streaming_text: String,
    /// The model's reasoning streaming in, until its reply or a tool call starts.
    pub(crate) streaming_reasoning: String,
    /// Prompts sent while a turn ran, joined by new lines: they go out when
    /// the turn ends, however it ends.
    pub(crate) queued: Option<Prompt>,
    /// Prompts sent this session, oldest first.
    pub(crate) past: Vec<Prompt>,
    /// While Up and Down step through `past`: the entry shown, and the draft
    /// that was in the input before.
    pub(crate) recall: Option<(usize, Prompt)>,
    /// The model's context size in tokens, when the server reported it.
    pub(crate) context_limit: Option<u64>,
    /// The tokens of it in use, as of the session's start or the last turn.
    pub(crate) context_used: Option<u64>,
    /// The running turn; Enter queues until it ends.
    pub(crate) turn: Option<Turn>,
    /// How the last turn ended, shown in the activity row until the next one.
    pub(crate) finished: Option<Finished>,
    /// The id of a tool call waiting for y or n; its change is already in
    /// the history and the y/n prompt replaces the input.
    pub(crate) approval: Option<u64>,
    /// The rules `a` adds to the session for the change waiting; empty
    /// when the core offers none, and then `a` does nothing.
    pub(crate) always: Vec<String>,
    /// The session's permission mode, as it last told it.
    pub(crate) mode: PermissionMode,
    /// `n` was pressed on the change of tool call `id`: the input now takes
    /// the reason for the rejection.
    pub(crate) reason: Option<Reason>,
    /// A question waiting for an answer; the question is already in the
    /// history and the input takes the answer.
    pub(crate) question: Option<Question>,
    /// What the background subagent is called that the last approval or question came from,
    /// between turns.
    pub(crate) asker: Option<String>,
    /// What a background subagent asked while the input had text: shown once
    /// it's empty, so what the user types can't answer it.
    pub(crate) held: Option<Event>,
    /// The background subagents running, by number; a line each.
    pub(crate) subagents: BTreeMap<u64, Subagent>,
    /// Names of the tool calls started and not yet finished, by id.
    pub(crate) calls: HashMap<u64, String>,
    /// The first history row shown, or `None` to follow the bottom.
    pub(crate) scroll: Option<u32>,
    /// The screen as last drawn.
    pub(crate) view: View,
    pub(crate) settings: Settings,
}

/// A background subagent that's running.
#[derive(Debug, PartialEq)]
pub(crate) struct Subagent {
    started: Instant,
    /// Time since it started, as of the last tick.
    pub(crate) elapsed: Duration,
    /// Its latest tool call; None before the first.
    pub(crate) step: Option<String>,
    /// The named agent it is, if any.
    agent: Option<String>,
}

impl Subagent {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            elapsed: Duration::ZERO,
            step: None,
            agent: None,
        }
    }
}

/// An `ask_user` call waiting for the user's answer.
#[derive(Debug, PartialEq)]
pub(crate) struct Question {
    pub(crate) id: u64,
    /// What was in the input when the question came; it comes back after.
    draft: Prompt,
}

/// A rejected change waiting for the reason the user wants to tell the model.
#[derive(Debug, PartialEq)]
pub(crate) struct Reason {
    pub(crate) id: u64,
    /// What was in the input when `n` was pressed; it comes back after.
    draft: Prompt,
}

/// How the TUI behaves, set by the binary.
#[derive(Debug, Clone)]
pub struct Settings {
    /// A paste longer than this many chars shows as one token in the input.
    pub paste_token_chars: usize,
    /// What shows below the input.
    pub status_line: StatusLine,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            paste_token_chars: 1000,
            status_line: StatusLine::default(),
        }
    }
}

/// Sizes from the last draw that keys need.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct View {
    /// The history pane's height in rows.
    pub(crate) height: u16,
    /// Rows the history takes.
    pub(crate) rows: u32,
    /// Columns the input's text wraps at.
    pub(crate) input_width: usize,
    /// The first input row shown.
    pub(crate) input_top: usize,
}

impl View {
    /// The first row shown when following the bottom.
    pub(crate) fn bottom(self) -> u32 {
        self.rows.saturating_sub(u32::from(self.height))
    }
}

/// What the activity row shows while a turn runs.
#[derive(Debug, PartialEq)]
pub(crate) struct Turn {
    started: Instant,
    /// Time since the prompt was sent, as of the last tick.
    pub(crate) elapsed: Duration,
    /// Advances on every tick; picks the spinner frame.
    pub(crate) frame: usize,
    pub(crate) activity: Activity,
    /// An error ended the turn.
    failed: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Finished {
    pub(crate) stop: StopReason,
    pub(crate) at: DateTime<Local>,
    pub(crate) took: Duration,
    pub(crate) failed: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Activity {
    Thinking,
    /// The model is streaming a call to this tool; `bytes` of arguments so far.
    Writing {
        name: String,
        bytes: usize,
    },
    Running(String),
    Approving,
    /// A rejected change waits for the reason to tell the model.
    Reasoning,
    /// A question waits for the user's answer.
    Answering,
    /// Waiting between model requests until the turn's `elapsed` reaches
    /// `until`; thinking after that.
    Cooling {
        until: Duration,
    },
    /// Cancel was sent; the turn ends when the session confirms it.
    Cancelling,
}

impl Turn {
    fn new(started: Instant) -> Self {
        Self {
            started,
            elapsed: Duration::ZERO,
            frame: 0,
            activity: Activity::Thinking,
            failed: false,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    Submit(Prompt),
    /// The answer to a change the model wants to make: `approve` says whether
    /// it runs, and `reason` why it was rejected, for the model.
    Answer {
        id: u64,
        approve: bool,
        reason: Option<String>,
        /// Approved, also letting calls like it run for the session.
        always: bool,
    },
    /// Switch the session to this permission mode.
    SetMode(PermissionMode),
    /// The user's answer to a question; `None` when they sent nothing.
    Reply {
        id: u64,
        answer: Option<String>,
    },
    Cancel,
    Quit,
}

/// A finished line for the history.
#[derive(Debug, PartialEq)]
pub(crate) enum Committed {
    User(String),
    Agent(String),
    /// The model's reasoning before a reply or tool call.
    Thought(String),
    ToolCall {
        name: String,
        args: String,
    },
    ToolResult {
        name: String,
        result: ToolResult,
    },
    /// A change asked for approval, kept whatever the answer.
    Change(Change),
    /// A question the model asked the user.
    Question(String),
    /// The change or question after it comes from this background subagent.
    Asks(String),
    Error(String),
    Cancelled,
    /// The history was replaced by a summary: about `before` tokens, then `after`.
    Compacted {
        before: u64,
        after: u64,
    },
    /// The model's plan, as it set it.
    Plan(Vec<Step>),
    /// A rule the user added with "always", for the rest of the session.
    RuleAdded {
        rule: String,
        agent: Option<String>,
    },
    /// A background command or task ended: what and how, then its output
    /// or result.
    Finished {
        title: String,
        failed: bool,
        text: String,
    },
}

/// A subagent's instruction as its lines show it: the first line, cut.
fn short(task: &str) -> String {
    let line = task.lines().next().unwrap_or_default();
    match line.char_indices().nth(TASK_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// A tool call in a few words: the tool and its first text argument, one
/// line of it. The drawing cuts it to the width.
fn step(name: &str, args: &str) -> String {
    let args: Option<serde_json::Value> = serde_json::from_str(args).ok();
    let first = args.as_ref().and_then(|args| {
        let mut values = args.as_object()?.values();
        values.find_map(|value| value.as_str()?.lines().next())
    });
    match first {
        Some(arg) => format!("{name} {arg}"),
        None => name.to_string(),
    }
}

/// The mode Shift+Tab switches to from `mode`.
fn next_mode(mode: PermissionMode) -> PermissionMode {
    match mode {
        PermissionMode::Ask => PermissionMode::AcceptEdits,
        PermissionMode::AcceptEdits => PermissionMode::Auto,
        PermissionMode::Auto => PermissionMode::Ask,
    }
}

impl App {
    pub(crate) fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::PageUp => return self.scroll_by(-i64::from(self.view.height)),
            KeyCode::PageDown => return self.scroll_by(i64::from(self.view.height)),
            KeyCode::End if key.modifiers == KeyModifiers::CONTROL => {
                return self.scroll_by(i64::from(self.view.rows));
            }
            // Any time, an approval waiting too: the calls after it use the
            // new mode; it shows once the session confirms it.
            KeyCode::BackTab => return Some(Action::SetMode(next_mode(self.mode))),
            _ => {}
        }
        if self.approval.is_some() {
            return self.on_approval_key(key);
        }
        if self.reason.is_some() {
            return self.on_reason_key(key);
        }
        if self.question.is_some() {
            return self.on_question_key(key);
        }
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) if self.turn.is_none() => {
                Some(Action::Quit)
            }
            (KeyCode::Char('c'), KeyModifiers::CONTROL) | (KeyCode::Esc, _) => self.cancel(),
            // Terminals without the kitty keyboard protocol send Shift+Enter as
            // a line feed, which crossterm reports as Ctrl+J.
            (KeyCode::Enter, KeyModifiers::SHIFT) | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.input.insert('\n');
                None
            }
            (KeyCode::Enter, KeyModifiers::CONTROL)
            | (KeyCode::Char('s'), KeyModifiers::CONTROL) => self.send_now(),
            (KeyCode::Enter, _) => self.submit(),
            _ => {
                self.edit(key);
                None
            }
        }
    }

    /// Typing and moving the cursor in the input.
    fn edit(&mut self, key: KeyEvent) {
        let input = &mut self.input;
        match (key.code, key.modifiers) {
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => input.insert(c),
            (KeyCode::Backspace, _) => input.backspace(),
            (KeyCode::Delete, _) => input.delete(),
            // macOS terminals send Option+Left/Right as Alt+B/F.
            (KeyCode::Left, KeyModifiers::ALT | KeyModifiers::CONTROL)
            | (KeyCode::Char('b'), KeyModifiers::ALT) => input.word_left(),
            (KeyCode::Right, KeyModifiers::ALT | KeyModifiers::CONTROL)
            | (KeyCode::Char('f'), KeyModifiers::ALT) => input.word_right(),
            (KeyCode::Left, _) => input.left(),
            (KeyCode::Right, _) => input.right(),
            (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => input.home(),
            (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => input.end(),
            (KeyCode::Up, _) if !input.up(self.view.input_width) => self.recall_older(),
            (KeyCode::Down, _) if !input.down(self.view.input_width) => self.recall_newer(),
            _ => {}
        }
    }

    /// While a change waits, only y, a (when it offers rules), n and the
    /// cancel keys do anything; other keys are ignored.
    fn on_approval_key(&mut self, key: KeyEvent) -> Option<Action> {
        match (key.code, key.modifiers) {
            (
                KeyCode::Char(c @ ('y' | 'Y' | 'a' | 'A')),
                KeyModifiers::NONE | KeyModifiers::SHIFT,
            ) => {
                let always = c.eq_ignore_ascii_case(&'a');
                if always && self.always.is_empty() {
                    return None;
                }
                let id = self.approval.take()?;
                self.always.clear();
                let activity = match self.calls.get(&id) {
                    Some(name) => Activity::Running(name.clone()),
                    None => Activity::Thinking,
                };
                self.set_activity(activity);
                Some(Action::Answer {
                    id,
                    approve: true,
                    reason: None,
                    always,
                })
            }
            (KeyCode::Char('n' | 'N'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                // The reason is typed in the input: it takes over, and the
                // change is no longer waiting for y or n.
                self.ask_reason();
                None
            }
            (KeyCode::Char('c' | 's'), KeyModifiers::CONTROL)
            | (KeyCode::Enter, KeyModifiers::CONTROL)
            | (KeyCode::Esc, _) => {
                self.approval = None;
                self.cancel()
            }
            _ => None,
        }
    }

    /// While a rejection waits for its reason, the input takes it: Enter with
    /// text rejects saying why, and the turn goes on so the model can put it
    /// right; Enter on an empty line rejects and ends the turn, as before. The
    /// keys that stop a turn cancel it, as during an approval. Up and Down move
    /// in the reason only.
    fn on_reason_key(&mut self, key: KeyEvent) -> Option<Action> {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c' | 's'), KeyModifiers::CONTROL)
            | (KeyCode::Enter, KeyModifiers::CONTROL)
            | (KeyCode::Esc, _) => {
                self.end_reason();
                self.cancel()
            }
            (KeyCode::Enter, KeyModifiers::SHIFT) | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.input.insert('\n');
                None
            }
            (KeyCode::Enter, _) => {
                let reason = self.input.trimmed().expanded();
                let id = self.end_reason()?;
                // The tool never runs either way, so the turn is thinking again.
                self.set_activity(Activity::Thinking);
                Some(Action::Answer {
                    id,
                    approve: false,
                    reason: Some(reason).filter(|reason| !reason.is_empty()),
                    always: false,
                })
            }
            (KeyCode::Up, _) => {
                self.input.up(self.view.input_width);
                None
            }
            (KeyCode::Down, _) => {
                self.input.down(self.view.input_width);
                None
            }
            _ => {
                self.edit(key);
                None
            }
        }
    }

    /// Take the input over for the reason of the change waiting; whatever was
    /// in it comes back afterwards.
    fn ask_reason(&mut self) {
        let Some(id) = self.approval.take() else {
            return;
        };
        self.end_reason();
        self.set_activity(Activity::Reasoning);
        let draft = mem::take(&mut self.input);
        self.reason = Some(Reason { id, draft });
    }

    /// Stop asking for a reason and put the draft back in the input; the
    /// rejected call's id, if one was waiting.
    fn end_reason(&mut self) -> Option<u64> {
        let reason = self.reason.take()?;
        self.input = reason.draft;
        Some(reason.id)
    }

    /// While a question waits, the input takes the answer: Enter sends it
    /// (`/exit` still quits), and the keys that stop a turn cancel it, as
    /// during an approval. Up and Down move in the answer only.
    fn on_question_key(&mut self, key: KeyEvent) -> Option<Action> {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c' | 's'), KeyModifiers::CONTROL)
            | (KeyCode::Enter, KeyModifiers::CONTROL)
            | (KeyCode::Esc, _) => {
                self.end_question();
                self.cancel()
            }
            (KeyCode::Enter, _) if self.is_exit() => Some(Action::Quit),
            (KeyCode::Enter, KeyModifiers::SHIFT) | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.input.insert('\n');
                None
            }
            (KeyCode::Enter, _) => {
                let answer = self.input.trimmed().expanded();
                let id = self.end_question()?;
                self.set_activity(Activity::Thinking);
                let answer = (!answer.is_empty()).then_some(answer);
                Some(Action::Reply { id, answer })
            }
            (KeyCode::Up, _) => {
                self.input.up(self.view.input_width);
                None
            }
            (KeyCode::Down, _) => {
                self.input.down(self.view.input_width);
                None
            }
            _ => {
                self.edit(key);
                None
            }
        }
    }

    /// Stop waiting for an answer and put the draft back in the input; the
    /// question's id, if one was waiting.
    fn end_question(&mut self) -> Option<u64> {
        let question = self.question.take()?;
        self.input = question.draft;
        Some(question.id)
    }

    /// Send the input, or queue it while a turn runs.
    fn submit(&mut self) -> Option<Action> {
        if self.input.is_empty() {
            return None;
        }
        if self.is_exit() {
            return Some(Action::Quit);
        }
        // A command isn't queued: it would merge with the prompts queued.
        if self.turn.is_some() && self.is_command() {
            return None;
        }
        let prompt = self.input.trimmed();
        self.input.clear();
        self.recall = None;
        if self.past.last().map(Prompt::expanded) != Some(prompt.expanded()) {
            self.past.push(prompt.clone());
        }
        if self.turn.is_some() {
            match &mut self.queued {
                Some(queued) => queued.push_line(&prompt),
                None => self.queued = Some(prompt),
            }
            return None;
        }
        // The prompt withdraws it; it's asked again after the turn.
        self.held = None;
        self.turn = Some(Turn::new(Instant::now()));
        Some(Action::Submit(prompt))
    }

    /// What background subagent `id` is called: "subagent 1", or "coder 1"
    /// for the named agent "coder".
    pub(crate) fn called(&self, id: u64) -> String {
        let agent = self.subagents.get(&id).and_then(|s| s.agent.as_deref());
        format!("{} {id}", agent.unwrap_or("subagent"))
    }

    /// What a background subagent asked while the user typed, once the input
    /// is empty and nothing else waits for them.
    pub(crate) fn show_held(&mut self) -> Vec<Committed> {
        let busy = self.turn.is_some()
            || !self.input.is_empty()
            || self.approval.is_some()
            || self.reason.is_some()
            || self.question.is_some();
        match self.held.take_if(|_| !busy) {
            Some(event) => self.on_event(event),
            None => Vec::new(),
        }
    }

    /// Queue the input, then cancel the turn so the queue is sent at once.
    fn send_now(&mut self) -> Option<Action> {
        if self.turn.is_none() || self.is_exit() {
            return self.submit();
        }
        self.submit();
        self.queued.as_ref()?;
        self.cancel()
    }

    /// Whether the input is a command for the session, such as `/compact`.
    fn is_command(&self) -> bool {
        matches!(
            Command::from_input(self.input.expanded()),
            Command::Compact { .. }
        )
    }

    fn is_exit(&self) -> bool {
        matches!(self.input.expanded().trim(), "/exit" | "/quit")
    }

    /// Show the prompt sent before the one shown, keeping the draft.
    fn recall_older(&mut self) {
        let older = match &self.recall {
            Some((i, _)) => i.checked_sub(1),
            None => self.past.len().checked_sub(1),
        };
        let Some(i) = older else { return };
        match &mut self.recall {
            Some((shown, _)) => *shown = i,
            None => self.recall = Some((i, mem::take(&mut self.input))),
        }
        self.input = self.past[i].clone();
    }

    /// Show the prompt sent after the one shown, or the draft after the newest.
    fn recall_newer(&mut self) {
        let Some((shown, _)) = &mut self.recall else {
            return;
        };
        if *shown + 1 < self.past.len() {
            *shown += 1;
            self.input = self.past[*shown].clone();
        } else if let Some((_, draft)) = self.recall.take() {
            self.input = draft;
        }
    }

    /// Once the turn has ended, the queued prompt to send.
    pub(crate) fn send_queued(&mut self) -> Option<Action> {
        if self.turn.is_some() {
            return None;
        }
        let prompt = self.queued.take()?;
        self.turn = Some(Turn::new(Instant::now()));
        Some(Action::Submit(prompt))
    }

    /// Pasted text goes into the input, newlines and all; a waiting change
    /// takes only y or n.
    pub(crate) fn on_paste(&mut self, text: &str) {
        if self.approval.is_none() {
            self.input.paste(text, self.settings.paste_token_chars);
        }
    }

    pub(crate) fn on_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_by(-i64::from(WHEEL_ROWS)),
            MouseEventKind::ScrollDown => self.scroll_by(i64::from(WHEEL_ROWS)),
            _ => None,
        };
    }

    /// Move the history by `rows` (up when negative). Reaching the bottom
    /// follows it again, so new output shows; above it, the view stays put.
    fn scroll_by(&mut self, rows: i64) -> Option<Action> {
        let bottom = i64::from(self.view.bottom());
        let top = i64::from(self.scroll.unwrap_or(self.view.bottom())) + rows;
        self.scroll = (top < bottom).then(|| top.max(0) as u32);
        None
    }

    /// Ask to cancel the running turn, once.
    fn cancel(&mut self) -> Option<Action> {
        let turn = self.turn.as_mut()?;
        if turn.activity == Activity::Cancelling {
            return None;
        }
        turn.activity = Activity::Cancelling;
        Some(Action::Cancel)
    }

    /// Animate the activity row.
    pub(crate) fn on_tick(&mut self, now: Instant) {
        if let Some(turn) = &mut self.turn {
            turn.frame += 1;
            turn.elapsed = now.saturating_duration_since(turn.started);
        }
        for subagent in self.subagents.values_mut() {
            subagent.elapsed = now.saturating_duration_since(subagent.started);
        }
    }

    /// Show `activity` unless a cancel is already under way.
    fn set_activity(&mut self, activity: Activity) {
        if let Some(turn) = &mut self.turn
            && turn.activity != Activity::Cancelling
        {
            turn.activity = activity;
        }
    }

    pub(crate) fn on_event(&mut self, event: Event) -> Vec<Committed> {
        match event {
            Event::ReasoningDelta { text } => {
                self.streaming_reasoning.push_str(&text);
                Vec::new()
            }
            Event::TextDelta { text } => {
                self.streaming_text.push_str(&text);
                self.take_thought().into_iter().collect()
            }
            Event::ToolCallStreaming { name, bytes } => {
                self.set_activity(Activity::Writing { name, bytes });
                self.take_thought().into_iter().collect()
            }
            Event::ToolCallStarted { id, name, args } => {
                self.set_activity(Activity::Running(name.clone()));
                self.calls.insert(id, name.clone());
                let mut committed = self.take_reply();
                // The question, or the plan, shows instead.
                if name != ASK_USER && name != UPDATE_PLAN {
                    committed.push(Committed::ToolCall { name, args });
                }
                committed
            }
            // The prompt sent meanwhile withdrew it; it comes again after
            // the turn.
            Event::ApprovalRequested {
                subagent: Some(_), ..
            }
            | Event::QuestionAsked {
                subagent: Some(_), ..
            } if self.turn.is_some() => Vec::new(),
            Event::ApprovalRequested {
                subagent: Some(_), ..
            }
            | Event::QuestionAsked {
                subagent: Some(_), ..
            } if !self.input.is_empty() => {
                self.held = Some(event);
                Vec::new()
            }
            Event::QuestionAsked {
                id,
                question,
                subagent,
            } => {
                self.set_activity(Activity::Answering);
                self.asker = subagent.map(|id| self.called(id));
                self.end_question();
                let draft = mem::take(&mut self.input);
                self.question = Some(Question { id, draft });
                let mut committed = self.take_reply();
                committed.extend(self.asker.clone().map(Committed::Asks));
                committed.push(Committed::Question(question));
                committed
            }
            Event::ApprovalRequested {
                id,
                change,
                always,
                subagent,
            } => {
                self.set_activity(Activity::Approving);
                self.asker = subagent.map(|id| self.called(id));
                self.approval = Some(id);
                self.always = always;
                let mut committed = self.take_reply();
                committed.extend(self.asker.clone().map(Committed::Asks));
                committed.push(Committed::Change(change));
                committed
            }
            Event::ToolCallFinished { id, result } => {
                self.set_activity(Activity::Thinking);
                self.approval = None;
                self.end_reason();
                self.end_question();
                let name = self.calls.remove(&id).unwrap_or_default();
                // The plan shows instead, unless it was refused.
                if name == UPDATE_PLAN && matches!(result, ToolResult::Output(_)) {
                    return Vec::new();
                }
                vec![Committed::ToolResult { name, result }]
            }
            Event::Paused { secs } => {
                if let Some(turn) = &self.turn {
                    let until = turn.started.elapsed() + Duration::from_secs(secs);
                    self.set_activity(Activity::Cooling { until });
                }
                Vec::new()
            }
            Event::Error { message } => {
                if let Some(turn) = &mut self.turn {
                    turn.failed = true;
                }
                let mut committed = self.take_reply();
                committed.push(Committed::Error(message));
                committed
            }
            Event::ContextLimit { tokens } => {
                self.context_limit = tokens;
                Vec::new()
            }
            Event::ContextUsed { tokens } => {
                self.context_used = Some(tokens);
                Vec::new()
            }
            Event::Compacted { before, after } => vec![Committed::Compacted { before, after }],
            Event::Plan { steps } => vec![Committed::Plan(steps)],
            // The model hears of these with the next prompt.
            Event::CommandFinished {
                id,
                command,
                exit,
                output,
                ..
            } => {
                let ending = match exit {
                    Exit::Code(code) => format!("exited with {code}"),
                    Exit::Killed => "was killed".into(),
                    Exit::TimedOut { secs } => format!("timed out after {secs} s"),
                    Exit::Cancelled => "was stopped".into(),
                };
                vec![Committed::Finished {
                    title: format!("command {id} {ending} · {command}"),
                    failed: exit != Exit::Code(0),
                    text: output,
                }]
            }
            Event::SubagentFinished {
                id,
                task,
                result,
                failed,
                stopped,
                ..
            } => {
                let called = self.called(id);
                self.subagents.remove(&id);
                let ending = match (stopped, failed) {
                    (true, _) => "was stopped",
                    (false, true) => "failed",
                    (false, false) => "finished",
                };
                vec![Committed::Finished {
                    title: format!("{called} {ending} · {}", short(&task)),
                    failed,
                    text: result,
                }]
            }
            Event::CommandLost { id, command } => vec![Committed::Finished {
                title: format!("command {id} was stopped when axon closed · {command}"),
                failed: true,
                text: String::new(),
            }],
            Event::SubagentLost { id, task, worktree } => {
                let called = self.called(id);
                self.subagents.remove(&id);
                vec![Committed::Finished {
                    title: format!("{called} was stopped when axon closed · {}", short(&task)),
                    failed: true,
                    text: worktree
                        .map(|name| format!("What it did is in the worktree {name}."))
                        .unwrap_or_default(),
                }]
            }
            // The tool call shows it.
            Event::CommandStarted { .. } => Vec::new(),
            Event::SubagentStarted { id, agent, .. } => {
                let subagent = self.subagents.entry(id).or_insert_with(Subagent::new);
                subagent.agent = agent;
                Vec::new()
            }
            // One in the background can come just before its start.
            Event::SubagentStep { id, name, args, .. } => {
                let step = step(&name, &args);
                match id {
                    Some(id) => {
                        let subagent = self.subagents.entry(id).or_insert_with(Subagent::new);
                        subagent.step = Some(step);
                    }
                    None => self.set_activity(Activity::Running(format!("subagent · {step}"))),
                }
                Vec::new()
            }
            // Kept in the session for measuring; not shown.
            Event::Usage(_) => Vec::new(),
            Event::ModeChanged { mode } => {
                self.mode = mode;
                Vec::new()
            }
            Event::RuleAdded { rule, agent } => vec![Committed::RuleAdded { rule, agent }],
            Event::History { items } => items
                .into_iter()
                .flat_map(|item| match item {
                    Past::Prompt(text) => vec![Committed::User(text)],
                    Past::Event(event) => self.on_event(event),
                })
                .collect(),
            Event::TurnEnded { stop } => {
                if let Some(turn) = self.turn.take() {
                    self.finished = Some(Finished {
                        stop,
                        at: Local::now(),
                        took: turn.started.elapsed(),
                        failed: turn.failed,
                    });
                }
                self.approval = None;
                self.end_reason();
                self.end_question();
                self.calls.clear();
                let mut committed = self.take_reply();
                match stop {
                    StopReason::EndTurn => {}
                    StopReason::MaxTurnRequests => committed.push(Committed::Error(
                        "stopped: too many model requests for one prompt".into(),
                    )),
                    StopReason::Cancelled => committed.push(Committed::Cancelled),
                    StopReason::MaxTokens => committed.push(Committed::Error(
                        "stopped: the reply reached the token limit (AXON_MAX_TOKENS)".into(),
                    )),
                }
                committed
            }
        }
    }

    /// The reasoning so far, then the reply so far.
    fn take_reply(&mut self) -> Vec<Committed> {
        let mut committed: Vec<_> = self.take_thought().into_iter().collect();
        let text = mem::take(&mut self.streaming_text);
        let text = text.trim();
        if !text.is_empty() {
            committed.push(Committed::Agent(text.into()));
        }
        committed
    }

    fn take_thought(&mut self) -> Option<Committed> {
        let text = mem::take(&mut self.streaming_reasoning);
        let text = text.trim();
        (!text.is_empty()).then(|| Committed::Thought(text.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn busy_app() -> App {
        App {
            turn: Some(Turn::new(Instant::now())),
            ..App::default()
        }
    }

    fn activity(app: &App) -> &Activity {
        &app.turn.as_ref().unwrap().activity
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    fn delta(text: &str) -> Event {
        Event::TextDelta { text: text.into() }
    }

    const END: Event = Event::TurnEnded {
        stop: StopReason::EndTurn,
    };

    #[test]
    fn history_commits_what_the_session_showed_without_a_finished_line() {
        let mut app = App::default();
        let items = vec![
            Past::Prompt("hi".into()),
            Past::Event(Event::ReasoningDelta { text: "Hm".into() }),
            Past::Event(delta("Hello")),
            Past::Event(END),
            Past::Prompt("stop".into()),
            Past::Event(Event::TurnEnded {
                stop: StopReason::Cancelled,
            }),
        ];

        assert_eq!(
            app.on_event(Event::History { items }),
            [
                Committed::User("hi".into()),
                Committed::Thought("Hm".into()),
                Committed::Agent("Hello".into()),
                Committed::User("stop".into()),
                Committed::Cancelled,
            ]
        );
        assert!(app.finished.is_none() && app.turn.is_none());
    }

    fn subagent_step(id: Option<u64>, args: &str) -> Event {
        Event::SubagentStep {
            call: 4,
            id,
            name: "run_command".into(),
            args: args.into(),
        }
    }

    #[test]
    fn a_running_background_subagent_has_a_line_until_it_ends() {
        let mut app = App::default();
        let started = Event::SubagentStarted {
            id: 1,
            call: 4,
            task: "Flash it.".into(),
            agent: None,
            worktree: None,
        };
        assert_eq!(app.on_event(started), []);
        assert_eq!(app.subagents[&1].step, None);
        let args = r#"{"timeout": 5, "command": "make flash\nmake test"}"#;
        assert_eq!(app.on_event(subagent_step(Some(1), args)), []);
        assert_eq!(
            app.subagents[&1].step.as_deref(),
            Some("run_command make flash")
        );
        app.on_tick(app.subagents[&1].started + Duration::from_secs(130));
        assert_eq!(app.subagents[&1].elapsed, Duration::from_secs(130));

        // A step that comes just before the start isn't lost.
        app.on_event(subagent_step(Some(2), "{}"));
        app.on_event(Event::SubagentStarted {
            id: 2,
            call: 5,
            task: "Check it.".into(),
            agent: None,
            worktree: None,
        });
        assert_eq!(app.subagents[&2].step.as_deref(), Some("run_command"));

        for id in [1, 2] {
            app.on_event(Event::SubagentFinished {
                id,
                call: 4,
                task: "Flash it.".into(),
                result: "Done.".into(),
                failed: false,
                stopped: false,
            });
        }
        assert!(app.subagents.is_empty());
    }

    #[test]
    fn a_named_agent_is_called_by_its_name() {
        let mut app = App::default();
        app.on_event(subagent_step(Some(1), "{}")); // before its start
        app.on_event(Event::SubagentStarted {
            id: 1,
            call: 4,
            task: "Flash it.".into(),
            agent: Some("coder".into()),
            worktree: None,
        });
        assert_eq!(app.called(1), "coder 1");
        assert_eq!(
            app.on_event(subagent_asks())[0],
            Committed::Asks("coder 1".into())
        );
        let finished = app.on_event(Event::SubagentFinished {
            id: 1,
            call: 4,
            task: "Flash it.".into(),
            result: "Done.".into(),
            failed: false,
            stopped: false,
        });
        assert_eq!(
            finished,
            [Committed::Finished {
                title: "coder 1 finished · Flash it.".into(),
                failed: false,
                text: "Done.".into(),
            }]
        );
    }

    #[test]
    fn a_waiting_subagents_step_shows_in_the_activity_row() {
        let mut app = busy_app();
        app.on_event(subagent_step(None, r#"{"command": "ls"}"#));
        assert_eq!(
            *activity(&app),
            Activity::Running("subagent · run_command ls".into())
        );
        assert!(app.subagents.is_empty());
    }

    #[test]
    fn a_resumed_session_shows_no_line_for_old_subagents() {
        let mut app = App::default();
        let started = |id| {
            Past::Event(Event::SubagentStarted {
                id,
                call: 4,
                task: "Check.".into(),
                agent: None,
                worktree: None,
            })
        };
        let lost = Past::Event(Event::SubagentLost {
            id: 1,
            task: "Check.".into(),
            worktree: None,
        });
        let items = vec![started(1), lost];
        app.on_event(Event::History { items });
        assert!(app.subagents.is_empty());
    }

    #[test]
    fn work_lost_when_axon_closed_shows_as_stopped() {
        let mut app = App::default();
        let items = vec![
            Past::Event(Event::CommandLost {
                id: 1,
                command: "make".into(),
            }),
            Past::Event(Event::SubagentLost {
                id: 2,
                task: "Check it.\nReport.".into(),
                worktree: None,
            }),
        ];
        let lost = |title: &str| Committed::Finished {
            title: title.into(),
            failed: true,
            text: String::new(),
        };
        assert_eq!(
            app.on_event(Event::History { items }),
            [
                lost("command 1 was stopped when axon closed · make"),
                lost("subagent 2 was stopped when axon closed · Check it."),
            ]
        );
    }

    /// Background subagent 1 asks to run `make flash`, as tool call 7.
    fn subagent_asks() -> Event {
        Event::ApprovalRequested {
            id: 7,
            change: flash(),
            always: vec![],
            subagent: Some(1),
        }
    }

    fn flash() -> Change {
        Change::RunCommand {
            command: "make flash".into(),
            background: false,
        }
    }

    #[test]
    fn a_background_subagents_request_between_turns_takes_y_and_esc_puts_it_off() {
        let mut app = App::default();
        assert_eq!(
            app.on_event(subagent_asks()),
            [
                Committed::Asks("subagent 1".into()),
                Committed::Change(flash())
            ]
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Some(Action::Answer {
                id: 7,
                approve: true,
                reason: None,
                always: false,
            })
        );

        app.on_event(subagent_asks());
        assert_eq!(app.on_key(key(KeyCode::Esc)), None, "nothing is sent");
        assert_eq!(app.approval, None);
        type_text(&mut app, "hi");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Submit("hi".into()))
        );
        // One that crossed the prompt was withdrawn by it.
        assert_eq!(app.on_event(subagent_asks()), []);
        assert_eq!(app.approval, None);
    }

    #[test]
    fn a_background_subagents_question_takes_an_answer_between_turns() {
        let mut app = App::default();
        let asked = app.on_event(Event::QuestionAsked {
            id: 7,
            question: "Which port?".into(),
            subagent: Some(1),
        });
        assert_eq!(
            asked,
            [
                Committed::Asks("subagent 1".into()),
                Committed::Question("Which port?".into())
            ]
        );
        type_text(&mut app, "ttyUSB0");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Reply {
                id: 7,
                answer: Some("ttyUSB0".into()),
            })
        );
        assert!(app.turn.is_none());
    }

    #[test]
    fn a_background_subagents_request_waits_for_an_empty_input() {
        let mut app = App::default();
        type_text(&mut app, "s");
        assert_eq!(app.on_event(subagent_asks()), []);
        type_text(&mut app, "y");
        assert_eq!(app.input.text(), "sy", "typing goes on");
        assert_eq!(app.show_held(), []);
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(
            app.show_held(),
            [
                Committed::Asks("subagent 1".into()),
                Committed::Change(flash())
            ]
        );
        assert_eq!(app.approval, Some(7));

        // Sent instead, the prompt withdraws it.
        let mut app = App::default();
        type_text(&mut app, "hi");
        app.on_event(subagent_asks());
        app.on_key(key(KeyCode::Enter));
        app.on_event(END);
        assert_eq!(app.show_held(), []);
    }

    #[test]
    fn enter_submits_the_trimmed_input_and_marks_busy() {
        let mut app = App::default();
        type_text(&mut app, " hi ");

        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Submit("hi".into()))
        );
        assert_eq!(app.input.text(), "");
        assert!(app.turn.is_some());
    }

    #[test]
    fn enter_with_blank_input_does_nothing() {
        let mut app = App::default();
        type_text(&mut app, "  ");

        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert!(app.turn.is_none());
    }

    #[test]
    fn shift_enter_and_ctrl_j_insert_a_newline() {
        let mut app = App::default();
        type_text(&mut app, "a");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        type_text(&mut app, "b");
        app.on_key(ctrl('j'));

        assert_eq!(app.input.text(), "a\nb\n");
    }

    #[test]
    fn backspace_removes_the_last_char() {
        let mut app = App::default();
        type_text(&mut app, "hé");
        app.on_key(key(KeyCode::Backspace));

        assert_eq!(app.input.text(), "h");
    }

    #[test]
    fn shift_types_and_other_modifiers_do_not() {
        let mut app = App::default();
        app.on_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
        app.on_key(ctrl('x'));
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));

        assert_eq!(app.input.text(), "A");
    }

    #[test]
    fn ctrl_c_quits_while_idle() {
        let mut app = App::default();

        assert_eq!(app.on_key(ctrl('c')), Some(Action::Quit));
        assert_eq!(app.on_key(key(KeyCode::Esc)), None);
    }

    #[test]
    fn esc_or_ctrl_c_cancels_a_turn_once() {
        for cancel_key in [key(KeyCode::Esc), ctrl('c')] {
            let mut app = busy_app();

            assert_eq!(app.on_key(cancel_key), Some(Action::Cancel));
            assert_eq!(*activity(&app), Activity::Cancelling);
            assert_eq!(app.on_key(cancel_key), None);
        }
    }

    #[test]
    fn exit_and_quit_quit_while_idle_or_during_a_turn() {
        for app in [App::default, busy_app] {
            for command in ["/exit", " /quit "] {
                for send in [key(KeyCode::Enter), ctrl('s')] {
                    let mut app = app();
                    type_text(&mut app, command);

                    assert_eq!(app.on_key(send), Some(Action::Quit));
                }
            }
        }
    }

    #[test]
    fn exit_inside_a_prompt_is_sent() {
        let mut app = App::default();
        type_text(&mut app, "/exit now");

        assert!(matches!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Submit(_))
        ));
    }

    #[test]
    fn activity_follows_tool_calls_but_cancelling_sticks() {
        let mut app = busy_app();
        let started = || Event::ToolCallStarted {
            id: 1,
            name: "list_dir".into(),
            args: "{}".into(),
        };
        let finished = || Event::ToolCallFinished {
            id: 1,
            result: ToolResult::Output(String::new()),
        };

        app.on_event(started());
        assert_eq!(*activity(&app), Activity::Running("list_dir".into()));
        app.on_event(finished());
        assert_eq!(*activity(&app), Activity::Thinking);

        app.on_key(key(KeyCode::Esc));
        app.on_event(started());
        assert_eq!(*activity(&app), Activity::Cancelling);
    }

    #[test]
    fn ticks_advance_the_spinner_and_the_clock() {
        let mut app = busy_app();
        let started = app.turn.as_ref().unwrap().started;

        app.on_tick(started + Duration::from_secs(3));

        let turn = app.turn.as_ref().unwrap();
        assert_eq!((turn.frame, turn.elapsed), (1, Duration::from_secs(3)));
    }

    #[test]
    fn cancelled_turn_commits_the_partial_reply_then_cancelled() {
        let mut app = busy_app();
        app.on_event(delta("partial"));

        assert_eq!(
            app.on_event(Event::TurnEnded {
                stop: StopReason::Cancelled
            }),
            [Committed::Agent("partial".into()), Committed::Cancelled]
        );
        assert!(app.turn.is_none());
    }

    #[test]
    fn deltas_stream_then_turn_end_commits_the_reply() {
        let mut app = busy_app();

        assert!(app.on_event(delta("Hel")).is_empty());
        assert!(app.on_event(delta("lo")).is_empty());
        assert_eq!(app.streaming_text, "Hello");

        assert_eq!(app.on_event(END), [Committed::Agent("Hello".into())]);
        assert_eq!(app.streaming_text, "");
        assert!(app.turn.is_none());
    }

    #[test]
    fn error_commits_the_partial_reply_then_the_error() {
        let mut app = App::default();
        app.on_event(delta("partial"));

        assert_eq!(
            app.on_event(Event::Error {
                message: "boom".into()
            }),
            [
                Committed::Agent("partial".into()),
                Committed::Error("boom".into())
            ]
        );
    }

    #[test]
    fn a_turn_that_errored_finishes_as_failed() {
        let mut app = busy_app();
        app.on_event(Event::Error {
            message: "boom".into(),
        });
        app.on_event(END);

        assert!(app.finished.unwrap().failed);
    }

    #[test]
    fn committed_reply_is_trimmed() {
        let mut app = App::default();
        app.on_event(delta("\n\nHello\n"));

        assert_eq!(app.on_event(END), [Committed::Agent("Hello".into())]);
    }

    #[test]
    fn tool_call_commits_the_text_before_it_then_the_call_and_result() {
        let mut app = App::default();
        app.on_event(delta("Let me look."));

        assert_eq!(
            app.on_event(Event::ToolCallStarted {
                id: 1,
                name: "list_dir".into(),
                args: "{}".into()
            }),
            [
                Committed::Agent("Let me look.".into()),
                Committed::ToolCall {
                    name: "list_dir".into(),
                    args: "{}".into()
                }
            ]
        );
        assert_eq!(
            app.on_event(Event::ToolCallFinished {
                id: 1,
                result: ToolResult::Output("src/\n".into())
            }),
            [Committed::ToolResult {
                name: "list_dir".into(),
                result: ToolResult::Output("src/\n".into())
            }]
        );
    }

    #[test]
    fn turn_limit_is_explained() {
        let mut app = busy_app();

        let committed = app.on_event(Event::TurnEnded {
            stop: StopReason::MaxTurnRequests,
        });

        assert!(matches!(&committed[..], [Committed::Error(e)] if e.contains("too many")));
        assert!(app.turn.is_none());
    }

    #[test]
    fn reasoning_streams_then_commits_when_the_reply_starts() {
        let mut app = busy_app();

        assert!(
            app.on_event(Event::ReasoningDelta { text: "Hmm".into() })
                .is_empty()
        );
        assert_eq!(app.streaming_reasoning, "Hmm");

        let committed = app.on_event(Event::TextDelta { text: "391".into() });

        assert_eq!(committed, [Committed::Thought("Hmm".into())]);
        assert!(app.streaming_reasoning.is_empty());
        assert_eq!(app.streaming_text, "391");
    }

    #[test]
    fn a_streaming_tool_call_shows_its_size_and_commits_the_reasoning() {
        let mut app = busy_app();
        app.on_event(Event::ReasoningDelta {
            text: "I'll edit it.".into(),
        });

        let committed = app.on_event(Event::ToolCallStreaming {
            name: "edit_file".into(),
            bytes: 3200,
        });

        assert_eq!(committed, [Committed::Thought("I'll edit it.".into())]);
        assert_eq!(
            app.turn.unwrap().activity,
            Activity::Writing {
                name: "edit_file".into(),
                bytes: 3200
            }
        );
    }

    #[test]
    fn enter_during_a_turn_queues_the_prompt_until_the_turn_ends() {
        let mut app = busy_app();
        type_text(&mut app, "next");

        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert_eq!(app.queued.as_ref().map(Prompt::text), Some("next"));
        assert_eq!(app.input.text(), "");
        assert_eq!(app.send_queued(), None, "the turn still runs");

        app.on_event(Event::TurnEnded {
            stop: StopReason::EndTurn,
        });

        assert_eq!(app.send_queued(), Some(Action::Submit("next".into())));
        assert!(app.turn.is_some());
        assert_eq!(app.queued, None);
    }

    #[test]
    fn a_cancelled_turn_sends_the_queued_prompts_as_one() {
        let mut app = busy_app();
        type_text(&mut app, "first");
        app.on_key(key(KeyCode::Enter));
        type_text(&mut app, "second");
        app.on_key(key(KeyCode::Enter));
        type_text(&mut app, "typing");
        app.on_key(key(KeyCode::Esc));

        app.on_event(Event::TurnEnded {
            stop: StopReason::Cancelled,
        });

        assert_eq!(
            app.send_queued(),
            Some(Action::Submit("first\nsecond".into()))
        );
        assert_eq!(app.input.text(), "typing");
    }

    #[test]
    fn ctrl_enter_and_ctrl_s_queue_the_input_and_cancel_the_turn() {
        for send_now in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            ctrl('s'),
        ] {
            let mut app = busy_app();
            type_text(&mut app, "first");
            app.on_key(key(KeyCode::Enter));
            type_text(&mut app, "now");

            assert_eq!(app.on_key(send_now), Some(Action::Cancel));
            assert_eq!(app.queued.as_ref().map(Prompt::text), Some("first\nnow"));
            assert_eq!(*activity(&app), Activity::Cancelling);
        }
    }

    #[test]
    fn a_command_typed_during_a_turn_stays_in_the_input_and_isnt_queued() {
        let mut app = busy_app();
        type_text(&mut app, "fix it");
        app.on_key(key(KeyCode::Enter));
        type_text(&mut app, "/compact the bug");

        assert_eq!(app.on_key(key(KeyCode::Enter)), None);

        assert_eq!(app.input.expanded(), "/compact the bug");
        assert_eq!(
            app.queued.as_ref().map(Prompt::expanded).as_deref(),
            Some("fix it")
        );
    }

    #[test]
    fn ctrl_enter_with_nothing_queued_or_typed_leaves_the_turn_running() {
        for send_now in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            ctrl('s'),
        ] {
            let mut app = busy_app();
            type_text(&mut app, "  ");

            assert_eq!(app.on_key(send_now), None);
            assert_eq!(*activity(&app), Activity::Thinking);
        }
    }

    #[test]
    fn a_turn_that_ends_while_cancelling_still_sends_the_queue() {
        let mut app = busy_app();
        type_text(&mut app, "next");
        app.on_key(key(KeyCode::Enter));
        app.on_key(key(KeyCode::Esc));

        app.on_event(Event::TurnEnded {
            stop: StopReason::EndTurn,
        });

        assert_eq!(app.send_queued(), Some(Action::Submit("next".into())));
    }

    #[test]
    fn ctrl_enter_while_idle_sends_like_enter() {
        let mut app = App::default();
        type_text(&mut app, "hi");

        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(Action::Submit("hi".into()))
        );
    }

    #[test]
    fn token_limit_is_explained() {
        let mut app = busy_app();

        let committed = app.on_event(Event::TurnEnded {
            stop: StopReason::MaxTokens,
        });

        assert!(matches!(&committed[..], [Committed::Error(e)] if e.contains("AXON_MAX_TOKENS")));
    }

    #[test]
    fn turn_end_records_how_it_ended() {
        let mut app = busy_app();

        app.on_event(Event::TurnEnded {
            stop: StopReason::Cancelled,
        });

        assert_eq!(app.finished.map(|f| f.stop), Some(StopReason::Cancelled));
    }

    #[test]
    fn a_pause_cools_down_until_its_end() {
        let mut app = busy_app();

        assert!(app.on_event(Event::Paused { secs: 30 }).is_empty());
        let Activity::Cooling { until } = *activity(&app) else {
            panic!("{:?}", activity(&app));
        };
        assert!(until >= Duration::from_secs(30) && until < Duration::from_secs(31));
    }

    #[test]
    fn turn_end_without_text_commits_nothing() {
        let mut app = busy_app();

        assert!(app.on_event(END).is_empty());
        assert!(app.turn.is_none());
    }

    fn change() -> Change {
        Change::WriteFile {
            path: "a.txt".into(),
            old_text: None,
            new_text: "hi\n".into(),
        }
    }

    fn asked_app() -> App {
        let mut app = busy_app();
        app.on_event(Event::ToolCallStarted {
            id: 7,
            name: "write_file".into(),
            args: "{}".into(),
        });
        app.on_event(Event::ApprovalRequested {
            id: 7,
            change: change(),
            always: vec![],
            subagent: None,
        });
        app
    }

    fn finished(result: ToolResult) -> Event {
        Event::ToolCallFinished { id: 7, result }
    }

    #[test]
    fn a_plan_shows_instead_of_its_tool_call_unless_it_is_refused() {
        let mut app = busy_app();
        let started = |app: &mut App| {
            app.on_event(Event::ToolCallStarted {
                id: 7,
                name: UPDATE_PLAN.into(),
                args: "{}".into(),
            })
        };
        let steps = vec![Step {
            step: "lock".into(),
            status: axon_protocol::StepStatus::Pending,
        }];

        assert_eq!(started(&mut app), []);
        assert_eq!(
            app.on_event(Event::Plan {
                steps: steps.clone()
            }),
            [Committed::Plan(steps)]
        );
        assert_eq!(
            app.on_event(finished(ToolResult::Output("Plan updated.".into()))),
            []
        );
        started(&mut app);
        let refused = ToolResult::Failed("only one step can be in_progress at a time".into());
        assert_eq!(
            app.on_event(finished(refused.clone())),
            [Committed::ToolResult {
                name: UPDATE_PLAN.into(),
                result: refused
            }]
        );
    }

    #[test]
    fn approval_request_commits_the_reply_and_waits() {
        let mut app = busy_app();
        app.on_event(delta("I'll write it."));

        let committed = app.on_event(Event::ApprovalRequested {
            id: 7,
            change: change(),
            always: vec![],
            subagent: None,
        });

        assert_eq!(
            committed,
            [
                Committed::Agent("I'll write it.".into()),
                Committed::Change(change())
            ]
        );
        assert_eq!(*activity(&app), Activity::Approving);
        assert_eq!(app.approval, Some(7));
    }

    #[test]
    fn a_finished_command_or_task_is_shown_with_how_it_ended() {
        let mut app = App::default();
        assert_eq!(
            app.on_event(Event::CommandFinished {
                id: 1,
                call: 4,
                command: "make".into(),
                exit: Exit::Code(2),
                output: "boom".into(),
            }),
            [Committed::Finished {
                title: "command 1 exited with 2 · make".into(),
                failed: true,
                text: "boom".into(),
            }]
        );
        assert_eq!(
            app.on_event(Event::SubagentFinished {
                id: 2,
                call: 7,
                task: "Check the memory.\nUse system_info.".into(),
                result: "9 GB free".into(),
                failed: false,
                stopped: false,
            }),
            [Committed::Finished {
                title: "subagent 2 finished · Check the memory.".into(),
                failed: false,
                text: "9 GB free".into(),
            }]
        );
        let long = Event::SubagentFinished {
            id: 3,
            call: 9,
            task: "x".repeat(100),
            result: String::new(),
            failed: true,
            stopped: false,
        };
        assert_eq!(
            app.on_event(long),
            [Committed::Finished {
                title: format!("subagent 3 failed · {}…", "x".repeat(TASK_CHARS)),
                failed: true,
                text: String::new(),
            }]
        );
        let stopped = Event::SubagentFinished {
            id: 4,
            call: 11,
            task: "flash".into(),
            result: "stopped".into(),
            failed: true,
            stopped: true,
        };
        assert_eq!(
            app.on_event(stopped),
            [Committed::Finished {
                title: "subagent 4 was stopped · flash".into(),
                failed: true,
                text: "stopped".into(),
            }]
        );
    }

    #[test]
    fn a_approves_and_adds_the_offered_rules_and_does_nothing_without_them() {
        let mut app = asked_app();
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), None);
        assert_eq!(app.approval, Some(7));

        app.on_event(Event::ApprovalRequested {
            id: 8,
            change: change(),
            always: vec!["write_file(a.txt)".into()],
            subagent: None,
        });
        assert_eq!(
            app.on_key(key(KeyCode::Char('a'))),
            Some(Action::Answer {
                id: 8,
                approve: true,
                reason: None,
                always: true,
            })
        );
        assert!(app.approval.is_none() && app.always.is_empty());
        assert_eq!(
            app.on_event(Event::RuleAdded {
                rule: "write_file(a.txt)".into(),
                agent: None,
            }),
            [Committed::RuleAdded {
                rule: "write_file(a.txt)".into(),
                agent: None,
            }]
        );
    }

    #[test]
    fn shift_tab_asks_for_the_next_mode_at_any_time_and_the_session_sets_it() {
        let shift_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        let mut app = App::default();
        let next = |app: &mut App| match app.on_key(shift_tab) {
            Some(Action::SetMode(mode)) => {
                app.on_event(Event::ModeChanged { mode });
                mode
            }
            other => panic!("{other:?}"),
        };

        assert_eq!(next(&mut app), PermissionMode::AcceptEdits);
        assert_eq!(next(&mut app), PermissionMode::Auto);
        assert_eq!(next(&mut app), PermissionMode::Ask);
        // Shown only once the session says so.
        assert_eq!(
            app.on_key(shift_tab),
            Some(Action::SetMode(PermissionMode::AcceptEdits))
        );
        assert_eq!(app.mode, PermissionMode::Ask);
        // While a change waits for y or n, too; it keeps waiting.
        let mut asked = asked_app();
        assert_eq!(
            asked.on_key(shift_tab),
            Some(Action::SetMode(PermissionMode::AcceptEdits))
        );
        assert_eq!(asked.approval, Some(7));
    }

    #[test]
    fn y_accepts_runs_and_the_result_follows_the_change() {
        let mut app = asked_app();

        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Some(Action::Answer {
                id: 7,
                approve: true,
                reason: None,
                always: false,
            })
        );
        assert!(app.approval.is_none());
        assert_eq!(*activity(&app), Activity::Running("write_file".into()));
        assert_eq!(
            app.on_event(finished(ToolResult::Output("out".into()))),
            [Committed::ToolResult {
                name: "write_file".into(),
                result: ToolResult::Output("out".into())
            }]
        );
    }

    #[test]
    fn n_opens_the_reason_and_an_empty_line_rejects_the_call() {
        let mut app = asked_app();

        // `n` takes the input over for the reason: nothing is sent yet.
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), None);
        assert!(app.approval.is_none());
        assert!(app.reason.is_some());
        assert_eq!(*activity(&app), Activity::Reasoning);

        // An empty line rejects, as before.
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Answer {
                id: 7,
                approve: false,
                reason: None,
                always: false,
            })
        );
        assert!(app.reason.is_none());
        assert_eq!(*activity(&app), Activity::Thinking);
        assert_eq!(
            app.on_event(finished(ToolResult::Rejected)),
            [Committed::ToolResult {
                name: "write_file".into(),
                result: ToolResult::Rejected
            }]
        );
    }

    #[test]
    fn typing_a_reason_and_pressing_enter_rejects_saying_why() {
        let mut app = asked_app();
        app.on_key(key(KeyCode::Char('n')));
        for c in "use the shorter name".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }

        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Answer {
                id: 7,
                approve: false,
                reason: Some("use the shorter name".into()),
                always: false,
            })
        );
        assert!(app.reason.is_none());
        // The tool never ran, so the turn is thinking again.
        assert_eq!(*activity(&app), Activity::Thinking);
    }

    #[test]
    fn the_draft_comes_back_when_the_reason_is_given_or_cancelled() {
        for cancel in [false, true] {
            let mut app = busy_app();
            // The draft was in the input before the change was asked for.
            for c in "a prompt in the making".chars() {
                app.on_key(key(KeyCode::Char(c)));
            }
            app.on_event(Event::ToolCallStarted {
                id: 7,
                name: "write_file".into(),
                args: "{}".into(),
            });
            app.on_event(Event::ApprovalRequested {
                id: 7,
                change: change(),
                always: vec![],
                subagent: None,
            });

            app.on_key(key(KeyCode::Char('n')));
            assert_eq!(app.input.text(), "");
            if cancel {
                assert_eq!(app.on_key(key(KeyCode::Esc)), Some(Action::Cancel));
            } else {
                app.on_key(key(KeyCode::Char('x')));
                app.on_key(key(KeyCode::Enter));
            }
            assert_eq!(app.input.text(), "a prompt in the making");
            assert!(app.reason.is_none());
        }
    }

    #[test]
    fn other_keys_are_ignored_while_asked() {
        let mut app = asked_app();

        assert_eq!(app.on_key(key(KeyCode::Char('x'))), None);
        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert_eq!(app.on_key(ctrl('y')), None);
        assert_eq!(app.input.text(), "");
        assert!(app.approval.is_some());
    }

    #[test]
    fn esc_ctrl_enter_and_ctrl_s_while_asked_cancel_the_turn() {
        for cancel in [
            key(KeyCode::Esc),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            ctrl('s'),
        ] {
            let mut app = asked_app();

            assert_eq!(app.on_key(cancel), Some(Action::Cancel));
            assert!(app.approval.is_none());
            assert_eq!(*activity(&app), Activity::Cancelling);
        }
    }

    fn scrolled_app() -> App {
        App {
            view: View {
                height: 10,
                rows: 50,
                input_width: 20,
                input_top: 0,
            },
            ..App::default()
        }
    }

    fn wheel(kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn wheel_scrolls_up_from_the_bottom_and_back_to_following_it() {
        let mut app = scrolled_app();

        app.on_mouse(wheel(MouseEventKind::ScrollUp));
        assert_eq!(app.scroll, Some(40 - WHEEL_ROWS));

        app.on_mouse(wheel(MouseEventKind::ScrollDown));
        assert_eq!(app.scroll, None);
    }

    #[test]
    fn page_keys_move_a_pane_and_stop_at_the_top() {
        let mut app = scrolled_app();

        app.on_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll, Some(30));
        for _ in 0..5 {
            app.on_key(key(KeyCode::PageUp));
        }
        assert_eq!(app.scroll, Some(0));

        app.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        assert_eq!(app.scroll, None);
    }

    #[test]
    fn end_moves_in_the_input_and_leaves_the_history() {
        let mut app = scrolled_app();
        type_text(&mut app, "ab");
        app.on_key(key(KeyCode::PageUp));
        app.on_key(key(KeyCode::Home));

        app.on_key(key(KeyCode::End));
        type_text(&mut app, "c");

        assert_eq!(app.input.text(), "abc");
        assert_eq!(app.scroll, Some(30));
    }

    /// Send `text` as a prompt and end its turn.
    fn send(app: &mut App, text: &str) {
        type_text(app, text);
        app.on_key(key(KeyCode::Enter));
        app.turn = None;
    }

    fn history_app() -> App {
        let mut app = App::default();
        app.view.input_width = 40;
        app
    }

    #[test]
    fn up_and_down_step_through_sent_prompts_then_back_to_the_draft() {
        let mut app = history_app();
        send(&mut app, "one");
        send(&mut app, "two");
        type_text(&mut app, "draft");

        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "two");
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "one");
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "one");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "two");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "draft");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input.text(), "draft");
    }

    #[test]
    fn up_moves_through_a_recalled_prompt_before_the_one_before_it() {
        let mut app = history_app();
        send(&mut app, "one");
        app.input = "two\nlines".into();
        app.on_key(key(KeyCode::Enter));
        app.turn = None;

        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "two\nlines");
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "two\nlines");
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "one");
    }

    #[test]
    fn a_prompt_sent_twice_in_a_row_is_recalled_once() {
        let mut app = history_app();
        send(&mut app, "one");
        send(&mut app, "two");
        send(&mut app, "two");

        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "one");
    }

    #[test]
    fn a_queued_prompt_is_recalled_too() {
        let mut app = history_app();
        app.turn = Some(Turn::new(Instant::now()));
        type_text(&mut app, "later");
        app.on_key(key(KeyCode::Enter));

        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input.text(), "later");
    }

    #[test]
    fn keys_edit_at_the_cursor() {
        let mut app = scrolled_app();
        type_text(&mut app, "one two");
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
        app.on_key(key(KeyCode::Backspace));
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        app.on_key(key(KeyCode::Delete));
        app.on_key(ctrl('e'));
        app.on_key(key(KeyCode::Left));
        type_text(&mut app, "!");
        app.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        app.on_key(key(KeyCode::Up));
        app.on_key(ctrl('a'));
        type_text(&mut app, ">");

        assert_eq!(app.input.text(), ">netw!\no");
    }

    #[test]
    fn scrolling_works_while_asked() {
        let mut app = asked_app();
        app.view = scrolled_app().view;

        app.on_key(key(KeyCode::PageUp));

        assert_eq!(app.scroll, Some(30));
        assert_eq!(app.approval, Some(7));
    }

    #[test]
    fn the_context_limit_and_use_are_kept_for_the_session() {
        let mut app = App::default();

        app.on_event(Event::ContextLimit {
            tokens: Some(262144),
        });

        app.on_event(Event::ContextUsed { tokens: 5000 });

        assert_eq!(app.context_limit, Some(262144));
        assert_eq!(app.context_used, Some(5000));
    }

    /// A turn that asked "Which colour?" while "half" was typed in the input.
    fn questioned_app() -> App {
        let mut app = busy_app();
        type_text(&mut app, "half");
        app.on_event(Event::ToolCallStarted {
            id: 7,
            name: "ask_user".into(),
            args: r#"{"question":"Which colour?"}"#.into(),
        });
        app.on_event(Event::QuestionAsked {
            id: 7,
            question: "Which colour?".into(),
            subagent: None,
        });
        app
    }

    #[test]
    fn a_question_commits_the_reply_and_itself_but_not_the_call() {
        let mut app = busy_app();
        app.on_event(delta("Let me check."));

        let started = app.on_event(Event::ToolCallStarted {
            id: 7,
            name: "ask_user".into(),
            args: "{}".into(),
        });
        let asked = app.on_event(Event::QuestionAsked {
            id: 7,
            question: "Which colour?".into(),
            subagent: None,
        });

        assert_eq!(started, [Committed::Agent("Let me check.".into())]);
        assert_eq!(asked, [Committed::Question("Which colour?".into())]);
        assert_eq!(*activity(&app), Activity::Answering);
    }

    #[test]
    fn enter_sends_the_typed_answer_and_the_draft_comes_back() {
        let mut app = questioned_app();
        assert_eq!(app.input.text(), "", "the draft is put aside");

        type_text(&mut app, "blue");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Reply {
                id: 7,
                answer: Some("blue".into())
            })
        );
        assert!(app.question.is_none());
        assert_eq!(app.input.text(), "half");
        assert_eq!(*activity(&app), Activity::Thinking);
    }

    #[test]
    fn an_empty_enter_is_no_answer() {
        let mut app = questioned_app();
        type_text(&mut app, "  ");

        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Reply {
                id: 7,
                answer: None
            })
        );
    }

    #[test]
    fn shift_enter_adds_a_line_to_the_answer() {
        let mut app = questioned_app();
        type_text(&mut app, "a");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        type_text(&mut app, "b");

        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Reply {
                id: 7,
                answer: Some("a\nb".into())
            })
        );
    }

    #[test]
    fn esc_while_asked_cancels_and_the_draft_comes_back() {
        for cancel in [
            key(KeyCode::Esc),
            ctrl('c'),
            ctrl('s'),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        ] {
            let mut app = questioned_app();
            type_text(&mut app, "bl");

            assert_eq!(app.on_key(cancel), Some(Action::Cancel));
            assert!(app.question.is_none());
            assert_eq!(app.input.text(), "half");
            assert_eq!(*activity(&app), Activity::Cancelling);
        }
    }

    #[test]
    fn exit_while_asked_quits() {
        let mut app = questioned_app();
        type_text(&mut app, "/exit");

        assert_eq!(app.on_key(key(KeyCode::Enter)), Some(Action::Quit));
    }

    #[test]
    fn up_while_asked_doesnt_recall_an_old_prompt() {
        let mut app = questioned_app();
        app.past.push("old prompt".into());

        app.on_key(key(KeyCode::Up));

        assert_eq!(app.input.text(), "");
    }

    #[test]
    fn the_turn_ending_while_asked_brings_the_draft_back() {
        let mut app = questioned_app();
        type_text(&mut app, "bl");

        app.on_event(END);

        assert!(app.question.is_none());
        assert_eq!(app.input.text(), "half");
    }
}
