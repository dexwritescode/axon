# Configuration

Axon is configured with environment variables. The terminal UI and `axon acp` read the same ones.

## Server and model

| Variable | Default | Meaning |
| --- | --- | --- |
| `AXON_BACKEND` | `lmstudio` | The server: `lmstudio`, `ollama`, `llamacpp`, `vllm`, or `openai` for any other OpenAI-compatible server |
| `OPENAI_BASE_URL` | `http://localhost:1234/v1` | The server's URL |
| `OPENAI_API_KEY` | `lm-studio` | The API key |
| `AXON_MODEL` | `qwen/qwen3.6-35b-a3b` | The model |

Axon adapts its requests to each backend's quirks, so set `AXON_BACKEND` to match the server.

To set the context size in LM Studio, load the model with `lms load qwen/qwen3.6-35b-a3b --context-length 32768`. `lms ps` shows what's loaded.

## Model replies

| Variable | Default | Meaning |
| --- | --- | --- |
| `AXON_MAX_TOKENS` | `32768` | Most tokens per reply, reasoning included. A reply cut off here ends the turn |
| `AXON_REASONING_EFFORT` | unset | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`, sent with each request. Which ones a model takes varies: LM Studio turns one the model lacks into its default, OpenRouter picks the nearest one it has, and some models refuse `none` |
| `AXON_REASONING_HISTORY` | `turn` | Which of the model's reasoning goes back to it with later requests: `turn` for every reply's since the current prompt, `all` for every reply's in the session. See [Reasoning sent back](#reasoning-sent-back) |
| `AXON_REQUEST_TIMEOUT_SECS` | `300` | Longest one model request may take, from sending it to the reply's end; `0` for no limit. A reply past it is dropped and the turn ends with an error, keeping what the turn did so far; a compaction summary past it is not used, and the history is kept |
| `AXON_COMPACT_KEEP_EXCHANGES` | `1` | Exchanges at the end of the history kept word for word when it's compacted, at most; `0` for none. See [Session compaction](compaction.md#keeping-the-last-exchanges) |
| `AXON_MAX_TURN_REQUESTS` | `0` | Model requests one prompt may make before the turn stops; `0` means no limit. Esc stops a turn at any time |

`none` turns thinking off where the server supports it, as LM Studio does for Qwen. A server may reject a value it doesn't support.

### Reasoning sent back

A thinking model plans its tool calls in its reasoning, so Axon sends each reply's reasoning back with the requests that follow, as `reasoning_content` and as `reasoning` (servers read one or the other). It's saved with the session, so a resumed session sends it too.

By default only the current turn's goes back: what the model thought since your last prompt. That's OpenAI's rule for gpt-oss, and DeepSeek, Kimi and GLM need it while they call tools. With `all`, earlier turns' goes back as well; Qwen 3.6 and later were trained to use it. Reasoning adds up fast, so `all` fills the context sooner.

A reply cut off at `AXON_MAX_TOKENS` ends the turn, and its reasoning is never sent back: it's unfinished, often a model going in circles. The session file still has it.

When a request wouldn't fit in the context with all of its reasoning, the oldest is left out first. Compaction only sums up what came before the turn, so this is what keeps a long turn going.

### Failed requests

A request the server refuses for a passing reason, a rate limit (429) or a server error (5xx), is sent again after 5, 15 and 45 seconds, shown as a pause; Esc stops the wait. A 5xx, or a 429 in OpenAI's shape, is first retried a few times within a second by the client library. If it still fails, or fails for another reason, the turn ends with the server's message (for OpenRouter, with what the provider behind it said).

What the turn did up to then stays in the conversation and the saved session, so the next prompt, or `--continue`, goes on from there. Only a prompt that got no reply at all is dropped.

## Pausing between requests

A turn can make many model requests in a row. To let the machine cool between them, set a pause.

| Variable | Default | Meaning |
| --- | --- | --- |
| `AXON_REQUEST_PAUSE_SECS` | `0` | Seconds to wait before each request after a turn's first |
| `AXON_REQUEST_PAUSE_RATIO` | unset | Wait this many times as long as the request took instead, capped at `AXON_REQUEST_PAUSE_SECS` (no cap when it is `0`) |

For example, with a ratio of `0.5` and `30` seconds, a 10 s request is followed by a 5 s pause and a 90 s request by a 30 s pause.

## Other settings

| Variable | Default | Meaning |
| --- | --- | --- |
| `AXON_PROFILE` | unset | A TOML file that changes the agent; see [Profiles](profiles.md) |
| `AXON_PERMISSION_MODE` | the profile's, else `ask` | What a file write, command or MCP call that no rule decides does: `ask`, `accept-edits` (writes run, the rest asks) or `auto` (everything runs but what a deny rule refuses). Overrides the profile's `permissions.mode`; see [Permission modes](profiles.md#permission-modes) |
| `AXON_SESSIONS_DIR` | `~/.axon/sessions` | Where sessions are saved; see [Terminal UI](tui.md#sessions) |
| `AXON_PASTE_TOKEN_CHARS` | `1000` | In the terminal UI, pastes longer than this show as one token; see [Terminal UI](tui.md#pastes) |
| `AXON_STATUS_LINE` | `context` | What the terminal UI shows below the input, or `none`; see [Terminal UI](tui.md#status-line) |

## Project instructions

If the folder a session starts in has an `AGENTS.md`, its text is added to the end of the system prompt under "Project instructions (AGENTS.md)", with a [profile](profiles.md)'s system prompt too. Only that folder is looked at, not its parents. The file is read each time a session starts or is resumed, so edits show from then on. An empty file adds nothing. A session doesn't start if the file can't be read.

## User instructions

Your own rules for every folder go in `~/.axon/AGENTS.md` (`%USERPROFILE%\.axon\AGENTS.md` on Windows). Its text is added to the system prompt under "User instructions (~/.axon/AGENTS.md)", before the [project's](#project-instructions). Like the project's file, it's read each time a session starts or is resumed, an empty or missing file adds nothing, and a session doesn't start if it can't be read. A [profile](profiles.md) can leave it out with `instructions_exclude_scopes = ["user"]`. [Evals](evals.md) never read it.
