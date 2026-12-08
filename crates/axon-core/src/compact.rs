//! Compaction: when the history nears the context limit, the model sums it
//! up, and the summary takes its place before the next prompt.

use std::pin::pin;

use anyhow::{Result, bail};
use async_openai::types::chat::{
    ChatCompletionRequestAssistantMessage, ChatCompletionRequestMessage,
    ChatCompletionRequestSystemMessage, ChatCompletionRequestUserMessage,
};
use axon_protocol::Event;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::model::Delta;
use crate::turn::{Agent, Used};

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

/// Whether a history of `size` tokens is to be compacted under `limit`:
/// over 75 % of it.
fn full(size: u64, limit: u64) -> bool {
    size.saturating_mul(4) > limit.saturating_mul(3)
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
    /// is over 75 % of `limit`, replace it with the model's summary of it and
    /// tell the frontend. Returns the summary. A failed summary is reported
    /// and the history kept; a cancelled one keeps it too.
    pub(crate) async fn compact(
        &self,
        history: &mut Vec<ChatCompletionRequestMessage>,
        limit: Option<u64>,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let Some((_, past)) = history.split_last() else {
            return Ok(None);
        };
        let before = self.size(past);
        match limit {
            Some(limit) if !past.is_empty() && full(before, limit) => {}
            _ => return Ok(None),
        }
        let summary = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            summary = self.summarize(past) => summary,
        };
        let summary = match summary {
            Ok(summary) => summary,
            Err(e) => {
                let message = format!("could not compact the conversation: {e:#}");
                events.send(Event::Error { message }).await?;
                return Ok(None);
            }
        };
        let mut compacted = self::history(&summary);
        compacted.push(history.last().expect("the prompt").clone());
        let after = self.estimate(&compacted);
        // Told first: if the frontend is gone, the history stays as it was.
        events.send(Event::Compacted { before, after }).await?;
        *history = compacted;
        *self.used.lock().expect("used lock") = None;
        Ok(Some(summary))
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
    fn a_history_over_three_quarters_of_the_limit_is_full() {
        assert!(!full(750, 1000));
        assert!(full(751, 1000));
        assert!(!full(0, 0));
    }
}
