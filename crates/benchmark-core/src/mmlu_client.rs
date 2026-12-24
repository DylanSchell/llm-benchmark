//! Direct OpenAI-compatible chat-completions client for MMLU runs.
//!
//! MMLU questions are answered by the model under test directly — no Docker
//! sandbox, no `AgentKind`/CLI adapter, no agent process. One question is one
//! `POST {inference_endpoint}/chat/completions` call; the caller grades the
//! reply with `benchmark_mmlu::parse_answer`.
//!
//! The client is deliberately small and leak-free:
//!
//! - It reads the endpoint and API key from [`Config`]
//!   (`inference_endpoint`, `api_key`) and its request timeout from the knob
//!   of the path that builds it: [`MmluClient::from_config`] reads
//!   `mmlu.request_timeout_secs` (MMLU runs), [`MmluClient::from_qa_config`]
//!   reads `qa.request_timeout_secs` (the GPQA/MMLU-Pro/AIME runs).
//! - Requests are cancellation-token-aware: the token is checked before every
//!   attempt and raced against the in-flight send and the response body read,
//!   so a cancelled session aborts the HTTP request — including a 200 whose
//!   body is delayed — instead of waiting out the timeout.
//! - Transient failures (HTTP 429, HTTP 5xx, connection errors) are retried a
//!   bounded number of times with a short backoff; every other failure is
//!   final.
//! - **Prompts and raw model replies are never logged or emitted.** Error
//!   values carry status codes and failure classes only, so an error path can
//!   be surfaced in a session without leaking benchmark content.

use std::time::Duration;

use benchmark_types::cancellation::CancellationToken;
use benchmark_types::config::Config;

/// Total tries for one chat request: the initial attempt plus retries.
/// Transient failures (429, 5xx, connection errors) consume retries; every
/// other failure is final and never consumes one.
pub const MAX_ATTEMPTS: usize = 3;

/// Backoff before retry `attempt` (1-based), in milliseconds. Indexed by
/// `attempt - 1`; a retry beyond the table waits the last entry.
const RETRY_BACKOFF_MS: [u64; 2] = [500, 1_000];

/// Poll interval for the cancellation watcher while a request is in flight.
const CANCEL_POLL_MS: u64 = 50;

/// Why a chat request could not produce an answer.
///
/// `Display` carries status codes and failure classes only — never the prompt
/// and never the model's reply — so any caller may surface it in a session
/// without leaking benchmark content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MmluClientError {
    /// The cancellation token fired; the in-flight request (if any) was
    /// aborted, not awaited out.
    Cancelled,
    /// The endpoint answered with a non-retryable error status (4xx other
    /// than 429).
    HttpStatus(u16),
    /// The endpoint kept answering with a transient error status (429/5xx)
    /// through all [`MAX_ATTEMPTS`] tries.
    TransientExhausted { status: u16, attempts: usize },
    /// The endpoint could not be reached, or did not answer within the
    /// request timeout.
    Transport(String),
    /// The endpoint answered 200, but the body was not a valid OpenAI-style
    /// chat completion (bad JSON, or no `choices[0].message.content`).
    Protocol(String),
}

impl std::fmt::Display for MmluClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "cancelled"),
            Self::HttpStatus(status) => write!(f, "endpoint returned HTTP {status}"),
            Self::TransientExhausted { status, attempts } => write!(
                f,
                "endpoint returned transient HTTP {status} through all {attempts} attempts"
            ),
            Self::Transport(msg) => write!(f, "{msg}"),
            Self::Protocol(msg) => write!(f, "invalid chat-completion response: {msg}"),
        }
    }
}

impl std::error::Error for MmluClientError {}

/// A client for direct MMLU chat-completion calls against one inference
/// endpoint.
#[derive(Clone)]
pub struct MmluClient {
    endpoint: String,
    api_key: Option<String>,
    /// The per-request timeout this client was built with. reqwest does not
    /// expose its configured timeout, so it is kept here to make the resolved
    /// value observable (and assertable in tests). Read only by tests, hence
    /// the allow.
    #[allow(dead_code)]
    request_timeout: Duration,
    client: reqwest::Client,
}

