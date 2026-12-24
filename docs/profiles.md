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

The built-in tools are `read_file`, `list_dir`, `grep`, `find`, `write_file`, `edit_file`, `run_command`, `update_plan` and `ask_user`. `command_output` and `stop_command` come with `run_command`: they show a [background command](acp.md#background-commands)'s output and stop one. `ask_user` lets the model ask the user a question mid-turn and get the answer back; see [Questions](tui.md#questions) in the TUI. Over ACP it's a form the editor shows ([ACP](acp.md#questions)); in evals the model always gets "The user didn't answer." `update_plan` keeps the model's [plan](plan.md).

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

## Errors

Axon stops with an error if the profile can't be read or parsed, names an unknown field or built-in tool, leaves out a scope other than `user` or `local`, gives a server a field of the other type or a `url` that isn't `http://` or `https://`, or uses a `${VAR}` that's unset (or empty) and has no default.

A server's tools are known only once Axon connects to it. So a server that fails to start or can't be reached, a header that isn't valid, or an `allow` entry its server doesn't list, is reported as an error when a session starts, not when Axon starts.

A top-level `allow`, from before servers had their own, is an error that points to `[mcp_servers.<name>] allow`.
