//! Streaming client for OpenAI-compatible chat completion servers.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use anyhow::Result;
use async_openai::{
    Client,
    config::OpenAIConfig,
    error::OpenAIError,
    types::chat::{
        ChatCompletionMessageToolCallChunk, ChatCompletionStreamOptions, ChatCompletionTools,
        CreateChatCompletionRequestArgs, ReasoningEffort as Effort,
    },
};
use futures::{Stream, StreamExt, stream, stream::BoxStream};
use serde::Deserialize;
use tokio::time::Instant;

use crate::backend::{Backend, ReasoningEffort, ReasoningHistory};
use crate::message::Message;

/// How long to wait before each of a turn's model requests after the first.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RequestPause {
    /// The same wait every time.
    Fixed(Duration),
    /// `ratio` times as long as the request before took, so a long request
    /// gets a long rest; at most `max` when set.
    Ratio { ratio: f64, max: Option<Duration> },
}

impl RequestPause {
    /// The wait after a request that took `took`.
    pub(crate) fn after(self, took: Duration) -> Duration {
        match self {
            Self::Fixed(pause) => pause,
            Self::Ratio { ratio, max } => {
                // Saturates instead of panicking when the product overflows.
                let pause = Duration::try_from_secs_f64(took.as_secs_f64() * ratio)
                    .unwrap_or(Duration::MAX);
                max.map_or(pause, |max| pause.min(max))
            }
        }
    }
}

/// Where to find the model and which one to use.
pub struct ModelConfig {
    pub backend: Backend,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Wait between a turn's model requests, to let the machine cool.
    pub request_pause: RequestPause,
    /// Most tokens one model reply may take, reasoning included.
    pub max_tokens: u32,
    /// Sent with each request when set; otherwise the server decides.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Which of the model's reasoning goes back to it.
    pub reasoning_history: ReasoningHistory,
    /// Longest one model request may take, from sending it to the reply's
    /// end; `None` for no limit.
    pub request_timeout: Option<Duration>,
    /// Exchanges at the end of the history that compaction keeps word for
    /// word; at most, see `docs/compaction.md`.
    pub compact_keep_exchanges: usize,
    /// Model requests one prompt may make before the turn stops; `None`
    /// means no limit.
    pub max_turn_requests: Option<usize>,
}

impl fmt::Debug for ModelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelConfig")
            .field("backend", &self.backend)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("request_pause", &self.request_pause)
            .field("max_tokens", &self.max_tokens)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("request_timeout", &self.request_timeout)
            .field("compact_keep_exchanges", &self.compact_keep_exchanges)
            .field("max_turn_requests", &self.max_turn_requests)
            .finish()
    }
}

/// A piece of a streamed reply.
#[derive(Debug)]
pub(crate) enum Delta {
    Text(String),
    /// A piece of the model's reasoning.
    Reasoning(String),
    /// A fragment of a tool call; `ToolCalls` puts them back together.
    ToolCall(ChatCompletionMessageToolCallChunk),
    /// The reply hit `max_tokens` and was cut off.
    Truncated,
    /// The request ran past the time limit, given, and was dropped; last.
    TimedOut(Duration),
    /// The request's token counts; last, from servers that report them.
    Usage(axon_protocol::Usage),
}

/// A complete tool call. `args` is the JSON text as the model sent it.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: String,
}

/// Assembles tool calls from their streamed fragments.
#[derive(Default)]
pub(crate) struct ToolCalls(BTreeMap<u32, ToolCall>);

impl ToolCalls {
    /// Add a fragment; returns the call it belongs to, as its name and the
    /// bytes of arguments so far, once the name is known.
    pub(crate) fn push(
        &mut self,
        chunk: ChatCompletionMessageToolCallChunk,
    ) -> Option<(&str, usize)> {
        let call = self.0.entry(chunk.index).or_default();
        if let Some(id) = chunk.id {
            call.id = id;
        }
        if let Some(function) = chunk.function {
            if let Some(name) = function.name {
                call.name = name;
            }
            if let Some(args) = function.arguments {
                call.args.push_str(&args);
            }
        }
        (!call.name.is_empty()).then_some((call.name.as_str(), call.args.len()))
    }

