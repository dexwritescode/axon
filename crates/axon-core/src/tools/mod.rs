//! The tools the model can call, and their schemas.

mod find;
mod grep;
mod list;
pub(crate) mod plan;
mod read;
mod shell;
mod walk;
mod write;

pub(crate) use shell::{Printed, Run, Sink};
pub(crate) use write::Write;

use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use async_openai::types::chat::{ChatCompletionTool, ChatCompletionTools, FunctionObject};
use serde_json::{Value, json};

use crate::jail;

/// The schemas sent with every request.
pub(crate) fn schemas() -> Vec<ChatCompletionTools> {
    vec![
        schema(
            "read_file",
            "Read a text file. Returns up to 2000 lines; use offset to read further. Lines over 2000 characters are cut. A file over 1 MB is not shown, but read_file still records it as read, so edit_file works on it.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the working directory"},
                    "offset": {"type": "integer", "description": "First line to read, starting at 1"},
                    "limit": {"type": "integer", "description": "Number of lines to read"}
                },
                "required": ["path"]
            }),
        ),
        schema(
            "list_dir",
            "List files and directories, skipping those ignored by .gitignore. Directories end with /.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory relative to the working directory; defaults to it"},
                    "depth": {"type": "integer", "description": "How many levels to descend, 1 to 5; defaults to 2"}
                }
            }),
        ),
        schema(
            "grep",
            "Search file contents with a regex, skipping files ignored by .gitignore. Use it to find where something is instead of reading every file.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regex to search for (Rust regex syntax)"},
                    "path": {"type": "string", "description": "File or directory to search; defaults to the working directory"},
                    "glob": {"type": "string", "description": "Only search files matching this glob, e.g. *.rs; a glob with / matches the path from the working directory"},
                    "ignore_case": {"type": "boolean", "description": "Match case-insensitively; defaults to false"},
                    "output": {"type": "string", "enum": ["lines", "count", "files"], "description": "lines: path:line: text for each match (default); count: matching lines per file; files: paths only"}
                },
                "required": ["pattern"]
            }),
        ),
        schema(
            "write_file",
            "Create a file or replace its whole content; missing directories are created. An existing file must be read first, and read again if it changed since. The user approves every write. To change part of an existing file, use edit_file.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the working directory"},
                    "content": {"type": "string", "description": "The complete new content of the file"}
                },
                "required": ["path", "content"]
            }),
        ),
        schema(
            "edit_file",
            "Replace exact text in an existing file. old_string must match the file exactly, including whitespace, and only once unless replace_all is set; read the file first, and again if it changed since (e.g. after a command). The user approves every edit.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the working directory"},
                    "old_string": {"type": "string", "description": "The exact text to replace"},
                    "new_string": {"type": "string", "description": "The text to put in its place"},
                    "replace_all": {"type": "boolean", "description": "Replace every match instead of requiring a unique one; defaults to false"}
                },
                "required": ["path", "old_string", "new_string"]
            }),
        ),
        run_command_schema(true),
        schema(
            "command_output",
            "How a background command (started by run_command with background: true) is doing, \
             and what it printed, by line. Use from to see only the lines since you last looked.",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": "The background command's number"},
                    "from": {"type": "integer", "description": "The first line to show, from 1; defaults to the first line kept"}
                },
                "required": ["id"]
            }),
        ),
        schema(
            "stop_command",
            "Stop a background command (started by run_command with background: true), and \
             everything it started. You are told how it ended and its last lines.",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": "The background command's number"}
                },
                "required": ["id"]
            }),
        ),
        schema(
            "find",
            "Find files by name or path with a glob, skipping those ignored by .gitignore.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob such as *.rs (matches file names) or crates/*/src/*.rs (matches the path from the working directory)"},
                    "path": {"type": "string", "description": "Directory to search; defaults to the working directory"}
                },
                "required": ["pattern"]
            }),
        ),
        schema(
            "update_plan",
            "Keep a plan for work of several steps: send the whole list each time, replacing the last one, \
             with at most one step in_progress. Update it as steps are done or the plan changes. \
             Skip it for a quick task. The user sees the plan, and it is kept when the conversation \
             is compacted.",
            json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "description": "Every step of the plan, in order; an empty list clears the plan",
                        "items": {
                            "type": "object",
                            "properties": {
                                "step": {"type": "string", "description": "What the step does, in a few words"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                            },
                            "required": ["step", "status"]
                        }
                    }
                },
                "required": ["steps"]
            }),
        ),
        schema(
            "run_subagent",
            "Hand work to a subagent: an agent of its own with a fresh context and your tools, \
             under the same permissions. Use it for work that would fill your context: searches \
             across many files, explorations, self-contained changes. Only its report comes back. \
             It doesn't see this conversation, so give it everything it needs and say what to \
             report. The user answers its approval requests and questions directly, without you \
             seeing them. By default you wait for its report, as \
             with any tool. With background: true it runs while you and the user go on, and you \
             are told its report before the user's next message after it ends; then just tell \
             the user you're on it.",
            json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "The whole instruction, standing on its own: what to do, where, and what to report"},
                    "background": {"type": "boolean", "description": "Run it in the background instead of waiting for its report; defaults to false"}
                },
                "required": ["task"]
            }),
        ),
        schema(
            "subagent_status",
            "How a background subagent (started by run_subagent with background: true) is doing: \
             its plan and latest step while it runs, or how it ended and its report.",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": "The background subagent's number"}
                },
                "required": ["id"]
            }),
        ),
        schema(
            "stop_subagent",
            "Stop a background subagent (started by run_subagent with background: true), and \
             any command it is running. You are told how far it got.",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": "The background subagent's number"}
                },
                "required": ["id"]
            }),
        ),
        schema(
            "ask_user",
            "Ask the user a question and wait for the answer. Use it only when you can't go on without something only the user knows; ask one short question.",
            json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string", "description": "The question, as the user will see or hear it"}
                },
                "required": ["question"]
            }),
        ),
    ]
}

