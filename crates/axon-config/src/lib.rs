//! Axon's configuration, read from env vars, the profile file
//! `AXON_PROFILE` names and the MCP server files in `~/.axon`. The only
//! place config is read; the instructions files are read by each session.

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axon_core::{
    AgentConfig, Backend, McpConfig, ModelConfig, NamedAgent, Permissions, RequestPause, Scope,
};
use axon_protocol::{McpServer, McpTransport, PermissionMode};
use serde::Deserialize;
use serde::de::IgnoredAny;

/// Everything Axon's env vars and profile configure.
#[derive(Debug)]
pub struct Config {
    pub model: ModelConfig,
    /// What the profile in `AXON_PROFILE` sets; the default without one.
    pub agent: AgentConfig,
    /// The MCP servers configured for each session.
    pub mcp: McpFiles,
    /// Where sessions are saved.
    pub sessions: PathBuf,
    /// How long a paste is before the TUI shows it as a token; None leaves
    /// the TUI's default.
    pub paste_token_chars: Option<usize>,
    /// `AXON_STATUS_LINE`, what the TUI's status line shows, read by the TUI;
    /// None leaves its default.
    pub status_line: Option<String>,
}

impl Config {
    /// Reads this process's env vars. An empty var counts as unset.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::read(|name| env::var(name).ok(), env::home_dir())
    }

    fn read(
        lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
        home: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        let lookup = move |name: &str| lookup(name).filter(|value| !value.is_empty());
        let profile = agent(&lookup)?;
        let mut agent = profile.agent;
        if !profile.exclude_user_instructions {
            agent.user_instructions = home.as_ref().map(|home| home.join(".axon/AGENTS.md"));
        }
        Ok(Self {
            model: model(&lookup)?,
            agent,
            sessions: sessions_dir(&lookup, home.clone())?,
            paste_token_chars: paste_token_chars(&lookup)?,
            status_line: lookup("AXON_STATUS_LINE"),
            mcp: McpFiles {
                profile: profile.mcp_servers,
                exclude: profile.mcp_exclude_scopes,
                dir: home.map(|home| home.join(".axon")),
                lookup: Box::new(lookup),
            },
        })
    }
}

/// The MCP servers configured for a session: the profile's, the user's in
/// `~/.axon/mcp.toml`, and the session folder's own in `~/.axon/local.toml`.
/// The files are read for each session, so a change reaches the next one.
pub struct McpFiles {
    profile: Vec<McpServer>,
    /// The scopes whose files aren't read.
    exclude: Vec<Scope>,
    /// `~/.axon`, where the user and local files are; None reads only the
    /// profile's servers.
    dir: Option<PathBuf>,
    /// Fills in the `${VAR}`s of the files' servers.
    lookup: Box<Lookup>,
}

/// Looks up an environment variable.
type Lookup = dyn Fn(&str) -> Option<String> + Send + Sync;

impl McpFiles {
    /// Only the profile's servers, so what runs doesn't depend on the
    /// machine's user and local servers (evals).
    pub fn only_profile(self) -> Self {
        Self {
            exclude: EXCLUDABLE.to_vec(),
            ..self
        }
    }
}

impl fmt::Debug for McpFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpFiles")
            .field("profile", &self.profile)
            .field("exclude", &self.exclude)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl McpConfig for McpFiles {
    fn servers(&self, cwd: &Path) -> Result<Vec<(Scope, McpServer)>, String> {
        let mut servers: Vec<_> = self
            .profile
            .iter()
            .map(|server| (Scope::Profile, server.clone()))
            .collect();
        let Some(dir) = &self.dir else {
            return Ok(servers);
        };
        let lookup = &self.lookup;
        let user = dir.join("mcp.toml");
        if !self.exclude.contains(&Scope::User)
            && let Some(text) = read_if_there(&user)?
        {
            let in_file = |message: String| format!("{}: {message}", user.display());
            let file: ServersFile = toml::from_str(&text).map_err(|e| in_file(e.to_string()))?;
            servers.extend(servers_of(file, "", Scope::User, lookup).map_err(in_file)?);
        }
        let local = dir.join("local.toml");
        if !self.exclude.contains(&Scope::Local)
            && let Some(text) = read_if_there(&local)?
        {
            let in_file = |message: String| format!("{}: {message}", local.display());
            let file: LocalFile = toml::from_str(&text).map_err(|e| in_file(e.to_string()))?;
            let mut matched: Option<String> = None;
            for (folder, project) in file.projects {
                let at = format!("projects.\"{folder}\"");
                if !Path::new(&folder).is_absolute() {
                    return Err(in_file(format!("{at}: not an absolute path")));
                }
                if Path::new(&folder)
                    .canonicalize()
                    .is_ok_and(|folder| folder == cwd)
                {
                    if let Some(first) = matched {
                        return Err(in_file(format!("{first} and {at} are the same folder")));
                    }
                    let found = servers_of(project, &format!("{at}."), Scope::Local, lookup)
                        .map_err(in_file)?;
                    servers.extend(found);
                    matched = Some(at);
                }
            }
        }
        Ok(servers)
    }
}

