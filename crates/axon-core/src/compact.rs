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
use axon_protocol::{Event, StepStatus, Usage};
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::message::Message;
use crate::model::Delta;
use crate::tools::plan;
use crate::turn::{Agent, EMPTY, Used};

/// What the model is asked, after the history.
const INSTRUCTION: &str = "Summarize this conversation for yourself, to continue it: what the user \
    wants and asked for, what was done and found (file names, commands, results, numbers), and \
    what is still open. Plain text, at most about 300 words.";
const HEADER: &str = "[Summary of the conversation so far]";

/// The history once compacted: the summary, and an answer to it so the
/// roles still alternate.
pub(crate) fn history(summary: &str) -> Vec<Message> {
    vec![
        ChatCompletionRequestUserMessage::from(format!("{HEADER}\n{summary}")).into(),
        ChatCompletionRequestAssistantMessage::from("Ok.").into(),
    ]
}

/// The tokens `messages` take without their reasoning, estimated on the
/// high side.
fn estimate(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| tokens(serde_json::to_string(&m.message).map_or(0, |json| json.len())))
        .sum()
}

/// The tokens the reasoning of `messages` takes, estimated on the high side.
pub(crate) fn reasoning(messages: &[Message]) -> u64 {
    messages
        .iter()
        .filter_map(|m| m.reasoning.as_ref())
        .map(|r| tokens(r.len()))
        .sum()
}