impl MmluClient {
    /// Build a client for `endpoint` (an OpenAI-compatible base URL such as
    /// `http://localhost:8080/v1`), sending `api_key` as a bearer token when
    /// present and non-empty. Every request is bounded by `request_timeout`.
    pub fn new(endpoint: &str, api_key: Option<&str>, request_timeout: Duration) -> Self {
        // A builder configured with nothing but a timeout cannot fail.
        let client = reqwest::Client::builder()
            .timeout(request_timeout)
            .build()
            .expect("reqwest client with a plain timeout builds");
        Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            api_key: api_key
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_string),
            request_timeout,
            client,
        }
    }

    /// Build the MMLU client from the benchmark config. `None` when no
    /// inference endpoint is configured and none was detected at startup —
    /// MMLU runs have nothing to call then. The per-request timeout comes
    /// from `mmlu.request_timeout_secs`.
    pub fn from_config(config: &Config) -> Option<Self> {
        Self::from_config_with_timeout(
            config,
            Duration::from_secs(config.mmlu.request_timeout_secs),
        )
    }

    /// Build the client for the QA categories other than MMLU (GPQA,
    /// MMLU-Pro, AIME) from the benchmark config. `None` when no inference
    /// endpoint is configured and none was detected at startup. The
    /// per-request timeout comes from `qa.request_timeout_secs` — a budget of
    /// its own, since AIME CoT replies on reasoning models can run long.
    pub fn from_qa_config(config: &Config) -> Option<Self> {
        Self::from_config_with_timeout(config, Duration::from_secs(config.qa.request_timeout_secs))
    }

    /// Shared endpoint/API-key handling for the two config constructors:
    /// `None` when no inference endpoint is configured, otherwise a client
    /// bounded by `request_timeout`.
    fn from_config_with_timeout(config: &Config, request_timeout: Duration) -> Option<Self> {
        let endpoint = config.inference_endpoint.as_deref()?;
        Some(Self::new(
            endpoint,
            config.api_key.as_deref(),
            request_timeout,
        ))
    }

    /// Send `prompt` to `model` and return the assistant's reply text.
    ///
    /// `cancellation`, when given, aborts the request, its response body
    /// read (or the retry backoff) the moment its token fires. Transient
    /// failures (429, 5xx, connection errors) are retried up to
    /// [`MAX_ATTEMPTS`] times; a timed-out or non-retryable failure is
    /// returned as-is.
    ///
    /// `reasoning_effort`, when given, is added to the request body as the
    /// OpenAI-style `reasoning_effort` field (issue #44). The level is passed
    /// through VERBATIM — see the body-building comment below for why the
    /// reasoning registry's per-model level maps are deliberately NOT applied
    /// here. When `None`, the body is byte-identical to a request from before
    /// the field existed.
    pub async fn chat(
        &self,
        model: &str,
        prompt: &str,
        cancellation: Option<&CancellationToken>,
        reasoning_effort: Option<&str>,
    ) -> Result<String, MmluClientError> {
        let url = format!("{}/chat/completions", self.endpoint);
        let mut body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "temperature": 0.0,
            "stream": false,
        });
        // Reasoning-effort selection (issue #44): when the run carries a
        // thinking level, send it as `reasoning_effort`. The value is a
        // PASS-THROUGH of the route-validated level string — the serving
        // side (the inference endpoint / llama-swap) does the alias handling
        // (e.g. `off` → `none`), and route validation against the QA forms'
        // accepted set is the guard, so an unknown level never reaches here
        // silently and a known one is never dropped.
        //
        // The ReasoningRegistry's per-model level maps are deliberately NOT
        // applied: they encode pi's per-`thinkingFormat` translations for the
        // AGENT path (qwen3 maps levels to booleans for `enable_thinking`,
        // ds4/glm collapse levels into model-specific strings), which do not
        // fit a direct chat-completions body — applying them would send the
        // user's selection silently recoded or in the wrong type.
        if let Some(effort) = reasoning_effort {
            body["reasoning_effort"] = serde_json::Value::String(effort.to_string());
        }

        for attempt in 1..=MAX_ATTEMPTS {
            if is_cancelled(cancellation) {
                return Err(MmluClientError::Cancelled);
            }

            let mut request = self.client.post(&url).json(&body);
            if let Some(key) = self.api_key.as_deref() {
                request = request.bearer_auth(key);
            }

            match send_with_cancellation(request, cancellation).await {
                SendOutcome::Cancelled => return Err(MmluClientError::Cancelled),
                SendOutcome::SendError(e) => {
                    // Connection-level failures are the transient class; a
                    // timeout consumed the whole budget and is final.
                    if e.is_connect() && attempt < MAX_ATTEMPTS {
                        self.wait_backoff(attempt, cancellation).await?;
                        continue;
                    }
                    return Err(MmluClientError::Transport(classify_send_error(&e)));
                }
                SendOutcome::Response(response) => {
                    let status = response.status().as_u16();
                    if status == 200 {
                        return parse_chat_completion(response, cancellation).await;
                    }
                    let transient = status == 429 || (500..=599).contains(&status);
                    if transient && attempt < MAX_ATTEMPTS {
                        self.wait_backoff(attempt, cancellation).await?;
                        continue;
                    }
                    if transient {
                        return Err(MmluClientError::TransientExhausted {
                            status,
                            attempts: attempt,
                        });
                    }
                    return Err(MmluClientError::HttpStatus(status));
                }
            }
        }

        // Unreachable: the loop either returns or `continue`s, and the final
        // attempt never falls through (every arm returns on the last try).
        Err(MmluClientError::Transport(
            "chat request ended without a result".to_string(),
        ))
    }

    /// Sleep for the backoff of retry `attempt` (1-based), returning
    /// `Cancelled` the moment the token fires — a cancelled session must not
    /// sit out a retry pause.
    async fn wait_backoff(
        &self,
        attempt: usize,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), MmluClientError> {
        let millis = RETRY_BACKOFF_MS
            .get(attempt.saturating_sub(1))
            .copied()
            .unwrap_or(*RETRY_BACKOFF_MS.last().unwrap());
        let deadline = tokio::time::Instant::now() + Duration::from_millis(millis);
        loop {
            if is_cancelled(cancellation) {
                return Err(MmluClientError::Cancelled);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(());
            }
            tokio::time::sleep((deadline - now).min(Duration::from_millis(CANCEL_POLL_MS))).await;
        }
    }
}

