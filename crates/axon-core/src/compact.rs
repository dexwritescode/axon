//! Compaction: when the history nears the context limit, the model sums it
//! up, and the summary takes its place before the next prompt; the last
//! exchanges stay word for word.

use std::pin::pin;

use anyhow::{Result, bail};
use async_openai::types::chat::{
    ChatCompletionMessageToolCalls, ChatCompletionRequestAssistantMessage,
    ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
    ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
};
use axon_protocol::Event;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::model::Delta;
use crate::turn::{Agent, EMPTY, Used};

/// What the model is asked, after the history.
const INSTRUCTION: &str = "Summarize this conversation for yourself, to continue it: what the user \
    wants and asked for, what was done and found (file names, commands, results, numbers), and \
    what is still open. Plain text, at most about 300 words.";
const HEADER: &str = "[Summary of the conversation so far]";

/// The history once compacted: the summary, and an answer to it so the
/// roles still alternate.
pub(crate) fn history(summary: &str) -> Vec<ChatCompletionRequestMessage> {
    vec![
        ChatCompletionRequestUserMessage::from(format!("{HEADER}\n{summary}")).into(),
        ChatCompletionRequestAssistantMessage::from("Ok.").into(),
    ]
}

/// The tokens `messages` take, estimated on the high side.
fn estimate(messages: &[ChatCompletionRequestMessage]) -> u64 {
    tokens(serde_json::to_string(messages).map_or(0, |json| json.len()))
}

fn tokens(bytes: usize) -> u64 {
    bytes as u64 / 3
}

/// `part / whole` of `size`.
fn share(size: u64, part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return size;
    }
    u64::try_from(u128::from(size) * u128::from(part) / u128::from(whole)).unwrap_or(u64::MAX)
}

/// Whether a history of `size` tokens is to be compacted under `limit`:
/// over 75 % of it.
fn full(size: u64, limit: u64) -> bool {
    size.saturating_mul(4) > limit.saturating_mul(3)
}

/// What compaction left: the summary, then the last `kept` messages of
/// the history before the prompt.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Summary {
    pub(crate) text: String,
    pub(crate) kept: usize,
}

/// Tool output in the summary request is shortened, oldest first, while
/// the request is over this share of the limit (%): room for the answer.
const ROOM: u64 = 90;
/// Tool output up to this many bytes isn't worth shortening.
const SHORT: usize = 1000;

/// Whether `message` starts an exchange: a user message, but not the
/// summary a compaction put first, nor axon's nudge after an empty reply.
fn starts_exchange(message: &ChatCompletionRequestMessage) -> bool {
    match message {
        ChatCompletionRequestMessage::User(user) => !matches!(
            &user.content,
            ChatCompletionRequestUserMessageContent::Text(text)
                if text.starts_with(HEADER) || text == EMPTY
        ),
        _ => false,
    }
}

/// `past` for the summary request, of about `size` tokens: if that is over
/// 90 % of `limit`, tool output over 1 KB is shortened, oldest first, until
/// it isn't. Only the request is shortened; the summary replaces this part
/// of the history anyway.
fn fit(
    past: &[ChatCompletionRequestMessage],
    mut size: u64,
    limit: u64,
) -> Vec<ChatCompletionRequestMessage> {
    let mut input = past.to_vec();
    let over = |size: u64| size.saturating_mul(100) > limit.saturating_mul(ROOM);
    for message in &mut input {
        if !over(size) {
            break;
        }
        let ChatCompletionRequestMessage::Tool(tool) = message else {
            continue;
        };
        let bytes = serde_json::to_string(&tool.content).map_or(0, |json| json.len());
        if bytes <= SHORT {
            continue;
        }
        let stub = format!(
            "[output of {} removed]",
            tool_name(past, &tool.tool_call_id)
        );
        size = size.saturating_sub(tokens(bytes.saturating_sub(stub.len())));
        tool.content = stub.into();
    }
    input
}

