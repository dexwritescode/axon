//! The Axon core: sessions that run an agent loop with file tools (reads,
//! and writes the user approves) and stream it to a frontend. Knows
//! nothing about any frontend.

mod agents;
mod backend;
mod background;
mod compact;
mod context;
mod jail;
#[cfg(test)]
mod live;
mod mcp;
mod message;
mod model;
mod permissions;
mod prompt;
mod restart;
mod session;
mod store;
mod subagents;
#[cfg(test)]
mod test_support;
mod tools;
mod turn;
mod worktree;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agents::Agents;
use axon_protocol::{McpServer, Resume, SessionError, SessionFactory, SessionHandle};
use context::Context;
use model::ModelClient;
use store::Store;
use turn::Agent;

pub use agents::NamedAgent;
pub use backend::{
    Backend, ReasoningEffort, ReasoningHistory, UnknownBackend, UnknownReasoningEffort,
    UnknownReasoningHistory,
};
pub use model::{ModelConfig, RequestPause};
pub use permissions::{BadRule, Permissions, Rule};

/// How long context discovery waits for the server before the session starts without it.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

/// What a profile changes about the agent; the default keeps Axon's own.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentConfig {
    /// Replaces Axon's system prompt.
    pub system_prompt: Option<String>,
    /// The built-in tools offered to the model, by name; None offers all.
    pub tools: Option<Vec<String>>,
    /// The user's own instructions, `~/.axon/AGENTS.md`, added after the
    /// system prompt and before the project's; None adds none.
    pub user_instructions: Option<PathBuf>,
    /// Which file writes and commands run or are refused without asking.
    pub permissions: Permissions,
    /// The agents `run_subagent` can start by name.
    pub agents: Vec<NamedAgent>,
}

/// Where a configured MCP server comes from. Of servers with the same name
/// the narrowest is used: local, then profile, then user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// For one folder.
    Local,
    /// The profile's, for any folder.
    Profile,
    /// The user's, for every folder.
    User,
}

impl Scope {
    /// Names the scope in messages.
    pub fn name(self) -> &'static str {
        match self {
            Scope::Local => "local",
            Scope::Profile => "profile",
            Scope::User => "user",
        }
    }
}

/// The MCP servers configured for a session, next to the ones a client sends.
pub trait McpConfig: Send + Sync {
    /// The servers configured for a session in `cwd`, a canonical path, each
    /// with its scope; or why they can't be read.
    fn servers(&self, cwd: &Path) -> Result<Vec<(Scope, McpServer)>, String>;
}

/// The same servers for every session.
#[cfg(test)]
impl McpConfig for Vec<(Scope, McpServer)> {
    fn servers(&self, _cwd: &Path) -> Result<Vec<(Scope, McpServer)>, String> {
        Ok(self.clone())
    }
}

/// The names of the built-in tools.
pub fn tool_names() -> Vec<String> {
    tools::schemas()
        .iter()
        .map(|tool| tools::name(tool).to_string())
        .collect()
}

/// Starts core sessions that all talk to the same model.
pub struct CoreFactory {
    config: ModelConfig,
    agent: AgentConfig,
    mcp: Box<dyn McpConfig>,
    /// Sessions are saved under here, a folder per working directory.
    sessions: PathBuf,
}

impl CoreFactory {
    pub fn new(
        config: ModelConfig,
        agent: AgentConfig,
        mcp: Box<dyn McpConfig>,
        sessions: PathBuf,
    ) -> Self {
        Self {
            config,
            agent,
            mcp,
            sessions,
        }
    }
}

