//! An OpenAI-compatible chat-completions client: one system and one user
//! message in, the first choice's text out. Any provider that serves
//! `POST {base}/chat/completions` works.

use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION};
use serde::Deserialize;

use crate::config::LlmConfig;

/// The call plus at most two retries.
const ATTEMPTS: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("llm request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("llm answered HTTP {0}")]
    Status(u16),
    #[error("llm reply has no message content")]
    NoContent,
}

impl LlmError {
    /// Worth retrying within the same call: a 5xx or a timeout.
    fn transient(&self) -> bool {
        match self {
            Self::Status(s) => *s >= 500,
            Self::Http(e) => e.is_timeout(),
            Self::NoContent => false,
        }
    }

    /// The provider refused this one request (moderation, context length, a
    /// reply with no content) rather than being unreachable or refusing every
    /// request: any 4xx except 401, 402, 408 and 429, or no content.
    pub fn rejects_request(&self) -> bool {
        match self {
            Self::Status(s) => (400..500).contains(s) && !matches!(s, 401 | 402 | 408 | 429),
            Self::Http(_) => false,
            Self::NoContent => true,
        }
    }

    /// The reply did not arrive whole: the call hit the client's total timeout
    /// (either the provider took the request and never finished answering, or
    /// the request never got through connecting before that timeout), or a 200
    /// came back whose body could not be read. An error the OS reports as a
    /// connect failure is not this. The same input is likely to break it again,
    /// unlike an endpoint that is unreachable or refusing every request.
    pub fn reply_broke(&self) -> bool {
        match self {
            Self::Http(e) => (e.is_timeout() && !e.is_connect()) || e.is_decode() || e.is_body(),
            Self::Status(_) | Self::NoContent => false,
        }
    }
}

#[derive(Debug)]
pub struct Completion {
    pub content: String,
    pub total_tokens: Option<u64>,
    /// The provider's `choices[0].finish_reason`; `None` when it is omitted, null, or not a string.
    pub finish_reason: Option<String>,
}

pub struct LlmClient {
    http: reqwest::Client,
    url: String,
    key: HeaderValue,
    model: String,
    extra_body: serde_json::Map<String, serde_json::Value>,
    retry_delay: Duration,
}

impl LlmClient {
    pub fn new(cfg: &LlmConfig) -> Self {
        Self::build(cfg, Duration::from_secs(60), Duration::from_secs(2))
    }

    /// Like `new`, with `timeout` for replies that can take longer than 60 s.
    pub fn with_timeout(cfg: &LlmConfig, timeout: Duration) -> Self {
        Self::build(cfg, timeout, Duration::from_secs(2))
    }

    /// A short timeout and no wait between retries, for tests across the crate.
    #[cfg(test)]
    pub(crate) fn for_test(cfg: &LlmConfig) -> Self {
        Self::build(cfg, Duration::from_secs(5), Duration::ZERO)
    }

