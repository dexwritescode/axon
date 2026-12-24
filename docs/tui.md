# Terminal UI

Run `cargo run --bin axon` from the repo's root folder to start the terminal UI. Type a prompt and press Enter to send it.

## Keys

| Key | Action |
| --- | --- |
| Enter | Send the prompt. During a turn, queue it |
| Ctrl+Enter, Ctrl+S | During a turn, stop it and send the queue now |
| Shift+Enter, Ctrl+J | New line |
| Arrow keys | Move the cursor |
| ↑ on the first row, ↓ on the last | Previous or next sent prompt |
| Alt+←/→, Ctrl+←/→, Alt+B/F | Move by word |
| Home/End, Ctrl+A/E | Start or end of the line |
| PageUp/PageDown, mouse wheel | Scroll the history |
| Ctrl+End | Jump to the bottom of the history |
| Y | Accept a change: it runs. While a change waits, other keys only cancel, and typing is ignored |
| N | Reject a change, saying why: type the reason and press Enter, the model hears it and the turn goes on. Enter on an empty line rejects and ends the turn |
| Enter while asked | Send the answer to the model's question; an empty answer is no answer. Ctrl+Enter and Ctrl+S cancel the turn, as during an approval |
| Esc, Ctrl+C | Cancel the turn |
| Ctrl+C when idle | Quit |

## Commands

| Command | Action |
| --- | --- |
| `/exit` (alias `/quit`) | Quit, even during a turn |
| `/compact [focus]` | Summarize the conversation so far to free context, keeping the last exchange; the summary pays particular attention to `focus` if given. See [Session compaction](compaction.md#compact) |

## Questions

The model can ask you something mid-turn (its `ask_user` tool). The question shows in the history as `?` and the input takes the answer: type it and press Enter. Whatever you had typed before is put aside and comes back after. Enter on an empty input tells the model you didn't answer; Esc cancels the turn as usual.

## Plan

When the model sets a [plan](plan.md) (its `update_plan` tool), the history shows it instead of the tool call: a line per step, `☑` done, `◐` in progress, `☐` to do. Each update shows the whole plan again.

## Rejections with a reason

Rejecting a change with N shows the rejected tool as `✗` and puts the reason in the history as your own line, then the turn goes on: the model hears why and can put it right in the same turn. The reason reaches the model as a tool result, which a resumed session doesn't replay, so after resuming the line isn't shown; the model still has it.

## Queued prompts

Prompts sent during a turn wait below it as `Next`. When the turn ends, whether it finishes, fails or is cancelled, they are sent together as one message. Ctrl+Enter adds the input to the queue and stops the turn at once, keeping the reply so far.

Ctrl+Enter needs a terminal with the kitty keyboard protocol, such as kitty, WezTerm, Ghostty, iTerm2, Alacritty or foot. On Windows it works in any console. Other terminals, including macOS Terminal and tmux by default, send it as Enter (it queues) or as Ctrl+J (a new line). Ctrl+S works everywhere.

## Pastes

A paste longer than 1000 characters shows as a single `[pasted N chars]` token in the input and the history. The model gets the full text. Set `AXON_PASTE_TOKEN_CHARS` to change the limit.

## Status line

Below the input, the status line shows the context in use, of the model's context size:

```
  48k / 65k context · 74 %
```

It updates when a session starts, after each reply of the model (as the server counted that request, reasoning sent back included), and after each turn. Over 75 %, the next prompt first [compacts](compaction.md) the conversation. The number comes from the server; what it hasn't measured yet, such as a resumed or cancelled turn, is estimated.

Axon asks the server for the context size. Every `AXON_BACKEND` except `openai` reports it; Ollama and LM Studio only while the model is loaded. Without it, the line shows only the tokens in use.

Set `AXON_STATUS_LINE` to choose what the line shows, as a list separated by commas, or to `none` to turn it off:

| Item | Shows |
| --- | --- |
| `context` | The context in use |

## Sessions

Axon saves the session after each turn, in `~/.axon/sessions` (`%USERPROFILE%\.axon\sessions` on Windows), or in `AXON_SESSIONS_DIR` if set. When you quit, it prints the command to resume.

| Command | Resumes |
| --- | --- |
| `axon --continue` | The last session used in the current folder |
| `axon --resume <id>` | The session in the current folder whose id starts with `<id>` |

A resumed session shows its history, and the model gets the conversation so far. The saved session also keeps each model reply's token counts as the server reported them (a `usage` event), so it can be measured afterwards; they aren't shown.