impl SessionFactory for CoreFactory {
    /// Must be called inside a tokio runtime; the session runs as a task on it.
    fn new_session(
        &self,
        cwd: PathBuf,
        resume: Resume,
        mcp_servers: Vec<McpServer>,
    ) -> Result<SessionHandle, SessionError> {
        tokio::runtime::Handle::try_current().map_err(|e| SessionError::Start(e.to_string()))?;
        let http = reqwest::Client::builder()
            .timeout(DISCOVERY_TIMEOUT)
            .build()
            .map_err(|e| SessionError::Start(e.to_string()))?;
        let cwd = cwd
            .canonicalize()
            .map_err(|e| SessionError::Start(format!("{}: {e}", cwd.display())))?;
        let system = self
            .agent
            .system_prompt
            .clone()
            .unwrap_or_else(|| prompt::system(&cwd));
        let system =
            prompt::with_instructions(system, self.agent.user_instructions.as_deref(), &cwd)
                .map_err(SessionError::Start)?;
        let configured = self.mcp.servers(&cwd).map_err(SessionError::Start)?;
        let (store, saved) = Store::open(&self.sessions, &cwd, &self.config.model, &resume)
            .map_err(|e| SessionError::Start(format!("{e:#}")))?
            .ok_or(SessionError::NotFound)?;
        let backend = self.config.backend;
        let base_url = self.config.base_url.clone();
        let api_key = self.config.api_key.clone();
        let model = self.config.model.clone();
        let agents = Agents::new(
            self.agent.agents.clone(),
            self.agent.user_instructions.clone(),
        );
        let tools = tools::enabled(self.agent.tools.as_deref());
        let tools = tools::with_agents(tools, &agents.listed(), agents.worktrees());
        let taken = tools
            .iter()
            .map(|tool| tools::name(tool).to_string())
            .collect();
        let mcp = mcp::start(mcp_servers, configured, cwd.clone(), taken);
        Ok(session::spawn(
            Agent {
                name: None,
                worktree: None,
                agents: Arc::new(agents),
                client: ModelClient::new(&self.config),
                system,
                tools,
                mcp: Default::default(),
                cwd,
                permissions: self.agent.permissions.clone(),
                mode: Arc::new(self.agent.permissions.mode.into()),
                added: Default::default(),
                max_requests: self.config.max_turn_requests,
                request_pause: self.config.request_pause,
                retry_waits: &turn::RETRY_WAITS,
                max_rejections: 1,
                seen: Default::default(),
                background: Default::default(),
                used: Default::default(),
                plan: Default::default(),
                subagents: Default::default(),
                calls: Default::default(),
                keep_exchanges: self.config.compact_keep_exchanges,
                reasoning_history: self.config.reasoning_history,
                context: Arc::new(Context::new(Box::new(move || {
                    let (http, base_url) = (http.clone(), base_url.clone());
                    let (api_key, model) = (api_key.clone(), model.clone());
                    Box::pin(async move {
                        context::discover(&http, backend, &base_url, &api_key, &model).await
                    })
                }))),
            },
            mcp,
            store,
            saved,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{api_url, config, delta, end, prompt, reply, respond, tool_calls};
    use axon_protocol::{Event, PermissionMode, StopReason};
    use wiremock::MockServer;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    /// A factory saving sessions in a temporary folder, which it returns too.
    fn factory(base_url: String) -> (CoreFactory, tempfile::TempDir) {
        factory_with(base_url, AgentConfig::default(), Box::new(vec![]))
    }

    /// Like `factory`, with what a profile set and the configured servers.
    fn factory_with(
        base_url: String,
        agent: AgentConfig,
        mcp: Box<dyn McpConfig>,
    ) -> (CoreFactory, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        (
            CoreFactory::new(config(base_url), agent, mcp, root.path().into()),
            root,
        )
    }

    /// The body of the first chat request `server` received, after context discovery.
    async fn first_request(server: &MockServer) -> serde_json::Value {
        let requests = server.received_requests().await.unwrap();
        let chat = requests
            .iter()
            .find(|request| request.url.path() == "/v1/chat/completions")
            .expect("no chat request");
        chat.body_json().unwrap()
    }

    #[test]
    fn new_session_outside_a_runtime_is_an_error() {
        let (factory, _root) = factory("http://unused".into());
        let result = factory.new_session(".".into(), Resume::New, vec![]);

        assert!(matches!(result, Err(SessionError::Start(_))));
    }

    #[tokio::test]
    async fn new_session_in_a_missing_directory_is_an_error() {
        let (factory, _root) = factory("http://unused".into());
        let result = factory.new_session("/no/such/dir".into(), Resume::New, vec![]);

        assert!(matches!(result, Err(SessionError::Start(e)) if e.starts_with("/no/such/dir")));
    }

    #[tokio::test]
    async fn resuming_with_nothing_saved_is_not_found() {
        let (factory, _root) = factory("http://unused".into());

        for resume in [Resume::Latest, Resume::Id("0193".into())] {
            let result = factory.new_session(".".into(), resume, vec![]);
            assert!(matches!(result, Err(SessionError::NotFound)));
        }
    }

    #[tokio::test]
    async fn new_session_streams_a_reply_from_the_configured_model() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hello"])).await;
        let (factory, _root) = factory(api_url(&server));
        let mut handle = factory
            .new_session(".".into(), Resume::New, vec![])
            .unwrap();

        assert_eq!(
            handle.events.recv().await,
            Some(Event::ContextLimit { tokens: None })
        );
        let mode = PermissionMode::Ask;
        assert_eq!(
            prompt(&mut handle, "hi").await,
            [
                Event::ModeChanged { mode },
                delta("Hello"),
                end(StopReason::EndTurn)
            ]
        );
    }

    #[tokio::test]
    async fn a_prompt_stops_after_the_configured_number_of_model_requests() {
        let server = MockServer::start().await;
        let mut model = config(api_url(&server));
        model.max_turn_requests = Some(2);
        let root = tempfile::tempdir().unwrap();
        let factory = CoreFactory::new(
            model,
            AgentConfig::default(),
            Box::new(vec![]),
            root.path().into(),
        );
        let mut handle = factory
            .new_session(".".into(), Resume::New, vec![])
            .unwrap();
        assert!(matches!(
            handle.events.recv().await,
            Some(Event::ContextLimit { .. })
        ));

        // A tool call every time, so the model never answers on its own.
        for _ in 0..3 {
            respond(&server, tool_calls(&[("c", "list_dir", r#"{"path":"."}"#)])).await;
        }

        let events = prompt(&mut handle, "go on").await;

        assert_eq!(events.last(), Some(&end(StopReason::MaxTurnRequests)));
        let sent = server.received_requests().await.unwrap();
        let chats = sent
            .iter()
            .filter(|request| request.url.path() == "/v1/chat/completions")
            .count();
        assert_eq!(chats, 2, "{sent:?}");
    }

    #[tokio::test]
    async fn a_profile_sets_the_system_prompt_and_tools_the_model_gets() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let agent = AgentConfig {
            system_prompt: Some("You are BUDDY.".into()),
            tools: Some(vec!["grep".into(), "read_file".into()]),
            ..AgentConfig::default()
        };
        let (factory, _root) = factory_with(api_url(&server), agent, Box::new(vec![]));
        let mut handle = factory
            .new_session(".".into(), Resume::New, vec![])
            .unwrap();
        handle.events.recv().await;

        prompt(&mut handle, "hi").await;

        let body = first_request(&server).await;
        assert_eq!(body["messages"][0]["content"], "You are BUDDY.");
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read_file", "grep"]);
    }

    #[tokio::test]
    async fn agents_md_in_the_folder_joins_the_system_prompt() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let agent = AgentConfig {
            system_prompt: Some("You are BUDDY.".into()),
            ..AgentConfig::default()
        };
        let (factory, _root) = factory_with(api_url(&server), agent, Box::new(vec![]));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "Stage files by name.\n").unwrap();
        let mut handle = factory
            .new_session(dir.path().into(), Resume::New, vec![])
            .unwrap();
        handle.events.recv().await;

        prompt(&mut handle, "hi").await;

        let body = first_request(&server).await;
        assert_eq!(
            body["messages"][0]["content"],
            "You are BUDDY.\n\n# Project instructions (AGENTS.md)\n\nStage files by name."
        );
    }

    #[tokio::test]
    async fn the_users_instructions_join_the_prompt_before_the_projects() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let home = tempfile::tempdir().unwrap();
        let user = home.path().join("AGENTS.md");
        std::fs::write(&user, "Be brief.\n").unwrap();
        let agent = AgentConfig {
            system_prompt: Some("You are BUDDY.".into()),
            user_instructions: Some(user),
            ..AgentConfig::default()
        };
        let (factory, _root) = factory_with(api_url(&server), agent, Box::new(vec![]));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "Stage files by name.\n").unwrap();
        let mut handle = factory
            .new_session(dir.path().into(), Resume::New, vec![])
            .unwrap();
        handle.events.recv().await;

        prompt(&mut handle, "hi").await;

        let body = first_request(&server).await;
        assert_eq!(
            body["messages"][0]["content"],
            "You are BUDDY.\n\n# User instructions (~/.axon/AGENTS.md)\n\nBe brief.\
             \n\n# Project instructions (AGENTS.md)\n\nStage files by name."
        );
    }

    #[tokio::test]
    async fn an_unreadable_agents_md_stops_the_session_from_starting() {
        let (factory, _root) = factory("http://127.0.0.1:9".into());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("AGENTS.md")).unwrap();

        let result = factory.new_session(dir.path().into(), Resume::New, vec![]);

        let Err(SessionError::Start(reason)) = result else {
            panic!("the session started");
        };
        assert!(reason.contains("AGENTS.md"), "{reason}");
    }