pub(crate) fn tokens(bytes: usize) -> u64 {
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
fn starts_exchange(message: &Message) -> bool {
    match &message.message {
        ChatCompletionRequestMessage::User(user) => !matches!(
            &user.content,
            ChatCompletionRequestUserMessageContent::Text(text)
                if text.starts_with(HEADER) || text == EMPTY
        ),
        _ => false,
    }
}

/// `input` for the summary request without the plan an earlier summary
/// ended with: the new summary gets the current plan, and an old copy
/// summed up into it would contradict that.
fn without_plan(mut input: Vec<Message>) -> Vec<Message> {
    if let Some(first) = input.first_mut()
        && let ChatCompletionRequestMessage::User(user) = &mut first.message
        && let ChatCompletionRequestUserMessageContent::Text(text) = &mut user.content
        && text.starts_with(HEADER)
        && let Some(at) = text.find(&format!("\n\n{}", plan::HEADER))
    {
        text.truncate(at);
    }
    input
}

/// `past` for the summary request, of about `size` tokens: if that is over
/// 90 % of `limit`, tool output over 1 KB is shortened, oldest first, until
/// it isn't. Only the request is shortened; the summary replaces this part
/// of the history anyway.
fn fit(past: &[Message], mut size: u64, limit: u64) -> Vec<Message> {
    let mut input = past.to_vec();
    let over = |size: u64| size.saturating_mul(100) > limit.saturating_mul(ROOM);
    for message in &mut input {
        if !over(size) {
            break;
        }
        let ChatCompletionRequestMessage::Tool(tool) = &mut message.message else {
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
fn tool_name(history: &[Message], id: &str) -> String {
    history
        .iter()
        .filter_map(|message| match &message.message {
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

/// How a compaction runs.
pub(crate) struct Plan<'a> {
    /// Messages at the end of the history that stay as they are and aren't
    /// summarized: the prompt, or the turn so far.
    pub(crate) tail: usize,
    /// Exchanges before those to keep word for word, at most.
    pub(crate) keep: usize,
    /// What the user asked the summary to pay attention to.
    pub(crate) focus: Option<&'a str>,
}

/// Whether `messages` hold an exchange, which a summary would sum up.
pub(crate) fn has_exchange(messages: &[Message]) -> bool {
    messages.iter().any(starts_exchange)
}

/// Where `past` is cut: what comes before is summarized, the rest kept
/// word for word. Up to `keep` exchanges are kept, but never all of them,
/// and with a `limit` only as many as fit in a quarter of it, so the
/// history isn't full again at the next prompt.
fn cut(past: &[Message], keep: usize, limit: Option<u64>) -> usize {
    let starts: Vec<usize> = past
        .iter()
        .enumerate()
        .filter(|(_, message)| starts_exchange(message))
        .map(|(i, _)| i)
        .collect();
    let mut keep = keep.min(starts.len().saturating_sub(1));
    if let Some(limit) = limit {
        while keep > 0 && estimate(&past[starts[starts.len() - keep]..]) > limit / 4 {
            keep -= 1;
        }
    }
    match keep {
        0 => past.len(),
        keep => starts[starts.len() - keep],
    }
}

impl Agent {
    /// The size in tokens of a request with `history`: as the last request
    /// measured it, plus an estimate of the messages added since (tool
    /// output a cancelled turn left, say); all estimated before one did, or
    /// when the history was cut back since.
    pub(crate) fn size(&self, history: &[Message]) -> u64 {
        self.measured(history)
            .unwrap_or_else(|| self.estimate(history))
    }

    /// The size as `size` gives it when a request measured part of it; None
    /// when it would be all estimated, which reads high: not enough to
    /// refuse a request on.
    pub(crate) fn measured(&self, history: &[Message]) -> Option<u64> {
        match *self.used.lock().expect("used lock") {
            Some(Used { tokens, messages }) if messages <= history.len() => {
                Some(tokens + estimate(&history[messages..]))
            }
            _ => None,
        }
    }

    /// Whether `history` is measured to be over `limit`: a request with it
    /// can't fit.
    pub(crate) fn too_big(&self, history: &[Message], limit: u64) -> bool {
        self.measured(history).is_some_and(|size| size > limit)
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
    fn estimate(&self, history: &[Message]) -> u64 {
        let tools = serde_json::to_string(&self.tools).map_or(0, |json| json.len());
        tokens(self.system.len() + tools) + estimate(history)
    }

    /// Before a turn, whose prompt ends `history`: if the history with it is
    /// over 75 % of `limit`, compact the part before it, keeping its last
    /// exchanges. Not
    /// when it's measured over the limit: the summary request wouldn't fit
    /// either.
    pub(crate) async fn compact_if_full(
        &self,
        history: &mut Vec<Message>,
        limit: Option<u64>,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<Option<Summary>> {
        let Some(limit) = limit else {
            return Ok(None);
        };
        let past = &history[..history.len().saturating_sub(1)];
        if !full(self.size(history), limit) || self.too_big(past, limit) {
            return Ok(None);
        }
        let plan = Plan {
            tail: 1,
            keep: self.keep_exchanges,
            focus: None,
        };
        self.compact(history, plan, Some(limit), events, cancel)
            .await
    }

    /// Between a turn's requests, the turn's messages starting at `start`:
    /// if the history is over 75 % of `limit`, compact everything before
    /// the turn and keep the turn as it is. `Some` when it tried, with the
    /// summary if that worked; the turn tries once.
    pub(crate) async fn compact_turn_if_full(
        &self,
        history: &mut Vec<Message>,
        start: usize,
        limit: Option<u64>,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<Option<Option<Summary>>> {
        let Some(limit) = limit else {
            return Ok(None);
        };
        if !full(self.size(history), limit) || !has_exchange(&history[..start]) {
            return Ok(None);
        }
        let plan = Plan {
            tail: history.len() - start,
            keep: 0,
            focus: None,
        };
        let summary = self
            .compact(history, plan, Some(limit), events, cancel)
            .await?;
        Ok(Some(summary))
    }

    /// Replace the history, but for its last `plan.tail` messages, with the
    /// model's summary of it, keeping up to `plan.keep` exchanges word for
    /// word, and tell the frontend. Returns the summary; `None` with no
    /// exchange to summarize. A failed summary is reported and the history
    /// kept; a cancelled one keeps it too. Without a `limit`, nothing is
    /// kept or shortened for size.
    pub(crate) async fn compact(
        &self,
        history: &mut Vec<Message>,
        plan: Plan<'_>,
        limit: Option<u64>,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<Option<Summary>> {
        let past = &history[..history.len() - plan.tail];
        if !has_exchange(past) {
            return Ok(None);
        }
        let before = self.size(history);
        let cut = cut(past, plan.keep, limit);
        let input = match limit {
            // The request is the system prompt and the history up to the
            // cut: the history's size, by the share of it estimated to come
            // before the cut.
            Some(limit) => {
                let size = share(
                    self.size(past),
                    self.estimate(&past[..cut]),
                    self.estimate(past),
                );
                fit(&past[..cut], size, limit)
            }
            None => past[..cut].to_vec(),
        };
        let input = without_plan(input);
        let summary = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            summary = self.summarize(&input, plan.focus, events) => summary,
        };
        let summary = match summary {
            Ok(summary) => summary,
            Err(e) => {
                let message = format!("could not compact the conversation: {e:#}");
                events.send(Event::Error { message }).await?;
                return Ok(None);
            }
        };
        // The plan goes on after the summary, so the model keeps it; not
        // once every step is done, or it would pull the model back to it.
        let steps = self.plan.lock().expect("plan lock").clone();
        let summary = match steps.iter().all(|s| s.status == StepStatus::Completed) {
            true => summary,
            false => format!("{summary}\n\n{}", plan::text(&steps)),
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

    /// The model's summary of `past`, paying particular attention to
    /// `focus` if given. Its token counts go to the frontend like a turn's,
    /// whether or not the summary came out.
    async fn summarize(
        &self,
        past: &[Message],
        focus: Option<&str>,
        events: &mpsc::Sender<Event>,
    ) -> Result<String> {
        let instruction = match focus {
            Some(focus) => format!("{INSTRUCTION} Pay particular attention to: {focus}"),
            None => INSTRUCTION.to_string(),
        };
        let messages =
            std::iter::once(ChatCompletionRequestSystemMessage::from(self.system.clone()).into())
                // The summary is of what was said, not thought.
                .chain(past.iter().map(|m| m.message.clone().into()))
                .chain(std::iter::once(
                    ChatCompletionRequestUserMessage::from(instruction).into(),
                ))
                .collect();
        let mut stream = pin!(self.client.stream_chat(messages, Vec::new()).await?);
        let mut summary = String::new();
        let mut usage = Usage::default();
        let streamed: Result<()> = async {
            while let Some(delta) = stream.next().await {
                match delta? {
                    Delta::Text(text) => summary.push_str(&text),
                    Delta::Usage(counts) => usage = counts,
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
            Ok(())
        }
        .await;
        events.send(Event::Usage(usage)).await?;
        streamed?;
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
        let user = |text: &str| Message::from(ChatCompletionRequestMessage::User(text.into()));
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