/// The name of the tool whose call `id` is in `history`; "tool" if none is.
fn tool_name(history: &[ChatCompletionRequestMessage], id: &str) -> String {
    history
        .iter()
        .filter_map(|message| match message {
            ChatCompletionRequestMessage::Assistant(reply) => reply.tool_calls.as_ref(),
            _ => None,
        })
        .flatten()
        .find_map(|call| match call {
            ChatCompletionMessageToolCalls::Function(call) if call.id == id => {
                Some(call.function.name.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| "tool".into())
}

impl Agent {
    /// The size in tokens of a request with `history`: as the last request
    /// measured it, plus an estimate of the messages added since (tool
    /// output a cancelled turn left, say); all estimated before one did, or
    /// when the history was cut back since.
    pub(crate) fn size(&self, history: &[ChatCompletionRequestMessage]) -> u64 {
        match *self.used.lock().expect("used lock") {
            Some(Used { tokens, messages }) if messages <= history.len() => {
                tokens + estimate(&history[messages..])
            }
            _ => self.estimate(history),
        }
    }

    /// The history was cut back to `len` messages: a size measured with more
    /// no longer holds.
    pub(crate) fn forget_past(&self, len: usize) {
        self.used
            .lock()
            .expect("used lock")
            .take_if(|used| used.messages > len);
    }

    /// A request's size with `history`, all estimated: the system prompt,
    /// the tools and the history.
    fn estimate(&self, history: &[ChatCompletionRequestMessage]) -> u64 {
        let tools = serde_json::to_string(&self.tools).map_or(0, |json| json.len());
        tokens(self.system.len() + tools) + estimate(history)
    }

    /// Before a turn, whose prompt ends `history`: if the history before it
    /// is over 75 % of `limit`, replace it with the model's summary of it,
    /// keeping its last exchanges word for word, and tell the frontend.
    /// Returns the summary. A failed summary is reported and the history
    /// kept; a cancelled one keeps it too.
    pub(crate) async fn compact(
        &self,
        history: &mut Vec<ChatCompletionRequestMessage>,
        limit: Option<u64>,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<Option<Summary>> {
        let Some((_, past)) = history.split_last() else {
            return Ok(None);
        };
        let before = self.size(past);
        let limit = match limit {
            Some(limit) if !past.is_empty() && full(before, limit) => limit,
            _ => return Ok(None),
        };
        let cut = self.cut(past, limit);
        // The request is the system prompt and the history up to the cut:
        // the history's size, by the share of it estimated to come before
        // the cut.
        let size = share(before, self.estimate(&past[..cut]), self.estimate(past));
        let input = fit(&past[..cut], size, limit);
        let summary = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            summary = self.summarize(&input) => summary,
        };
        let summary = match summary {
            Ok(summary) => summary,
            Err(e) => {
                let message = format!("could not compact the conversation: {e:#}");
                events.send(Event::Error { message }).await?;
                return Ok(None);
            }
        };
        let kept = past.len() - cut;
        let mut compacted = self::history(&summary);
        compacted.extend_from_slice(&history[cut..]);
        let after = self.estimate(&compacted);
        // Told first: if the frontend is gone, the history stays as it was.
        events.send(Event::Compacted { before, after }).await?;
        *history = compacted;
        *self.used.lock().expect("used lock") = None;
        Ok(Some(Summary {
            text: summary,
            kept,
        }))
    }

    /// Where `past` is cut: what comes before is summarized, the rest kept
    /// word for word. Up to `keep_exchanges` exchanges are kept, but never
    /// all of them, and only as many as fit in a quarter of `limit`, so the
    /// history isn't full again at the next prompt.
    fn cut(&self, past: &[ChatCompletionRequestMessage], limit: u64) -> usize {
        let starts: Vec<usize> = past
            .iter()
            .enumerate()
            .filter(|(_, message)| starts_exchange(message))
            .map(|(i, _)| i)
            .collect();
        let mut keep = self.keep_exchanges.min(starts.len().saturating_sub(1));
        while keep > 0 && estimate(&past[starts[starts.len() - keep]..]) > limit / 4 {
            keep -= 1;
        }
        match keep {
            0 => past.len(),
            keep => starts[starts.len() - keep],
        }
    }

    /// The model's summary of `past`.
    async fn summarize(&self, past: &[ChatCompletionRequestMessage]) -> Result<String> {
        let messages =
            std::iter::once(ChatCompletionRequestSystemMessage::from(self.system.clone()).into())
                .chain(past.iter().cloned())
                .chain(std::iter::once(
                    ChatCompletionRequestUserMessage::from(INSTRUCTION).into(),
                ))
                .collect();
        let mut stream = pin!(self.client.stream_chat(messages, Vec::new()).await?);
        let mut summary = String::new();
        while let Some(delta) = stream.next().await {
            match delta? {
                Delta::Text(text) => summary.push_str(&text),
                Delta::Truncated => bail!("the summary was cut off at the token limit"),
                Delta::TimedOut(limit) => {
                    bail!(
                        "the summary took over {} s (AXON_REQUEST_TIMEOUT_SECS)",
                        limit.as_secs()
                    )
                }
                _ => {}
            }
        }
        let summary = summary.trim();
        if summary.is_empty() {
            bail!("the summary was empty");
        }
        Ok(summary.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_of_a_size_is_in_proportion() {
        assert_eq!(share(900, 1, 3), 300);
        assert_eq!(share(900, 5, 0), 900);
        assert_eq!(share(u64::MAX, 2, 2), u64::MAX);
    }

    #[test]
    fn the_summary_and_the_nudge_after_an_empty_reply_start_no_exchange() {
        let user = |text: &str| ChatCompletionRequestMessage::User(text.into());
        assert!(starts_exchange(&user("hi")));
        assert!(!starts_exchange(&history("s")[0]));
        assert!(!starts_exchange(&user(EMPTY)));
        assert!(!starts_exchange(&history("s")[1]));
    }

    #[test]
    fn a_history_over_three_quarters_of_the_limit_is_full() {
        assert!(!full(750, 1000));
        assert!(full(751, 1000));
        assert!(!full(0, 0));
    }
}