    #[tokio::test]
    async fn with_every_tool_off_the_request_sends_no_tools() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let agent = AgentConfig {
            tools: Some(vec![]),
            ..AgentConfig::default()
        };
        let (factory, _root) = factory_with(api_url(&server), agent, Box::new(vec![]));
        let mut handle = factory
            .new_session(".".into(), Resume::New, vec![])
            .unwrap();
        handle.events.recv().await;

        prompt(&mut handle, "hi").await;

        let body = first_request(&server).await;
        assert!(body.get("tools").is_none(), "{body}");
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.starts_with("You are Axon"), "{system}");
    }

    /// Gives each session the servers configured for its folder, and
    /// remembers the folders it was asked about.
    struct PerFolder(std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>);

    impl McpConfig for PerFolder {
        fn servers(&self, cwd: &Path) -> Result<Vec<(Scope, McpServer)>, String> {
            self.0.lock().unwrap().push(cwd.into());
            Ok(vec![(
                Scope::Local,
                McpServer {
                    name: "gone".into(),
                    transport: axon_protocol::McpTransport::Stdio {
                        command: "/no/such/server".into(),
                        args: vec![],
                        env: vec![],
                    },
                    allow: vec![],
                },
            )])
        }
    }

    #[tokio::test]
    async fn every_session_starts_the_servers_configured_for_its_folder() {
        let server = MockServer::start().await;
        respond(&server, reply(&["Hi"])).await;
        let folders = std::sync::Arc::default();
        let mcp = Box::new(PerFolder(std::sync::Arc::clone(&folders)));
        let (factory, _root) = factory_with(api_url(&server), AgentConfig::default(), mcp);
        // Like the TUI: the frontend sends no servers of its own.
        let mut handle = factory
            .new_session(".".into(), Resume::New, vec![])
            .unwrap();
        handle.events.recv().await;

        let events = prompt(&mut handle, "hi").await;

        let Event::Error { message } = &events[1] else {
            panic!("{events:?}")
        };
        assert!(message.starts_with("MCP server gone: "), "{message}");
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(*folders.lock().unwrap(), [cwd]);
    }

    struct Broken;

    impl McpConfig for Broken {
        fn servers(&self, _cwd: &Path) -> Result<Vec<(Scope, McpServer)>, String> {
            Err("~/.axon/mcp.toml: bad".into())
        }
    }

    #[tokio::test]
    async fn servers_that_cant_be_read_stop_the_session_from_starting() {
        let (factory, _root) = factory_with(
            "http://unused".into(),
            AgentConfig::default(),
            Box::new(Broken),
        );
        let result = factory.new_session(".".into(), Resume::New, vec![]);

        assert!(matches!(result, Err(SessionError::Start(e)) if e == "~/.axon/mcp.toml: bad"));
    }

    #[tokio::test]
    async fn new_session_first_reports_the_servers_context_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v0/models/test-model"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"loaded_context_length": 128000}"#),
            )
            .mount(&server)
            .await;
        let (factory, _root) = factory(api_url(&server));
        let mut handle = factory
            .new_session(".".into(), Resume::New, vec![])
            .unwrap();

        assert_eq!(
            handle.events.recv().await,
            Some(Event::ContextLimit {
                tokens: Some(128000)
            })
        );
    }
}
