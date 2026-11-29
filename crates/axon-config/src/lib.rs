//! Axon's configuration, read from env vars and the profile file
//! `AXON_PROFILE` names. The only place config is read.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use axon_core::{AgentConfig, Backend, ModelConfig, RequestPause};
use axon_protocol::{McpServer, McpTransport};
use serde::Deserialize;
use serde::de::IgnoredAny;

/// Everything Axon's env vars and profile configure.
#[derive(Debug)]
pub struct Config {
    pub model: ModelConfig,
    /// What the profile in `AXON_PROFILE` sets; the default without one.
    pub agent: AgentConfig,
    /// Where sessions are saved.
    pub sessions: PathBuf,
    /// How long a paste is before the TUI shows it as a token; None leaves
    /// the TUI's default.
    pub paste_token_chars: Option<usize>,
}

impl Config {
    /// Reads this process's env vars. An empty var counts as unset.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::read(|name| env::var(name).ok(), env::home_dir())
    }

    fn read(
        lookup: impl Fn(&str) -> Option<String>,
        home: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        let lookup = |name: &str| lookup(name).filter(|value| !value.is_empty());
        Ok(Self {
            model: model(lookup)?,
            agent: agent(lookup)?,
            sessions: sessions_dir(lookup, home)?,
            paste_token_chars: paste_token_chars(lookup)?,
        })
    }
}

/// Why the configuration could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The env var `var` holds a value that can't be used.
    #[error("{var}: {message}")]
    Invalid { var: &'static str, message: String },
    /// The profile file at `path` can't be read or used.
    #[error("profile {path}: {message}")]
    Profile { path: PathBuf, message: String },
    /// Neither `AXON_SESSIONS_DIR` nor a home folder says where sessions go.
    #[error("no home folder to save sessions in; set AXON_SESSIONS_DIR")]
    NoHome,
}

/// `AXON_SESSIONS_DIR`, or `.axon/sessions` in the home folder.
fn sessions_dir(
    lookup: impl Fn(&str) -> Option<String>,
    home: Option<PathBuf>,
) -> Result<PathBuf, ConfigError> {
    if let Some(dir) = lookup("AXON_SESSIONS_DIR") {
        return Ok(dir.into());
    }
    let home = home.ok_or(ConfigError::NoHome)?;
    Ok(home.join(".axon").join("sessions"))
}

/// Defaults to LM Studio's local server; env vars override each field.
fn model(lookup: impl Fn(&str) -> Option<String>) -> Result<ModelConfig, ConfigError> {
    let var = |name, default: &str| lookup(name).unwrap_or_else(|| default.into());
    let invalid = |var, message| ConfigError::Invalid { var, message };
    let pause = var("AXON_REQUEST_PAUSE_SECS", "0");
    let pause = Duration::from_secs(pause.parse().map_err(|_| {
        invalid(
            "AXON_REQUEST_PAUSE_SECS",
            format!("not a whole number of seconds: {pause}"),
        )
    })?);
    // With a ratio, the seconds cap the pause; 0 leaves it uncapped.
    let request_pause = match lookup("AXON_REQUEST_PAUSE_RATIO") {
        None => RequestPause::Fixed(pause),
        Some(ratio) => RequestPause::Ratio {
            ratio: ratio
                .parse()
                .ok()
                .filter(|r: &f64| r.is_finite() && *r >= 0.0)
                .ok_or_else(|| {
                    invalid(
                        "AXON_REQUEST_PAUSE_RATIO",
                        format!("not a number from 0 up: {ratio}"),
                    )
                })?,
            max: (!pause.is_zero()).then_some(pause),
        },
    };
    let backend: Backend = var("AXON_BACKEND", "lmstudio")
        .parse()
        .map_err(|e| invalid("AXON_BACKEND", format!("{e}")))?;
    let max_tokens = var("AXON_MAX_TOKENS", "16384");
    let max_tokens = max_tokens.parse().map_err(|_| {
        invalid(
            "AXON_MAX_TOKENS",
            format!("not a whole number: {max_tokens}"),
        )
    })?;
    let reasoning_effort = lookup("AXON_REASONING_EFFORT")
        .map(|effort| effort.parse())
        .transpose()
        .map_err(|e| invalid("AXON_REASONING_EFFORT", format!("{e}")))?;
    Ok(ModelConfig {
        backend,
        base_url: var("OPENAI_BASE_URL", "http://localhost:1234/v1"),
        api_key: var("OPENAI_API_KEY", "lm-studio"),
        model: var("AXON_MODEL", "qwen/qwen3.6-35b-a3b"),
        request_pause,
        max_tokens,
        reasoning_effort,
    })
}

