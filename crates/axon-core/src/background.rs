//! Commands running in the background: started by a turn, they run on after
//! it, until they exit or the session ends.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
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
/// What the model is told of work that axon's end stopped.
pub(crate) const LOST: &str = "was still running when axon closed, which stopped it. It may have \
    done part of its work.";
/// The lines a finished command's notice shows.
const LAST_LINES: usize = 20;
const LAST_BYTES: usize = 4 * 1024;

/// A session's background commands. Dropping it kills those still running.
pub(crate) struct Background {
    /// The last number given.
    last: AtomicU64,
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
            last: AtomicU64::new(0),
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
    /// Stops it (`stop_command`); cancelled with the session's too.
    stop: CancellationToken,
    /// Cancelled once it ended and `ended` is set, or the session ended.
    done: CancellationToken,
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

    /// What the model is told, before the next prompt; nothing for one it
    /// stopped, since it knows.
    pub(crate) fn notice(&self) -> Option<String> {
        if self.exit == Exit::Cancelled {
            return None;
        }
        Some(format!(
            "[Background command {} (`{}`) {} after {}. {}\nSee all of it with command_output.]",
            self.id,
            self.command,
            ending(self.exit),
            duration(self.took),
            last_lines(&self.output),
        ))
    }
}

/// What the model is told, on resuming, of a command of an earlier run in
/// `event`: its end or loss. Nothing for one it stopped, since it knows.
pub(crate) fn past_notice(event: &Event) -> Option<String> {
    match event {
        Event::CommandFinished {
            exit: Exit::Cancelled,
            ..
        } => None,
        Event::CommandFinished {
            id,
            command,
            exit,
            output,
            ..
        } => Some(format!(
            "[Background command {id} (`{command}`) {}. {}]",
            ending(*exit),
            last_lines(output)
        )),
        Event::CommandLost { id, command } => {
            Some(format!("[Background command {id} (`{command}`) {LOST}]"))
        }
        _ => None,
    }
}