    fn build(cfg: &LlmConfig, timeout: Duration, retry_delay: Duration) -> Self {
        let mut key = HeaderValue::from_str(&format!("Bearer {}", cfg.api_key))
            .expect("api key is valid header text");
        // Keeps the key out of reqwest/hyper debug output.
        key.set_sensitive(true);
        Self {
            http: reqwest::Client::builder()
                .timeout(timeout)
                // reqwest forwards custom headers on cross-host redirects; a
                // misconfigured base must not leak the key.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client"),
            url: format!("{}/chat/completions", cfg.base_url),
            key,
            model: cfg.model.clone(),
            extra_body: cfg.extra_body.clone(),
            retry_delay,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// One completion at temperature 0. Retries only 5xx and timeouts, at most
    /// twice, inside this call; anything else is returned at once.
    pub async fn complete(&self, system: &str, user: &str) -> Result<Completion, LlmError> {
        let mut attempt = 1;
        loop {
            match self.send(system, user).await {
                Err(e) if e.transient() && attempt < ATTEMPTS => {
                    tracing::warn!(error = ?e, attempt, "llm call failed; retrying");
                    tokio::time::sleep(self.retry_delay).await;
                    attempt += 1;
                }
                done => return done,
            }
        }
    }

    async fn send(&self, system: &str, user: &str) -> Result<Completion, LlmError> {
        // Extra fields first, ours last: ours win a clash.
        let mut body = self.extra_body.clone();
        body.insert("model".into(), self.model.clone().into());
        body.insert("temperature".into(), 0.into());
        body.insert(
            "messages".into(),
            serde_json::json!([
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ]),
        );
        let res = self
            .http
            .post(&self.url)
            .header(AUTHORIZATION, self.key.clone())
            .json(&body)
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(LlmError::Status(res.status().as_u16()));
        }
        let body: ChatResponse = res.json().await?;
        let choice = body.choices.into_iter().next().ok_or(LlmError::NoContent)?;
        let content = choice.message.content.ok_or(LlmError::NoContent)?;
        Ok(Completion {
            content,
            total_tokens: body.usage.and_then(|u| u.total_tokens),
            finish_reason: match choice.finish_reason {
                Some(serde_json::Value::String(reason)) => Some(reason),
                _ => None,
            },
        })
    }
}

/// The outermost `{…}` of a model reply, parsed. Tolerates a code fence or
/// prose around it, since providers differ on `response_format`.
pub fn json_object(content: &str) -> Result<serde_json::Value, String> {
    let (Some(start), Some(end)) = (content.find('{'), content.rfind('}')) else {
        return Err("no JSON object in the reply".into());
    };
    if end < start {
        return Err("no JSON object in the reply".into());
    }
    serde_json::from_str(&content[start..=end]).map_err(|e| e.to_string())
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
    // Read as any JSON value: it is only logged, so a provider's odd type must not fail the call.
    finish_reason: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Message {
    content: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    total_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use wiremock::matchers::{body_json, body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn cfg(server: &MockServer) -> LlmConfig {
        LlmConfig {
            base_url: format!("{}/v1", server.uri()),
            api_key: "k".into(),
            model: "m".into(),
            extra_body: Default::default(),
        }
    }

    fn reply(content: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": content}}],
            "usage": {"prompt_tokens": 30, "completion_tokens": 12, "total_tokens": 42}
        }))
    }

    #[test]
    fn only_a_refusal_of_this_one_request_rejects_it() {
        for s in [400, 403, 404, 413, 422] {
            assert!(LlmError::Status(s).rejects_request(), "{s}");
        }
        assert!(LlmError::NoContent.rejects_request());
        for s in [401, 402, 408, 429, 500, 503] {
            assert!(!LlmError::Status(s).rejects_request(), "{s}");
        }
    }

    #[tokio::test]
    async fn reply_broke_is_a_timeout_or_an_unreadable_body_not_a_dead_endpoint() {
        let slow = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply("late").set_delay(Duration::from_millis(500)))
            .mount(&slow)
            .await;
        let err = LlmClient::build(&cfg(&slow), Duration::from_millis(100), Duration::ZERO)
            .complete("S", "U")
            .await
            .unwrap_err();
        assert!(err.reply_broke(), "{err:?}");