/// The schemas of the tools in `names`, in the usual order; all of them
/// but `run_subagent` (and what comes with it) when `names` is None.
/// `command_output` and `stop_command` come with `run_command`;
/// `subagent_status` and `stop_subagent` with `run_subagent`.
pub(crate) fn enabled(names: Option<&[String]>) -> Vec<ChatCompletionTools> {
    let mut tools = schemas();
    match names {
        Some(names) => {
            let named = |name: &str| names.iter().any(|named| named == name);
            tools.retain(|tool| match self::name(tool) {
                "command_output" | "stop_command" => named("run_command"),
                "subagent_status" | "stop_subagent" => named("run_subagent"),
                name => named(name),
            });
        }
        None => tools.retain(|tool| {
            !matches!(
                self::name(tool),
                "run_subagent" | "subagent_status" | "stop_subagent"
            )
        }),
    }
    tools
}

/// The string argument `key`, trimmed; None when it's missing or blank.
fn optional_name(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => {
            Ok(Some(name.trim().to_string()).filter(|name| !name.is_empty()))
        }
        Some(_) => Err(format!("{key} must be a string")),
    }
}

/// `tools` with `agents` (names and descriptions) as `run_subagent`'s
/// choices; without any, it has no `agent` argument. With `worktrees`, some
/// of them work in worktrees, and it can go on in one.
pub(crate) fn with_agents(
    mut tools: Vec<ChatCompletionTools>,
    agents: &[(&str, String)],
    worktrees: bool,
) -> Vec<ChatCompletionTools> {
    if agents.is_empty() {
        return tools;
    }
    let names: Vec<&str> = agents.iter().map(|(name, _)| *name).collect();
    let list: Vec<String> = agents
        .iter()
        .map(|(name, description)| format!("{name}: {description}"))
        .collect();
    let description = format!(
        "Who does the work, when one of these fits it. Each already works in its project's \
         folder, with its own tools and permissions, so just say what to do there. Leave it out \
         for a copy of yourself.\n{}",
        list.join("\n")
    );
    for tool in &mut tools {
        if let ChatCompletionTools::Function(tool) = tool
            && tool.function.name == "run_subagent"
            && let Some(parameters) = &mut tool.function.parameters
        {
            parameters["properties"]["agent"] =
                json!({"type": "string", "enum": names, "description": description});
            if worktrees {
                parameters["properties"]["worktree"] = json!({
                    "type": "string",
                    "description": "To go on with the work of an earlier job: the name of the \
                     worktree its report gave, like coder-1. The agent sees that work but not the \
                     earlier task. Leave it out to start fresh"
                });
            }
        }
    }
    tools
}

/// The tools a subagent gets of `tools`: no subagents of its own, and
/// commands in the foreground only.
pub(crate) fn for_subagent(tools: &[ChatCompletionTools]) -> Vec<ChatCompletionTools> {
    tools
        .iter()
        .filter(|tool| {
            !matches!(
                self::name(tool),
                "run_subagent"
                    | "subagent_status"
                    | "stop_subagent"
                    | "command_output"
                    | "stop_command"
            )
        })
        .map(|tool| match self::name(tool) {
            "run_command" => run_command_schema(false),
            _ => tool.clone(),
        })
        .collect()
}