impl Background {
    /// Number the commands from after `last`, the last of an earlier run.
    pub(crate) fn number_after(&self, last: u64) {
        self.last.store(last, Ordering::Relaxed);
    }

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
            stop: self.stop.child_token(),
            done: CancellationToken::new(),
        });
        let id = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        self.commands
            .lock()
            .expect("background lock")
            .insert(id, Arc::clone(&command));
        let (session, finished) = (self.stop.clone(), self.finished.clone());
        tokio::spawn(async move {
            let _done = command.done.clone().drop_guard();
            let exit = child
                .wait_or(async {
                    command.stop.cancelled().await;
                    Exit::Cancelled
                })
                .await;
            if session.is_cancelled() {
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
        let start = lines.first;
        let range = if lines.text.is_empty() {
            format!("no output from line {start}")
        } else {
            let last = start + lines.text.len() - 1;
            format!("lines {start}-{last} of {}", log.count())
        };
        let dropped = match log.first {
            1 => String::new(),
            first => format!(", lines before {first} were dropped (over 1 MB)"),
        };
        let unended = match lines.unended {
            true => " (the last line hasn't ended)",
            false => "",
        };
        let next = lines.next();
        Ok(format!(
            "`{}`: {state}; {range}{dropped}{unended}. Next, from {next}.\n{}",
            command.command,
            shorten(start, &lines.text)
        ))
    }

    /// For `stop_command`: kill command `id` and what it started, wait for
    /// it to end; what happened, with its last lines.
    pub(crate) async fn stop(&self, id: u64) -> Result<String, String> {
        let command = self
            .get(id)
            .ok_or_else(|| format!("no background command {id}"))?;
        let stopped_before = matches!(
            *command.ended.lock().expect("ended lock"),
            Some((Exit::Cancelled, _))
        );
        command.stop.cancel();
        command.done.cancelled().await;
        let (exit, took) =
            (*command.ended.lock().expect("ended lock")).ok_or("the session is ending")?;
        let what = match exit {
            Exit::Cancelled if stopped_before => format!(
                "Background command {id} (`{}`) was already stopped, after {}.",
                command.command,
                duration(took)
            ),
            Exit::Cancelled => format!(
                "Stopped background command {id} (`{}`) after {}.",
                command.command,
                duration(took)
            ),
            _ => format!(
                "Background command {id} (`{}`) {} after {}, before it could be stopped.",
                command.command,
                ending(exit),
                duration(took)
            ),
        };
        let output = command.log.lock().expect("log lock").last(LAST_LINES);
        Ok(format!(
            "{what} {}",
            last_lines(keep_end(&output, LAST_BYTES))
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
    text: Vec<Cow<'a, str>>,
    /// The last line hasn't ended yet, so it may still grow.
    unended: bool,
}

impl Lines<'_> {
    /// The line to read from next: the unended one again, since it may grow.
    fn next(&self) -> usize {
        self.first + self.text.len() - usize::from(self.unended)
    }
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
        // A line that never ends is cut, so it can't grow without bound;
        // not inside a char.
        if self.partial.len() > KEEP_BYTES {
            let mut over = self.partial.len() - KEEP_BYTES;
            while self.partial.get(over).is_some_and(|b| b & 0xC0 == 0x80) {
                over += 1;
            }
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
        // A char cut off at the end is left for when the rest of it comes.
        let partial = match std::str::from_utf8(&self.partial) {
            Err(e) if e.error_len().is_none() => &self.partial[..e.valid_up_to()],
            _ => &self.partial[..],
        };
        let unended = !self.partial.is_empty();
        let partial = unended.then(|| String::from_utf8_lossy(partial));
        let text: Vec<_> = self
            .lines
            .iter()
            .map(|line| Cow::Borrowed(line.as_str()))
            .chain(partial)
            .skip(from - first)
            .collect();
        let unended = unended && !text.is_empty();
        Lines {
            first: from,
            text,
            unended,
        }
    }

    /// The last `n` lines, as one text.
    fn last(&self, n: usize) -> String {
        let lines = self.lines(None).text;
        lines[lines.len().saturating_sub(n)..].join("\n")
    }
}

/// `lines`, numbered from `first`, as one text; when long, its first and
/// last lines, saying which lines were cut. A line too long for that is cut
/// by bytes.
fn shorten(first: usize, lines: &[Cow<str>]) -> String {
    let text = lines.join("\n");
    if text.len() <= SHOW_HEAD_BYTES + SHOW_TAIL_BYTES {
        return text;
    }
    let fits = |budget: usize, lines: &mut dyn Iterator<Item = &Cow<str>>| {
        let mut used = 0;
        lines
            .take_while(|line| {
                used += line.len() + 1;
                used <= budget
            })
            .count()
    };
    let head = fits(SHOW_HEAD_BYTES, &mut lines.iter());
    let tail = fits(SHOW_TAIL_BYTES, &mut lines.iter().rev());
    if head == 0 || tail == 0 {
        let head = keep_start(&text, SHOW_HEAD_BYTES);
        let tail = keep_end(&text, SHOW_TAIL_BYTES);
        let cut = text.len() - head.len() - tail.len();
        return format!("{head}\n[… {cut} bytes cut …]\n{tail}");
    }
    let (cut_from, cut_to) = (first + head, first + lines.len() - tail - 1);
    format!(
        "{}\n[… lines {cut_from}-{cut_to} cut; read them with from …]\n{}",
        lines[..head].join("\n"),
        lines[lines.len() - tail..].join("\n"),
    )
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
        Exit::Cancelled => "was stopped".into(),
    }
}

/// A command's last lines, as the model is told them.
fn last_lines(output: &str) -> String {
    match output.trim_end() {
        "" => "It printed nothing.".to_string(),
        output => format!("Its last lines:\n{output}"),
    }
}

/// Like "4m 3s".
pub(crate) fn duration(took: Duration) -> String {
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
        assert!(log.lines(None).unended);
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
    fn many_lines_keep_the_first_and_last_saying_which_were_cut() {
        let line = "x".repeat(1023);
        let lines: Vec<Cow<str>> = (0..40).map(|_| Cow::from(line.as_str())).collect();

        let shown = shorten(5, &lines);

        // 8 lines fit in the head, 24 in the tail: lines 13 to 20 are cut.
        assert!(
            shown.contains("\n[… lines 13-20 cut; read them with from …]\n"),
            "{}",
            &shown[..100]
        );
        assert_eq!(shown.matches(line.as_str()).count(), 32);
    }

    #[test]
    fn one_huge_line_is_cut_by_bytes() {
        let line = format!(
            "{}{}{}",
            "h".repeat(SHOW_HEAD_BYTES),
            "x".repeat(10),
            "t".repeat(SHOW_TAIL_BYTES)
        );

        let shown = shorten(1, &[Cow::from(line.as_str())]);

        assert!(shown.starts_with(&"h".repeat(SHOW_HEAD_BYTES)));
        assert!(shown.contains("\n[… 10 bytes cut …]\n"));
        assert!(shown.ends_with(&"t".repeat(SHOW_TAIL_BYTES)));
    }

    #[test]
    fn an_unended_line_is_read_again_next_time() {
        let mut log = log(&["one\nCompil"]);
        let lines = log.lines(None);
        assert_eq!((lines.unended, lines.next()), (true, 2));

        log.push(b"ing foo\n");
        let lines = log.lines(Some(2));
        assert_eq!(lines.text, ["Compiling foo"]);
        assert_eq!((lines.unended, lines.next()), (false, 3));
    }

    #[test]
    fn an_unended_line_cut_inside_a_char_or_with_a_bad_byte_still_shows() {
        let mut log = Log::default();
        log.push(b"x");
        log.push(&"█".repeat(KEEP_BYTES / 3 + 1).into_bytes());
        assert!(log.lines(None).text[0].starts_with('█'));

        let mut bad = Log::default();
        bad.push(b"ok \xff then more");
        assert_eq!(bad.lines(None).text, ["ok \u{fffd} then more"]);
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
            running.starts_with(
                "`echo one; sleep 0.3; echo two; exit 3`: running for 0s; lines 1-1 of 1. Next, from 2.\none"
            ),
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
            finished.notice().unwrap(),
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

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_command_is_killed_with_what_it_started_and_the_model_not_told() {
        let dir = TempDir::new().unwrap();
        let background = Background::default();
        let mut receiver = background.receiver().unwrap();
        let command = "echo one; (sleep 1; touch late.txt) & sleep 30";
        let id = background.start(&run(command), dir.path(), 1).unwrap();
        while !background.output(id, None).unwrap().ends_with("\none") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let stopped = tokio::time::timeout(Duration::from_secs(5), background.stop(id))
            .await
            .expect("it stops")
            .unwrap();

        let start = format!("Stopped background command 1 (`{command}`) after ");
        assert!(stopped.starts_with(&start), "{stopped}");
        assert!(stopped.ends_with("s. Its last lines:\none"), "{stopped}");
        let output = background.output(id, None).unwrap();
        assert!(
            output.starts_with(&format!("`{command}`: was stopped after ")),
            "{output}"
        );
        let again = background.stop(id).await.unwrap();
        assert!(
            again.starts_with(&format!(
                "Background command 1 (`{command}`) was already stopped, after "
            )),
            "{again}"
        );
        assert_eq!(next_finished(&mut receiver).await, id);
        let finished = background.finished(id).unwrap();
        assert_eq!(finished.exit, Exit::Cancelled);
        assert_eq!(finished.notice(), None);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!dir.path().join("late.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_a_command_that_ended_says_how_it_ended() {
        let dir = TempDir::new().unwrap();
        let background = Background::default();
        let mut receiver = background.receiver().unwrap();
        let id = background.start(&run("exit 4"), dir.path(), 1).unwrap();
        next_finished(&mut receiver).await;

        assert_eq!(
            background.stop(id).await,
            Ok(
                "Background command 1 (`exit 4`) exited with code 4 after 0s, before it \
                could be stopped. It printed nothing."
                    .into()
            )
        );
        assert_eq!(
            background.stop(9).await,
            Err("no background command 9".into())
        );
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
            finished.notice().unwrap(),
            "[Background command 2 (`true`) exited with code 0 after 1m 1s. It printed nothing.\n\
             See all of it with command_output.]"
        );
    }
}
