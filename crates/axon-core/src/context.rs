//! Discover the model's loaded context size from the inference server.

use std::sync::Mutex;

use futures::future::BoxFuture;
use reqwest::Client;
use serde_json::Value;

use crate::backend::Backend;

/// Asks the server for the model's context size; None when it doesn't say.
pub(crate) type Probe = Box<dyn Fn() -> BoxFuture<'static, Option<u64>> + Send + Sync>;

/// The model's context size as last found. Asked again when it may have
/// changed: the model loaded on the first request, or reloaded at another
/// size.
pub(crate) struct Context {
    probe: Probe,
    limit: Mutex<Option<u64>>,
}

impl Context {
    pub(crate) fn new(probe: Probe) -> Self {
        Self {
            probe,
            limit: Mutex::new(None),
        }
    }

    /// One that never asks: `limit` for good.
    #[cfg(test)]
    pub(crate) fn fixed(limit: Option<u64>) -> Self {
        Self {
            probe: Box::new(|| Box::pin(async { None })),
            limit: Mutex::new(limit),
        }
    }

    /// One whose server gives `answers` in turn, then the last one again.
    #[cfg(test)]
    pub(crate) fn answering(answers: &[Option<u64>]) -> Self {
        let answers = std::sync::Arc::new(Mutex::new(answers.to_vec()));
        Self::new(Box::new(move || {
            let answers = answers.clone();
            Box::pin(async move {
                let mut answers = answers.lock().expect("answers lock");
                if answers.len() > 1 {
                    answers.remove(0)
                } else {
                    answers.first().copied().flatten()
                }
            })
        }))
    }

    pub(crate) fn limit(&self) -> Option<u64> {
        *self.limit.lock().expect("limit lock")
    }

    /// Ask the server again; the new size when it changed. When the server
    /// says nothing, the last size is kept.
    pub(crate) async fn ask(&self) -> Option<u64> {
        let found = (self.probe)().await?;
        let mut limit = self.limit.lock().expect("limit lock");
        (*limit != Some(found)).then(|| {
            *limit = Some(found);
            found
        })
    }
}

/// Asks the server for the size, each backend in its own way; None when it
/// doesn't say, or when the backend has no way to ask.
pub(crate) async fn discover(
    http: &Client,
    backend: Backend,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Option<u64> {
    let base_url = base_url.trim_end_matches('/');
    let root = base_url.strip_suffix("/v1").unwrap_or(base_url);
    let get = |url: String| get_json(http, url, api_key);
    match backend {
        Backend::LmStudio => {
            get(format!("{root}/api/v0/models/{model}")).await?["loaded_context_length"].as_u64()
        }
        Backend::Vllm => {
            let json = get(format!("{base_url}/models")).await?;
            find_model(&json["data"], &["id"], model)?["max_model_len"].as_u64()
        }
        Backend::LlamaCpp => {
            get(format!("{root}/props")).await?["default_generation_settings"]["n_ctx"].as_u64()
        }
        Backend::Ollama => {
            let json = get(format!("{root}/api/ps")).await?;
            find_model(&json["models"], &["name", "model"], model)?["context_length"].as_u64()
        }
        Backend::OpenAi => None,
    }
}

async fn get_json(http: &Client, url: String, api_key: &str) -> Option<Value> {
    let response = http.get(url).bearer_auth(api_key).send().await.ok()?;
    response.error_for_status().ok()?.json().await.ok()
}

/// The entry in a list of models whose `keys` field names `model`.
fn find_model<'a>(list: &'a Value, keys: &[&str], model: &str) -> Option<&'a Value> {
    list.as_array()?
        .iter()
        .find(|entry| keys.iter().any(|key| entry[*key].as_str() == Some(model)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::api_url;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn lm_studio_returns_loaded_context_length() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v0/models/test-model"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"loaded_context_length": 128000}"#),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::LmStudio,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, Some(128000));
    }

    #[tokio::test]
    async fn a_base_url_with_a_trailing_slash_finds_the_same_paths() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"data":[{"id":"test-model","max_model_len":32768}]}"#),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::Vllm,
            &format!("{}/", api_url(&server)),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, Some(32768));
    }

    #[tokio::test]
    async fn an_error_status_is_no_answer() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v0/models/test-model"))
            .respond_with(
                ResponseTemplate::new(500).set_body_string(r#"{"loaded_context_length": 128000}"#),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::LmStudio,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn plain_openai_has_no_way_to_ask() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"loaded_context_length": 128000}"#),
            )
            .expect(0)
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::OpenAi,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn lm_studio_404_returns_none() {
        let server = MockServer::start().await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::LmStudio,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn vllm_returns_max_model_len_for_matching_model() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"data":[{"id":"other-model","max_model_len":4096},{"id":"test-model","max_model_len":32768}]}"#,
                ),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::Vllm,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, Some(32768));
    }

    #[tokio::test]
    async fn vllm_no_matching_model_returns_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"data":[{"id":"other-model","max_model_len":4096}]}"#),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::Vllm,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn llama_cpp_returns_n_ctx() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"default_generation_settings":{"n_ctx":8192}}"#),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::LlamaCpp,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, Some(8192));
    }

    #[tokio::test]
    async fn llama_cpp_no_n_ctx_returns_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"default_generation_settings":{}}"#),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::LlamaCpp,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn ollama_returns_context_length_for_matching_model() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"models":[{"name":"other-model","model":"other-model","context_length":4096},{"name":"test-model","model":"test-model","context_length":32768}]}"#,
                ),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::Ollama,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, Some(32768));
    }

    #[tokio::test]
    async fn ollama_no_matching_model_returns_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"models":[{"name":"other-model","model":"other-model","context_length":4096}]}"#,
                ),
            )
            .mount(&server)
            .await;

        let http = Client::new();
        let result = discover(
            &http,
            Backend::Ollama,
            &api_url(&server),
            "test",
            "test-model",
        )
        .await;
        assert_eq!(result, None);
    }
}