/// `run_command`'s schema; without `background`, it has no background
/// commands.
fn run_command_schema(background: bool) -> ChatCompletionTools {
    let mut description = format!(
        "Run a command with {} in the working directory. The user approves every command. \
         stdin is closed; stdout and stderr come back together, capped at {} KB (the first {} KB \
         and the last {} KB). Background jobs are killed when the command exits.",
        shell::SHELL,
        (shell::HEAD_BYTES + shell::TAIL_BYTES) / 1024,
        shell::HEAD_BYTES / 1024,
        shell::TAIL_BYTES / 1024
    );
    let mut parameters = json!({
        "type": "object",
        "properties": {
            "command": {"type": "string", "description": "The command line"},
            "timeout": {"type": "integer", "description": format!(
                "Seconds before the command is killed, 1 to {}; defaults to {}",
                shell::MAX_TIMEOUT_SECS,
                shell::DEFAULT_TIMEOUT_SECS
            )}
        },
        "required": ["command"]
    });
    if background {
        description.push_str(
            " With background: true, it starts the command and returns at once, so you can go on; \
             it runs with no timeout until it exits or the session ends. See its output meanwhile \
             with command_output, or stop it with stop_command; when it ends by itself, you are \
             told before the user's next message.",
        );
        parameters["properties"]["background"] = json!({"type": "boolean", "description": "Run it in the background, for commands that take long (builds, test suites, flashing); defaults to false"});
    }
    schema("run_command", &description, parameters)
}

/// The name a schema gives its tool.
pub(crate) fn name(tool: &ChatCompletionTools) -> &str {
    match tool {
        ChatCompletionTools::Function(tool) => &tool.function.name,
        ChatCompletionTools::Custom(tool) => &tool.custom.name,
    }
}

pub(crate) fn schema(name: &str, description: &str, parameters: Value) -> ChatCompletionTools {
    ChatCompletionTools::Function(ChatCompletionTool {
        function: FunctionObject {
            name: name.into(),
            description: Some(description.into()),
            parameters: Some(parameters),
            strict: None,
        },
    })
}

/// What a tool call produced.
#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    /// The tool ran; this is its output.
    Output(String),
    /// `read_file` ran: its output, and the file as the model now knows it.
    Read { output: String, seen: Seen },
    /// The tool wants to change a file, once the user approves.
    Write(Write),
    /// The tool wants to run a command, once the user approves.
    Run(Run),
    /// `ask_user`: the user is asked `question`.
    Ask { question: String },
    /// `command_output`: background command `id`'s state and output, from
    /// line `from`.
    CommandOutput { id: u64, from: Option<usize> },
    /// `stop_command`: stop background command `id`.
    StopCommand { id: u64 },
    /// `update_plan`: the model's whole plan, replacing the last one.
    Plan(Vec<axon_protocol::Step>),
    /// `run_subagent`: run `task` with a subagent, the named `agent` if
    /// given (in `worktree`, left by an earlier job), waiting for its report
    /// unless in the `background`.
    Subagent {
        task: String,
        background: bool,
        agent: Option<String>,
        worktree: Option<String>,
    },
    /// `subagent_status`: how background subagent `id` is doing.
    SubagentStatus { id: u64 },
    /// `stop_subagent`: stop background subagent `id`.
    StopSubagent { id: u64 },
}

