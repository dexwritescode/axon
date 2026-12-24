# Evals

`axon-eval` runs coding tasks through Axon on the configured model and checks the results.

```sh
cargo run -p axon-eval -- evals/tasks evals/runs/NAME [--runs N] [--turn-minutes N]
```

It runs each task in the folder `N` times (default once), one run at a time. It uses the same [configuration](configuration.md) as Axon, but always in the `auto` [permission mode](profiles.md#permission-modes), since nobody is there to answer: every tool call runs unless a deny rule of the profile refuses it. A pass-rate summary prints at the end.

Without a profile there are no deny rules, so the model can run any command on your machine. [`profiles/unattended.toml`](../profiles/unattended.toml) refuses what shouldn't happen unwatched: pushing, network tools, installing, `sudo`, and commands that hide what they run. It's a guard against mistakes, not a sandbox:

```sh
AXON_PROFILE=profiles/unattended.toml cargo run -p axon-eval -- evals/tasks evals/runs/NAME
```

The same profile works for the terminal UI left to run on its own, in a repository you can reset.

A run's turn is cancelled after 30 minutes, or after `--turn-minutes`. Axon has no per-turn request limit by default; set `AXON_MAX_TURN_REQUESTS` to bound a run's requests and cost as well.

## Task sets

| Folder | Tasks |
| --- | --- |
| `evals/tasks` | Small bug fixes in Rust and Python. The Python tasks need `uv` |
| `evals/axon` | Changes from Axon's own history, starting at the commit before each. The check is that the workspace's tests pass |

## Writing a task

A task is a folder with a `task.toml`:

```toml
prompt = "The tests fail (run `uv run --no-project python -m unittest`). Fix the bugs in the code, not the tests."
check = ["uv", "run", "--no-project", "python", "-m", "unittest", "--quiet"]
tests = ["test_totals.py"]
```

| Field | Meaning |
| --- | --- |
| `prompt` | What the model is asked to do |
| `check` | The command that passes once the task is done |
| `tests` | Test files to put back before the check, in case the model changed them |
| `rev` | A commit of this repo to start from |

Without `rev`, the model starts from the task's `repo/` folder.

An `AGENTS.md` at the top of the folder the model starts in joins its system prompt, as in any session ([Project instructions](configuration.md#project-instructions)). The [user's instructions](configuration.md#user-instructions) in `~/.axon/AGENTS.md` don't, so results don't depend on who runs them.

## Scoring

- A run that changes nothing fails.
- For a `rev` task, any change that keeps the tests passing counts, so read its diff.

## Output

Each run leaves its `work/` folder, `diff.patch` and `check.txt` in `evals/runs/NAME/<task>-<n>`, and adds a line to `evals/runs/NAME/results.jsonl`.

A line counts the run's model requests (`requests`, compaction's summary requests and cancelled ones included) and adds up the token counts the server reported for them: `prompt_tokens`, `completion_tokens`, and, when the server gives them, `reasoning_tokens` (part of the completion) and `cached_tokens` (part of the prompt). A count no reply reported is left out rather than written as 0. Every request sends the whole history, so `prompt_tokens` counts it again each time.

It also counts the tool calls (`tool_calls`), those that failed (`tool_failures`), those a deny rule refused (`denied`), and the commands that exited with an error (`command_failures`). `errors` lists the session's errors; a call that asked for approval, which `auto` shouldn't let happen, is refused and listed there too.

The runs share one cargo build folder, `<out>/target`, which is deleted at the end or on Ctrl+C. `CARGO_TARGET_DIR` must be unset. Each run's copy of the task gets its files modified at copy time, so cargo rebuilds it instead of taking an earlier run's fixed build. A check that passes before the model has run is a broken task when it happens on run 1 (the task is skipped); on a later run it is recorded as a run that could not finish, and the earlier runs keep their results.
