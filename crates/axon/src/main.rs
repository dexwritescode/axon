use std::env;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use axon_core::CoreFactory;
use axon_protocol::Resume;

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Cli {
    Tui(Resume),
    Acp,
}

/// How long the end waits for blocking work still running.
const SHUTDOWN: Duration = Duration::from_secs(1);

fn main() -> ExitCode {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let ended = runtime.block_on(async {
        tokio::select! {
            result = run() => Ended::Done(result),
            signal = signal() => Ended::Signal(signal),
        }
    });
    // Dropping the runtime drops every task, and with them the commands
    // still running: each one's process group is killed. A signal ends
    // axon the same way, so it leaves nothing running behind it.
    runtime.shutdown_timeout(SHUTDOWN);
    match ended {
        Ended::Done(Ok(())) => ExitCode::SUCCESS,
        Ended::Done(Err(e)) => {
            eprintln!("Error: {e:?}");
            ExitCode::FAILURE
        }
        Ended::Signal(number) => ExitCode::from(128 + number),
    }
}

enum Ended {
    Done(Result<()>),
    /// Ended by this signal.
    Signal(u8),
}

/// The first SIGINT, SIGTERM or SIGHUP (Ctrl-C on Windows); its number.
#[cfg(unix)]
async fn signal() -> u8 {
    use tokio::signal::unix::{SignalKind, signal};
    let listen = |kind| signal(kind).expect("signal handler");
    let (mut int, mut term, mut hup) = (
        listen(SignalKind::interrupt()),
        listen(SignalKind::terminate()),
        listen(SignalKind::hangup()),
    );
    tokio::select! {
        _ = int.recv() => 2,
        _ = term.recv() => 15,
        _ = hup.recv() => 1,
    }
}

#[cfg(windows)]
async fn signal() -> u8 {
    let _ = tokio::signal::ctrl_c().await;
    2
}

async fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match cli(&args)? {
        Cli::Tui(resume) => {
            let config = axon_config::Config::from_env()?;
            let settings = tui_settings(config.paste_token_chars, config.status_line)?;
            let factory = CoreFactory::new(
                config.model,
                config.agent,
                Box::new(config.mcp),
                config.sessions,
            );
            axon_tui::run(&factory, settings, resume).await?
        }
        Cli::Acp => {
            let config = axon_config::Config::from_env()?;
            let factory = CoreFactory::new(
                config.model,
                config.agent,
                Box::new(config.mcp),
                config.sessions,
            );
            axon_acp::serve(Arc::new(factory)).await?
        }
    }
    Ok(())
}

fn cli(args: &[String]) -> Result<Cli> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(match args[..] {
        [] => Cli::Tui(Resume::New),
        ["--continue"] => Cli::Tui(Resume::Latest),
        ["--resume", id] => Cli::Tui(Resume::Id(id.into())),
        ["--resume"] => bail!("--resume needs a session id"),
        ["acp"] => Cli::Acp,
        _ => bail!("unknown command: {}", args.join(" ")),
    })
}

/// The TUI's defaults, with what the config sets.
fn tui_settings(
    paste_token_chars: Option<usize>,
    status_line: Option<String>,
) -> Result<axon_tui::Settings> {
    let mut settings = axon_tui::Settings::default();
    if let Some(chars) = paste_token_chars {
        settings.paste_token_chars = chars;
    }
    if let Some(items) = status_line {
        settings.status_line = items
            .parse()
            .map_err(|e| anyhow!("AXON_STATUS_LINE: {e}"))?;
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn the_command_line_picks_the_frontend_and_the_session() {
        assert_eq!(cli(&args("")).unwrap(), Cli::Tui(Resume::New));
        assert_eq!(cli(&args("--continue")).unwrap(), Cli::Tui(Resume::Latest));
        assert_eq!(
            cli(&args("--resume 0193")).unwrap(),
            Cli::Tui(Resume::Id("0193".into()))
        );
        assert_eq!(cli(&args("acp")).unwrap(), Cli::Acp);
        assert!(cli(&args("--resume")).is_err());
        let err = cli(&args("--continue extra")).unwrap_err();
        assert!(err.to_string().contains("--continue extra"), "{err}");
    }

    #[test]
    fn tui_settings_keep_the_default_unless_the_config_sets_it() {
        let defaults = tui_settings(None, None).unwrap();
        assert_eq!(defaults.paste_token_chars, 1000);
        assert_eq!(defaults.status_line, axon_tui::StatusLine::default());
        let set = tui_settings(Some(50), Some("none".into())).unwrap();
        assert_eq!(set.paste_token_chars, 50);
        assert_ne!(set.status_line, defaults.status_line);
        let err = tui_settings(None, Some("contxt".into())).unwrap_err();
        assert!(err.to_string().starts_with("AXON_STATUS_LINE: "), "{err}");
    }
}