/// Run a tool call inside `cwd`: what it produced, or an error message for the model.
pub(crate) fn run(cwd: &Path, name: &str, args: &str) -> Result<Action, String> {
    let args: Value = if args.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(args).map_err(|e| format!("arguments were not valid JSON: {e}"))?
    };
    match name {
        "read_file" => read::run(cwd, &args).map(|(output, seen)| Action::Read { output, seen }),
        "list_dir" => list::run(cwd, &args).map(Action::Output),
        "grep" => grep::run(cwd, &args).map(Action::Output),
        "find" => find::run(cwd, &args).map(Action::Output),
        "write_file" => write::write_file(cwd, &args).map(Action::Write),
        "edit_file" => write::edit_file(cwd, &args).map(Action::Write),
        "run_command" => shell::run_command(&args).map(Action::Run),
        "ask_user" => ask(&args),
        "run_subagent" => match required_str(&args, "task")?.trim() {
            "" => Err("task must be a non-empty string".into()),
            task => Ok(Action::Subagent {
                task: task.into(),
                background: optional_bool(&args, "background")?.unwrap_or(false),
                agent: optional_name(&args, "agent")?,
                worktree: optional_name(&args, "worktree")?,
            }),
        },
        "update_plan" => plan::parse(&args).map(Action::Plan),
        "command_output" => command_output(&args),
        "stop_command" => Ok(Action::StopCommand {
            id: optional_usize(&args, "id")?.ok_or("id is required")? as u64,
        }),
        "subagent_status" => Ok(Action::SubagentStatus {
            id: optional_usize(&args, "id")?.ok_or("id is required")? as u64,
        }),
        "stop_subagent" => Ok(Action::StopSubagent {
            id: optional_usize(&args, "id")?.ok_or("id is required")? as u64,
        }),
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn ask(args: &Value) -> Result<Action, String> {
    match args.get("question").and_then(Value::as_str).map(str::trim) {
        Some(question) if !question.is_empty() => Ok(Action::Ask {
            question: question.into(),
        }),
        _ => Err("question must be a non-empty string".into()),
    }
}

fn command_output(args: &Value) -> Result<Action, String> {
    let id = optional_usize(args, "id")?.ok_or("id is required")?;
    Ok(Action::CommandOutput {
        id: id as u64,
        from: optional_usize(args, "from")?,
    })
}

fn optional_usize(args: &Value, name: &str) -> Result<Option<usize>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(|n| Some(n as usize))
            .ok_or_else(|| format!("{name} must be a non-negative integer")),
    }
}

fn optional_bool(args: &Value, name: &str) -> Result<Option<bool>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("{name} must be true or false")),
    }
}

fn optional_str<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("{name} must be a string")),
    }
}

fn required_str<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    optional_str(args, name)?.ok_or_else(|| format!("{name} is required"))
}

/// The directory at `path`, inside the working directory.
fn resolve_dir(cwd: &Path, path: &str) -> Result<PathBuf, String> {
    let dir = jail::resolve(cwd, path)?;
    if !dir.is_dir() {
        return Err(format!("{path}: not a directory"));
    }
    Ok(dir)
}

/// The first `max` chars of `text`, if it is longer.
fn cut_chars(text: &str, max: usize) -> Option<&str> {
    text.char_indices().nth(max).map(|(end, _)| &text[..end])
}

/// A file's content as the model last read or wrote it, by hash, to tell
/// whether the file changed since.
#[derive(Debug, PartialEq)]
pub(crate) struct Seen {
    pub(crate) target: PathBuf,
    pub(crate) hash: u64,
}