    /// The calls in the order the model made them.
    pub(crate) fn finish(self) -> Vec<ToolCall> {
        self.0.into_values().collect()
    }
}

#[derive(Clone)]
pub(crate) struct ModelClient {
    inner: Client<OpenAIConfig>,
    model: String,
    backend: Backend,
    max_tokens: u32,
    reasoning_effort: Option<ReasoningEffort>,
    request_timeout: Option<Duration>,
}

impl ModelClient {
    pub(crate) fn new(config: &ModelConfig) -> Self {
        let openai = OpenAIConfig::new()
            .with_api_base(&config.base_url)
            .with_api_key(&config.api_key);
        Self {
            inner: Client::with_config(openai),
            model: config.model.clone(),
            backend: config.backend,
            max_tokens: config.max_tokens,
            reasoning_effort: config.reasoning_effort,
            request_timeout: config.request_timeout,
        }
    }

    /// Stream the model's reply: reasoning, text and tool-call fragments, in order.
    /// A message's reasoning goes with it, under both names servers read it
    /// by. Dropping the stream cancels the request. Past the time limit, the
    /// request is dropped and the stream ends with `TimedOut`.
    pub(crate) async fn stream_chat(
        &self,
        messages: Vec<Message>,
        tools: Vec<ChatCompletionTools>,
    ) -> Result<BoxStream<'static, Result<Delta>>> {
        let deadline = self
            .request_timeout
            .map(|limit| (Instant::now() + limit, limit));
        let (messages, reasoning): (Vec<_>, Vec<_>) = messages
            .into_iter()
            .map(|m| (m.message, m.reasoning))
            .unzip();
        let mut request = CreateChatCompletionRequestArgs::default();
        request
            .model(&self.model)
            .messages(messages)
            .stream(true)
            .stream_options(ChatCompletionStreamOptions {
                include_usage: Some(true),
                ..Default::default()
            });
        // Some servers reject an empty list; with no tools, send none.
        if !tools.is_empty() {
            request.tools(tools);
        }
        match self.backend {
            Backend::Ollama => request.max_tokens(self.max_tokens),
            _ => request.max_completion_tokens(self.max_tokens),
        };
        if let Some(effort) = self.reasoning_effort {
            request.reasoning_effort(match effort {
                ReasoningEffort::None => Effort::None,
                ReasoningEffort::Minimal => Effort::Minimal,
                ReasoningEffort::Low => Effort::Low,
                ReasoningEffort::Medium => Effort::Medium,
                ReasoningEffort::High => Effort::High,
                ReasoningEffort::Xhigh => Effort::Xhigh,
                ReasoningEffort::Max => Effort::Max,
            });
        }
        let mut request = serde_json::to_value(request.build()?)?;
        if let Some(sent) = request["messages"].as_array_mut() {
            for (message, reasoning) in sent.iter_mut().zip(reasoning) {
                if let Some(reasoning) = reasoning {
                    // LM Studio, llama.cpp and older vLLM read the first;
                    // OpenRouter and newer vLLM the second.
                    message["reasoning_content"] = reasoning.clone().into();
                    message["reasoning"] = reasoning.into();
                }
            }
        }
        let chat = self.inner.chat();
        let sending = chat.create_stream_byot::<_, Chunk>(request);
        let stream = match deadline {
            None => sending.await.map_err(server_error)?,
            Some((at, limit)) => match tokio::time::timeout_at(at, sending).await {
                Ok(stream) => stream.map_err(server_error)?,
                Err(_) => return Ok(stream::iter([Ok(Delta::TimedOut(limit))]).boxed()),
            },
        };