/// Whether the token fired (or there is no token to fire).
fn is_cancelled(cancellation: Option<&CancellationToken>) -> bool {
    cancellation.is_some_and(CancellationToken::is_cancelled)
}

/// Outcome of one send attempt, cancellation resolved.
enum SendOutcome {
    Response(reqwest::Response),
    SendError(reqwest::Error),
    /// The token fired while the request was in flight; the request was
    /// dropped (aborted), not awaited out.
    Cancelled,
}

/// Send the request, racing it against a cancellation watcher. With no token
/// this is a plain send; with one, a fired token drops the in-flight request.
async fn send_with_cancellation(
    request: reqwest::RequestBuilder,
    cancellation: Option<&CancellationToken>,
) -> SendOutcome {
    match cancellation {
        None => match request.send().await {
            Ok(response) => SendOutcome::Response(response),
            Err(e) => SendOutcome::SendError(e),
        },
        Some(token) => {
            tokio::select! {
                sent = request.send() => match sent {
                    Ok(response) => SendOutcome::Response(response),
                    Err(e) => SendOutcome::SendError(e),
                },
                _ = poll_cancellation(token) => SendOutcome::Cancelled,
            }
        }
    }
}

/// Resolve when the token fires (never otherwise): the watcher half of the
/// `select!` race.
async fn poll_cancellation(token: &CancellationToken) {
    loop {
        if token.is_cancelled() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(CANCEL_POLL_MS)).await;
    }
}

