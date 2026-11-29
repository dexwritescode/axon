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
| `system_prompt` | Replaces Axon's own system prompt |
| `tools` | The built-in tools the model gets. Leave it out for all of them; `[]` gives none |
| `mcp_servers` | MCP servers every session starts, by name; see below |

The built-in tools are `read_file`, `list_dir`, `grep`, `find`, `write_file`, `edit_file` and `run_command`.

## MCP servers

Each `[mcp_servers.<name>]` table is a stdio server, in the same shape as Claude Code's `mcpServers`. Every session starts them, in the TUI, over [ACP](acp.md) and in evals, next to the servers an editor sends.

| Field | Meaning |
| --- | --- |
| `command` | The program to run. Required |
| `args` | Its arguments |
| `env` | Variables set on top of Axon's environment |
| `allow` | This server's tools that run without asking. Every other tool asks first |

Paths are taken as written, so a server that needs its folder says so in its own arguments, e.g. `uv --directory /path/to/server run server.py`.

`${VAR}` in `command`, `args` and `env` is replaced by the variable's value from Axon's environment, and `${VAR:-default}` by its value or, when it's unset or empty, `default`. Keep secrets out of the profile this way: `env = { TOKEN = "${SCOPE_TOKEN}" }`.

Their tools are offered after the editor's servers, in name order. A tool with the same name as one already offered is skipped, and a server with the same name as one an editor sends is left out; both are reported when the session starts.

Only the two forms above are filled in: `${...}` can't nest, and a literal `${` can't be written.

A server's stderr is dropped, so it can't draw over the TUI.

## Errors

Axon stops with an error if the profile can't be read or parsed, names an unknown field or built-in tool, or uses a `${VAR}` that's unset (or empty) and has no default.

A server's tools are known only once it starts. So a server that fails to start, or an `allow` entry its server doesn't list, is reported as an error when a session starts, not when Axon starts.

A top-level `allow`, from before servers had their own, is an error that points to `[mcp_servers.<name>] allow`.
