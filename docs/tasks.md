# Background tasks

**Status:** Built 2026-12-24, first version: start a task and get its result. Tested by tool,
session, TUI and ACP tests, and live in the TUI against Qwen4 35B-A3B (LM Studio): in `ask` mode a
task was refused a command and used the file tools instead; in `auto` mode a task ran a 20-second
command while the conversation went on; each result showed after the turn and reached the model with
the next prompt.

The model can hand off work of several steps to a background task with its `start_task` tool.
The task runs as an agent of its own while the conversation goes on, and its result reaches the
model and the frontend when it ends. The model can start several at once.

`start_task` is offered only when the profile lists it in `tools`.

## The tool

`start_task` takes one argument, `task`: the whole instruction. The task doesn't see the
conversation, so the instruction has to stand on its own. The tool returns at once
("Started background task 1."), and the turn goes on and ends as usual. It needs no approval: what
the task runs is checked call by call (below).

## The task

The task runs with:

- the same model, working directory and MCP servers as the session;
- the profile's system prompt, plus a line saying it runs in the background, can't ask the user
  anything, and its last reply is its result;
- the task as its first message;
- its own history, plan, files seen and request limit (`AXON_MAX_TURN_REQUESTS`).

Its tools are the session's, minus `start_task`, `ask_user`, `command_output` and `stop_command`.
`run_command` runs in the foreground only, with its usual timeout; a call with `background: true`
is refused.

**Permissions.** A task follows the session's [rules and mode](profiles.md#permissions). The mode
is read as each call comes up, so switching it (Shift+Tab in the TUI) applies to running tasks
too. The "always" rules the user added apply as well. Deny rules refuse a call as always. A call
that would ask the user is refused instead: the model is told it needs approval, which a background
task can't ask for. So in `ask` mode a task runs only what the rules allow and the read-only tools;
in `auto` mode, or with the [unattended profile](profiles.md#permissions), only deny rules stop it.

**Its result** is its last reply. A task that fails (a model error, the request limit, a reply cut
off at the token limit, no reply at all) reports why instead.

Its steps aren't shown or saved; only its result is. A task stops when the session ends; cancelling
a turn doesn't stop it.

## When it ends

Like a [background command](acp.md#background-commands):

- **The model** is told with the next prompt: a notice comes before the prompt's text, saved with
  that turn. For example, `[Background task 1 ("Check the system memory.") finished: 9 of 32 GB
  free.]`, or `failed: <why>`. The notice repeats the task's first line, cut to 80 characters, and
  a long result keeps its start and end.
- **The frontend** gets `TaskFinished`, between turns only: a task that ends during a turn is
  reported right after it.
  - The TUI shows `◆ task 1 finished · <task>` (its first line, cut to 80 characters), then the
    result.
  - Over ACP it's a `tool_call_update` on the `start_task` call: status `completed` (or `failed`),
    with the result as its content. ACP has no turns the agent starts by itself, so to let the
    model act on the result, the client sends a prompt, such as "A background task finished."
