//! Commands running in the background: started by a turn, they run on after
//! it, until they exit or the session ends.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axon_protocol::{Event, Exit};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::tools::{Run, Sink};

/// Output kept per command; older lines are dropped, and counted.
const KEEP_BYTES: usize = 1024 * 1024;
/// What `command_output` shows at most: its first and last bytes.
const SHOW_HEAD_BYTES: usize = 8 * 1024;
const SHOW_TAIL_BYTES: usize = 24 * 1024;
/// The lines a finished command's notice shows.
const LAST_LINES: usize = 20;
const LAST_BYTES: usize = 4 * 1024;

/// A session's background commands. Dropping it kills those still running.
pub(crate) struct Background {
    commands: Mutex<BTreeMap<u64, Arc<Command>>>,
    /// Ids of commands that ended, for the session.
    finished: mpsc::UnboundedSender<u64>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<u64>>>,
    /// Fires when the session ends.
    stop: CancellationToken,
}

impl Default for Background {
    fn default() -> Self {
        let (finished, receiver) = mpsc::unbounded_channel();
        Self {
            commands: Mutex::default(),
            finished,
            receiver: Mutex::new(Some(receiver)),
            stop: CancellationToken::new(),
        }
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Command {
    /// The tool call that started it.
    call: u64,
    command: String,
    started: Instant,
    log: Arc<Mutex<Log>>,
    /// How it ended, and after how long; None while it runs.
    ended: Mutex<Option<(Exit, Duration)>>,
}

/// A background command that ended.
#[derive(Debug, PartialEq)]
pub(crate) struct Finished {
    id: u64,
    call: u64,
    command: String,
    exit: Exit,
    took: Duration,
    /// Its last lines.
    output: String,
}

impl Finished {
    /// What the frontend is told.
    pub(crate) fn event(&self) -> Event {
        Event::CommandFinished {
            id: self.id,
            call: self.call,
            command: self.command.clone(),
            exit: self.exit,
            output: self.output.clone(),
        }
    }

    /// What the model is told, before the next prompt.
    pub(crate) fn notice(&self) -> String {
        let output = match self.output.trim_end() {
            "" => "It printed nothing.".to_string(),
            output => format!("Its last lines:\n{output}"),
        };
        format!(
            "[Background command {} (`{}`) {} after {}. {output}\nSee all of it with command_output.]",
            self.id,
            self.command,
            ending(self.exit),
            duration(self.took),
        )
    }
}

impl Background {
    /// Start `run` in `cwd` for tool call `call`; its number, or why it
    /// couldn't start. When it ends, its number goes to the receiver.
    pub(crate) fn start(&self, run: &Run, cwd: &Path, call: u64) -> Result<u64, String> {
        let log = Arc::new(Mutex::new(Log::default()));
        let child = run.start(cwd, Arc::clone(&log))?;
        let command = Arc::new(Command {
            call,
            command: run.command().to_string(),
            started: Instant::now(),
            log,
            ended: Mutex::default(),
        });
        let id = {
            let mut commands = self.commands.lock().expect("background lock");
            let id = commands.keys().next_back().map_or(1, |last| last + 1);
            commands.insert(id, Arc::clone(&command));
            id
        };
        let (stop, finished) = (self.stop.clone(), self.finished.clone());
        tokio::spawn(async move {
            let exit = child
                .wait_or(async {
                    stop.cancelled().await;
                    Exit::Cancelled
                })
                .await;
            if exit == Exit::Cancelled {
                return; // the session ended; nobody to tell
            }
            *command.ended.lock().expect("ended lock") = Some((exit, command.started.elapsed()));
            let _ = finished.send(id);
        });
        Ok(id)
    }

    /// Where the numbers of commands that ended arrive; there is one, for
    /// the session to take.
    pub(crate) fn receiver(&self) -> Option<mpsc::UnboundedReceiver<u64>> {
        self.receiver.lock().expect("receiver lock").take()
    }

    /// Command `id`, which ended.
    pub(crate) fn finished(&self, id: u64) -> Option<Finished> {
        let command = self.get(id)?;
        let (exit, took) = (*command.ended.lock().expect("ended lock"))?;
        let output = command.log.lock().expect("log lock").last(LAST_LINES);
        Some(Finished {
            id,
            call: command.call,
            command: command.command.clone(),
            exit,
            took,
            output: keep_end(&output, LAST_BYTES).to_string(),
        })
    }

    /// For `command_output`: how command `id` is doing, then its output from
    /// line `from` (all that is kept when None).
    pub(crate) fn output(&self, id: u64, from: Option<usize>) -> Result<String, String> {
        let command = self
            .get(id)
            .ok_or_else(|| format!("no background command {id}"))?;
        let state = match *command.ended.lock().expect("ended lock") {
            None => format!("running for {}", duration(command.started.elapsed())),
            Some((exit, took)) => format!("{} after {}", ending(exit), duration(took)),
        };
        let log = command.log.lock().expect("log lock");
        let lines = log.lines(from);
        let (start, end) = (lines.first, lines.first + lines.text.len());
        let range = if lines.text.is_empty() {
            format!("no output from line {start}")
        } else {
            format!("lines {start}-{} of {}", end - 1, log.count())
        };
        let dropped = match log.first {
            1 => String::new(),
            first => format!(", lines before {first} were dropped (over 1 MB)"),
        };
        let text = shorten(&lines.text.join("\n"));
        Ok(format!(
            "`{}`: {state}; {range}{dropped}. Next, from {end}.\n{text}",
            command.command
        ))
    }

    fn get(&self, id: u64) -> Option<Arc<Command>> {
        self.commands
            .lock()
            .expect("background lock")
            .get(&id)
            .cloned()
    }
}

/// A command's output by line, the last `KEEP_BYTES` of it.
#[derive(Debug)]
struct Log {
    lines: VecDeque<String>,
    /// The number of `lines[0]`, from 1.
    first: usize,
    /// A line not ended yet.
    partial: Vec<u8>,
    bytes: usize,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            lines: VecDeque::new(),
            first: 1,
            partial: Vec::new(),
            bytes: 0,
        }
    }
}

