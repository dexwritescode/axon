# MCP servers

Every session connects to the MCP servers configured for it, in the TUI, over [ACP](acp.md) and in [evals](evals.md), and offers their tools next to the built-in ones. A server is written the same way wherever it's configured; [Profiles](profiles.md#mcp-servers) describes the fields, `${VAR}` and `allow`.

## Where servers come from

| Scope | Where | For |
| --- | --- | --- |
| local | `~/.axon/local.toml`, under the folder's absolute path | one folder only, kept out of its repo |
| profile | the profile `AXON_PROFILE` names | a persona, in any folder |
| user | `~/.axon/mcp.toml` | every folder |

An ACP client can also send servers with `session/new`.

```toml
# ~/.axon/mcp.toml
[mcp_servers.lab]
type = "http"
url = "https://lab.local/mcp"
headers = { Authorization = "Bearer ${LAB_TOKEN}" }
```

```toml
# ~/.axon/local.toml
[projects."/Users/me/src/game".mcp_servers.unreal]
command = "uv"
args = ["--directory", "/Users/me/src/unreal-mcp", "run", "server.py"]
```

- The files are read when a session starts, so a change reaches the next session.
- A missing file gives no servers.
- A local entry is for that exact folder, not the folders under it. Its path must be absolute; symlinks and `..` are resolved before it's compared with the session's folder.
- A profile can leave out the user or local files, or both, with `mcp_exclude_scopes = ["user", "local"]`: those files aren't read for its sessions. For example, a voice assistant's profile can keep the servers you use for coding out of its sessions.
- Evals use only the profile's servers, so a run doesn't depend on the machine it runs on.

## Servers with the same name

Only one is used: one the client sent, else the local one, else the profile's, else the user's. Each one left out is reported when the session starts, e.g. `MCP server lab: the local one is used, so the user one is left out`.

Tools are offered in that order too, each server's in name order, so of two tools with the same name from different servers, the one from the narrower scope is offered and the other is skipped, saying so.

## Errors

A file that can't be read or parsed, or has an unknown field, stops the session from starting (unless the profile leaves its scope out, so it isn't read), with a message naming the file. So does a server for this session that isn't valid (a missing `command`, an unset `${VAR}`, …), naming the server too; a local server for another folder is checked only when a session starts there. In the TUI that stops Axon; over ACP `session/new` fails with that message.

Two local entries whose paths are the same folder (e.g. a symlink and its target) are an error too.

A server that fails to start or can't be reached is reported when the session starts, and the session goes on without it.
