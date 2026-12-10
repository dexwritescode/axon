# Session compaction

**Status:** Built 2026-12-06 (branch `compaction`). Tested by session tests (wiremock) and live
over ACP against qwen at 8192 tokens: a ~7.2k-token first message made the next prompt compact
(7237 → about 3790 tokens, the estimate counting the system prompt and all of axon's tool
definitions); the summary kept the board serial from that message, and qwen answered questions
about it afterwards. The TUI showed `context compacted · 7.2k → 1.8k tokens` on resume (before the
estimate counted the tools).
Tried in BUDDY by voice 2026-12-06 (qwen at its 8192-token limit): three files shown, then the next
prompt compacted 7368 → about 1789 tokens and qwen still knew the first file. The next steps
(Later iterations below, context strategies, `/compact` in the TUI) are tracked as issues.
Keeping the last exchanges word for word (below) built 2026-12-09.

## Why

Axon sends the whole history with every request, and only reports the context limit. BUDDY keeps
one session for as long as it runs, so the history only grows; LM Studio has qwen loaded with
8192 tokens today (`loaded_context_length`), which a few dozen exchanges with tool output fill.
Then every request fails, and BUDDY is stuck until it's restarted.

## The first version

Simple first: one summary, between prompts, when the history gets near the limit.

### Measure

- Requests ask for usage (`stream_options: {include_usage: true}`). LM Studio sends it as a last
  chunk with no choices: `usage: {prompt_tokens, completion_tokens}`. Checked 2026-12-06; without
  the option it sends none. A server that sends none is fine: axon estimates instead.
- The session keeps the last request's size: its prompt tokens plus its completion tokens, and
  how many history messages that covers. The size before a prompt is that, plus an estimate of
  the messages added since (tool output from a turn that was cancelled or ran out of requests
  after its tools ran). Before the first request (a resumed session), after compaction, or with
  a server that reports nothing, it's all estimated: the system prompt, the tool definitions and
  the history, bytes / 3 (on the high side).

### When

- Before each prompt, if the history is over **75 %** of the context limit. 75 % leaves room for
  the summary request itself (the history plus a short instruction) and its answer.
- Only when the limit is known (`ContextLimit`). Otherwise nothing changes. axon asks the server
  for it when the session starts, again before each prompt (a model reloaded at another size), and
  right after a model request while it's still unknown (a model the server loads on demand).
- Not during a turn. A turn that overflows still fails, as today; compacting between a turn's
  requests is the next iteration.

### How

- One request to the model: the history as it is, then a user message asking for a summary.
  - **What it asks:** "Summarize this conversation for yourself, to continue it: what the user
    wants and asked for, what was done and found (file names, commands, results, numbers), what's
    still open. Plain text, at most about 300 words."
  - **Request settings:** no tools; `max_tokens` the same as other requests.
  - **What the frontend sees:** none of its text.
- The new history (the system prompt goes before it in every request, as today) is:
  - one user message, `[Summary of the conversation so far]\n<summary>`;
  - an assistant message `Ok.`, so roles still alternate;
  - then the new prompt, with its background notices. (Since then, the last exchanges are kept
    between `Ok.` and the prompt; see Keeping the last exchanges, below.)
- If the summary request fails, or the summary is cut off at the token limit, the history is
  kept and the prompt goes ahead, as without compaction. The error is reported (`Event::Error`),
  so it isn't silent.
- Background commands keep running: they're held by the session, not the history.

### Events and frontends

- `Event::Compacted { before, after }` (tokens, estimated after) goes out before the turn's first
  event. It's saved with the turn's events, so a resumed TUI shows it.
- **TUI:** a dim line, `context compacted: 6.1k → 0.4k tokens`.
- **ACP:** nothing. ACP has no message for this, and BUDDY has nothing to say about it.
  `ContextLimit` isn't sent over ACP either.

### Saved sessions

- A new entry, `compacted { summary, kept }`. When a session is loaded, the history restarts from
  it (summary, `Ok.`, the `kept` messages that ended the history, then the messages after it). The entries before it stay in the file, so rewind and
  fork can still reach them later.
- An older axon skips the entry it doesn't know, so it resumes with the full history from
  before the summary and after it. That's wrong, but nothing breaks, and there's no downgrade
  path for other changes either.