struct Lines<'a> {
    /// The number of `text[0]`.
    first: usize,
    text: Vec<&'a str>,
}

impl Sink for Log {
    fn push(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            self.partial.extend_from_slice(&rest[..end]);
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.partial)).into_owned();
            self.bytes += line.len() + 1;
            self.lines.push_back(line);
            rest = &rest[end + 1..];
        }
        self.partial.extend_from_slice(rest);
        // A line that never ends is cut, so it can't grow without bound.
        if self.partial.len() > KEEP_BYTES {
            let over = self.partial.len() - KEEP_BYTES;
            self.partial.drain(..over);
        }
        while self.bytes + self.partial.len() > KEEP_BYTES {
            let Some(line) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= line.len() + 1;
            self.first += 1;
        }
    }
}

impl Log {
    /// Lines printed so far, counting one not ended yet.
    fn count(&self) -> usize {
        self.first - 1 + self.lines.len() + usize::from(!self.partial.is_empty())
    }

    /// The kept lines from line `from` on (from the first kept when None, or
    /// when that line was dropped), with one not ended yet last.
    fn lines(&self, from: Option<usize>) -> Lines<'_> {
        let first = self.first;
        let from = from.unwrap_or(first).max(first);
        let partial = (!self.partial.is_empty()).then(|| {
            // Valid UTF-8 up to a char cut off at the end; the rest comes later.
            match std::str::from_utf8(&self.partial) {
                Ok(text) => text,
                Err(e) => std::str::from_utf8(&self.partial[..e.valid_up_to()]).unwrap_or(""),
            }
        });
        let text = self
            .lines
            .iter()
            .map(String::as_str)
            .chain(partial)
            .skip(from - first)
            .collect();
        Lines { first: from, text }
    }

    /// The last `n` lines, as one text.
    fn last(&self, n: usize) -> String {
        let lines = self.lines(None).text;
        lines[lines.len().saturating_sub(n)..].join("\n")
    }
}