        let deltas = stream.flat_map(|chunk| {
            let deltas: Vec<Result<Delta>> = match chunk {
                Err(e) => vec![Err(server_error(e))],
                Ok(Chunk { choices, usage }) => choices
                    .into_iter()
                    .flat_map(|choice| {
                        let reasoning = choice
                            .delta
                            .reasoning
                            .or(choice.delta.reasoning_content)
                            .filter(|text| !text.is_empty());
                        let text = choice.delta.content.filter(|text| !text.is_empty());
                        let calls = choice.delta.tool_calls.unwrap_or_default();
                        let truncated = choice.finish_reason.as_deref() == Some("length");
                        reasoning
                            .map(Delta::Reasoning)
                            .into_iter()
                            .chain(text.map(Delta::Text))
                            .chain(calls.into_iter().map(Delta::ToolCall))
                            .chain(truncated.then_some(Delta::Truncated))
                    })
                    .chain(usage.map(|usage| Delta::Usage(usage.into())))
                    .map(Ok)
                    .collect(),
            };
            stream::iter(deltas)
        });
        Ok(match deadline {
            None => deltas.boxed(),
            Some((at, limit)) => until(at, limit, deltas).boxed(),
        })
    }
}

/// `deltas` until `at`, when it is dropped and `TimedOut(limit)` ends it.
/// The deadline is checked first: a client reading slower than the server
/// streams always finds a delta ready, which mustn't put the deadline off.
fn until(
    at: Instant,
    limit: Duration,
    deltas: impl Stream<Item = Result<Delta>> + Send + 'static,
) -> impl Stream<Item = Result<Delta>> + Send + 'static {
    let state = Some((deltas.boxed(), Box::pin(tokio::time::sleep_until(at))));
    stream::unfold(state, move |state| async move {
        let (mut deltas, mut sleep) = state?;
        tokio::select! {
            biased;
            _ = &mut sleep => Some((Ok(Delta::TimedOut(limit)), None)),
            delta = deltas.next() => delta.map(|delta| (delta, Some((deltas, sleep)))),
        }
    })
}

/// A streamed chunk, read with the reasoning that async-openai's own type drops.
/// `choices` is required, so an error object in its place fails to parse.
#[derive(Deserialize)]
struct Chunk {
    choices: Vec<Choice>,
    /// With `include_usage`, on a last chunk with no choices.
    usage: Option<Usage>,
}

/// The counts a server reports; missing ones stay `None`.
#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CompletionDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

impl From<Usage> for axon_protocol::Usage {
    fn from(usage: Usage) -> Self {
        Self {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            reasoning_tokens: usage
                .completion_tokens_details
                .and_then(|d| d.reasoning_tokens),
            cached_tokens: usage.prompt_tokens_details.and_then(|d| d.cached_tokens),
        }
    }
}

#[derive(Deserialize)]
struct Choice {
    delta: ChunkDelta,
    /// A string, so a server's own reason (`abort`, `eos`) still parses.
    finish_reason: Option<String>,
}

/// Servers name the reasoning `reasoning_content` (LM Studio, llama.cpp) or
/// `reasoning` (Ollama), and some send both.
#[derive(Deserialize)]
struct ChunkDelta {
    content: Option<String>,
    reasoning: Option<String>,
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<ChatCompletionMessageToolCallChunk>>,
}

/// A request the server refused, or a reply it broke off.
#[derive(Debug)]
pub(crate) struct ServerError {
    message: String,
    /// Refused for a reason that passes (rate-limited, busy, down for a
    /// moment): the same request may work a little later.
    pub(crate) passing: bool,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServerError {}

/// HTTP 429 (too many requests) or a server error.
fn passing_code(code: u64) -> bool {
    code == 429 || (500..600).contains(&code)
}

/// A server error, saying whether it passes. An error object that isn't
/// OpenAI's shape, from a server that fails mid-stream or one whose error
/// `code` is a number (OpenRouter), fails to parse: report its message, and
/// OpenRouter's `metadata.raw`, which says what the provider behind it said,
/// rather than the failed parse.
fn server_error(error: OpenAIError) -> anyhow::Error {
    let (message, passing) = match &error {
        OpenAIError::ApiError(response) => (
            error.to_string(),
            passing_code(response.status_code.as_u16().into()),
        ),
        OpenAIError::JSONDeserialize(_, body) => {
            let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
                return error.into();
            };
            let object = &json["error"];
            let Some(message) = object["message"].as_str().or(object.as_str()) else {
                return error.into();
            };
            let message = match object["metadata"]["raw"].as_str() {
                Some(raw) if raw != message => format!("{message}: {raw}"),
                _ => message.to_string(),
            };
            let code = object["code"]
                .as_u64()
                .or_else(|| object["code"].as_str()?.parse().ok());
            (
                format!("server error: {message}"),
                code.is_some_and(passing_code),
            )
        }
        _ => return error.into(),
    };
    ServerError { message, passing }.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{api_url, chunk, client_error, config, reply, respond, sse};
    use async_openai::types::chat::{
        ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
    };
    use serde_json::json;
    use wiremock::matchers::body_partial_json;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn user(text: &str) -> Message {
        ChatCompletionRequestUserMessage {
            content: ChatCompletionRequestUserMessageContent::Text(text.into()),
            name: None,
        }
        .into()
    }