        let garbled = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&garbled)
            .await;
        let err = LlmClient::for_test(&cfg(&garbled))
            .complete("S", "U")
            .await
            .unwrap_err();
        assert!(err.reply_broke(), "{err:?}");

        // Nothing listening: the endpoint, not the request.
        let dead = LlmConfig {
            base_url: "http://127.0.0.1:1/v1".into(),
            ..cfg(&garbled)
        };
        let err = LlmClient::for_test(&dead)
            .complete("S", "U")
            .await
            .unwrap_err();
        assert!(!err.reply_broke(), "{err:?}");

        for e in [
            LlmError::Status(500),
            LlmError::Status(429),
            LlmError::Status(403),
            LlmError::NoContent,
        ] {
            assert!(!e.reply_broke(), "{e:?}");
        }
    }

    #[test]
    fn json_object_reads_fenced_or_wrapped_replies() {
        for content in [
            r#"{"a":1}"#.to_string(),
            "```json\n{\"a\":1}\n```".to_string(),
            "Sure:\n{\"a\":1}\nDone.".to_string(),
        ] {
            assert_eq!(json_object(&content).unwrap()["a"], 1, "{content}");
        }
        for bad in ["no json", "} {", "{not json}"] {
            assert!(json_object(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn posts_an_openai_shaped_request_and_returns_content_and_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer k"))
            .and(body_partial_json(serde_json::json!({
                "model": "m",
                "temperature": 0,
                "messages": [
                    {"role": "system", "content": "S"},
                    {"role": "user", "content": "U"}
                ]
            })))
            .respond_with(reply("hi"))
            .expect(1)
            .mount(&server)
            .await;

        let c = LlmClient::for_test(&cfg(&server))
            .complete("S", "U")
            .await
            .unwrap();
        assert_eq!(c.content, "hi");
        assert_eq!(c.total_tokens, Some(42));
    }

    #[tokio::test]
    async fn extra_body_rides_along_but_never_replaces_our_fields() {
        let server = MockServer::start().await;
        let mut c = cfg(&server);
        c.extra_body = serde_json::json!({
            "venice_parameters": {"include_venice_system_prompt": false},
            "model": "x", "temperature": 1, "messages": []
        })
        .as_object()
        .unwrap()
        .clone();
        Mock::given(method("POST"))
            .and(body_json(serde_json::json!({
                "model": "m",
                "temperature": 0,
                "messages": [
                    {"role": "system", "content": "S"},
                    {"role": "user", "content": "U"}
                ],
                "venice_parameters": {"include_venice_system_prompt": false}
            })))
            .respond_with(reply("hi"))
            .expect(1)
            .mount(&server)
            .await;
        LlmClient::for_test(&c).complete("S", "U").await.unwrap();
    }

    #[tokio::test]
    async fn without_extra_body_the_request_has_only_our_three_fields() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_json(serde_json::json!({
                "model": "m",
                "temperature": 0,
                "messages": [
                    {"role": "system", "content": "S"},
                    {"role": "user", "content": "U"}
                ]
            })))
            .respond_with(reply("hi"))
            .expect(1)
            .mount(&server)
            .await;
        LlmClient::for_test(&cfg(&server))
            .complete("S", "U")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_5xx_is_retried_twice_then_returned() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(3)
            .mount(&server)
            .await;
        let err = LlmClient::for_test(&cfg(&server))
            .complete("S", "U")
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Status(500)), "{err:?}");
    }

    #[tokio::test]
    async fn a_retry_that_succeeds_returns_the_answer() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(reply("ok"))
            .expect(1)
            .mount(&server)
            .await;
        let c = LlmClient::for_test(&cfg(&server))
            .complete("S", "U")
            .await
            .unwrap();
        assert_eq!(c.content, "ok");
    }

    #[tokio::test]
    async fn a_4xx_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        let err = LlmClient::for_test(&cfg(&server))
            .complete("S", "U")
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Status(401)), "{err:?}");
    }

    #[tokio::test]
    async fn a_timeout_is_retried_twice_then_returned() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply("late").set_delay(Duration::from_millis(500)))
            .expect(3)
            .mount(&server)
            .await;
        let client = LlmClient::build(&cfg(&server), Duration::from_millis(100), Duration::ZERO);
        let err = client.complete("S", "U").await.unwrap_err();
        assert!(
            matches!(err, LlmError::Http(ref e) if e.is_timeout()),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn redirects_are_never_followed() {
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply("leaked"))
            .expect(0)
            .mount(&target)
            .await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/elsewhere", target.uri()).as_str()),
            )
            .expect(1)
            .mount(&server)
            .await;
        let err = LlmClient::for_test(&cfg(&server))
            .complete("S", "U")
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Status(302)), "{err:?}");
    }

    #[tokio::test]
    async fn a_reply_without_content_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"choices": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let err = LlmClient::for_test(&cfg(&server))
            .complete("S", "U")
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::NoContent), "{err:?}");
    }

    #[tokio::test]
    async fn finish_reason_is_read_when_the_provider_sends_one() {
        for (sent, want) in [
            (
                serde_json::json!({"message": {"content": "hi"}, "finish_reason": "length"}),
                Some("length"),
            ),
            (
                serde_json::json!({"message": {"content": "hi"}, "finish_reason": null}),
                None,
            ),
            (serde_json::json!({"message": {"content": "hi"}}), None),
            (
                serde_json::json!({"message": {"content": "hi"}, "finish_reason": 0}),
                None,
            ),
            (
                serde_json::json!({"message": {"content": "hi"}, "finish_reason": {"reason": "stop"}}),
                None,
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"choices": [sent]})),
                )
                .mount(&server)
                .await;
            let c = LlmClient::for_test(&cfg(&server))
                .complete("S", "U")
                .await
                .unwrap();
            assert_eq!(
                (c.content.as_str(), c.finish_reason.as_deref()),
                ("hi", want)
            );
        }
    }

    #[test]
    fn the_key_header_is_sensitive() {
        let c = LlmClient::new(&LlmConfig {
            base_url: "http://llm.invalid".into(),
            api_key: "k".into(),
            model: "m".into(),
            extra_body: Default::default(),
        });
        assert!(c.key.is_sensitive());
        assert_eq!(c.model(), "m");
    }
}