### Tests (wiremock, as today)

- Usage is read from the last chunk; a server without it falls back to the estimate.
- Over 75 %: the summary request goes first, with no tools, ending in the instruction. The next
  request is the system prompt, the summary pair and the prompt. `Compacted` comes before the
  turn's events.
- At 75 % or below, or with no limit: no summary request.
- The summary request fails: an error event, then the prompt is sent with the full history.
- Saved and resumed: the history starts from the summary.
- Live: BUDDY against qwen at 8192 tokens, talking until it compacts, then a question that needs
  something from before the summary.

### Known limits

- A turn that takes the history from under 75 % to nearly 100 % at once (a big tool output) leaves
  no room for the summary request's answer. Fixed: tool output is shortened in the summary
  request (Keeping the last exchanges, below). A single message too big for the request still
  fails it.
- A model reloaded smaller than the history (64k to 8k with 20k of history): the summary request
  doesn't fit either, so compaction fails before every prompt. Shortening tool output in the
  summary request helps when tool output is most of it; otherwise it's tracked as an issue.
- Ollama's usage may leave out a cached prefix, so its sizes may read low (not checked).
- The summary request sends the history's tool calls with no tools offered. LM Studio and qwen
  accept that (checked live); a strict server could reject it.

## Keeping the last exchanges

After a summary, the last exchanges stay word for word, so a follow-up such as "yes, do it" still
has what it answers. Anthropic's keep-tail compaction, OpenHands, Claude Code and Codex all keep a
recent tail; none has published a measure of how much it helps.

- **Setting:** `AXON_COMPACT_KEEP_EXCHANGES`, default `1`; `0` summarizes everything, as before.
- **An exchange** is a user message and everything after it up to the next one: replies, tool
  calls and their results, so a call is never kept without its result. The summary message of
  an earlier compaction isn't one.
- **How many are kept:** up to the setting, but never all of them (at least one is summarized),
  and only as many as fit in **25 %** of the limit, estimated. More would leave the history full
  again at the next prompt, and compacting every prompt drops the server's prefix cache each time.
- **The new history:** the summary, `Ok.`, the kept exchanges, then the prompt.
- **The summary request** gets the system prompt, the history up to the kept exchanges, and the
  instruction. The kept exchanges aren't in it.
- **Not an exchange either:** axon's nudge after an empty reply ("Your last reply was empty…"),
  which is a user message in the middle of a turn.
- **A second compaction** sums up the first summary with what followed it, up to the kept
  exchanges, so there is only ever one summary. Details can fade over several; what must last
  belongs in memory across sessions.
- **Room for the summary's answer:** if the summary request is estimated over **90 %** of the
  limit (the history's size, by the estimated share of it before the kept exchanges), tool results over 1 KB in it are replaced,
  oldest first, by `[output of <tool> removed]` until it isn't. Only the request is shortened;
  the history keeps them until the summary replaces that part. Shortening tool output in the
  history itself was decided against: outside a summary, the model shouldn't
  lose part of what it saw.
- **Saved sessions:** the `compacted` entry gains `kept`, the number of messages at the end of the
  history that follow the summary. An entry without it (written before) keeps none. An older axon
  ignores `kept` and resumes without the kept messages.
- **Events:** none new. `Compacted.after` counts the kept exchanges.

## Later iterations

1. Compact during a turn, between requests: a long tool loop fills the context too. The turn's own
   messages need keeping verbatim (or their tool output shortened) for it to go on.
2. ~~Keep the last exchange or two verbatim after the summary~~: built, see above.
3. ~~Shorten old tool output before summarizing~~: decided against, except in the summary request.
4. `/compact` in the TUI. (The context in use now shows in its status line.)
5. The "Context strategies" trait: choose and tune per use.

## Decisions to confirm

1. Compact before a prompt when the history is over 75 % of a known context limit; not during a
   turn yet.
2. Size from the server's usage (`include_usage`), else estimated from the history's length.
3. One summary request; the history becomes the summary and an `Ok.`, then the prompt. If the request fails, keep the history and report the error.
4. A `compacted` entry in the saved session. Resuming starts from the summary, and the earlier
   entries stay in the file.
5. `Event::Compacted` shown in the TUI; nothing over ACP.