/// What a profile file holds. Unknown fields are errors, so a typo isn't
/// silently ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    system_prompt: Option<String>,
    tools: Option<Vec<String>>,
    /// The old top-level allow list, read only to point to its new place.
    allow: Option<IgnoredAny>,
    #[serde(default)]
    mcp_servers: BTreeMap<String, ServerEntry>,
}

/// An `[mcp_servers.<name>]` entry, as in Claude Code's `mcpServers`: a
/// stdio server (`command`, `args`, `env`) or, with `type = "http"`, a
/// streamable HTTP one (`url`, `headers`); plus the tools that run without
/// asking. Which fields go with which type is checked in `server`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerEntry {
    #[serde(rename = "type")]
    kind: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    url: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    allow: Vec<String>,
}

/// The profile file `AXON_PROFILE` names, or the default without one.
fn agent(lookup: impl Fn(&str) -> Option<String>) -> Result<AgentConfig, ConfigError> {
    let Some(path) = lookup("AXON_PROFILE") else {
        return Ok(AgentConfig::default());
    };
    let path = PathBuf::from(path);
    let error = |message| ConfigError::Profile {
        path: path.clone(),
        message,
    };
    let text = fs::read_to_string(&path).map_err(|e| error(e.to_string()))?;
    profile(&text, lookup).map_err(error)
}