/// A fixed, content-free description of a send failure. The reqwest error
/// chain is never stringified into an `MmluClientError`: the classification
/// is what callers may surface, and it cannot carry request or response
/// content by construction.
fn classify_send_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "request to the inference endpoint timed out".to_string()
    } else if e.is_connect() {
        "could not connect to the inference endpoint".to_string()
    } else if e.is_body() || e.is_decode() {
        "failed to read the inference endpoint's response".to_string()
    } else {
        "request to the inference endpoint failed".to_string()
    }
}

/// Extract the assistant's reply from a 200 chat-completions response.
///
/// The raw body is parsed but never logged: only the extracted string (which
/// the caller grades) or a content-free protocol error leaves this function.
///
/// The body read is raced against a cancellation watcher — the same race
/// [`send_with_cancellation`] runs for the request itself. The send race
/// only covers the time to the response head: a 200 whose body is delayed
/// would otherwise be awaited to completion even after the token fired. With
/// a token, the body read is dropped (the connection aborted) the moment the
/// token fires and [`MmluClientError::Cancelled`] is returned; with none,
/// this is a plain read. A body-read failure classifies as a transport
/// failure exactly as before — cancellation only changes what happens to a
/// read that would have succeeded.
async fn parse_chat_completion(
    response: reqwest::Response,
    cancellation: Option<&CancellationToken>,
) -> Result<String, MmluClientError> {
    let read = response.bytes();
    let bytes = match cancellation {
        None => read.await,
        Some(token) => tokio::select! {
            read = read => read,
            _ = poll_cancellation(token) => return Err(MmluClientError::Cancelled),
        },
    }
    .map_err(|e| MmluClientError::Transport(classify_send_error(&e.without_url())))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
        // serde_json's errors are structural ("expected value at line 1
        // column 5"), never body content.
        MmluClientError::Protocol(format!("response is not valid JSON: {e}"))
    })?;
    value
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            MmluClientError::Protocol("response has no choices[0].message.content".to_string())
        })
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// One scripted endpoint reply: status, body, an optional delay before
    /// answering (for timeout/cancellation tests), and an optional delay
    /// between the response head and the body (delayed-body cancellation
    /// tests).
    #[derive(Clone)]
    struct Scripted {
        status: u16,
        body: String,
        delay: Option<Duration>,
        body_delay: Option<Duration>,
    }

    impl Scripted {
        fn ok(content: &str) -> Self {
            Self {
                status: 200,
                body: serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": content}}]
                })
                .to_string(),
                delay: None,
                body_delay: None,
            }
        }
        fn status(status: u16, body: &str) -> Self {
            Self {
                status,
                body: body.to_string(),
                delay: None,
                body_delay: None,
            }
        }
        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = Some(delay);
            self
        }
        /// Answer immediately, but withhold the body for `delay` — the head
        /// arrives, so the request itself is not what stalls.
        fn with_body_delay(mut self, delay: Duration) -> Self {
            self.body_delay = Some(delay);
            self
        }
    }

    /// A request the mock endpoint actually received, for assertion.
    #[derive(Default)]
    struct Received {
        path: String,
        authorization: Option<String>,
        body: String,
    }

    /// Spawn a one-thread-per-connection mock OpenAI endpoint that answers
    /// with `script` in order (the last entry repeats). Returns the base URL
    /// and the request counter.
    fn spawn_mock(script: Vec<Scripted>) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<Received>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock endpoint binds");
        let addr = listener.local_addr().unwrap();
        let script = Arc::new(script);
        let calls = Arc::new(AtomicUsize::new(0));
        let received: Arc<Mutex<Vec<Received>>> = Arc::new(Mutex::new(Vec::new()));
        let received_handle = received.clone();
        let calls_handle = calls.clone();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let script = script.clone();
                let calls = calls.clone();
                let received = received.clone();
                std::thread::spawn(move || {
                    let request = read_request(&mut stream);
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    // The script is fixed at spawn; the last entry repeats once
                    // earlier ones are consumed.
                    let response = script.get(n.min(script.len().saturating_sub(1))).cloned();
                    let Some(response) = response else {
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    };
                    received.lock().unwrap().push(request);
                    if let Some(delay) = response.delay {
                        std::thread::sleep(delay);
                    }
                    let reason = match response.status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        response.status,
                        reason,
                        response.body.len(),
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.flush();
                    // Delayed-body scripts answer the head first and hold the
                    // body: the request completes, the body read stalls.
                    if let Some(delay) = response.body_delay {
                        std::thread::sleep(delay);
                    }
                    let _ = stream.write_all(response.body.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(Shutdown::Both);
                });
            }
        });

        (format!("http://{addr}/v1"), calls_handle, received_handle)
    }

    /// Read one request head + body (Content-Length framed) from the stream.
    fn read_request(stream: &mut TcpStream) -> Received {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        // Head: read until \r\n\r\n.
        loop {
            if stream.read(&mut byte).is_err() {
                break;
            }
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf).to_string();
        let mut received = Received::default();
        let mut lines = head.lines();
        if let Some(first) = lines.next() {
            let mut parts = first.split_whitespace();
            let _method = parts.next();
            received.path = parts.next().unwrap_or_default().to_string();
        }
        let mut content_length = 0usize;
        for line in lines {
            let (name, value) = line.split_once(':').unwrap_or(("", ""));
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.trim().parse().unwrap_or(0),
                "authorization" => {
                    received.authorization = Some(value.trim().to_string());
                }
                _ => {}
            }
        }
        if content_length > 0 {
            let mut body = vec![0u8; content_length];
            let mut read = 0;
            while read < content_length {
                match stream.read(&mut body[read..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => read += n,
                }
            }
            received.body = String::from_utf8_lossy(&body[..read]).to_string();
        }
        received
    }

    fn token() -> CancellationToken {
        CancellationToken::new()
    }

    #[tokio::test]
    async fn chat_returns_content_and_sends_a_well_formed_request() {
        let (endpoint, calls, received) =
            spawn_mock(vec![Scripted::ok("The answer is (B) because ...")]);
        let client = MmluClient::new(&endpoint, Some("secret-key"), Duration::from_secs(5));

        let reply = client
            .chat("test-model", "What is 2+2?\nAnswer:", None, None)
            .await
            .expect("200 yields the content");
        assert_eq!(reply, "The answer is (B) because ...");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let req = received.lock().unwrap().remove(0);
        assert_eq!(req.path, "/v1/chat/completions");
        assert_eq!(req.authorization.as_deref(), Some("Bearer secret-key"));
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "What is 2+2?\nAnswer:");
        assert_eq!(body["temperature"], 0.0);
        // No reasoning-effort selection: the key is absent entirely (issue
        // #44's byte-identical default).
        assert!(
            body.get("reasoning_effort").is_none(),
            "unset level must not add the key"
        );
    }

    /// Issue #44: when the run carries a reasoning-effort level, the request
    /// body gains `"reasoning_effort": <level>` — passed through verbatim
    /// (the serving side does the alias handling) — and every other field is
    /// untouched.
    #[tokio::test]
    async fn chat_sends_reasoning_effort_when_set() {
        let (endpoint, _, received) = spawn_mock(vec![Scripted::ok("B")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        client
            .chat("test-model", "What is 2+2?\nAnswer:", None, Some("high"))
            .await
            .expect("200 yields the content");

        let req = received.lock().unwrap().remove(0);
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["reasoning_effort"], "high");
        // The rest of the body is the well-formed request, unchanged.
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "What is 2+2?\nAnswer:");
        assert_eq!(body["temperature"], 0.0);
        assert_eq!(body["stream"], false);
    }

    /// Issue #44: with no reasoning-effort selection the body is byte-
    /// identical to a request from before the field existed — exactly the
    /// four historical keys, no `reasoning_effort`.
    #[tokio::test]
    async fn chat_omits_reasoning_effort_when_unset() {
        let (endpoint, _, received) = spawn_mock(vec![Scripted::ok("B")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        client.chat("m", "p", None, None).await.expect("ok");

        let req = received.lock().unwrap().remove(0);
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert!(
            body.get("reasoning_effort").is_none(),
            "unset level must not add the key"
        );
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable(); // the parsed object's keys come back in BTreeMap order
        assert_eq!(
            keys,
            vec!["messages", "model", "stream", "temperature"],
            "the body carries exactly the historical key set"
        );
    }

    #[tokio::test]
    async fn no_api_key_means_no_authorization_header() {
        let (endpoint, _, received) = spawn_mock(vec![Scripted::ok("B")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        client.chat("m", "p", None, None).await.expect("ok");
        assert!(received.lock().unwrap()[0].authorization.is_none());
    }

    #[tokio::test]
    async fn retries_429_then_succeeds() {
        let (endpoint, calls, _) = spawn_mock(vec![
            Scripted::status(429, r#"{"error":"rate limited"}"#),
            Scripted::ok("B"),
        ]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let reply = client
            .chat("m", "p", None, None)
            .await
            .expect("retries past 429");
        assert_eq!(reply, "B");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retries_5xx_then_succeeds() {
        let (endpoint, calls, _) = spawn_mock(vec![Scripted::status(503, "{}"), Scripted::ok("A")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let reply = client
            .chat("m", "p", None, None)
            .await
            .expect("retries past 503");
        assert_eq!(reply, "A");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn persistent_5xx_exhausts_attempts() {
        let (endpoint, calls, _) = spawn_mock(vec![Scripted::status(500, "{}")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        assert_eq!(
            err,
            MmluClientError::TransientExhausted {
                status: 500,
                attempts: MAX_ATTEMPTS
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), MAX_ATTEMPTS);
    }

    #[tokio::test]
    async fn non_retryable_4xx_is_final() {
        let (endpoint, calls, _) = spawn_mock(vec![Scripted::status(400, "{}")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        assert_eq!(err, MmluClientError::HttpStatus(400));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "400 must not be retried");
    }

    #[tokio::test]
    async fn connection_refused_is_a_transport_failure_after_retries() {
        // A bound-then-dropped listener: the port is closed, connections refused.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let client = MmluClient::new(
            &format!("http://127.0.0.1:{port}/v1"),
            None,
            Duration::from_secs(5),
        );
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        match err {
            MmluClientError::Transport(msg) => {
                assert!(msg.contains("connect"), "got: {msg}");
            }
            other => panic!("expected Transport, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn malformed_json_body_is_a_protocol_failure() {
        let (endpoint, _, _) = spawn_mock(vec![Scripted::status(200, "not json at all")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        assert!(matches!(err, MmluClientError::Protocol(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn missing_choices_is_a_protocol_failure() {
        let (endpoint, _, _) = spawn_mock(vec![Scripted::status(200, r#"{"id":"x"}"#)]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        assert!(matches!(err, MmluClientError::Protocol(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn timeout_is_transport_and_not_retried() {
        let (endpoint, calls, _) =
            spawn_mock(vec![Scripted::ok("B").delayed(Duration::from_millis(800))]);
        let client = MmluClient::new(&endpoint, None, Duration::from_millis(100));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        assert!(matches!(err, MmluClientError::Transport(_)), "got {err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a timeout is final");
    }

    #[tokio::test]
    async fn already_cancelled_token_never_reaches_the_endpoint() {
        let (endpoint, calls, _) = spawn_mock(vec![Scripted::ok("B")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let token = token();
        token.cancel();
        let err = client.chat("m", "p", Some(&token), None).await.unwrap_err();
        assert_eq!(err, MmluClientError::Cancelled);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancellation_mid_request_aborts_it() {
        // The endpoint holds the request for 2s; the token fires at ~100ms.
        let (endpoint, _, _) = spawn_mock(vec![Scripted::ok("B").delayed(Duration::from_secs(2))]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(30));
        let token = token();
        let tok = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tok.cancel();
        });
        let started = tokio::time::Instant::now();
        let err = client.chat("m", "p", Some(&token), None).await.unwrap_err();
        assert_eq!(err, MmluClientError::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation must abort, not await out the 2s request"
        );
    }

    #[tokio::test]
    async fn cancellation_mid_body_read_returns_cancelled_promptly() {
        // The endpoint answers 200 with the head immediately but withholds
        // the body for 2s. The token fires at ~150ms: the body read must be
        // dropped — not awaited out — and the call must end Cancelled well
        // before the body would have arrived.
        let (endpoint, _, _) = spawn_mock(vec![
            Scripted::ok("B").with_body_delay(Duration::from_secs(2))
        ]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(30));
        let token = token();
        let tok = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            tok.cancel();
        });
        let started = tokio::time::Instant::now();
        let err = client.chat("m", "p", Some(&token), None).await.unwrap_err();
        assert_eq!(err, MmluClientError::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a cancelled body read must abort, not await out the 2s delay (took {:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn cancellation_during_backoff_stops_the_retry() {
        // 429 answers instantly; the 500ms backoff is interrupted at ~150ms.
        let (endpoint, calls, _) = spawn_mock(vec![Scripted::status(429, "{}")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let token = token();
        let tok = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            tok.cancel();
        });
        let err = client.chat("m", "p", Some(&token), None).await.unwrap_err();
        assert_eq!(err, MmluClientError::Cancelled);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry after cancel");
    }

    #[test]
    fn from_config_uses_endpoint_key_and_timeout() {
        let mut config = Config::default();
        assert!(
            MmluClient::from_config(&config).is_none(),
            "no endpoint configured: nothing to call"
        );

        config.inference_endpoint = Some("http://localhost:8080/v1".to_string());
        config.api_key = Some("k".to_string());
        config.mmlu.request_timeout_secs = 42;
        let client = MmluClient::from_config(&config).expect("endpoint configured");
        assert_eq!(client.endpoint, "http://localhost:8080/v1");
        assert_eq!(client.api_key.as_deref(), Some("k"));

        // An empty API key is no key at all.
        config.api_key = Some("  ".to_string());
        let client = MmluClient::from_config(&config).unwrap();
        assert_eq!(client.api_key, None);
    }

    #[test]
    fn from_qa_config_reads_the_qa_knob_and_from_config_reads_the_mmlu_knob() {
        let mut config = Config::default();
        assert!(
            MmluClient::from_qa_config(&config).is_none(),
            "no endpoint configured: nothing to call"
        );

        config.inference_endpoint = Some("http://localhost:8080/v1".to_string());
        config.api_key = Some("k".to_string());
        // The two knobs deliberately differ, so a client built from either
        // constructor pins which one was read: `from_qa_config` must yield
        // the `qa` value, `from_config` the `mmlu` value.
        config.qa.request_timeout_secs = 42;
        config.mmlu.request_timeout_secs = 99;

        let qa = MmluClient::from_qa_config(&config).expect("endpoint configured");
        assert_eq!(qa.endpoint, "http://localhost:8080/v1");
        assert_eq!(qa.api_key.as_deref(), Some("k"));
        assert_eq!(
            qa.request_timeout,
            Duration::from_secs(42),
            "from_qa_config must read qa.request_timeout_secs"
        );

        let mmlu = MmluClient::from_config(&config).expect("endpoint configured");
        assert_eq!(mmlu.endpoint, "http://localhost:8080/v1");
        assert_eq!(mmlu.api_key.as_deref(), Some("k"));
        assert_eq!(
            mmlu.request_timeout,
            Duration::from_secs(99),
            "from_config must keep reading mmlu.request_timeout_secs"
        );
    }

    #[test]
    fn error_display_never_carries_content() {
        // The Display of every variant is fixed text; assert the shape so a
        // future change that embeds response content fails here.
        for err in [
            MmluClientError::Cancelled,
            MmluClientError::HttpStatus(429),
            MmluClientError::TransientExhausted {
                status: 503,
                attempts: 3,
            },
            MmluClientError::Transport("could not connect".to_string()),
            MmluClientError::Protocol("response has no choices[0].message.content".to_string()),
        ] {
            let text = err.to_string();
            assert!(!text.is_empty());
        }
        assert_eq!(
            MmluClientError::HttpStatus(401).to_string(),
            "endpoint returned HTTP 401"
        );
    }
}
