# Subagents

**Status:** Built 2026-12-24 as background tasks (`start_task`), renamed and extended 2026-12-25:
`run_subagent`, waiting for the report by default. Background subagents ask the user since
2026-12-25. Tested by tool, session, TUI and ACP tests, and live against a local model through the
real binary.

The model can hand work to a subagent with its `run_subagent` tool: an agent of its own with a
fresh context and the session's tools, under the same permissions. Only its report comes back, so
its reading and searching don't fill the conversation's context. The model either waits for the
report, as with any tool call, or runs the subagent in the background and goes on.

`run_subagent` is offered only when the profile lists it in `tools`, and brings `subagent_status`
and `stop_subagent` with it ([below](#status-and-stop)).

## The tool

`run_subagent` takes:

- `task`: the whole instruction. The subagent doesn't see the conversation, so the instruction has
  to stand on its own and say what to report.
- `agent`: one of the [profile's agents](profiles.md#agents), with its own folder, prompt, tools and
  permissions. Left out, the subagent is a copy of the session's agent, as described below. Offered
  only when the profile has agents.
- `worktree`: for an agent that works in [worktrees](profiles.md#worktrees), the name of one an
  earlier job left, to go on with that work. The agent starts with a fresh context.
- `background` (default `false`): run it while the conversation goes on, instead of waiting. An agent
  with [`background = true`](profiles.md#agents) in the profile always does.

The subagent is the same either way. What differs is the conversation's side:

- **Waiting** (the default): the call runs until the subagent ends, and its report is the tool's
  output. The turn goes on with it, so the model can use it right away (open the file the subagent
  found, say).
- **In the background:** the call returns at once ("Started background subagent 1."), and the turn
  goes on and ends as usual. The report comes when the subagent ends ([below](#in-the-background)).

## The subagent

It runs with:

- the same model, working directory and MCP servers as the session;
- the profile's system prompt, plus a line saying it's a subagent, should ask the user only what it
  can't find out, and its last reply is its report, which goes back to the agent that asked;
- the task as its first message;
- its own history, plan, files seen and request limit (`AXON_MAX_TURN_REQUESTS`).

Its tools are the session's, minus `run_subagent` (one level deep), `command_output` and
`stop_command`. `run_command` runs in the foreground only, with its usual timeout; a call with
`background: true` is refused.

**Its report** is its last reply; a long one keeps its first 8 KB and last 4 KB. A subagent that
fails (a model error, the request limit, a reply cut off at the token limit, no reply at all)
reports why instead, and a waiting call fails with it.

Its approval requests, its questions (`ask_user`) and its report reach the user; of its steps, only
the latest is shown ([below](#seeing-what-one-does)), and none are saved.

## Permissions

A subagent follows the session's [rules and mode](profiles.md#permissions). The mode is read as
each call comes up, so switching it (Shift+Tab in the TUI) applies to running subagents too. The
"always" rules the user added apply as well, and deny rules refuse as always.

- **Waiting:** a call that needs approval asks the user, as the session's own calls do (the TUI's
  prompt, an ACP permission request). "Always" adds the rule to the session. Rejecting without a
  reason stops the subagent and ends the turn, so the user can say what they want instead;
  rejecting with a reason lets the subagent hear it and go on.
- **In the background:** it asks the user too, but only between turns
  ([below](#asking-from-the-background)).

Its questions (`ask_user`) reach the user the same way.

Cancelling the turn stops a waiting subagent. A background one stops when the session ends.

## Status and stop

Added 2026-12-25 (tested by session, TUI and ACP tests, and live on Qwen4: "How's it going?" →
`subagent_status`, "Stop it." → `stop_subagent`, the command it ran killed). For background
subagents, the two tools a background command has:

- **`subagent_status {id}`**: how background subagent `id` is doing. While it runs: how long it has
  run, its plan (as it last set it with `update_plan`) and its latest step, the tool call it made
  with its first text argument, and how long it has run or how it ended:

  ```
  Background subagent 1 ("Flash the board and run the bring-up tests.") running for 2m 10s.
  Plan:
  [x] flash the board
  [~] run the bring-up tests
  Latest step: run_command `tests/bringup.sh` · running for 40s.
  ```

  A step that waits for the user says so: `· waiting for the user's approval` (or `answer`).

  Once it ended: `finished after …` with its report, `failed after …: <why>`, or `was stopped
  after …` with its plan and latest step. Read-only; no approval.
- **`stop_subagent {id}`**: stops it (its model request is dropped and a command it runs is killed),
  waits for it to end and returns how far it got. No approval: starting it was asked for. One that
  already ended says so.

A stopped subagent's end isn't told to the model again (no notice before the next prompt). The
frontend still gets `SubagentFinished`, with `stopped: true`.

## Seeing what one does

The TUI shows a subagent's latest step, its tool call with the first text argument, and nothing else
of its work: the report is what matters, and `subagent_status` tells the model the rest.

- **Waiting:** in the activity row: `Running subagent · grep fn turn… 12s`.
- **In the background:** one line per running subagent above the activity row, gone when it ends:
  `◆ subagent 1 · 2m 10s · run_command make flash`.

Frontends get it as `SubagentStep`, sent at once, during turns too. It isn't saved, and isn't sent
over ACP.

## When axon closes

Added 2026-12-25. Closing axon (or a crash) stops the subagents and commands running in the
background; they aren't started again, since they may have done part of their work. When the session
is resumed:

- Each one that was still running shows as `◆ subagent 1 was stopped when axon closed · <task>`, and
  the model is told with the next prompt.
- One that ended after the last prompt the model answered is told with the next prompt too: ends are
  saved as they happen. A command's output beyond its last lines is gone.
- Numbers go on, so a new subagent never takes the number of an old one.

In the session file these are the events `subagent_started`, `subagent_finished` and
`subagent_lost`, and the same for `command_`. A turn cut off by a crash isn't saved, so nor is what it
started. A session saved before this version has no `_started` events, so nothing is told for its
lost work.

## Asking from the background

A background subagent's approval requests and questions wait in the session until no turn runs, and
the subagent waits with them. Then the frontend gets the oldest as an `ApprovalRequested` or
`QuestionAsked` event with `subagent` set to its number; the next one comes once that is answered.

- **A prompt sent instead of an answer** withdraws the request: it isn't a no, and it's sent again
  after that turn. A `/compact` does too. An answer that comes meanwhile is ignored.
- **"Always"** adds the rule to the session and saves it at once, so it holds after resuming.
- **Rejecting** doesn't end the subagent: it's told not to get the same done another way, to go on
  with what doesn't depend on it, and to say in its report what was left undone. With a reason, it hears the reason.
- **Three rejections in a row** without a reason end it, so it can't keep asking. It fails with, for
  example, `the user rejected 3 requests in a row, the last run_command` and the command. Approving
  one, or giving a reason, starts the count over; calls that run without asking don't.
- **Stopping the subagent** drops its request.

In the TUI, `◆ subagent 1 asks:` comes before the change or question, and the keys work as in a
turn, but Esc puts the request off until after your next prompt. One that comes while you're typing
waits until you send or clear the input, so your typing can't answer it.

Over ACP it's a `session/request_permission` or `elicitation/create` between prompts, with `Subagent
1: ` before the title or question. A client that answers `cancelled` puts it off until after the next
prompt; so does sending a prompt while it's open, and the client should then close it.

## In the background

Like a [background command](acp.md#background-commands):

- **The model** is told with the next prompt: a notice comes before the prompt's text, saved with
  that turn. For example, `[Background subagent 1 ("Check the system memory.") finished: 9 of 32
  GB free.]`, or `failed: <why>`. The notice repeats the task's first line, cut to 80 characters.
- **The frontend** gets `SubagentFinished`, between turns only: one that ends during a turn is
  reported right after it. `stopped` is set for one the model stopped.
  - The TUI shows `◆ subagent 1 finished · <task>` (its first line, cut to 80 characters; `failed`
    or `was stopped` instead of `finished`), then the report.
  - Over ACP it's a `tool_call_update` on the `run_subagent` call: status `completed` (or
    `failed`), with the report as its content (`Stopped` for a stopped one), and `rawOutput`
    `{"stopped": true}` or `false`, so a client can tell a stop from a failure. When it starts, an
    update with `rawOutput` `{"subagent": 1}` says the call is background subagent 1. ACP has no turns the agent starts by itself, so to
    let the model act on it, the client sends a prompt, such as "A background subagent finished."