/// `text`, or its first and last bytes when long.
fn shorten(text: &str) -> String {
    if text.len() <= SHOW_HEAD_BYTES + SHOW_TAIL_BYTES {
        return text.to_string();
    }
    let head = keep_start(text, SHOW_HEAD_BYTES);
    let tail = keep_end(text, SHOW_TAIL_BYTES);
    let cut = text.len() - head.len() - tail.len();
    format!("{head}\n[… {cut} bytes cut; use from to read further …]\n{tail}")
}

/// At most the first `max` bytes of `text`, ending on a char boundary.
fn keep_start(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// At most the last `max` bytes of `text`, starting on a char boundary.
fn keep_end(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn ending(exit: Exit) -> String {
    match exit {
        Exit::Code(code) => format!("exited with code {code}"),
        Exit::Killed => "was killed by a signal".into(),
        Exit::TimedOut { secs } => format!("timed out after {secs} s"),
        Exit::Cancelled => "was cancelled".into(),
    }
}

/// Like "4m 3s".
fn duration(took: Duration) -> String {
    let secs = took.as_secs();
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn log(chunks: &[&str]) -> Log {
        let mut log = Log::default();
        for chunk in chunks {
            log.push(chunk.as_bytes());
        }
        log
    }

    fn run(command: &str) -> Run {
        let args = json!({"command": command, "background": true}).to_string();
        match crate::tools::run(Path::new("."), "run_command", &args) {
            Ok(crate::tools::Action::Run(run)) => run,
            _ => panic!("not a command"),
        }
    }

    /// Wait for the next command to end; its number.
    async fn next_finished(receiver: &mut mpsc::UnboundedReceiver<u64>) -> u64 {
        tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("a command ended")
            .unwrap()
    }

    #[test]
    fn the_log_keeps_lines_across_chunks_and_the_unended_one_last() {
        let log = log(&["one\ntw", "o\nthr"]);

        assert_eq!(log.lines(None).text, ["one", "two", "thr"]);
        assert_eq!(log.lines(Some(2)).text, ["two", "thr"]);
        assert_eq!(log.lines(Some(2)).first, 2);
        assert!(log.lines(Some(9)).text.is_empty());
        assert_eq!(log.count(), 3);
        assert_eq!(log.last(2), "two\nthr");
    }

    #[test]
    fn the_log_drops_its_oldest_lines_over_the_limit_and_counts_them() {
        let line = "x".repeat(1023);
        let mut log = Log::default();
        for _ in 0..1030 {
            log.push(format!("{line}\n").as_bytes());
        }

        assert_eq!(log.lines.len(), 1024);
        assert_eq!(log.first, 7);
        assert_eq!(log.count(), 1030);
        // A dropped line can't be read; reading starts at the first kept one.
        assert_eq!(log.lines(Some(1)).first, 7);
    }

    #[test]
    fn a_line_that_never_ends_is_cut_to_the_limit() {
        let mut log = Log::default();
        log.push(&vec![b'x'; KEEP_BYTES + 10]);

        assert_eq!(log.partial.len(), KEEP_BYTES);
    }

    #[test]
    fn a_char_split_between_chunks_is_shown_once_whole() {
        let bytes = "é".as_bytes();
        let mut log = Log::default();
        log.push(&bytes[..1]);
        assert_eq!(log.lines(None).text, [""]);
        log.push(&bytes[1..]);
        assert_eq!(log.lines(None).text, ["é"]);
    }

    #[test]
    fn long_text_keeps_its_start_and_end() {
        let text = format!(
            "{}{}{}",
            "h".repeat(SHOW_HEAD_BYTES),
            "x".repeat(10),
            "t".repeat(SHOW_TAIL_BYTES)
        );

        let shown = shorten(&text);

        assert!(shown.starts_with(&"h".repeat(SHOW_HEAD_BYTES)));
        assert!(shown.contains("[… 10 bytes cut; use from to read further …]"));
        assert!(shown.ends_with(&"t".repeat(SHOW_TAIL_BYTES)));
    }

    #[test]
    fn durations_read_like_a_clock() {
        assert_eq!(duration(Duration::from_secs(5)), "5s");
        assert_eq!(duration(Duration::from_secs(243)), "4m 3s");
        assert_eq!(duration(Duration::from_secs(3720)), "1h 2m");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_runs_on_its_output_can_be_read_and_its_end_is_reported() {
        let dir = TempDir::new().unwrap();
        let background = Background::default();
        let mut receiver = background.receiver().unwrap();
        assert!(background.receiver().is_none());

        let id = background
            .start(&run("echo one; sleep 0.3; echo two; exit 3"), dir.path(), 7)
            .unwrap();
        assert_eq!(id, 1);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let running = background.output(id, None).unwrap();
        assert!(
            running.starts_with("`echo one; sleep 0.3; echo two; exit 3`: running for 0s; lines 1-1 of 1. Next, from 2.\none"),
            "{running}"
        );
        assert!(background.finished(id).is_none());

        assert_eq!(next_finished(&mut receiver).await, id);
        let finished = background.finished(id).unwrap();
        assert_eq!(
            (finished.call, finished.exit, finished.output.as_str()),
            (7, Exit::Code(3), "one\ntwo")
        );
        assert_eq!(
            background.output(id, Some(2)).unwrap(),
            "`echo one; sleep 0.3; echo two; exit 3`: exited with code 3 after 0s; lines 2-2 of 2. Next, from 3.\ntwo"
        );
        assert_eq!(
            background.output(id, Some(3)).unwrap(),
            "`echo one; sleep 0.3; echo two; exit 3`: exited with code 3 after 0s; no output from line 3. Next, from 3.\n"
        );
        assert_eq!(
            finished.notice(),
            "[Background command 1 (`echo one; sleep 0.3; echo two; exit 3`) exited with code 3 after 0s. \
             Its last lines:\none\ntwo\nSee all of it with command_output.]"
        );
        assert_eq!(
            finished.event(),
            Event::CommandFinished {
                id: 1,
                call: 7,
                command: "echo one; sleep 0.3; echo two; exit 3".into(),
                exit: Exit::Code(3),
                output: "one\ntwo".into(),
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commands_are_numbered_in_order_and_an_unknown_one_is_an_error() {
        let dir = TempDir::new().unwrap();
        let background = Background::default();
        assert_eq!(background.start(&run("true"), dir.path(), 1), Ok(1));
        assert_eq!(background.start(&run("true"), dir.path(), 2), Ok(2));
        assert_eq!(
            background.output(9, None),
            Err("no background command 9".into())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ending_the_session_kills_its_commands() {
        let dir = TempDir::new().unwrap();
        let background = Background::default();
        let mut receiver = background.receiver().unwrap();
        background
            .start(&run("sleep 1; touch late.txt"), dir.path(), 1)
            .unwrap();

        drop(background);
        tokio::time::sleep(Duration::from_millis(1500)).await;

        assert!(!dir.path().join("late.txt").exists());
        assert_eq!(receiver.recv().await, None, "nothing reported");
    }

    #[test]
    fn a_command_that_printed_nothing_says_so() {
        let finished = Finished {
            id: 2,
            call: 1,
            command: "true".into(),
            exit: Exit::Code(0),
            took: Duration::from_secs(61),
            output: String::new(),
        };

        assert_eq!(
            finished.notice(),
            "[Background command 2 (`true`) exited with code 0 after 1m 1s. It printed nothing.\n\
             See all of it with command_output.]"
        );
    }
}
