# The plan

**Status:** Built 2026-12-13. Tested by tool, turn, session (resume and compaction), TUI and ACP
tests, and live against a fake server through the real binary.

The model keeps a plan for work of several steps with its `update_plan` tool, and the user sees
it. It is meant for long tasks, and for following them as they go.

## The tool

`update_plan` takes the whole plan each time, replacing the last one: a list of steps, each with
a short text and a status, `pending`, `in_progress` or `completed`. At most one step is
`in_progress`. An empty list clears the plan. A bad plan is refused with what's wrong, and the
plan stays as it was.

Sending the whole list is easy for small models to get right: there are no step ids to keep track
of, and nothing to merge.

## Where it lives

In the session, not in the repo or the working directory:

- Each update is a `Plan` event, saved with the turn like any event, so a resumed session shows
  the plan again where it was set, and goes on with the last one.
- Compaction would drop the tool call that set it, so the summary that replaces the history ends
  with the plan:

  ```
  [Your plan, as you last set it with update_plan]
  [x] read the store
  [>] add the lock
  [ ] test it
  ```

  The summary is saved, so the plan stays after compacting and resuming.
- A later compaction sums up the earlier summary without its plan, so the new summary can't
  carry an old copy that contradicts the current one.
- Once every step is completed, the plan isn't added to summaries any more: a finished plan would
  pull the model back to work that's done.

## Frontends

- **TUI:** the plan shows in the history as a line per step, `☑` done, `◐` in progress (bold),
  `☐` to do, instead of the tool call. A refused plan shows as a failed tool call.
- **ACP:** a `plan` session update; every step has medium priority, since Axon's have none.

## Not in this version

- Plan mode (read-only until a plan is approved) is separate.
- No nudge to make or update a plan: the tool's description says when to use it.