/// Parse a profile, checking that it names only built-in tools, and fill
/// in the `${VAR}`s of its servers from `lookup`.
fn profile(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<AgentConfig, String> {
    let profile: Profile = toml::from_str(text).map_err(|e| e.to_string())?;
    if profile.allow.is_some() {
        return Err("allow moved into each server: [mcp_servers.<name>] allow = [...]".into());
    }
    if let Some(tools) = &profile.tools {
        let known = axon_core::tool_names();
        if let Some(unknown) = tools.iter().find(|tool| !known.contains(tool)) {
            return Err(format!(
                "unknown tool: {unknown}; the tools are {}",
                known.join(", ")
            ));
        }
    }
    let mcp_servers = profile
        .mcp_servers
        .into_iter()
        .map(|(name, entry)| {
            server(&name, entry, &lookup).map_err(|e| format!("mcp_servers.{name}: {e}"))
        })
        .collect::<Result<_, _>>()?;
    Ok(AgentConfig {
        system_prompt: profile.system_prompt,
        tools: profile.tools,
        mcp_servers,
    })
}

/// The server `name` that `entry` describes, its `${VAR}`s filled in.
fn server(
    name: &str,
    entry: ServerEntry,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<McpServer, String> {
    let fill = |text: &str| expand(text, lookup);
    let fill_map = |map: Option<BTreeMap<String, String>>| {
        map.unwrap_or_default()
            .iter()
            .map(|(key, value)| Ok((key.clone(), fill(value)?)))
            .collect::<Result<Vec<_>, String>>()
    };
    let only = |field: &str, present: bool, kind: &str| {
        if present {
            return Err(format!("{field} is only for type = \"{kind}\""));
        }
        Ok(())
    };
    let transport = match entry.kind.as_deref().unwrap_or("stdio") {
        "stdio" => {
            only("url", entry.url.is_some(), "http")?;
            only("headers", entry.headers.is_some(), "http")?;
            let command = fill(&entry.command.ok_or("command is missing")?)?;
            if command.is_empty() {
                return Err("command is empty".into());
            }
            McpTransport::Stdio {
                command: command.into(),
                args: entry
                    .args
                    .unwrap_or_default()
                    .iter()
                    .map(|arg| fill(arg))
                    .collect::<Result<_, _>>()?,
                env: fill_map(entry.env)?,
            }
        }
        "http" => {
            only("command", entry.command.is_some(), "stdio")?;
            only("args", entry.args.is_some(), "stdio")?;
            only("env", entry.env.is_some(), "stdio")?;
            let url = fill(&entry.url.ok_or("url is missing")?)?;
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(format!("url must start with http:// or https://: {url}"));
            }
            McpTransport::Http {
                url,
                headers: fill_map(entry.headers)?,
            }
        }
        other => return Err(format!("unknown type {other}; the types are stdio, http")),
    };
    Ok(McpServer {
        name: name.into(),
        transport,
        allow: entry.allow,
    })
}

/// `text` with each `${VAR}` replaced by the variable's value, and each
/// `${VAR:-default}` by its value or, when unset, the default. A `$` not
/// followed by `{` is kept as it is.
fn expand(text: &str, lookup: &impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| format!("unclosed ${{ in {text}"))?;
        let (var, default) = match after[..end].split_once(":-") {
            Some((var, default)) => (var, Some(default)),
            None => (&after[..end], None),
        };
        if var.is_empty() {
            return Err(format!("a variable name is missing in {text}"));
        }
        match (lookup(var), default) {
            (Some(value), _) => out.push_str(&value),
            (None, Some(default)) => out.push_str(default),
            (None, None) => return Err(format!("{var} is not set")),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// `AXON_PASTE_TOKEN_CHARS`, when set.
fn paste_token_chars(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<usize>, ConfigError> {
    lookup("AXON_PASTE_TOKEN_CHARS")
        .map(|chars| {
            chars.parse().map_err(|_| ConfigError::Invalid {
                var: "AXON_PASTE_TOKEN_CHARS",
                message: format!("not a whole number: {chars}"),
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::ReasoningEffort;

    #[test]
    fn sessions_are_saved_in_the_home_folder_unless_the_env_var_says_where() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(
            sessions_dir(|_| None, home.clone()).unwrap(),
            PathBuf::from("/home/u/.axon/sessions")
        );
        let set = |name: &str| (name == "AXON_SESSIONS_DIR").then(|| "/elsewhere".into());
        assert_eq!(
            sessions_dir(set, home).unwrap(),
            PathBuf::from("/elsewhere")
        );
        assert_eq!(
            sessions_dir(|_| None, None).unwrap_err().to_string(),
            "no home folder to save sessions in; set AXON_SESSIONS_DIR"
        );
    }

    #[test]
    fn model_config_defaults_to_lm_studio() {
        let config = model(|_| None).unwrap();

        assert_eq!(config.backend, Backend::LmStudio);
        assert_eq!(config.base_url, "http://localhost:1234/v1");
        assert_eq!(config.api_key, "lm-studio");
        assert_eq!(config.model, "qwen/qwen3.6-35b-a3b");
        assert_eq!(config.request_pause, RequestPause::Fixed(Duration::ZERO));
        assert_eq!(config.max_tokens, 16384);
        assert_eq!(config.reasoning_effort, None);
    }

    #[test]
    fn env_vars_override_each_field() {
        let config = model(|name| match name {
            "AXON_REQUEST_PAUSE_SECS" => Some("30".into()),
            "AXON_REQUEST_PAUSE_RATIO" => Some("0.5".into()),
            "AXON_MAX_TOKENS" => Some("2048".into()),
            "AXON_BACKEND" => Some("ollama".into()),
            "AXON_REASONING_EFFORT" => Some("none".into()),
            _ => Some(format!("{name}-value")),
        })
        .unwrap();

        assert_eq!(config.base_url, "OPENAI_BASE_URL-value");
        assert_eq!(config.api_key, "OPENAI_API_KEY-value");
        assert_eq!(config.model, "AXON_MODEL-value");
        assert_eq!(
            config.request_pause,
            RequestPause::Ratio {
                ratio: 0.5,
                max: Some(Duration::from_secs(30))
            }
        );
        assert_eq!(config.max_tokens, 2048);
        assert_eq!(config.backend, Backend::Ollama);
        assert_eq!(config.reasoning_effort, Some(ReasoningEffort::None));
    }

    #[test]
    fn an_unknown_backend_is_an_error() {
        let err = model(|name| (name == "AXON_BACKEND").then(|| "lm-studio".into()));

        let message = err.unwrap_err().to_string();
        assert!(
            message.contains("AXON_BACKEND") && message.contains("lmstudio"),
            "{message}"
        );
    }

    #[test]
    fn an_unknown_reasoning_effort_is_an_error() {
        let err = model(|name| (name == "AXON_REASONING_EFFORT").then(|| "off".into()));

        let message = err.unwrap_err().to_string();
        assert!(
            message.contains("AXON_REASONING_EFFORT") && message.contains("none, low"),
            "{message}"
        );
    }

    #[test]
    fn a_bad_token_limit_is_an_error() {
        let err = model(|name| (name == "AXON_MAX_TOKENS").then(|| "lots".into()));

        assert_eq!(
            err.unwrap_err().to_string(),
            "AXON_MAX_TOKENS: not a whole number: lots"
        );
    }

    #[test]
    fn a_pause_ratio_without_seconds_has_no_cap_and_a_bad_one_is_an_error() {
        let ratio = |value: &'static str| {
            model(move |name| (name == "AXON_REQUEST_PAUSE_RATIO").then(|| value.into()))
        };

        assert_eq!(
            ratio("2").unwrap().request_pause,
            RequestPause::Ratio {
                ratio: 2.0,
                max: None
            }
        );
        for bad in ["-1", "lots", "inf"] {
            assert_eq!(
                ratio(bad).unwrap_err().to_string(),
                format!("AXON_REQUEST_PAUSE_RATIO: not a number from 0 up: {bad}")
            );
        }
    }

    #[test]
    fn a_bad_pause_is_an_error() {
        let err = model(|name| (name == "AXON_REQUEST_PAUSE_SECS").then(|| "1.5".into()));

        assert_eq!(
            err.unwrap_err().to_string(),
            "AXON_REQUEST_PAUSE_SECS: not a whole number of seconds: 1.5"
        );
    }

    #[test]
    fn the_paste_token_size_is_read_when_set() {
        assert_eq!(paste_token_chars(|_| None).unwrap(), None);
        let set = |name: &str| (name == "AXON_PASTE_TOKEN_CHARS").then(|| "50".into());
        assert_eq!(paste_token_chars(set).unwrap(), Some(50));
        let bad = |name: &str| (name == "AXON_PASTE_TOKEN_CHARS").then(|| "lots".into());
        assert_eq!(
            paste_token_chars(bad).unwrap_err().to_string(),
            "AXON_PASTE_TOKEN_CHARS: not a whole number: lots"
        );
    }

    #[test]
    fn a_profile_sets_the_system_prompt_and_tools() {
        let text = "system_prompt = \"\"\"\nYou are BUDDY.\nBe brief.\"\"\"\ntools = [\"read_file\", \"grep\"]";
        let config = profile(text, no_vars).unwrap();

        assert_eq!(
            config.system_prompt.as_deref(),
            Some("You are BUDDY.\nBe brief.")
        );
        assert_eq!(config.tools, Some(vec!["read_file".into(), "grep".into()]));
    }

    fn no_vars(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn a_profile_lists_mcp_servers_by_name_with_the_tools_that_run_without_asking() {
        let text = r#"
[mcp_servers.unreal-mcp]
command = "uv"
args = ["--directory", "/path/to/unreal-mcp", "run", "unreal_mcp_server.py"]
env = { TZ = "UTC", LOG = "info" }
allow = ["get_actors"]

[mcp_servers.buddy-tools]
command = "/bin/buddy-tools"
"#;
        let config = profile(text, no_vars).unwrap();

        assert_eq!(
            config.mcp_servers,
            [
                McpServer {
                    name: "buddy-tools".into(),
                    transport: McpTransport::Stdio {
                        command: "/bin/buddy-tools".into(),
                        args: vec![],
                        env: vec![],
                    },
                    allow: vec![],
                },
                McpServer {
                    name: "unreal-mcp".into(),
                    transport: McpTransport::Stdio {
                        command: "uv".into(),
                        args: vec![
                            "--directory".into(),
                            "/path/to/unreal-mcp".into(),
                            "run".into(),
                            "unreal_mcp_server.py".into()
                        ],
                        env: vec![("LOG".into(), "info".into()), ("TZ".into(), "UTC".into())],
                    },
                    allow: vec!["get_actors".into()],
                },
            ]
        );
    }

    #[test]
    fn a_servers_vars_are_filled_in_from_the_environment() {
        let text = r#"
[mcp_servers.buddy-tools]
command = "${HOME}/bin/uv"
args = ["--directory", "${BUDDY_DIR}", "run", "x-${MODE:-prod}.py", "$5"]
env = { TOKEN = "Bearer ${TOKEN}" }
"#;
        let vars = |name: &str| match name {
            "HOME" => Some("/home/u".into()),
            "BUDDY_DIR" => Some("/src/buddy".into()),
            "TOKEN" => Some("t0k".into()),
            _ => None,
        };

        let server = profile(text, vars).unwrap().mcp_servers.remove(0);

        assert_eq!(
            server.transport,
            McpTransport::Stdio {
                command: "/home/u/bin/uv".into(),
                args: ["--directory", "/src/buddy", "run", "x-prod.py", "$5"]
                    .map(String::from)
                    .into(),
                env: vec![("TOKEN".into(), "Bearer t0k".into())],
            }
        );
    }

    #[test]
    fn an_http_server_has_a_url_and_headers_with_vars_filled_in() {
        let text = r#"
[mcp_servers.scope]
type = "http"
url = "https://${HOST}/mcp"
headers = { Authorization = "Bearer ${SCOPE_TOKEN}", X-Lab = "1" }
allow = ["measure"]
"#;
        let vars = |name: &str| match name {
            "HOST" => Some("lab.local".into()),
            "SCOPE_TOKEN" => Some("t0k".into()),
            _ => None,
        };

        assert_eq!(
            profile(text, vars).unwrap().mcp_servers,
            [McpServer {
                name: "scope".into(),
                transport: McpTransport::Http {
                    url: "https://lab.local/mcp".into(),
                    headers: vec![
                        ("Authorization".into(), "Bearer t0k".into()),
                        ("X-Lab".into(), "1".into())
                    ],
                },
                allow: vec!["measure".into()],
            }]
        );
    }

    #[test]
    fn each_type_has_its_own_fields() {
        let error = |text: &str| profile(text, no_vars).unwrap_err();

        assert_eq!(
            error("[mcp_servers.x]\nurl = 'http://x'"),
            "mcp_servers.x: url is only for type = \"http\""
        );
        assert_eq!(
            error("[mcp_servers.x]\ncommand = 'x'\nheaders = {}"),
            "mcp_servers.x: headers is only for type = \"http\""
        );
        for field in ["command = 'x'", "args = []", "env = {}"] {
            let text = format!("[mcp_servers.x]\ntype = 'http'\nurl = 'http://x'\n{field}");
            let name = field.split(' ').next().unwrap();
            assert_eq!(
                error(&text),
                format!("mcp_servers.x: {name} is only for type = \"stdio\"")
            );
        }
        assert_eq!(
            error("[mcp_servers.x]\ntype = 'http'"),
            "mcp_servers.x: url is missing"
        );
        assert_eq!(
            error("[mcp_servers.x]\ntype = 'http'\nurl = 'lab.local/mcp'"),
            "mcp_servers.x: url must start with http:// or https://: lab.local/mcp"
        );
        assert_eq!(
            error("[mcp_servers.x]\ntype = 'sse'\nurl = 'http://x'"),
            "mcp_servers.x: unknown type sse; the types are stdio, http"
        );
    }

    #[test]
    fn an_unset_var_without_a_default_names_the_server_and_the_var() {
        let text = "[mcp_servers.scope]\ncommand = 'scope'\nenv = { T = '${SCOPE_TOKEN}' }";
        assert_eq!(
            profile(text, no_vars).unwrap_err(),
            "mcp_servers.scope: SCOPE_TOKEN is not set"
        );

        let nameless = "[mcp_servers.scope]\ncommand = 'a${}b'";
        assert_eq!(
            profile(nameless, no_vars).unwrap_err(),
            "mcp_servers.scope: a variable name is missing in a${}b"
        );

        let unclosed = "[mcp_servers.scope]\ncommand = '${HOME'";
        assert_eq!(
            profile(unclosed, no_vars).unwrap_err(),
            "mcp_servers.scope: unclosed ${ in ${HOME"
        );
    }

    #[test]
    fn a_server_needs_a_command_and_known_fields() {
        let empty = profile("[mcp_servers.x]\ncommand = ''", no_vars).unwrap_err();
        assert_eq!(empty, "mcp_servers.x: command is empty");

        let missing = profile("[mcp_servers.x]\nargs = []", no_vars).unwrap_err();
        assert_eq!(missing, "mcp_servers.x: command is missing");

        let typo = profile("[mcp_servers.x]\ncommand = 'x'\nalow = []", no_vars).unwrap_err();
        assert!(typo.contains("alow"), "{typo}");
    }

    #[test]
    fn the_old_top_level_allow_points_to_its_new_place() {
        assert_eq!(
            profile("allow = ['get_time']", no_vars).unwrap_err(),
            "allow moved into each server: [mcp_servers.<name>] allow = [...]"
        );
    }

    #[test]
    fn a_profile_may_leave_fields_out_or_turn_every_tool_off() {
        assert_eq!(profile("", no_vars).unwrap(), AgentConfig::default());
        assert_eq!(profile("tools = []", no_vars).unwrap().tools, Some(vec![]));
    }

    #[test]
    fn an_unknown_field_or_tool_in_a_profile_is_an_error() {
        let typo = profile("sytem_prompt = 'hi'", no_vars).unwrap_err();
        assert!(typo.contains("sytem_prompt"), "{typo}");

        let tool = profile("tools = ['rm']", no_vars).unwrap_err();
        assert!(
            tool.starts_with("unknown tool: rm; the tools are read_file,"),
            "{tool}"
        );

        let syntax = profile("tools = [", no_vars).unwrap_err();
        assert!(syntax.contains("line 1"), "{syntax}");
    }

    #[test]
    fn the_profile_is_read_from_the_file_axon_profile_names() {
        assert_eq!(agent(|_| None).unwrap(), AgentConfig::default());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("buddy.toml");
        fs::write(&file, "tools = []").unwrap();
        let path = file.to_str().unwrap().to_string();
        let set = |name: &str| (name == "AXON_PROFILE").then(|| path.clone());
        assert_eq!(agent(set).unwrap().tools, Some(vec![]));

        fs::write(&file, "tools = ['rm']").unwrap();
        let message = agent(set).unwrap_err().to_string();
        assert!(
            message.starts_with(&format!("profile {path}: unknown tool: rm")),
            "{message}"
        );
    }

    #[test]
    fn a_missing_profile_file_is_an_error() {
        let missing = |name: &str| (name == "AXON_PROFILE").then(|| "/no/such/profile.toml".into());

        let message = agent(missing).unwrap_err().to_string();
        assert!(
            message.starts_with("profile /no/such/profile.toml: "),
            "{message}"
        );
    }

    #[test]
    fn an_empty_var_counts_as_unset() {
        let empty = |_: &str| Some(String::new());
        let config = Config::read(empty, Some(PathBuf::from("/home/u"))).unwrap();

        assert_eq!(config.model.model, "qwen/qwen3.6-35b-a3b");
        assert_eq!(config.model.max_tokens, 16384);
        assert_eq!(config.model.reasoning_effort, None);
        assert_eq!(config.sessions, PathBuf::from("/home/u/.axon/sessions"));
        assert_eq!(config.paste_token_chars, None);
        assert_eq!(config.agent, AgentConfig::default());
    }
}
