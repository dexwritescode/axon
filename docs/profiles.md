# Profiles

A profile is a TOML file that changes the agent. Point `AXON_PROFILE` at it:

```sh
AXON_PROFILE=buddy.toml axon
```

For example:

```toml
system_prompt = """
You are BUDDY, a voice assistant. Answer in one or two short sentences.
"""
tools = ["read_file", "grep"]

[mcp_servers.buddy-tools]
command = "uv"
args = ["--directory", "${BUDDY_DIR}", "run", "buddy_tools.py"]
allow = ["get_time"]
```

## Fields

Every field is optional.

| Field | Meaning |
| --- | --- |
| `system_prompt` | Replaces Axon's own system prompt; the [user's](configuration.md#user-instructions) and the folder's [`AGENTS.md`](configuration.md#project-instructions) are still added after it |
| `tools` | The built-in tools the model gets. Leave it out for all of them; `[]` gives none |
| `mcp_servers` | MCP servers every session with this profile connects to, by name; see below |
| `mcp_exclude_scopes` | Scopes whose [MCP servers](mcp.md) this profile's sessions leave out: `"user"`, `"local"` |
| `instructions_exclude_scopes` | `["user"]` leaves out the [user's instructions](configuration.md#user-instructions), `~/.axon/AGENTS.md` |
| `permissions` | Rules for which file writes and commands run or are refused without asking, and the mode for the rest; see below |
| `agents` | Agents `run_subagent` can start by name, each with its own folder, prompt, tools and permissions; see [Agents](#agents) |

The built-in tools are `read_file`, `list_dir`, `grep`, `find`, `write_file`, `edit_file`, `run_command`, `update_plan`, `ask_user` and `run_subagent`. `run_subagent` is offered only when `tools` lists it: it hands work to a [subagent](subagents.md); `subagent_status` and `stop_subagent` come with it. `command_output` and `stop_command` come with `run_command`: they show a [background command](acp.md#background-commands)'s output and stop one. `ask_user` lets the model ask the user a question mid-turn and get the answer back; see [Questions](tui.md#questions) in the TUI. Over ACP it's a form the editor shows ([ACP](acp.md#questions)); in evals the model always gets "The user didn't answer." `update_plan` keeps the model's [plan](plan.md).

## MCP servers

Each `[mcp_servers.<name>]` table is an MCP server, in the same shape as Claude Code's `mcpServers`. Every session connects to them, in the TUI, over [ACP](acp.md) and in evals, next to the servers an editor sends. Servers for every folder or for one folder go in `~/.axon`, written the same way; see [MCP servers](mcp.md).

A server is stdio (the default: Axon starts it and talks over its stdin and stdout) or `type = "http"` (MCP's streamable HTTP, at a URL).

| Field | Type | Meaning |
| --- | --- | --- |
| `type` | | `"stdio"` (the default) or `"http"` |
| `command` | stdio | The program to run. Required |
| `args` | stdio | Its arguments |
| `env` | stdio | Variables set on top of Axon's environment |
| `url` | http | The server's endpoint, `http://` or `https://`. Required |
| `headers` | http | Sent with every request, e.g. a token |
| `allow` | both | This server's tools that run without asking. Every other tool asks first |

A field of the other type is an error, so a `url` without `type = "http"` is caught. MCP's older SSE transport isn't supported.

```toml
[mcp_servers.scope]
type = "http"
url = "https://lab.local/mcp"
headers = { Authorization = "Bearer ${SCOPE_TOKEN}" }
allow = ["measure"]
```

Paths are taken as written, so a server that needs its folder says so in its own arguments, e.g. `uv --directory /path/to/server run server.py`.

`${VAR}` in `command`, `args`, `env`, `url` and `headers` is replaced by the variable's value from Axon's environment, and `${VAR:-default}` by its value or, when it's unset or empty, `default`. Keep secrets out of the profile this way, as in the `Authorization` header above.

Of servers with the same name only one is used, and a tool with the same name as one already offered is skipped; [MCP servers](mcp.md#servers-with-the-same-name) says which wins. Both are reported when the session starts.

Only the two forms above are filled in: `${...}` can't nest, and a literal `${` can't be written.

A stdio server's stderr is dropped, so it can't draw over the TUI.

## Permissions

By default every file write and command asks first ([modes](#permission-modes) change that). The `[permissions]` table lets some run without asking and refuses others outright:

```toml
[permissions]
allow = ["run_command(cargo test *)", "run_command(git status)", "write_file(docs/**)"]
deny  = ["run_command(git push*)", "run_command(sudo *)"]
```

A rule is a tool that asks (`run_command`, `write_file` or `edit_file`) with an optional pattern in brackets; without one it matches every call of that tool.

- A command pattern matches the whole command, `*` matching anything: `cargo test*` matches `cargo test -p core`, and `cargo testx` too. A pattern ending in a space and `*` also matches the command alone, so `cargo test *` matches `cargo test` and `cargo test -p core`, but not `cargo testx`; prefer that form.
- A path pattern matches the path relative to the working folder: `*` stays within a folder, `**` crosses folders. `write_file` and `edit_file` rules are separate.

Deny rules come first, then allow rules; a call neither decides asks. A denied call doesn't run: the model is told which rule refused it and the turn goes on. The terminal UI shows it as `✗ denied by <rule>`.

A command is split into the commands it runs, on `&&`, `||`, `;`, `|`, `&` and new lines (not inside quotes). It's allowed only if every one of them matches an allow rule, and denied if any matches a deny rule. A command whose text doesn't show what it runs is never allowed by a rule, so it asks: one with `$`, backticks, a redirection into or out of a file (`2>&1` and `/dev/null` are fine), brackets, an unclosed quote, or a program that runs text as a command (`sh -c`, `eval`, `xargs`...). Deny rules still check the parts they can read.

Rules are a guard against mistakes, not a sandbox. A model can run the same thing in a way no pattern sees: a script it writes and runs, a variable, an alias. Anything that must never happen needs a boundary outside the model's reach.

Deny rules also apply in [evals](evals.md), which run in `auto`. [`profiles/unattended.toml`](../profiles/unattended.toml) is a profile for runs nobody watches, evals or the terminal UI: `auto` with deny rules for pushing, network tools, installing and `sudo`.

In the terminal UI, approving a call with [always](tui.md#always) adds an allow rule to the session, after the profile's; the profile's deny rules still win.

### Permission modes

What a call that no rule decides does depends on the session's mode:

| Mode | File writes and edits | Commands | MCP tools |
| --- | --- | --- | --- |
| `ask` (default) | ask | ask | ask, unless the server's `allow` lists them |
| `accept-edits` | run | ask | as in `ask` |
| `auto` | run | run | run |

```toml
[permissions]
mode = "auto"
deny = ["run_command(git push*)", "run_command(sudo *)"]
```

`AXON_PERMISSION_MODE` overrides the profile's mode, for one run: `AXON_PERMISSION_MODE=auto axon`. A resumed session starts in the configured mode, not the one it ended in.

Deny rules refuse a call in every mode, `auto` too. A command whose text doesn't show what it runs gets no help from allow rules, but the mode still applies: it asks in `ask` and `accept-edits`, and runs in `auto`. File writes and edits stay inside the working folder in every mode.

A frontend can switch the mode during a session, even in the middle of a turn: the calls decided from then on use the new mode, while a call already asking keeps waiting for its answer.

`auto` with deny rules is meant for unattended work in a repository you can reset, not for a machine you can't: the deny list is a guard, not a sandbox.

## Agents

An `[agents.<name>]` table is an agent the model can hand work to with [`run_subagent`](subagents.md), instead of a copy of itself. For example, a voice assistant that passes code changes on:

```toml
system_prompt = "You are BUDDY, a voice assistant. Answer in one or two short sentences."
tools = ["ask_user", "run_subagent"]

[agents.axon-coder]
description = "Changes code in the axon repo"
cwd = "~/source/axon"
tools = ["read_file", "list_dir", "grep", "find", "write_file", "edit_file", "run_command", "update_plan"]

[agents.axon-coder.permissions]
mode = "accept-edits"
allow = ["run_command(cargo test *)", "run_command(git diff *)"]
deny = ["run_command(git push*)"]
```

| Field | Meaning |
| --- | --- |
| `description` | What the agent is for; the model picks by it. Required |
| `cwd` | The folder it works in: an absolute path, `~/...`, or with `${VAR}`. The session's when left out. The model sees it next to the description |
| `system_prompt` | Its system prompt. Left out, it's Axon's own, not the profile's |
| `tools` | The built-in tools it gets. Left out, all of them |
| `worktree` | `true` gives each job a git worktree and a branch of its own; see [Worktrees](#worktrees). `false` by default |
| `background` | `true` runs its jobs in the [background](subagents.md#in-the-background) always, also when the model asks to wait. `false` by default: the model chooses |
| `permissions` | Its rules and mode, as [above](#permissions). Left out, everything asks |

- The user's instructions and its folder's `AGENTS.md` are added to its prompt.
- Its permissions are its own: the profile's rules, the session's mode (Shift+Tab, `AXON_PERMISSION_MODE`) and the session's "always" rules don't apply to it. "Always" on one of its requests is for that agent, for the rest of the session. With `mode = "auto"` it runs everything its `deny` rules don't refuse, while the session itself still asks.
- It gets no MCP tools, and like any subagent it can't start others.
- The folder is looked up when the agent starts: if it's gone, the call fails and the model is told.
- A name has letters, digits, `-` and `_`. `tools` in the profile has to list `run_subagent`.
- In [evals](evals.md) agents run in `auto`, as the session does.

### Worktrees

With `worktree = true`, Axon makes a [git worktree](https://git-scm.com/docs/git-worktree) for each job before it starts, so the agent never works in your checkout:

- It's `.axon/worktrees/<agent>-<number>` in the project, on a new branch of the same name, from the project's current commit. Changes you haven't committed aren't in it. Axon adds the folder to the repository's `.git/info/exclude`, so it doesn't show in `git status`.
- The agent is told to commit to its branch, not to switch or merge, and to push only that branch, only when the task says so. Its file tools can't write outside the worktree; its commands can, so `permissions` has to say what may run.
- `AGENTS.md` is read from the project's own folder, committed or not.
- When the job ends, its report says where the work is: `[Its work is on the branch axon-coder-1, from 1a2b3c4: 2 commits. The worktree: …]`. So does stopping it. A worktree without any change is removed, with its branch.
- Otherwise it stays, also after a failure or when Axon closes. The model can send the agent back to it with `run_subagent`'s `worktree` argument, for a follow-up. Two jobs can't use one at the same time.
- Removing it is up to you: `git worktree remove .axon/worktrees/axon-coder-1`, and `git branch -d axon-coder-1` once it's merged.

The folder has to be in a git project with a commit. Each worktree builds from nothing: a Rust project has a `target` folder per worktree.

## Errors

Axon stops with an error if the profile can't be read or parsed, names an unknown field or built-in tool, has a permission rule that isn't valid or names a tool other than `run_command`, `write_file` or `edit_file`, has an agent without a `description` or with a relative `cwd`, has a permission `mode` other than `ask`, `accept-edits` or `auto`, leaves out a scope other than `user` or `local`, gives a server a field of the other type or a `url` that isn't `http://` or `https://`, or uses a `${VAR}` that's unset (or empty) and has no default.

A server's tools are known only once Axon connects to it. So a server that fails to start or can't be reached, a header that isn't valid, or an `allow` entry its server doesn't list, is reported as an error when a session starts, not when Axon starts.

A top-level `allow`, from before servers had their own, is an error that points to `[mcp_servers.<name>] allow`.
