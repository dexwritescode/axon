//! A message of the history: what the server's API takes, and the model's
//! reasoning before it when it was a reply.

use async_openai::types::chat::{
    ChatCompletionRequestAssistantMessageContent, ChatCompletionRequestMessage,
};
use serde::{Deserialize, Serialize};

/// A history message and, for the model's replies, what it thought first.
/// Saved and sent as the message with a `reasoning` field added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Message {
    #[serde(flatten)]
    pub(crate) message: ChatCompletionRequestMessage,
    /// The model's reasoning before this reply; `None` when it gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning: Option<String>,
}

impl<T: Into<ChatCompletionRequestMessage>> From<T> for Message {
    fn from(message: T) -> Self {
        Self {
            message: message.into(),
            reasoning: None,
        }
    }
}

impl Message {
    /// The text of a reply from the model; `None` for any other message,
    /// or a reply with no text.
    pub(crate) fn assistant_text(&self) -> Option<String> {
        let ChatCompletionRequestMessage::Assistant(reply) = &self.message else {
            return None;
        };
        match reply.content.as_ref()? {
            ChatCompletionRequestAssistantMessageContent::Text(text) => Some(text.clone()),
            ChatCompletionRequestAssistantMessageContent::Array(parts) => Some(
                serde_json::to_value(parts)
                    .ok()?
                    .as_array()?
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::chat::ChatCompletionRequestAssistantMessage;
    use serde_json::json;

    #[test]
    fn reasoning_is_saved_next_to_the_message_and_read_back() {
        let message = Message {
            message: ChatCompletionRequestAssistantMessage::from("Hi").into(),
            reasoning: Some("Greet.".into()),
        };

        let saved = serde_json::to_value(&message).unwrap();

        assert_eq!(
            saved,
            json!({"role": "assistant", "content": "Hi", "reasoning": "Greet."})
        );
        assert_eq!(serde_json::from_value::<Message>(saved).unwrap(), message);
    }

    #[test]
    fn a_message_saved_without_reasoning_reads_back_without_it() {
        let saved = json!({"role": "assistant", "content": "Hi"});

        let message: Message = serde_json::from_value(saved.clone()).unwrap();

        assert_eq!(message.reasoning, None);
        assert_eq!(serde_json::to_value(&message).unwrap(), saved);
    }
}
