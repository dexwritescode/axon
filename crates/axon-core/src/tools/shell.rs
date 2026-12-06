//! `run_command`: run a command in the platform shell, once the user approves.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use axon_protocol::{Change, Exit};
use process_wrap::tokio::*;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{optional_bool, optional_usize, required_str};

pub(super) const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub(super) const MAX_TIMEOUT_SECS: u64 = 600;
pub(super) const HEAD_BYTES: usize = 8 * 1024;
pub(super) const TAIL_BYTES: usize = 24 * 1024;
/// How long to keep reading after the command is gone, in case something
/// outside its process group still holds the output pipe.
const DRAIN: Duration = Duration::from_secs(1);

#[cfg(unix)]
pub(super) const SHELL: &str = "sh -c";
#[cfg(windows)]
pub(super) const SHELL: &str = "cmd /C";

/// What a command printed, keeping its first and last bytes when long.
#[derive(Debug, PartialEq)]
pub(crate) struct Printed {
    pub(crate) head: String,
    /// Bytes left out between `head` and `tail`; 0 means `head` is everything.
    pub(crate) cut: usize,
    pub(crate) tail: String,
}

/// A command the model wants to run.
#[derive(Debug, PartialEq)]
pub(crate) struct Run {
    command: String,
    timeout_secs: u64,
    /// Started, and left running, without the turn waiting for it.
    background: bool,
}

pub(super) fn run_command(args: &Value) -> Result<Run, String> {
    let command = required_str(args, "command")?;
    if command.trim().is_empty() {
        return Err("command is empty".into());
    }
    let timeout_secs = optional_usize(args, "timeout")?
        .map_or(DEFAULT_TIMEOUT_SECS, |secs| secs as u64)
        .clamp(1, MAX_TIMEOUT_SECS);
    Ok(Run {
        command: command.into(),
        timeout_secs,
        background: optional_bool(args, "background")?.unwrap_or(false),
    })
}

impl Run {
    /// What the user is asked to approve.
    pub(crate) fn change(&self) -> Change {
        Change::RunCommand {
            command: self.command.clone(),
            background: self.background,
        }
    }

    pub(crate) fn command(&self) -> &str {
        &self.command
    }

    pub(crate) fn background(&self) -> bool {
        self.background
    }

    /// Run the command in `cwd` until it exits, times out or `cancel` fires;
    /// then kill whatever is left of it. Returns what it printed and how it
    /// ended, or why it couldn't start.
    pub(crate) async fn execute(
        &self,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> Result<(Printed, Exit), String> {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let child = self.start(cwd, Arc::clone(&capture))?;
        let secs = self.timeout_secs;
        let exit = child
            .wait_or(async {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(secs)) => Exit::TimedOut { secs },
                    _ = cancel.cancelled() => Exit::Cancelled,
                }
            })
            .await;
        let printed = capture.lock().unwrap().printed();
        Ok((printed, exit))
    }

    /// Start the command in `cwd`, its output (stdout and stderr together)
    /// going to `sink`; or why it couldn't start.
    pub(crate) fn start(
        &self,
        cwd: &Path,
        sink: Arc<Mutex<impl Sink + 'static>>,
    ) -> Result<Child, String> {
        let (reader, writer) = io::pipe().map_err(|e| e.to_string())?;
        let mut command = shell(&self.command);
        command.command_mut().current_dir(cwd).stdin(Stdio::null());
        command
            .command_mut()
            .stdout(writer.try_clone().map_err(|e| e.to_string())?)
            .stderr(writer);
        let group = Group(
            command
                .spawn()
                .map_err(|e| format!("could not start {SHELL}: {e}"))?,
        );
        drop(command);

        // A plain thread, not the blocking pool: something that escaped the
        // group can hold the pipe open forever, and the runtime waits for
        // blocking tasks when it shuts down.
        let (done, reading) = oneshot::channel();
        thread::spawn(move || {
            read_into(reader, &*sink);
            let _ = done.send(());
        });
        Ok(Child { group, reading })
    }
}

/// Takes a command's output as it comes.
pub(crate) trait Sink: Send {
    fn push(&mut self, bytes: &[u8]);
}

/// A started command.
pub(crate) struct Child {
    group: Group,
    /// Fires once its output pipe is closed and read.
    reading: oneshot::Receiver<()>,
}

