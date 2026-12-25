# ACP

`axon acp` runs Axon as an [Agent Client Protocol](https://agentclientprotocol.com/) agent over stdio, so editors such as Zed can use it. It reads the same [configuration](configuration.md) and [profile](profiles.md) as the terminal UI.

## Zed

Zed starts `axon` itself, so install it on your PATH first with `cargo install --path crates/axon`. Then add it to Zed's settings:

```json
"agent_servers": { "Axon": { "command": "axon", "args": ["acp"] } }
```

## What it supports

- `session/new`, `session/prompt` (text only) and `session/cancel`
- Streamed replies, reasoning and tool calls
- Approval through `session/request_permission` for file changes (with a diff), commands and MCP tools
- The model's questions (`ask_user`) through `elicitation/create`, for clients that show forms
- The model's [plan](plan.md) (`update_plan`) as a `plan` session update
- The context in use, of the model's context size, as a `usage_update` session update during a prompt: after each reply and as the turn ends, like the [terminal UI's status line](tui.md#status-line). Not sent when the server doesn't report the context size
- Background commands, reported when they end ([below](#background-commands))
- [Subagents](subagents.md) (`run_subagent`): their approvals and questions as permission requests and forms, for background ones [between prompts](subagents.md#asking-from-the-background); background ones reported when they end as an update of the `run_subagent` call
- The `/compact [focus]` slash command, listed with `available_commands_update` when a session starts; see [Session compaction](compaction.md#compact)

A session runs one prompt at a time. A prompt sent while another runs is an error.

## Questions

When the model calls `ask_user`, Axon sends `elicitation/create`: a form scoped to the session and the tool call, with the question as its message and one required text field, `answer`. Accepting it with an answer gives the model that answer; declining, cancelling, an empty answer or an error gives it "The user didn't answer." It waits until the client replies; after `session/cancel` the turn ends without waiting, and the client should close the form.

Only a client that says it can show forms (`clientCapabilities.elicitation.form` in `initialize`) is asked; for any other, the model gets "The user didn't answer." at once. ACP still marks elicitation as unstable.

## Background commands

`run_command` with `background: true` starts the command (once approved; the request's title ends with "(in the background)") and returns at once, so the turn goes on and ends without it. The command runs with no timeout until it exits or the session ends, which kills it. Axon ending kills it too: when the client closes stdin, and on SIGINT, SIGTERM or SIGHUP (a client's Ctrl-C usually reaches Axon too). Only SIGKILL or a crash leaves it running. Meanwhile the model can see what it printed so far with `command_output`, and stop it with `stop_command` (no approval: running it was approved), which kills it and what it started; a stopped command still gets its late update (status `failed`), but the model gets no notice, since it knows.

When it ends between turns, Axon sends a `tool_call_update` on the `run_command` call: `completed` for exit code 0, `failed` otherwise, with its last lines as the content and how it ended as `rawOutput` (`{"exit": {"type": "code", "value": 2}}`, or `{"exit": {"type": "cancelled"}}` for one the model stopped). One that ends during a turn is reported right after it. The model is told with the next prompt: the notice comes before the prompt's text. ACP has no turns the agent starts by itself, so to let the model act on the result (look at the output, run more tools, then tell the user), the client sends a prompt, such as "Background command 1 finished."

## MCP servers

Axon connects to the MCP servers the editor sends with `session/new`, and those [configured](mcp.md) for the session's folder, and disconnects when the session ends, stopping the stdio ones. Stdio servers start in the session's working directory; HTTP servers (streamable HTTP, with the headers the editor sends) are supported too, and Axon says so in `initialize` (`mcpCapabilities.http`). Their tools are offered next to the built-in ones, under their own names.

- A configured server with the same name as one the editor sent is left out, with an error message.
- A tool with the same name as one already offered is skipped.
- A server that fails to start or can't be reached, or a skipped tool, is reported as an error message. The session goes on without it.
- A call runs until it answers, the turn is cancelled, or 60 s pass. The model gets the call's text content.
- SSE servers are ignored, with a note on stderr.

MCP tools ask for approval before they run. A configured server's `allow` lists the tools of its own that run without asking; ACP can't send one, so the editor's servers always ask.