/// A file of servers: `~/.axon/mcp.toml`, or one folder's in `local.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServersFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, ServerEntry>,
}

/// `~/.axon/local.toml`: each folder's own servers, by its absolute path.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalFile {
    #[serde(default)]
    projects: BTreeMap<String, ServersFile>,
}

/// The servers of `file` in `scope`, their `${VAR}`s filled in; an error
/// names the server, after `at`.
fn servers_of(
    file: ServersFile,
    at: &str,
    scope: Scope,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<(Scope, McpServer)>, String> {
    file.mcp_servers
        .into_iter()
        .map(|(name, entry)| {
            let server =
                server(&name, entry, lookup).map_err(|e| format!("{at}mcp_servers.{name}: {e}"))?;
            Ok((scope, server))
        })
        .collect()
}

/// The text of the file at `path`, or None when there is no such file.
fn read_if_there(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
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
    let max_tokens = var("AXON_MAX_TOKENS", "32768");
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
    let reasoning_history = var("AXON_REASONING_HISTORY", "turn")
        .parse()
        .map_err(|e| invalid("AXON_REASONING_HISTORY", format!("{e}")))?;
    let timeout = var("AXON_REQUEST_TIMEOUT_SECS", "300");
    let timeout: u64 = timeout.parse().map_err(|_| {
        invalid(
            "AXON_REQUEST_TIMEOUT_SECS",
            format!("not a whole number of seconds: {timeout}"),
        )
    })?;
    let keep = var("AXON_COMPACT_KEEP_EXCHANGES", "1");
    let compact_keep_exchanges = keep.parse().map_err(|_| {
        invalid(
            "AXON_COMPACT_KEEP_EXCHANGES",
            format!("not a whole number: {keep}"),
        )
    })?;
    let requests = var("AXON_MAX_TURN_REQUESTS", "0");
    let max_turn_requests: usize = requests.parse().map_err(|_| {
        invalid(
            "AXON_MAX_TURN_REQUESTS",
            format!("not a whole number: {requests}"),
        )
    })?;
    Ok(ModelConfig {
        backend,
        base_url: var("OPENAI_BASE_URL", "http://localhost:1234/v1"),
        api_key: var("OPENAI_API_KEY", "lm-studio"),
        model: var("AXON_MODEL", "qwen/qwen3.6-35b-a3b"),
        request_pause,
        max_tokens,
        reasoning_effort,
        reasoning_history,
        // 0 means no limit.
        request_timeout: (timeout > 0).then(|| Duration::from_secs(timeout)),
        compact_keep_exchanges,
        // 0 means no limit.
        max_turn_requests: (max_turn_requests > 0).then_some(max_turn_requests),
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
    #[serde(default)]
    mcp_exclude_scopes: Vec<String>,
    #[serde(default)]
    instructions_exclude_scopes: Vec<String>,
    #[serde(default)]
    permissions: PermissionsEntry,
    #[serde(default)]
    agents: BTreeMap<String, AgentEntry>,
}

/// An `[agents.<name>]` entry: an agent `run_subagent` starts by name.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentEntry {
    description: String,
    cwd: Option<String>,
    system_prompt: Option<String>,
    tools: Option<Vec<String>>,
    #[serde(default)]
    permissions: PermissionsEntry,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    background: bool,
}

/// The `[permissions]` table: rules like `run_command(cargo test*)`, and
/// the mode a session starts in.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionsEntry {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    mode: PermissionMode,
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

/// The scopes a profile can leave out.
const EXCLUDABLE: [Scope; 2] = [Scope::User, Scope::Local];

/// What a profile configures.
#[derive(Debug, Default, PartialEq)]
struct ProfileConfig {
    agent: AgentConfig,
    mcp_servers: Vec<McpServer>,
    /// The scopes whose servers this profile's sessions don't get.
    mcp_exclude_scopes: Vec<Scope>,
    /// Whether this profile's sessions leave out the user's instructions.
    exclude_user_instructions: bool,
}

/// The profile file `AXON_PROFILE` names, or the default without one.
fn profile_file(lookup: &impl Fn(&str) -> Option<String>) -> Result<ProfileConfig, ConfigError> {
    let Some(path) = lookup("AXON_PROFILE") else {
        return Ok(ProfileConfig::default());
    };
    let path = PathBuf::from(path);
    let error = |message| ConfigError::Profile {
        path: path.clone(),
        message,
    };
    let text = fs::read_to_string(&path).map_err(|e| error(e.to_string()))?;
    profile(&text, lookup).map_err(error)
}

/// The profile's settings, with `AXON_PERMISSION_MODE` over its mode.
fn agent(lookup: impl Fn(&str) -> Option<String>) -> Result<ProfileConfig, ConfigError> {
    let mode = lookup("AXON_PERMISSION_MODE")
        .map(|mode| mode.parse())
        .transpose()
        .map_err(|e| ConfigError::Invalid {
            var: "AXON_PERMISSION_MODE",
            message: format!("{e}"),
        })?;
    let mut config = profile_file(&lookup)?;
    if let Some(mode) = mode {
        config.agent.permissions.mode = mode;
    }
    Ok(config)
}

/// Parse a profile, checking that it names only built-in tools, and fill
/// in the `${VAR}`s of its servers from `lookup`.
fn profile(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<ProfileConfig, String> {
    let profile: Profile = toml::from_str(text).map_err(|e| e.to_string())?;
    if profile.allow.is_some() {
        return Err("allow moved into each server: [mcp_servers.<name>] allow = [...]".into());
    }
    known_tools(profile.tools.as_deref())?;
    let runs_subagents = |tools: &Vec<String>| tools.iter().any(|tool| tool == "run_subagent");
    if !profile.agents.is_empty() && !profile.tools.as_ref().is_some_and(runs_subagents) {
        return Err("agents: tools has to list run_subagent, which starts them".into());
    }
    let agents = profile
        .agents
        .into_iter()
        .map(|(name, entry)| {
            named_agent(&name, entry, &lookup).map_err(|e| format!("agents.{name}: {e}"))
        })
        .collect::<Result<_, _>>()?;
    let mcp_servers = profile
        .mcp_servers
        .into_iter()
        .map(|(name, entry)| {
            server(&name, entry, &lookup).map_err(|e| format!("mcp_servers.{name}: {e}"))
        })
        .collect::<Result<_, _>>()?;
    let mcp_exclude_scopes = profile
        .mcp_exclude_scopes
        .iter()
        .map(|name| {
            EXCLUDABLE
                .into_iter()
                .find(|scope| scope.name() == name)
                .ok_or_else(|| {
                    format!("mcp_exclude_scopes: {name} can't be left out; only user and local can")
                })
        })
        .collect::<Result<_, _>>()?;
    if let Some(name) = profile
        .instructions_exclude_scopes
        .iter()
        .find(|name| *name != "user")
    {
        return Err(format!(
            "instructions_exclude_scopes: {name} can't be left out; only user can"
        ));
    }
    let permissions = permissions(&profile.permissions)?;
    Ok(ProfileConfig {
        agent: AgentConfig {
            system_prompt: profile.system_prompt,
            tools: profile.tools,
            user_instructions: None,
            permissions,
            agents,
        },
        mcp_servers,
        mcp_exclude_scopes,
        exclude_user_instructions: !profile.instructions_exclude_scopes.is_empty(),
    })
}

/// An error naming the first of `tools` that isn't a built-in one.
fn known_tools(tools: Option<&[String]>) -> Result<(), String> {
    let known = axon_core::tool_names();
    let unknown = tools.and_then(|tools| tools.iter().find(|tool| !known.contains(tool)));
    match unknown {
        Some(unknown) => Err(format!(
            "unknown tool: {unknown}; the tools are {}",
            known.join(", ")
        )),
        None => Ok(()),
    }
}

fn permissions(entry: &PermissionsEntry) -> Result<Permissions, String> {
    let rules = |list: &[String], key: &str| {
        list.iter()
            .map(|rule| rule.parse().map_err(|e| format!("permissions.{key}: {e}")))
            .collect::<Result<Vec<_>, _>>()
    };
    Ok(Permissions {
        allow: rules(&entry.allow, "allow")?,
        deny: rules(&entry.deny, "deny")?,
        mode: entry.mode,
    })
}

/// The agent `name` that `entry` describes.
fn named_agent(
    name: &str,
    entry: AgentEntry,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<NamedAgent, String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if name.is_empty() || !name.chars().all(plain) {
        return Err("a name has only letters, digits, - and _".into());
    }
    if entry.description.trim().is_empty() {
        return Err("description is empty; the model picks the agent by it".into());
    }
    known_tools(entry.tools.as_deref())?;
    let cwd = entry.cwd.map(|cwd| folder(&cwd, lookup)).transpose()?;
    Ok(NamedAgent {
        name: name.into(),
        description: entry.description.trim().into(),
        cwd,
        system_prompt: entry.system_prompt,
        tools: entry.tools,
        permissions: permissions(&entry.permissions)?,
        worktree: entry.worktree,
        background: entry.background,
    })
}

/// The folder `cwd` names, its `${VAR}`s and a leading `~` filled in. A
/// relative one is an error: it would depend on where axon was started.
fn folder(cwd: &str, lookup: &impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    let filled = match cwd.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("${{HOME}}{rest}"),
        _ => cwd.to_string(),
    };
    let path = PathBuf::from(expand(&filled, lookup).map_err(|e| format!("cwd: {e}"))?);
    match path.is_absolute() {
        true => Ok(path),
        false => Err(format!(
            "cwd: {cwd} must be an absolute path, or start with ~/"
        )),
    }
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
    use axon_core::{ReasoningEffort, ReasoningHistory};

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
        assert_eq!(config.max_tokens, 32768);
        assert_eq!(config.reasoning_effort, None);
        assert_eq!(config.reasoning_history, ReasoningHistory::Turn);
        assert_eq!(config.request_timeout, Some(Duration::from_secs(300)));
        assert_eq!(config.compact_keep_exchanges, 1);
        assert_eq!(config.max_turn_requests, None);
    }

    #[test]
    fn env_vars_override_each_field() {
        let config = model(|name| match name {
            "AXON_REQUEST_PAUSE_SECS" => Some("30".into()),
            "AXON_REQUEST_PAUSE_RATIO" => Some("0.5".into()),
            "AXON_MAX_TOKENS" => Some("2048".into()),
            "AXON_BACKEND" => Some("ollama".into()),
            "AXON_REASONING_EFFORT" => Some("none".into()),
            "AXON_REASONING_HISTORY" => Some("all".into()),
            "AXON_REQUEST_TIMEOUT_SECS" => Some("60".into()),
            "AXON_COMPACT_KEEP_EXCHANGES" => Some("3".into()),
            "AXON_MAX_TURN_REQUESTS" => Some("7".into()),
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
        assert_eq!(config.reasoning_history, ReasoningHistory::All);
        assert_eq!(config.request_timeout, Some(Duration::from_secs(60)));
        assert_eq!(config.compact_keep_exchanges, 3);
        assert_eq!(config.max_turn_requests, Some(7));
    }

    #[test]
    fn an_unknown_reasoning_history_is_an_error() {
        let err = model(|name| (name == "AXON_REASONING_HISTORY").then(|| "last".into()));

        let message = err.unwrap_err().to_string();
        assert!(
            message.contains("AXON_REASONING_HISTORY") && message.contains("turn, all"),
            "{message}"
        );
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
            message.contains("AXON_REASONING_EFFORT") && message.contains("high, xhigh, max"),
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
    fn a_bad_number_of_exchanges_to_keep_is_an_error() {
        let err = model(|name| (name == "AXON_COMPACT_KEEP_EXCHANGES").then(|| "-1".into()));

        assert_eq!(
            err.unwrap_err().to_string(),
            "AXON_COMPACT_KEEP_EXCHANGES: not a whole number: -1"
        );
    }

    #[test]
    fn zero_turn_requests_means_no_limit_and_a_bad_number_is_an_error() {
        let requests = |value: &'static str| {
            model(move |name| (name == "AXON_MAX_TURN_REQUESTS").then(|| value.into()))
        };

        assert_eq!(requests("0").unwrap().max_turn_requests, None);
        assert_eq!(
            requests("lots").unwrap_err().to_string(),
            "AXON_MAX_TURN_REQUESTS: not a whole number: lots"
        );
        assert_eq!(requests("1").unwrap().max_turn_requests, Some(1));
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
    fn a_request_timeout_of_0_is_no_limit_and_a_bad_one_is_an_error() {
        let timeout = |value: &'static str| {
            model(move |name| (name == "AXON_REQUEST_TIMEOUT_SECS").then(|| value.into()))
        };

        assert_eq!(timeout("0").unwrap().request_timeout, None);
        assert_eq!(
            timeout("2.5").unwrap_err().to_string(),
            "AXON_REQUEST_TIMEOUT_SECS: not a whole number of seconds: 2.5"
        );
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
        let config = profile(text, no_vars).unwrap().agent;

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
        assert_eq!(profile("", no_vars).unwrap(), ProfileConfig::default());
        assert_eq!(
            profile("tools = []", no_vars).unwrap().agent.tools,
            Some(vec![])
        );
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
    fn the_profiles_excluded_scopes_reach_the_sessions_servers() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir(home.path().join(".axon")).unwrap();
        // Broken, so reading it would be an error.
        fs::write(home.path().join(".axon/mcp.toml"), "nope").unwrap();
        let file = home.path().join("buddy.toml");
        fs::write(&file, "mcp_exclude_scopes = ['user']").unwrap();
        let path = file.to_str().unwrap().to_string();
        let set = move |name: &str| (name == "AXON_PROFILE").then(|| path.clone());

        let config = Config::read(set, Some(home.path().into())).unwrap();

        assert_eq!(config.mcp.servers(home.path()).unwrap(), []);
    }

    #[test]
    fn the_profile_is_read_from_the_file_axon_profile_names() {
        assert_eq!(agent(|_| None).unwrap(), ProfileConfig::default());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("buddy.toml");
        fs::write(&file, "tools = []").unwrap();
        let path = file.to_str().unwrap().to_string();
        let set = |name: &str| (name == "AXON_PROFILE").then(|| path.clone());
        assert_eq!(agent(set).unwrap().agent.tools, Some(vec![]));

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
        assert_eq!(config.model.max_tokens, 32768);
        assert_eq!(config.model.reasoning_effort, None);
        assert_eq!(config.sessions, PathBuf::from("/home/u/.axon/sessions"));
        assert_eq!(config.paste_token_chars, None);
        assert_eq!(config.status_line, None);
        assert_eq!(config.agent.system_prompt, None);
        assert_eq!(config.agent.tools, None);
        assert_eq!(config.mcp.dir, Some(PathBuf::from("/home/u/.axon")));

        let homeless = Config::read(empty, None);
        // Sessions need a home folder (or AXON_SESSIONS_DIR); servers don't.
        let sessions = |name: &str| (name == "AXON_SESSIONS_DIR").then(|| "/s".to_string());
        assert!(homeless.is_err());
        assert_eq!(Config::read(sessions, None).unwrap().mcp.dir, None);
    }

    #[test]
    fn a_local_entry_written_through_a_symlink_is_for_the_folder_it_points_to() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path().canonicalize().unwrap();
        let link = home.path().join("game");
        std::os::unix::fs::symlink(&cwd, &link).unwrap();
        let entry = |key: &Path| {
            format!(
                "[projects.\"{}\".mcp_servers.game]\ncommand = 'g'\n",
                key.display()
            )
        };

        let servers = configured(vec![], None, Some(&entry(&link)), &cwd, home.path());
        assert_eq!(servers.unwrap(), [(Scope::Local, stdio("game", "g"))]);

        let both = format!("{}{}", entry(&link), entry(&cwd).replace("game]", "other]"));
        let error = configured(vec![], None, Some(&both), &cwd, home.path()).unwrap_err();
        assert!(error.ends_with("are the same folder"), "{error}");
    }

    /// The servers `files` configure for a session in `cwd`, with `~/.axon`
    /// holding `user` (mcp.toml) and `local` (local.toml) when given.
    fn configured(
        profile: Vec<McpServer>,
        user: Option<&str>,
        local: Option<&str>,
        cwd: &Path,
        home: &Path,
    ) -> Result<Vec<(Scope, McpServer)>, String> {
        let dir = home.join(".axon");
        fs::create_dir_all(&dir).unwrap();
        for (name, text) in [("mcp.toml", user), ("local.toml", local)] {
            if let Some(text) = text {
                fs::write(dir.join(name), text).unwrap();
            }
        }
        let vars = |name: &str| (name == "LAB_TOKEN").then(|| "t0k".to_string());
        McpFiles {
            profile,
            exclude: vec![],
            dir: Some(dir),
            lookup: Box::new(vars),
        }
        .servers(cwd)
    }

    fn stdio(name: &str, command: &str) -> McpServer {
        McpServer {
            name: name.into(),
            transport: McpTransport::Stdio {
                command: command.into(),
                args: vec![],
                env: vec![],
            },
            allow: vec![],
        }
    }

    #[test]
    fn a_session_gets_the_profiles_the_users_and_its_folders_servers() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path().canonicalize().unwrap();
        let user = r#"
[mcp_servers.lab]
type = "http"
url = "http://lab.local/mcp"
headers = { Authorization = "Bearer ${LAB_TOKEN}" }
"#;
        let local = format!(
            r#"
[projects."{}".mcp_servers.game]
command = "/bin/game"

[projects."/somewhere/else".mcp_servers.other]
command = "/bin/other"
"#,
            // Written as the user may have, not resolved.
            project.path().display()
        );

        let servers = configured(
            vec![stdio("buddy", "/bin/buddy")],
            Some(user),
            Some(&local),
            &cwd,
            home.path(),
        )
        .unwrap();

        let lab = McpServer {
            name: "lab".into(),
            transport: McpTransport::Http {
                url: "http://lab.local/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer t0k".into())],
            },
            allow: vec![],
        };
        assert_eq!(
            servers,
            [
                (Scope::Profile, stdio("buddy", "/bin/buddy")),
                (Scope::User, lab),
                (Scope::Local, stdio("game", "/bin/game")),
            ]
        );
    }

    #[test]
    fn without_the_files_or_a_home_folder_only_the_profiles_servers_are_used() {
        let home = tempfile::tempdir().unwrap();
        let profile = vec![stdio("buddy", "/bin/buddy")];

        let none = configured(profile.clone(), None, None, Path::new("/"), home.path());
        assert_eq!(none.unwrap(), [(Scope::Profile, profile[0].clone())]);

        let only = McpFiles {
            profile: profile.clone(),
            exclude: vec![],
            dir: Some(home.path().join(".axon")),
            lookup: Box::new(no_vars),
        }
        .only_profile();
        let cwd = home.path().canonicalize().unwrap();
        fs::write(
            home.path().join(".axon/mcp.toml"),
            "[mcp_servers.x]\ncommand = 'x'",
        )
        .unwrap();
        fs::write(
            home.path().join(".axon/local.toml"),
            format!(
                "[projects.\"{}\".mcp_servers.y]\ncommand = 'y'",
                cwd.display()
            ),
        )
        .unwrap();
        assert_eq!(
            only.servers(&cwd).unwrap(),
            [(Scope::Profile, profile[0].clone())]
        );
    }

    #[test]
    fn the_users_instructions_are_in_the_home_folder_unless_the_profile_leaves_them_out() {
        let home = tempfile::tempdir().unwrap();
        let config = Config::read(|_| None, Some(home.path().into())).unwrap();
        assert_eq!(
            config.agent.user_instructions,
            Some(home.path().join(".axon/AGENTS.md"))
        );

        let sessions = |name: &str| (name == "AXON_SESSIONS_DIR").then(|| "/s".to_string());
        let homeless = Config::read(sessions, None).unwrap();
        assert_eq!(homeless.agent.user_instructions, None);

        let file = home.path().join("buddy.toml");
        fs::write(&file, "instructions_exclude_scopes = ['user']").unwrap();
        let path = file.to_str().unwrap().to_string();
        let set = move |name: &str| (name == "AXON_PROFILE").then(|| path.clone());
        let config = Config::read(set, Some(home.path().into())).unwrap();
        assert_eq!(config.agent.user_instructions, None);

        assert_eq!(
            profile("instructions_exclude_scopes = ['project']", no_vars),
            Err("instructions_exclude_scopes: project can't be left out; only user can".into())
        );
    }

    #[test]
    fn a_profiles_agents_are_read() {
        let home = |name: &str| (name == "HOME").then(|| "/home/u".to_string());
        let text = "tools = ['run_subagent']\n\
            [agents.axon-coder]\ndescription = ' Changes axon '\ncwd = '~/source/axon'\nworktree = true\nbackground = true\n\
            system_prompt = 'Be brief.'\ntools = ['read_file']\n\
            [agents.axon-coder.permissions]\nmode = 'auto'\ndeny = ['run_command(git push*)']\n\
            [agents.reader]\ndescription = 'Finds things'";
        let agents = profile(text, home).unwrap().agent.agents;
        assert_eq!(
            agents,
            [
                NamedAgent {
                    name: "axon-coder".into(),
                    description: "Changes axon".into(),
                    cwd: Some("/home/u/source/axon".into()),
                    system_prompt: Some("Be brief.".into()),
                    tools: Some(vec!["read_file".into()]),
                    permissions: Permissions {
                        allow: vec![],
                        deny: vec!["run_command(git push*)".parse().unwrap()],
                        mode: PermissionMode::Auto,
                    },
                    worktree: true,
                    background: true,
                },
                NamedAgent {
                    name: "reader".into(),
                    description: "Finds things".into(),
                    cwd: None,
                    system_prompt: None,
                    tools: None,
                    permissions: Permissions::default(),
                    worktree: false,
                    background: false,
                },
            ]
        );
    }

    #[test]
    fn a_bad_agent_is_an_error_naming_it() {
        let error = |agent: &str| {
            let text = format!("tools = ['run_subagent']\n{agent}");
            profile(&text, no_vars).unwrap_err()
        };
        for (agent, expected) in [
            (
                "[agents.'a b']\ndescription = 'x'",
                "agents.a b: a name has only letters, digits, - and _",
            ),
            (
                "[agents.a]\ndescription = ' '",
                "agents.a: description is empty; the model picks the agent by it",
            ),
            (
                "[agents.a]\ndescription = 'x'\ncwd = 'source/axon'",
                "agents.a: cwd: source/axon must be an absolute path, or start with ~/",
            ),
            (
                "[agents.a]\ndescription = 'x'\ncwd = '~/axon'",
                "agents.a: cwd: HOME is not set",
            ),
            (
                "[agents.a]\ndescription = 'x'\ntools = ['fly']",
                "agents.a: unknown tool: fly;",
            ),
            (
                "[agents.a]\ndescription = 'x'\npermissions.deny = ['read_file']",
                "agents.a: permissions.deny: read_file: ",
            ),
        ] {
            let error = error(agent);
            assert!(error.starts_with(expected), "{error}");
        }
        assert!(error("[agents.a]").contains("missing field `description`"));
        assert_eq!(
            profile("[agents.a]\ndescription = 'x'", no_vars),
            Err("agents: tools has to list run_subagent, which starts them".into())
        );
    }

    #[test]
    fn a_profiles_permissions_are_read_and_a_bad_rule_is_an_error() {
        let read = profile(
            "[permissions]\nallow = ['run_command(cargo test*)']\ndeny = ['run_command(git push*)']",
            no_vars,
        )
        .unwrap()
        .agent
        .permissions;
        assert_eq!(read.allow, ["run_command(cargo test*)".parse().unwrap()]);
        assert_eq!(read.deny, ["run_command(git push*)".parse().unwrap()]);

        assert_eq!(
            profile("[permissions]\ndeny = ['read_file']", no_vars),
            Err(
                "permissions.deny: read_file: rules can name only the tools that ask: \
                 run_command, write_file, edit_file"
                    .into()
            )
        );
        let typo = profile("[permissions]\nalow = []", no_vars).unwrap_err();
        assert!(typo.contains("alow"), "{typo}");
    }

    #[test]
    fn the_permission_mode_comes_from_the_profile_and_the_env_var_overrides_it() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("auto.toml");
        fs::write(&file, "[permissions]\nmode = 'auto'").unwrap();
        let path = file.to_str().unwrap().to_string();
        let mode = |env: Option<&str>, profile: bool| {
            let (path, env) = (path.clone(), env.map(String::from));
            agent(move |name| match name {
                "AXON_PROFILE" if profile => Some(path.clone()),
                "AXON_PERMISSION_MODE" => env.clone(),
                _ => None,
            })
            .map(|config| config.agent.permissions.mode)
        };
        assert_eq!(mode(None, false).unwrap(), PermissionMode::Ask);
        assert_eq!(mode(None, true).unwrap(), PermissionMode::Auto);
        assert_eq!(
            mode(Some("accept-edits"), true).unwrap(),
            PermissionMode::AcceptEdits
        );
        assert_eq!(mode(Some("ask"), true).unwrap(), PermissionMode::Ask);
        assert_eq!(
            mode(Some("yolo"), false).unwrap_err().to_string(),
            "AXON_PERMISSION_MODE: unknown permission mode \"yolo\"; \
             expected one of ask, accept-edits, auto"
        );
        let bad = profile("[permissions]\nmode = 'yolo'", no_vars).unwrap_err();
        assert!(
            bad.contains("yolo") && bad.contains("accept-edits"),
            "{bad}"
        );
    }

    #[test]
    fn the_unattended_profile_runs_in_auto_and_refuses_pushes() {
        let text = include_str!("../../../profiles/unattended.toml");
        let permissions = profile(text, no_vars).unwrap().agent.permissions;
        assert_eq!(permissions.mode, PermissionMode::Auto);
        assert!(
            permissions
                .deny
                .contains(&"run_command(git push *)".parse().unwrap())
        );
    }

    #[test]
    fn a_profile_can_leave_out_the_user_and_local_scopes() {
        let excluded = |text: &str| profile(text, no_vars).map(|p| p.mcp_exclude_scopes);

        assert_eq!(excluded(""), Ok(vec![]));
        assert_eq!(
            excluded("mcp_exclude_scopes = ['user', 'local']"),
            Ok(vec![Scope::User, Scope::Local])
        );
        assert_eq!(
            excluded("mcp_exclude_scopes = ['project']"),
            Err("mcp_exclude_scopes: project can't be left out; only user and local can".into())
        );

        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".axon");
        fs::create_dir(&dir).unwrap();
        // Broken, so reading it would be an error.
        fs::write(dir.join("mcp.toml"), "nope").unwrap();
        let cwd = home.path().canonicalize().unwrap();
        let local = format!(
            "[projects.\"{}\".mcp_servers.game]\ncommand = 'g'",
            cwd.display()
        );
        fs::write(dir.join("local.toml"), local).unwrap();
        let files = |exclude| McpFiles {
            profile: vec![],
            exclude,
            dir: Some(dir.clone()),
            lookup: Box::new(no_vars),
        };

        assert_eq!(
            files(vec![Scope::User]).servers(&cwd).unwrap(),
            [(Scope::Local, stdio("game", "g"))]
        );
        assert_eq!(
            files(vec![Scope::User, Scope::Local])
                .servers(&cwd)
                .unwrap(),
            []
        );
    }

    #[test]
    fn a_bad_server_file_is_an_error_naming_the_file_and_the_server() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".axon");
        let cwd = Path::new("/");
        let error = |user: Option<&str>, local: Option<&str>| {
            let _ = fs::remove_file(dir.join("mcp.toml"));
            let _ = fs::remove_file(dir.join("local.toml"));
            configured(vec![], user, local, cwd, home.path()).unwrap_err()
        };
        let user = dir.join("mcp.toml").display().to_string();
        let local = dir.join("local.toml").display().to_string();

        assert_eq!(
            error(Some("[mcp_servers.x]\nargs = []"), None),
            format!("{user}: mcp_servers.x: command is missing")
        );
        let typo = error(Some("[mcp_server.x]\ncommand = 'x'"), None);
        assert!(
            typo.starts_with(&format!("{user}: ")) && typo.contains("mcp_server"),
            "{typo}"
        );
        assert_eq!(
            error(
                None,
                Some("[projects.\"/\".mcp_servers.x]\ncommand = '${NOPE}'")
            ),
            format!("{local}: projects.\"/\".mcp_servers.x: NOPE is not set")
        );
        assert_eq!(
            error(
                None,
                Some("[projects.\"src/game\".mcp_servers.x]\ncommand = 'x'")
            ),
            format!("{local}: projects.\"src/game\": not an absolute path")
        );
    }
}