impl Child {
    /// Wait until the shell exits or `stop` gives an ending first; then kill
    /// whatever is left of the command and read the rest of its output.
    pub(crate) async fn wait_or(mut self, stop: impl Future<Output = Exit>) -> Exit {
        // Wait for the shell alone: on Windows the full wait also waits for
        // everything left in the job.
        let exit = tokio::select! {
            status = self.group.0.inner_mut().wait() => match status.map(|s| s.code()) {
                Ok(Some(code)) => Exit::Code(code),
                Ok(None) | Err(_) => Exit::Killed,
            },
            exit = stop => exit,
        };
        let _ = self.group.0.start_kill();
        let _ = self.group.0.wait().await;
        let _ = tokio::time::timeout(DRAIN, self.reading).await;
        exit
    }
}

/// A running command's process group or job; dropping it kills what is left,
/// e.g. when the session goes away mid-command.
struct Group(Box<dyn ChildWrapper>);

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

#[cfg(unix)]
fn shell(command: &str) -> CommandWrap {
    let mut wrap = CommandWrap::with_new("sh", |c| {
        c.arg("-c").arg(command);
    });
    wrap.wrap(ProcessGroup::leader()).wrap(KillOnDrop);
    wrap
}

#[cfg(windows)]
fn shell(command: &str) -> CommandWrap {
    let cmd = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    // /S keeps the outer quotes the only ones cmd strips; /D skips AutoRun.
    let mut wrap = CommandWrap::with_new(cmd, |c| {
        c.raw_arg(format!("/D /S /C \"{command}\""));
    });
    wrap.wrap(JobObject).wrap(KillOnDrop);
    wrap
}

fn read_into(mut reader: io::PipeReader, sink: &Mutex<impl Sink>) {
    let mut buf = [0; 8192];
    while let Ok(n @ 1..) = reader.read(&mut buf) {
        sink.lock().unwrap().push(&buf[..n]);
    }
}

/// The first `HEAD_BYTES` and last `TAIL_BYTES` of a stream, and its length.
#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
}