    async fn client_for(response: ResponseTemplate) -> (MockServer, ModelClient) {
        let server = MockServer::start().await;
        respond(&server, response).await;
        let client = ModelClient::new(&config(api_url(&server)));
        (server, client)
    }

    /// Run a request to the end: its text deltas and assembled tool calls,
    /// or the first error.
    async fn collect(client: &ModelClient) -> Result<(Vec<String>, Vec<ToolCall>)> {
        let stream = client.stream_chat(vec![user("hi")], Vec::new()).await?;
        let mut texts = Vec::new();
        let mut calls = ToolCalls::default();
        for delta in stream.collect::<Vec<_>>().await {
            match delta? {
                Delta::Text(text) => texts.push(text),
                Delta::Reasoning(text) => texts.push(format!("<reasoning>{text}")),
                Delta::ToolCall(chunk) => {
                    calls.push(chunk);
                }
                Delta::Truncated => texts.push("<truncated>".into()),
                Delta::TimedOut(limit) => texts.push(format!("<timed out {limit:?}>")),
                Delta::Usage(usage) => texts.push(format!(
                    "<usage {:?} {:?} {:?} {:?}>",
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.reasoning_tokens,
                    usage.cached_tokens
                )),
            }
        }
        Ok((texts, calls.finish()))
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            args: args.into(),
        }
    }

    #[test]
    fn a_ratio_pause_follows_the_request_time_up_to_its_max() {
        let secs = Duration::from_secs;
        let ratio = |max| RequestPause::Ratio { ratio: 0.5, max };

        assert_eq!(RequestPause::Fixed(secs(30)).after(secs(90)), secs(30));
        assert_eq!(ratio(None).after(secs(10)), secs(5));
        assert_eq!(ratio(None).after(secs(90)), secs(45));
        assert_eq!(ratio(Some(secs(30))).after(secs(90)), secs(30));
        let huge = |max| RequestPause::Ratio { ratio: 1e20, max };
        assert_eq!(huge(None).after(secs(90)), Duration::MAX);
        assert_eq!(huge(Some(secs(30))).after(secs(90)), secs(30));
    }

    #[tokio::test]
    async fn a_chunk_with_both_reasoning_fields_parses() {
        let chunks = [chunk(
            json!({"reasoning": "Hmm", "reasoning_content": "Hmm"}),
            Some("eos"),
        )];
        let (_server, client) = client_for(sse(&chunks)).await;

        assert_eq!(collect(&client).await.unwrap().0, ["<reasoning>Hmm"]);
    }

    #[tokio::test]
    async fn reasoning_streams_under_either_field_name() {
        let chunks = [
            chunk(json!({"reasoning_content": "Hmm"}), None),
            chunk(json!({"reasoning": ", so"}), None),
            chunk(json!({"content": "391"}), None),
        ];
        let (_server, client) = client_for(sse(&chunks)).await;

        assert_eq!(
            collect(&client).await.unwrap().0,
            ["<reasoning>Hmm", "<reasoning>, so", "391"]
        );
    }

    #[tokio::test]
    async fn requests_ask_for_at_most_max_tokens() {
        let server = MockServer::start().await;
        Mock::given(body_partial_json(json!({"max_completion_tokens": 4096})))
            .respond_with(reply(&["ok"]))
            .mount(&server)
            .await;
        let client = ModelClient::new(&config(api_url(&server)));

        assert_eq!(collect(&client).await.unwrap().0, ["ok"]);
    }

    #[tokio::test]
    async fn requests_ask_for_usage_and_the_last_chunk_gives_it() {
        let usage = json!({
            "id": "c", "object": "chat.completion.chunk", "created": 0, "model": "m",
            "choices": [],
            "usage": {"prompt_tokens": 15, "completion_tokens": 10, "total_tokens": 25}
        });
        let chunks = [
            chunk(json!({"content": "Hi"}), Some("stop")),
            usage.to_string(),
        ];
        let (server, client) = client_for(sse(&chunks)).await;

        assert_eq!(
            collect(&client).await.unwrap().0,
            ["Hi", "<usage Some(15) Some(10) None None>"]
        );
        let sent = server.received_requests().await.unwrap();
        let body = sent[0].body_json::<serde_json::Value>().unwrap();
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    #[tokio::test]
    async fn reasoning_and_cached_tokens_are_read_from_the_details() {
        let usage = json!({
            "id": "c", "object": "chat.completion.chunk", "created": 0, "model": "m",
            "choices": [],
            "usage": {
                "prompt_tokens": 1200, "completion_tokens": 300, "total_tokens": 1500,
                "prompt_tokens_details": {"cached_tokens": 1000},
                "completion_tokens_details": {"reasoning_tokens": 250}
            }
        });
        let chunks = [
            chunk(json!({"content": "Hi"}), Some("stop")),
            usage.to_string(),
        ];
        let (_server, client) = client_for(sse(&chunks)).await;

        assert_eq!(
            collect(&client).await.unwrap().0,
            ["Hi", "<usage Some(1200) Some(300) Some(250) Some(1000)>"]
        );
    }

    #[tokio::test]
    async fn requests_send_the_reasoning_effort_only_when_set() {
        let server = MockServer::start().await;
        let client = ModelClient::new(&config(api_url(&server)));
        respond(&server, reply(&["ok"])).await;
        collect(&client).await.unwrap();
        let client = ModelClient::new(&ModelConfig {
            reasoning_effort: Some(ReasoningEffort::None),
            ..config(api_url(&server))
        });
        respond(&server, reply(&["ok"])).await;
        collect(&client).await.unwrap();
        let client = ModelClient::new(&ModelConfig {
            reasoning_effort: Some(ReasoningEffort::Xhigh),
            ..config(api_url(&server))
        });
        respond(&server, reply(&["ok"])).await;
        collect(&client).await.unwrap();

        let sent = server.received_requests().await.unwrap();
        let effort = |n: usize| {
            sent[n].body_json::<serde_json::Value>().unwrap()["reasoning_effort"].clone()
        };
        assert_eq!(effort(0), serde_json::Value::Null);
        assert_eq!(effort(1), "none");
        assert_eq!(effort(2), "xhigh");
    }

    #[tokio::test]
    async fn ollama_requests_use_max_tokens_which_it_honours() {
        let server = MockServer::start().await;
        Mock::given(body_partial_json(json!({"max_tokens": 4096})))
            .respond_with(reply(&["ok"]))
            .mount(&server)
            .await;
        let client = ModelClient::new(&ModelConfig {
            backend: Backend::Ollama,
            ..config(api_url(&server))
        });

        assert_eq!(collect(&client).await.unwrap().0, ["ok"]);
    }

    #[tokio::test]
    async fn a_server_slower_than_the_time_limit_ends_the_reply_with_timed_out() {
        let server = MockServer::start().await;
        respond(&server, reply(&["late"]).set_delay(Duration::from_secs(3))).await;
        let client = ModelClient::new(&ModelConfig {
            request_timeout: Some(Duration::from_millis(200)),
            ..config(api_url(&server))
        });

        let started = Instant::now();
        let (texts, _) = collect(&client).await.unwrap();

        assert_eq!(texts, ["<timed out 200ms>"]);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_reply_still_streaming_at_the_time_limit_ends_with_timed_out() {
        let limit = Duration::from_millis(100);
        let deltas = stream::iter([Ok(Delta::Text("Hmm".into()))]).chain(stream::pending());

        let got: Vec<_> = until(Instant::now() + limit, limit, deltas)
            .map(|delta| format!("{:?}", delta.unwrap()))
            .collect()
            .await;

        assert_eq!(got, [r#"Text("Hmm")"#, "TimedOut(100ms)"]);
    }

    #[tokio::test]
    async fn deltas_always_ready_dont_put_off_the_time_limit() {
        let limit = Duration::from_millis(100);
        let deltas = stream::repeat_with(|| Ok(Delta::Text("again".into())));

        let got: Vec<_> = until(Instant::now() + limit, limit, deltas)
            .then(|delta| async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                delta.unwrap()
            })
            .collect()
            .await;

        assert!(matches!(got.last(), Some(Delta::TimedOut(_))));
    }

    #[tokio::test]
    async fn a_reply_cut_at_the_limit_ends_with_truncated() {
        let chunks = [chunk(json!({"content": "Once upon"}), Some("length"))];
        let (_server, client) = client_for(sse(&chunks)).await;

        assert_eq!(
            collect(&client).await.unwrap().0,
            ["Once upon", "<truncated>"]
        );
    }

    #[tokio::test]
    async fn an_error_object_in_the_stream_reports_the_servers_message() {
        let error =
            json!({"error": {"message": "The model has crashed without additional information."}});
        let (_server, client) = client_for(sse(&[error.to_string()])).await;

        let message = collect(&client).await.unwrap_err().to_string();

        assert_eq!(
            message,
            "server error: The model has crashed without additional information."
        );
    }

    #[tokio::test]
    async fn an_error_string_in_the_stream_reports_it() {
        let (_server, client) =
            client_for(sse(&[json!({"error": "model unloaded"}).to_string()])).await;

        let message = collect(&client).await.unwrap_err().to_string();

        assert_eq!(message, "server error: model unloaded");
    }

    #[test]
    fn debug_hides_the_api_key() {
        let mut config = config("http://unused".into());
        config.api_key = "sk-secret".into();

        assert!(!format!("{config:?}").contains("sk-secret"));
    }

    #[tokio::test]
    async fn streams_text_deltas_in_order_skipping_empty_ones() {
        let (_server, client) = client_for(sse(&[
            chunk(json!({"role": "assistant", "content": "Hello"}), None),
            chunk(json!({"content": ", "}), None),
            chunk(json!({"content": "world"}), None),
            chunk(json!({}), Some("stop")),
        ]))
        .await;

        let (texts, calls) = collect(&client).await.unwrap();
        assert_eq!(texts, ["Hello", ", ", "world"]);
        assert!(calls.is_empty());
    }

    #[tokio::test]
    async fn tool_call_fragments_are_assembled_in_index_order() {
        let fragment = |index: u32, rest: serde_json::Value| {
            let mut call = json!({"index": index});
            call.as_object_mut()
                .unwrap()
                .extend(rest.as_object().unwrap().clone());
            chunk(json!({"tool_calls": [call]}), None)
        };
        let (_server, client) = client_for(sse(&[
            chunk(json!({"content": "Looking"}), None),
            fragment(1, json!({"id": "b", "type": "function", "function": {"name": "list_dir", "arguments": ""}})),
            fragment(0, json!({"id": "a", "type": "function", "function": {"name": "read_file", "arguments": "{\"pa"}})),
            fragment(1, json!({"function": {"arguments": "{}"}})),
            fragment(0, json!({"function": {"arguments": "th\":\"x\"}"}})),
            chunk(json!({}), Some("tool_calls")),
        ]))
        .await;

        let (texts, calls) = collect(&client).await.unwrap();
        assert_eq!(texts, ["Looking"]);
        assert_eq!(
            calls,
            [
                call("a", "read_file", r#"{"path":"x"}"#),
                call("b", "list_dir", "{}")
            ]
        );
    }

    #[tokio::test]
    async fn http_error_is_returned_as_an_error() {
        let (_server, client) = client_for(client_error()).await;

        assert!(collect(&client).await.is_err());
    }
}