impl Seen {
    fn new(target: &Path, text: &str) -> Self {
        Self {
            target: target.to_path_buf(),
            hash: hash(text),
        }
    }
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Files larger than this are not read by `read_file` or searched by `grep`.
pub(super) const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// A file's size in bytes, and `true` when it is over `MAX_FILE_BYTES`.
pub(super) fn over_cap(target: &Path, path: &str) -> Result<(u64, bool), String> {
    match fs::metadata(target) {
        Ok(meta) => Ok((meta.len(), meta.len() > MAX_FILE_BYTES)),
        Err(e) => Err(format!("{path}: {e}")),
    }
}

/// The text of the file at `target`; `path` is how errors name it.
fn read_text(target: &Path, path: &str) -> Result<String, String> {
    let bytes = fs::read(target).map_err(|e| format!("{path}: {e}"))?;
    String::from_utf8(bytes).map_err(|_| format!("{path}: not a UTF-8 text file"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_json_is_reported_to_the_model() {
        let error = run(Path::new("."), "read_file", "{not json").unwrap_err();

        assert!(
            error.starts_with("arguments were not valid JSON"),
            "{error}"
        );
    }

    #[test]
    fn empty_arguments_are_an_empty_object() {
        for args in ["", "  "] {
            assert_eq!(
                run(Path::new("."), "read_file", args),
                Err("path is required".into())
            );
        }
    }

    #[test]
    fn enabled_keeps_the_named_tools_in_order() {
        let names = |tools: Vec<ChatCompletionTools>| -> Vec<String> {
            tools.iter().map(|tool| name(tool).to_string()).collect()
        };

        let mut all = names(schemas());
        all.retain(|name| {
            !["run_subagent", "subagent_status", "stop_subagent"].contains(&name.as_str())
        });
        assert_eq!(names(enabled(None)), all, "run_subagent only when named");
        assert_eq!(
            names(enabled(Some(&["run_subagent".into()]))),
            ["run_subagent", "subagent_status", "stop_subagent"],
            "status and stop come with it"
        );
        assert_eq!(
            names(enabled(Some(&["grep".into(), "read_file".into()]))),
            ["read_file", "grep"]
        );
        assert!(enabled(Some(&[])).is_empty());
        assert_eq!(
            names(enabled(Some(&["run_command".into()]))),
            ["run_command", "command_output", "stop_command"]
        );
        assert!(enabled(Some(&["command_output".into()])).is_empty());
        assert!(enabled(Some(&["stop_command".into()])).is_empty());
    }

    #[test]
    fn named_agents_are_run_subagents_choices() {
        let agent = |tools: Vec<ChatCompletionTools>| {
            let tool = tools
                .into_iter()
                .find(|t| name(t) == "run_subagent")
                .unwrap();
            serde_json::to_value(tool).unwrap()["function"]["parameters"]["properties"]["agent"]
                .clone()
        };
        assert_eq!(agent(with_agents(schemas(), &[], false)), Value::Null);
        let two = agent(with_agents(
            schemas(),
            &[
                ("coder", "Changes code".into()),
                ("reader", "Finds things".into()),
            ],
            true,
        ));
        assert_eq!(two["enum"], json!(["coder", "reader"]));
        let description = two["description"].as_str().unwrap();
        assert!(
            description.ends_with("\ncoder: Changes code\nreader: Finds things"),
            "{description}"
        );
    }

    #[test]
    fn command_output_needs_an_id() {
        let output = |args| run(Path::new("."), "command_output", args);
        assert_eq!(
            output(r#"{"id": 2, "from": 5}"#),
            Ok(Action::CommandOutput {
                id: 2,
                from: Some(5)
            })
        );
        assert_eq!(output("{}"), Err("id is required".into()));
    }

    #[test]
    fn stop_command_needs_an_id() {
        let stop = |args| run(Path::new("."), "stop_command", args);
        assert_eq!(stop(r#"{"id": 2}"#), Ok(Action::StopCommand { id: 2 }));
        assert_eq!(stop("{}"), Err("id is required".into()));
    }

    #[test]
    fn a_subagent_gets_no_subagents_or_background_commands() {
        let tools = for_subagent(&schemas());
        let names: Vec<&str> = tools.iter().map(name).collect();
        for gone in ["run_subagent", "command_output", "stop_command"] {
            assert!(!names.contains(&gone), "{gone}");
        }
        assert!(names.contains(&"ask_user"));
        let ChatCompletionTools::Function(run) =
            &tools[names.iter().position(|n| *n == "run_command").unwrap()]
        else {
            panic!("not a function tool");
        };
        let schema = run.function.parameters.as_ref().unwrap();
        assert!(schema["properties"].get("background").is_none());
        assert!(
            !run.function
                .description
                .as_ref()
                .unwrap()
                .contains("background: true")
        );
        assert!(schema["properties"].get("timeout").is_some());
    }

    #[test]
    fn run_subagent_needs_a_task_and_waits_unless_in_the_background() {
        let start = |args| run(Path::new("."), "run_subagent", args);
        assert_eq!(
            start(r#"{"task": " check it "}"#),
            Ok(Action::Subagent {
                task: "check it".into(),
                background: false,
                agent: None,
                worktree: None,
            })
        );
        assert_eq!(
            start(r#"{"task": "check it", "background": true}"#),
            Ok(Action::Subagent {
                task: "check it".into(),
                background: true,
                agent: None,
                worktree: None,
            })
        );
        assert_eq!(
            start(r#"{"task": "check it", "agent": "coder"}"#),
            Ok(Action::Subagent {
                task: "check it".into(),
                background: false,
                agent: Some("coder".into()),
                worktree: None,
            })
        );
        assert_eq!(
            start(r#"{"task": "check it", "agent": 2}"#),
            Err("agent must be a string".into())
        );
        assert_eq!(
            start(r#"{"task": " "}"#),
            Err("task must be a non-empty string".into())
        );
        assert_eq!(start("{}"), Err("task is required".into()));
    }

    #[test]
    fn unknown_tool_is_an_error() {
        assert_eq!(
            run(Path::new("."), "rm", "{}"),
            Err("unknown tool: rm".into())
        );
    }

    #[test]
    fn every_schema_names_a_tool_that_runs() {
        for tool in schemas() {
            let ChatCompletionTools::Function(tool) = tool else {
                panic!("not a function tool");
            };
            let error = run(Path::new("."), &tool.function.name, "{}").err();
            assert_ne!(error, Some(format!("unknown tool: {}", tool.function.name)));
        }
    }
}