impl Sink for Capture {
    fn push(&mut self, mut bytes: &[u8]) {
        self.total += bytes.len();
        let room = HEAD_BYTES - self.head.len();
        let (head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(head);
        bytes = rest;
        self.tail.extend(bytes);
        let over = self.tail.len().saturating_sub(TAIL_BYTES);
        self.tail.drain(..over);
    }
}

impl Capture {
    /// The text kept; a char split by the cut is left out rather than shown
    /// as U+FFFD.
    fn printed(&self) -> Printed {
        let mut tail: Vec<u8> = self.tail.iter().copied().collect();
        if self.total == self.head.len() + tail.len() {
            let mut all = self.head.clone();
            all.append(&mut tail);
            return Printed {
                head: String::from_utf8_lossy(&all).into_owned(),
                cut: 0,
                tail: String::new(),
            };
        }
        let head = &self.head[..char_end(&self.head)];
        let start = tail
            .iter()
            .take(3)
            .take_while(|&&b| b & 0xC0 == 0x80)
            .count();
        let tail = &tail[start..];
        Printed {
            head: String::from_utf8_lossy(head).into_owned(),
            cut: self.total - head.len() - tail.len(),
            tail: String::from_utf8_lossy(tail).into_owned(),
        }
    }
}

/// The length of `bytes` without a char cut off at its end.
fn char_end(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => bytes.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    /// All of `printed`, which must not have been cut.
    fn whole(printed: Printed) -> String {
        assert_eq!((printed.cut, printed.tail.as_str()), (0, ""));
        printed.head
    }

    async fn run(command: &str, timeout_secs: u64) -> (String, Exit) {
        let dir = TempDir::new().unwrap();
        let run = Run {
            command: command.into(),
            timeout_secs,
            background: false,
        };
        let (printed, exit) = run
            .execute(dir.path(), &CancellationToken::new())
            .await
            .unwrap();
        (whole(printed), exit)
    }

    #[test]
    fn args_need_a_command_and_clamp_the_timeout() {
        assert_eq!(run_command(&json!({})), Err("command is required".into()));
        assert_eq!(
            run_command(&json!({"command": " "})),
            Err("command is empty".into())
        );
        let timeout = |args| run_command(&args).unwrap().timeout_secs;
        assert_eq!(timeout(json!({"command": "ls"})), DEFAULT_TIMEOUT_SECS);
        assert_eq!(timeout(json!({"command": "ls", "timeout": 0})), 1);
        assert_eq!(
            timeout(json!({"command": "ls", "timeout": 9999})),
            MAX_TIMEOUT_SECS
        );
        let background = |args| run_command(&args).map(|run| run.background);
        assert_eq!(background(json!({"command": "ls"})), Ok(false));
        assert_eq!(
            background(json!({"command": "ls", "background": true})),
            Ok(true)
        );
        assert_eq!(
            background(json!({"command": "ls", "background": "yes"})),
            Err("background must be true or false".into())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_and_exit_code_come_back() {
        assert_eq!(
            run("echo out; echo err >&2; exit 3", 10).await,
            ("out\nerr\n".into(), Exit::Code(3))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_in_the_working_directory() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("here.txt"), "").unwrap();
        let run = Run {
            command: "ls".into(),
            timeout_secs: 10,
            background: false,
        };

        let (printed, _) = run
            .execute(dir.path(), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(whole(printed), "here.txt\n");
    }

    /// Run `command` in a temp dir; returns its result and whether
    /// `late.txt` exists `after` it returned.
    #[cfg(unix)]
    async fn run_then_look(
        command: &str,
        timeout_secs: u64,
        after: Duration,
    ) -> (String, Exit, bool) {
        let dir = TempDir::new().unwrap();
        let run = Run {
            command: command.into(),
            timeout_secs,
            background: false,
        };
        let (printed, exit) = run
            .execute(dir.path(), &CancellationToken::new())
            .await
            .unwrap();
        tokio::time::sleep(after).await;
        (whole(printed), exit, dir.path().join("late.txt").exists())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_kills_the_command_and_its_children() {
        let command = "echo started; (sleep 1.5; touch late.txt) & sleep 30";

        let result = run_then_look(command, 1, Duration::from_secs(1)).await;

        assert_eq!(
            result,
            ("started\n".into(), Exit::TimedOut { secs: 1 }, false)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_jobs_are_killed_when_the_command_exits() {
        let command = "(sleep 0.5; touch late.txt) & echo done";

        let result = run_then_look(command, 60, Duration::from_secs(1)).await;

        assert_eq!(result, ("done\n".into(), Exit::Code(0), false));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_killed_by_a_signal_has_no_code() {
        assert_eq!(run("kill -9 $$", 10).await.1, Exit::Killed);
    }

    #[tokio::test]
    async fn a_command_that_cannot_start_is_an_error() {
        let run = Run {
            command: "echo hi".into(),
            timeout_secs: 10,
            background: false,
        };

        let result = run
            .execute(Path::new("/no/such/dir"), &CancellationToken::new())
            .await;

        assert!(result.unwrap_err().starts_with("could not start"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_kills_the_command() {
        let dir = TempDir::new().unwrap();
        let cancel = CancellationToken::new();
        let run = Run {
            command: "sleep 30".into(),
            timeout_secs: 60,
            background: false,
        };

        let (result, ()) = tokio::join!(run.execute(dir.path(), &cancel), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });
        let (printed, exit) = result.unwrap();
        assert_eq!((whole(printed), exit), (String::new(), Exit::Cancelled));
    }

    #[test]
    fn long_output_keeps_its_head_and_tail() {
        let mut capture = Capture::default();
        capture.push(&vec![b'h'; HEAD_BYTES]);
        capture.push(&[b'x'; 100]);
        capture.push(&vec![b't'; TAIL_BYTES]);

        assert_eq!(
            capture.printed(),
            Printed {
                head: "h".repeat(HEAD_BYTES),
                cut: 100,
                tail: "t".repeat(TAIL_BYTES)
            }
        );
    }

    #[test]
    fn a_char_split_by_the_head_is_kept_when_nothing_is_cut() {
        let mut capture = Capture::default();
        capture.push(&vec![b'a'; HEAD_BYTES - 1]);
        capture.push("é!".as_bytes());

        assert_eq!(
            whole(capture.printed()),
            format!("{}é!", "a".repeat(HEAD_BYTES - 1))
        );
    }

    #[test]
    fn chars_split_by_a_cut_are_left_out() {
        let mut capture = Capture::default();
        capture.push(&vec![b'a'; HEAD_BYTES - 1]);
        capture.push("é".as_bytes());
        capture.push(&[b'x'; 10]);
        capture.push("é".as_bytes());
        capture.push(&vec![b'z'; TAIL_BYTES - 1]);

        assert_eq!(
            capture.printed(),
            Printed {
                head: "a".repeat(HEAD_BYTES - 1),
                cut: 14,
                tail: "z".repeat(TAIL_BYTES - 1)
            }
        );
    }

    #[test]
    fn invalid_utf8_is_replaced() {
        let mut capture = Capture::default();
        capture.push(b"ok \xff\n");

        assert_eq!(whole(capture.printed()), "ok \u{fffd}\n");
    }
}
