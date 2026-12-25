//! The agents a profile names, which `run_subagent` starts instead of a
//! copy of the session's.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::background::Background;
use crate::permissions::{Permissions, Rule};
use crate::prompt;
use crate::subagents::{SUBAGENT_PROMPT, Subagents};
use crate::tools;
use crate::turn::Agent;

/// An agent `run_subagent` starts by `name`: its own folder, prompt, tools
/// and permissions, with the session's model.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedAgent {
    pub name: String,
    /// What the model picks it by.
    pub description: String,
    /// The folder it works in; the session's when None.
    pub cwd: Option<PathBuf>,
    /// Replaces Axon's own system prompt, not the session's.
    pub system_prompt: Option<String>,
    /// The built-in tools it gets, by name; None gives all.
    pub tools: Option<Vec<String>>,
    pub permissions: Permissions,
}

/// The named agents of a session.
#[derive(Debug, Default)]
pub(crate) struct Agents {
    agents: Vec<Named>,
    /// The user's instructions file, for each one's prompt.
    user_instructions: Option<PathBuf>,
}

#[derive(Debug)]
struct Named {
    config: NamedAgent,
    /// Rules the user added with "always" on its calls, for its later runs
    /// too.
    added: Arc<Mutex<Vec<Rule>>>,
}

impl Agents {
    pub(crate) fn new(agents: Vec<NamedAgent>, user_instructions: Option<PathBuf>) -> Self {
        let agents = agents
            .into_iter()
            .map(|config| Named {
                config,
                added: Arc::default(),
            })
            .collect();
        Self {
            agents,
            user_instructions,
        }
    }

    /// Each one's name, and for the model its description and folder.
    pub(crate) fn listed(&self) -> Vec<(&str, String)> {
        let named = self.agents.iter().map(|named| &named.config);
        named
            .map(|config| {
                let folder = match &config.cwd {
                    Some(cwd) => format!(" (works in {})", cwd.display()),
                    None => String::new(),
                };
                let name = config.name.as_str();
                (name, format!("{}{folder}", config.description))
            })
            .collect()
    }

    /// Let `rule` allow calls of the agent `name`, if there still is one.
    pub(crate) fn allow(&self, name: &str, rule: Rule) {
        if let Some(named) = self.agents.iter().find(|named| named.config.name == name) {
            named.added.lock().expect("added lock").push(rule);
        }
    }

    /// The agent `name` as a subagent of `session`; an error for the model
    /// when there is none or its folder or instructions can't be read.
    pub(crate) fn start(&self, name: &str, session: &Agent) -> Result<Agent, String> {
        let Some(Named { config, added }) =
            self.agents.iter().find(|named| named.config.name == name)
        else {
            let names: Vec<&str> = self.listed().into_iter().map(|(name, _)| name).collect();
            return Err(match names.is_empty() {
                true => format!("no agent {name}: none are set up; leave agent out"),
                false => format!("no agent {name}; the agents are {}", names.join(", ")),
            });
        };
        let cwd = match &config.cwd {
            Some(cwd) => cwd
                .canonicalize()
                .map_err(|e| format!("agent {name}: {}: {e}", cwd.display()))?,
            None => session.cwd.clone(),
        };
        let system = self.system(config, &cwd)?;
        Ok(Agent {
            name: Some(name.to_string()),
            agents: Arc::default(),
            client: session.client.clone(),
            system: format!("{system}\n\n{SUBAGENT_PROMPT}"),
            tools: tools::for_subagent(&tools::enabled(config.tools.as_deref())),
            // The session's MCP servers aren't offered to it.
            mcp: Arc::default(),
            cwd,
            permissions: config.permissions.clone(),
            mode: Arc::new(Mutex::new(config.permissions.mode)),
            added: Arc::clone(added),
            max_requests: session.max_requests,
            request_pause: session.request_pause,
            retry_waits: session.retry_waits,
            seen: Mutex::default(),
            background: Background::default(),
            used: Mutex::default(),
            keep_exchanges: session.keep_exchanges,
            reasoning_history: session.reasoning_history,
            context: Arc::clone(&session.context),
            plan: Mutex::default(),
            subagents: Subagents::default(),
            calls: Arc::clone(&session.calls),
        })
    }

    fn system(&self, config: &NamedAgent, cwd: &Path) -> Result<String, String> {
        let system = match &config.system_prompt {
            Some(prompt) => prompt.clone(),
            None => prompt::system(cwd),
        };
        prompt::with_instructions(system, self.user_instructions.as_deref(), cwd)
    }
}
