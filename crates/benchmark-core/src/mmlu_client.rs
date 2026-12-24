//! Direct OpenAI-compatible chat-completions client for MMLU runs.
//!
//! MMLU questions are answered by the model under test directly — no Docker
//! sandbox, no `AgentKind`/CLI adapter, no agent process. One question is one
//! `POST {inference_endpoint}/chat/completions` call; the caller grades the
//! reply with `benchmark_mmlu::parse_answer`.
//!
//! The client is deliberately small and leak-free:
//!
//! - It reads the endpoint and API key from [`Config`] (`inference_endpoint`,
//!   `api_key`) and its request timeout from the knob of the path that
//!   builds it: [`MmluClient::from_config`] reads `mmlu.request_timeout_secs`
//!   (MMLU runs), [`MmluClient::from_qa_config`] reads `qa.request_timeout_secs`
//!   (the GPQA/MMLU-Pro/AIME runs).
//! - QA requests stream (issue #43): `chat` sends `stream: true` and
//!   accumulates the SSE deltas (`choices[0].delta.content`) across `data:`
//!   lines until the `[DONE]` sentinel; an endpoint that ignores `stream`
//!   and answers a single JSON body (non-SSE `Content-Type`) keeps working
//!   through a fallback parse. QA clients carry a second timeout tier —
//!   `qa.idle_timeout_secs`: the request fails when no bytes arrive for
//!   that long, on top of the `qa.request_timeout_secs` total backstop.
//! - Streaming progress is injectable ([`MmluClient::chat_with_progress`],
//!   [`QaProgressEvent`]): the model's full output (reasoning and content
//!   deltas) plus counts and timings — never prompt text — so a session can
//!   surface live activity without leaking the benchmark prompt. Reasoning
//!   is observability only; it is never part of the graded reply.
//! - Requests are cancellation-token-aware: the token is checked before every
//!   attempt and raced against the in-flight send, the response body read —
//!   including MID-STREAM — and the retry backoff, so a cancelled session
//!   aborts the HTTP request instead of waiting out the timeout.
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

/// Live-progress events of a chat request (issue #43).
///
/// Emitted by [`MmluClient::chat_with_progress`] while the response
/// streams. [`QaProgressEvent::Reasoning`] and [`QaProgressEvent::Content`]
/// carry the model's output text as it arrives — the full output, reasoning
/// included, exactly as agent runs already stream theirs; the other events
/// carry counts and timings. Prompt text never appears in an event, so
/// sinks (session output, logs, the dashboard preview) can surface these
/// without leaking the benchmark prompt. Reasoning is observability only:
/// it is never part of the accumulated reply and never returned from
/// `chat`, so grading sees the answer only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QaProgressEvent {
    /// The first output delta of any kind arrived (content or reasoning —
    /// the first delta is what proves the stream is alive); `latency` is
    /// the wall time since the request started.
    FirstToken { latency: Duration },
    /// A reasoning delta of the model's output — a slice of
    /// `delta.reasoning_content` (or `reasoning`/`thinking`). Sinks append
    /// it verbatim exactly like [`QaProgressEvent::Content`]: the preview
    /// shows the model's full output, reasoning included. Reasoning is NOT
    /// part of the accumulated reply and is never returned from `chat` —
    /// grading sees the answer only.
    Reasoning(String),
    /// A content delta of the assistant's reply — a slice of
    /// `choices[0].delta.content`. Sinks append it verbatim to the output
    /// stream. Emitted once per SSE chunk carrying content; on the
    /// non-streaming JSON fallback path, emitted once with the whole reply
    /// just before [`QaProgressEvent::Done`].
    Content(String),
    /// Cumulative progress tokens: one per stream chunk that carried any
    /// output delta (content or reasoning). Emitted once per chunk — a sink
    /// that displays them should throttle with [`ProgressThrottle`].
    Tokens { total: u64 },
    /// The response completed. On the streaming path `tokens` is the
    /// cumulative count and `duration` the wall time since the request
    /// started; on the non-streaming JSON fallback (an endpoint that
    /// ignored `stream: true`) `tokens` is 0 — nothing streamed to count.
    Done { tokens: u64, duration: Duration },
}

/// Throttling policy for [`QaProgressEvent::Tokens`]: a sink emits a count
/// line when EITHER gate crosses — at least `min_interval` since the last
/// emission (or since the first-token anchor, when nothing has been emitted
/// yet), or at least `min_tokens` new tokens since the same reference point.
///
/// The time gate keeps a dashboard live during long reasoning phases (the
/// endpoint streams reasoning deltas continuously, so tokens keep arriving
/// even before the answer text starts); the token gate keeps a fast model
/// from flooding the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressThrottle {
    min_interval: Duration,
    min_tokens: u64,
}

impl ProgressThrottle {
    /// The QA default: one progress line per ~5s or ~256 tokens, whichever
    /// gate crosses first.
    pub fn qa_default() -> Self {
        Self {
            min_interval: Duration::from_secs(5),
            min_tokens: 256,
        }
    }

    /// A policy with explicit gates (for tests and callers with other
    /// cadences in mind).
    pub fn new(min_interval: Duration, min_tokens: u64) -> Self {
        Self {
            min_interval,
            min_tokens,
        }
    }

    /// Whether to emit now: `since_last` is the time since the last emitted
    /// count line (or the first-token anchor), `new_tokens` the tokens
    /// accumulated since that same reference point.
    pub fn should_emit(&self, since_last: Duration, new_tokens: u64) -> bool {
        since_last >= self.min_interval || new_tokens >= self.min_tokens
    }
}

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
    /// The idle-timeout tier (issue #43): when `Some`, an in-flight request
    /// fails if the endpoint sends no bytes for this long — liveness on top
    /// of the total `request_timeout` backstop. `None` for MMLU clients
    /// (seconds-scale requests; the total backstop alone is their budget).
    idle_timeout: Option<Duration>,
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
            // No idle tier: `new` is the plain total-backstop constructor
            // (MMLU runs and tests). QA runs go through `from_qa_config`,
            // which wires `qa.idle_timeout_secs`.
            idle_timeout: None,
            client,
        }
    }

    /// Build the MMLU client from the benchmark config. `None` when no
    /// inference endpoint is configured and none was detected at startup —
    /// MMLU runs have nothing to call then. The per-request timeout comes
    /// from `mmlu.request_timeout_secs`.
    pub fn from_config(config: &Config) -> Option<Self> {
        Self::from_config_with_timeouts(
            config,
            Duration::from_secs(config.mmlu.request_timeout_secs),
            // MMLU requests are seconds-scale: the total backstop alone is
            // their budget — issue #43's idle tier is QA-scoped.
            None,
        )
    }

    /// Build the client for the QA categories other than MMLU (GPQA,
    /// MMLU-Pro, AIME) from the benchmark config. `None` when no inference
    /// endpoint is configured and none was detected at startup. The total
    /// timeout comes from `qa.request_timeout_secs` — a budget of its own,
    /// since AIME CoT replies on reasoning models can run long — and the
    /// idle tier from `qa.idle_timeout_secs` (issue #43): a request fails
    /// when the endpoint sends no bytes for that long. Reasoning models can
    /// sit in prefill for minutes with zero bytes on the wire, and a stalled
    /// stream must not await out the whole total budget.
    pub fn from_qa_config(config: &Config) -> Option<Self> {
        Self::from_config_with_timeouts(
            config,
            Duration::from_secs(config.qa.request_timeout_secs),
            Some(Duration::from_secs(config.qa.idle_timeout_secs)),
        )
    }

    /// Shared endpoint/API-key handling for the two config constructors:
    /// `None` when no inference endpoint is configured, otherwise a client
    /// bounded by `request_timeout` (the total backstop) and, when given,
    /// `idle_timeout` (the liveness tier).
    fn from_config_with_timeouts(
        config: &Config,
        request_timeout: Duration,
        idle_timeout: Option<Duration>,
    ) -> Option<Self> {
        let endpoint = config.inference_endpoint.as_deref()?;
        let mut client = Self::new(endpoint, config.api_key.as_deref(), request_timeout);
        client.idle_timeout = idle_timeout;
        Some(client)
    }

    /// Send `prompt` to `model` and return the assistant's reply text, with
    /// no progress reporting — see [`Self::chat_with_progress`] for the
    /// streaming + progress path.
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
        self.chat_with_progress(model, prompt, cancellation, reasoning_effort, |_event| {})
            .await
    }

    /// Send `prompt` to `model` and return the assistant's reply text,
    /// reporting live progress through `on_progress`.
    ///
    /// # Streaming (issue #43)
    ///
    /// The request asks for a streamed response (`stream: true`) and
    /// accumulates the SSE `choices[0].delta.content` deltas across `data:`
    /// lines until the `[DONE]` sentinel. An endpoint that ignores
    /// `stream: true` and answers a single JSON body (non-SSE `Content-Type`)
    /// is parsed as a complete reply instead — the graceful fallback that
    /// keeps non-streaming endpoints working (see [`is_event_stream`]).
    ///
    /// `on_progress` receives [`QaProgressEvent`]s: first-token latency,
    /// cumulative token counts (emitted per chunk — throttle with
    /// [`ProgressThrottle`]), and completion. Events carry counts and
    /// timings only, never prompt or model text. Reasoning deltas
    /// (`reasoning_content` & friends) count toward liveness; their text is
    /// never stored, emitted, or returned.
    ///
    /// # Timeouts (issue #43)
    ///
    /// Two tiers: the client's `request_timeout` (reqwest) is the TOTAL
    /// backstop — connect, prefill, and the whole streamed body; `idle_timeout`
    /// (when the client carries one) fails the request when no bytes arrive
    /// for that long, so a dead connection is caught within minutes instead
    /// of awaiting out the total budget.
    ///
    /// # Cancellation
    ///
    /// `cancellation`, when given, aborts the request, its response body
    /// read — including MID-STREAM — and the retry backoff the moment its
    /// token fires.
    ///
    /// # Retry semantics (issue #43)
    ///
    /// Transient failures (429, 5xx, connection errors) are retried up to
    /// [`MAX_ATTEMPTS`] times — but only because they all occur BEFORE the
    /// first content byte: statuses and connection errors resolve at the
    /// request level, before any body byte is consumed, so retrying them is
    /// transparent. A failure once the body is streaming CANNOT be retried —
    /// partial output has already been consumed and counted — so mid-stream
    /// failures (idle timeout, truncated stream, protocol errors,
    /// body-read errors) are surfaced as errors, never retried. A timed-out
    /// or non-retryable failure is returned as-is.
    ///
    /// `reasoning_effort`, when given, is added to the request body as the
    /// OpenAI-style `reasoning_effort` field (issue #44) — see [`Self::chat`]
    /// for the verbatim pass-through rationale.
    pub async fn chat_with_progress<F>(
        &self,
        model: &str,
        prompt: &str,
        cancellation: Option<&CancellationToken>,
        reasoning_effort: Option<&str>,
        mut on_progress: F,
    ) -> Result<String, MmluClientError>
    where
        F: FnMut(QaProgressEvent),
    {
        let url = format!("{}/chat/completions", self.endpoint);
        let start = std::time::Instant::now();
        let mut body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "temperature": 0.0,
            // Streamed so a reasoning model emits deltas instead of
            // buffering the whole completion behind one wall-clock timeout
            // (issue #43). An endpoint that ignores the flag answers JSON,
            // which `is_event_stream` routes to the fallback parse.
            "stream": true,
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
                        // Body phase from here on: every failure below is
                        // surfaced, never retried — partial output may
                        // already be consumed (retry-semantics note above).
                        if is_event_stream(&response) {
                            return parse_chat_completion_stream(
                                response,
                                self.idle_timeout,
                                cancellation,
                                start,
                                &mut on_progress,
                            )
                            .await;
                        }
                        return parse_chat_completion(
                            response,
                            self.idle_timeout,
                            cancellation,
                            start,
                            &mut on_progress,
                        )
                        .await;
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

/// Whether a 200 response is an SSE stream (`Content-Type:
/// text/event-stream`, with or without parameters). The choice between the
/// streaming parse and the single-JSON parse is made on the Content-Type
/// alone: an endpoint that ignores `stream: true` and answers JSON keeps
/// working — issue #43's graceful fallback.
fn is_event_stream(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|mime| {
            mime.split(';')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("text/event-stream"))
        })
}

/// A fixed, content-free description of an idle-timeout failure: the
/// configured budget, no response content (issue #43's liveness tier).
fn idle_timeout_error(idle_timeout: Duration) -> MmluClientError {
    MmluClientError::Transport(format!(
        "the inference endpoint sent no data for {}s (idle timeout)",
        idle_timeout.as_secs()
    ))
}

/// A fixed, content-free description of a body-read failure.
fn body_transport_error(e: reqwest::Error) -> MmluClientError {
    MmluClientError::Transport(classify_send_error(&e.without_url()))
}

/// Read the next chunk of an in-flight response body into `out`, under both
/// timeout tiers and the cancellation race:
///
/// - `idle_timeout` (the liveness tier, issue #43): when `Some(d)`, the read
///   fails with a content-free transport error when no bytes arrive for `d`.
///   The client's total `request_timeout` backstop applies underneath —
///   reqwest enforces it across the whole body read.
/// - `cancellation`: the read — and with it the connection — is dropped the
///   moment the token fires, so a cancelled session aborts a MID-STREAM
///   response exactly as it aborts a delayed body (the pre-streaming race
///   this extends; see the send race for the request head).
///
/// Returns `false` at end of stream. A body-read failure classifies as a
/// transport failure exactly as the buffered read did before.
async fn next_chunk_into(
    response: &mut reqwest::Response,
    idle_timeout: Option<Duration>,
    cancellation: Option<&CancellationToken>,
    out: &mut Vec<u8>,
) -> Result<bool, MmluClientError> {
    match (idle_timeout, cancellation) {
        (None, None) => match response.chunk().await.map_err(body_transport_error)? {
            Some(data) => {
                out.extend_from_slice(&data);
                Ok(true)
            }
            None => Ok(false),
        },
        (Some(idle), None) => {
            let chunk = tokio::time::timeout(idle, response.chunk())
                .await
                .map_err(|_elapsed| idle_timeout_error(idle))?
                .map_err(body_transport_error)?;
            match chunk {
                Some(data) => {
                    out.extend_from_slice(&data);
                    Ok(true)
                }
                None => Ok(false),
            }
        }
        (None, Some(token)) => tokio::select! {
            chunk = response.chunk() => match chunk.map_err(body_transport_error)? {
                Some(data) => {
                    out.extend_from_slice(&data);
                    Ok(true)
                }
                None => Ok(false),
            },
            _ = poll_cancellation(token) => Err(MmluClientError::Cancelled),
        },
        (Some(idle), Some(token)) => tokio::select! {
            read = tokio::time::timeout(idle, response.chunk()) => {
                let chunk = read
                    .map_err(|_elapsed| idle_timeout_error(idle))?
                    .map_err(body_transport_error)?;
                match chunk {
                    Some(data) => {
                        out.extend_from_slice(&data);
                        Ok(true)
                    }
                    None => Ok(false),
                }
            }
            _ = poll_cancellation(token) => Err(MmluClientError::Cancelled),
        },
    }
}

/// Read a whole (non-streaming) response body chunk-by-chunk, under the same
/// idle timeout and cancellation race as the streaming path.
async fn read_body(
    response: &mut reqwest::Response,
    idle_timeout: Option<Duration>,
    cancellation: Option<&CancellationToken>,
) -> Result<Vec<u8>, MmluClientError> {
    let mut out = Vec::new();
    while next_chunk_into(response, idle_timeout, cancellation, &mut out).await? {}
    Ok(out)
}

/// Accumulated state of one streaming response.
#[derive(Default)]
struct SseState {
    /// The assistant's reply: `choices[0].delta.content` deltas, in order.
    content: String,
    /// Progress tokens: one per chunk carrying any output delta (content or
    /// reasoning). Reasoning deltas count here for liveness; their text is
    /// emitted as `Reasoning` events but never stored in `content` or
    /// returned (grading sees the answer only).
    tokens: u64,
    /// Whether the first output delta has arrived (drives the FirstToken
    /// progress event).
    first_token: bool,
}

/// Consume one SSE line. `data:` lines carry the chunks; blank lines, SSE
/// comments (`:`-prefixed keep-alives), and other fields (`event:`, `id:`,
/// `retry:`) are ignored. `data: [DONE]` ends the stream.
///
/// A `data:` line that is neither the sentinel nor valid JSON is a protocol
/// failure: a stream that silently dropped chunks could grade a wrong
/// answer, so it fails loudly instead.
///
/// Content deltas are accumulated AND emitted as [`QaProgressEvent::Content`]
/// events; reasoning deltas (`reasoning_content`, `reasoning`, `thinking` —
/// the field names across OpenAI-compatible reasoning endpoints) are emitted
/// as [`QaProgressEvent::Reasoning`] events so the preview shows the model's
/// full output. Reasoning text is observability only: it is not accumulated
/// into the reply and never returned, so grading sees the answer only.
///
/// Returns `true` when the `[DONE]` sentinel was seen.
fn consume_sse_line(
    line: &str,
    state: &mut SseState,
    start: std::time::Instant,
    on_progress: &mut impl FnMut(QaProgressEvent),
) -> Result<bool, MmluClientError> {
    let text = line.trim();
    if text.is_empty() || text.starts_with(':') {
        return Ok(false);
    }
    let Some(data) = text.strip_prefix("data:") else {
        return Ok(false);
    };
    let data = data.trim();
    if data == "[DONE]" {
        return Ok(true);
    }
    if data.is_empty() {
        return Ok(false);
    }
    let value: serde_json::Value = serde_json::from_str(data).map_err(|e| {
        // serde_json's errors are structural ("expected value at line 1
        // column 5"), never body content.
        MmluClientError::Protocol(format!("stream chunk is not valid JSON: {e}"))
    })?;
    // No `choices[0].delta` (a usage-only chunk, say): nothing to count.
    let Some(delta) = value.pointer("/choices/0/delta") else {
        return Ok(false);
    };
    let content_text = delta
        .get("content")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    // Reasoning deltas: surfaced as Reasoning events so the preview shows
    // the model's full output (parity with the agent runs, which already
    // stream their reasoning). The text is NOT accumulated into the reply
    // and never returned — grading sees the answer only. The three field
    // names are alternatives; a chunk carries at most one in practice.
    let reasoning_text = ["reasoning_content", "reasoning", "thinking"]
        .into_iter()
        .filter_map(|field| {
            delta
                .get(field)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .next();
    if content_text.is_some() || reasoning_text.is_some() {
        if let Some(text) = content_text {
            state.content.push_str(text);
        }
        state.tokens += 1;
        if !state.first_token {
            state.first_token = true;
            on_progress(QaProgressEvent::FirstToken {
                latency: start.elapsed(),
            });
        }
        if let Some(text) = reasoning_text {
            on_progress(QaProgressEvent::Reasoning(text.to_string()));
        }
        if let Some(text) = content_text {
            on_progress(QaProgressEvent::Content(text.to_string()));
        }
        on_progress(QaProgressEvent::Tokens {
            total: state.tokens,
        });
    }
    Ok(false)
}

/// Accumulate a streamed chat completion: SSE `data:` lines are consumed
/// across chunk boundaries (a line may straddle chunks),
/// `choices[0].delta.content` deltas are concatenated, and the `[DONE]`
/// sentinel ends the stream. Progress (first token, content deltas, counts,
/// completion) goes to `on_progress` — content deltas carry the reply text;
/// reasoning text never does.
///
/// A stream that ends without `[DONE]` is a truncated response — a protocol
/// failure, never a silently-short answer. A complete stream whose content
/// is empty fails with the same protocol error the buffered parse uses
/// (`response has no choices[0].message.content`).
async fn parse_chat_completion_stream(
    mut response: reqwest::Response,
    idle_timeout: Option<Duration>,
    cancellation: Option<&CancellationToken>,
    start: std::time::Instant,
    on_progress: &mut impl FnMut(QaProgressEvent),
) -> Result<String, MmluClientError> {
    let mut state = SseState::default();
    let mut buf: Vec<u8> = Vec::new();
    let mut done = false;

    while !done {
        if !next_chunk_into(&mut response, idle_timeout, cancellation, &mut buf).await? {
            break; // EOF: a trailing line may still be pending, handled below.
        }
        // Consume every complete line; the trailing partial line stays in
        // `buf` for the next chunk. UTF-8 continuation bytes never equal
        // `\n` (0x0A), so a line cut at a newline is always whole characters.
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            done = consume_sse_line(
                &String::from_utf8_lossy(&line),
                &mut state,
                start,
                on_progress,
            )?;
            if done {
                break;
            }
        }
    }

    if !done && !buf.is_empty() {
        // EOF with a pending line (a server that closed without a trailing
        // newline): consume it — it may carry the last chunk or `[DONE]`.
        done = consume_sse_line(
            &String::from_utf8_lossy(&buf),
            &mut state,
            start,
            on_progress,
        )?;
    }

    if !done {
        return Err(MmluClientError::Protocol(
            "stream ended without a [DONE] sentinel".to_string(),
        ));
    }
    if state.content.is_empty() {
        return Err(MmluClientError::Protocol(
            "response has no choices[0].message.content".to_string(),
        ));
    }
    on_progress(QaProgressEvent::Done {
        tokens: state.tokens,
        duration: start.elapsed(),
    });
    Ok(state.content)
}

/// Extract the assistant's reply from a 200 chat-completions response whose
/// `Content-Type` is not `text/event-stream` — the endpoint ignored
/// `stream: true` and answered a single JSON body (the graceful fallback,
/// issue #43).
///
/// The body is read chunk-by-chunk under the same idle timeout and
/// cancellation race as the streaming path — a body withheld past the idle
/// budget fails exactly like a stalled stream, and a fired token aborts it
/// — then parsed as a complete chat completion.
///
/// The raw body is parsed but never logged: only the extracted string (which
/// the caller grades) or a content-free protocol error leaves this function.
async fn parse_chat_completion(
    mut response: reqwest::Response,
    idle_timeout: Option<Duration>,
    cancellation: Option<&CancellationToken>,
    start: std::time::Instant,
    on_progress: &mut impl FnMut(QaProgressEvent),
) -> Result<String, MmluClientError> {
    let bytes = read_body(&mut response, idle_timeout, cancellation).await?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
        // serde_json's errors are structural ("expected value at line 1
        // column 5"), never body content.
        MmluClientError::Protocol(format!("response is not valid JSON: {e}"))
    })?;
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            MmluClientError::Protocol("response has no choices[0].message.content".to_string())
        })?;
    // Reasoning, if the endpoint included it alongside the reply: surfaced
    // like the streaming path, so the preview shows the full output here too.
    let reasoning = [
        "/choices/0/message/reasoning_content",
        "/choices/0/message/reasoning",
        "/choices/0/message/thinking",
    ]
    .into_iter()
    .filter_map(|path| {
        value
            .pointer(path)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    })
    .next();
    if let Some(text) = reasoning {
        on_progress(QaProgressEvent::Reasoning(text.to_string()));
    }
    // The whole reply arrives at once: surface it as a single Content event
    // (the preview shows the answer on the fallback path too), then close.
    // Nothing streamed to count — Done carries tokens: 0.
    on_progress(QaProgressEvent::Content(content.clone()));
    on_progress(QaProgressEvent::Done {
        tokens: 0,
        duration: start.elapsed(),
    });
    Ok(content)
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
    /// answering (for timeout/cancellation tests), an optional delay
    /// between the response head and the body (delayed-body cancellation
    /// tests), and the response Content-Type (the streaming/fallback split
    /// keys on it — issue #43).
    #[derive(Clone)]
    struct Scripted {
        status: u16,
        body: String,
        content_type: String,
        delay: Option<Duration>,
        body_delay: Option<Duration>,
        /// When non-empty, the body is written as these fragments instead of
        /// the single `body` write — each fragment optionally preceded by a
        /// stall delay and flushed as written: SSE streaming and
        /// mid-stream-stall tests (issue #43).
        sse_parts: Vec<(Option<Duration>, String)>,
    }

    impl Scripted {
        fn ok(content: &str) -> Self {
            Self {
                status: 200,
                body: serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": content}}]
                })
                .to_string(),
                content_type: "application/json".to_string(),
                delay: None,
                body_delay: None,
                sse_parts: Vec::new(),
            }
        }
        fn status(status: u16, body: &str) -> Self {
            Self {
                status,
                body: body.to_string(),
                content_type: "application/json".to_string(),
                delay: None,
                body_delay: None,
                sse_parts: Vec::new(),
            }
        }
        /// An SSE endpoint answer (issue #43): `Content-Type:
        /// text/event-stream`, no Content-Length (the body ends at stream
        /// close), and the body written fragment-by-fragment — each
        /// fragment optionally preceded by a delay (a stalled-stream test),
        /// flushed as it is written.
        fn sse(parts: Vec<(Option<Duration>, &str)>) -> Self {
            let body = parts.iter().map(|(_, p)| *p).collect::<String>();
            Self {
                status: 200,
                body,
                content_type: "text/event-stream".to_string(),
                delay: None,
                body_delay: None,
                sse_parts: parts
                    .into_iter()
                    .map(|(delay, part)| (delay, part.to_string()))
                    .collect(),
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
        /// Override the response Content-Type (the default is
        /// `application/json`; the fallback parse keys on it).
        fn with_content_type(mut self, content_type: &str) -> Self {
            self.content_type = content_type.to_string();
            self
        }
    }

    /// One SSE `data:` line carrying a JSON chunk.
    fn sse_chunk(value: &serde_json::Value) -> String {
        format!("data: {value}\n\n")
    }

    /// An SSE chunk carrying a content delta.
    fn sse_content(text: &str) -> String {
        sse_chunk(&serde_json::json!({"choices": [{"delta": {"content": text}}]}))
    }

    /// An SSE chunk carrying a reasoning delta (the `reasoning_content`
    /// field name across OpenAI-compatible reasoning endpoints).
    fn sse_reasoning(text: &str) -> String {
        sse_chunk(&serde_json::json!({"choices": [{"delta": {"reasoning_content": text}}]}))
    }

    /// The SSE end-of-stream sentinel.
    const SSE_DONE: &str = "data: [DONE]\n\n";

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
                    let head = if response.sse_parts.is_empty() {
                        format!(
                            "HTTP/1.1 {} {}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            response.status,
                            reason,
                            response.content_type,
                            response.body.len(),
                        )
                    } else {
                        // SSE answers stream without a Content-Length: the
                        // body ends at stream close (issue #43).
                        format!(
                            "HTTP/1.1 {} {}\r\ncontent-type: {}\r\nconnection: close\r\n\r\n",
                            response.status, reason, response.content_type,
                        )
                    };
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.flush();
                    // Delayed-body scripts answer the head first and hold the
                    // body: the request completes, the body read stalls.
                    if let Some(delay) = response.body_delay {
                        std::thread::sleep(delay);
                    }
                    if response.sse_parts.is_empty() {
                        let _ = stream.write_all(response.body.as_bytes());
                        let _ = stream.flush();
                    } else {
                        // Fragmented SSE body: each part flushed as written,
                        // each optionally preceded by a stall delay — a
                        // stalled part is a stream that went quiet mid-flight
                        // (the idle-timeout test).
                        for (delay, part) in &response.sse_parts {
                            if let Some(delay) = delay {
                                std::thread::sleep(*delay);
                            }
                            let _ = stream.write_all(part.as_bytes());
                            let _ = stream.flush();
                        }
                    }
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
        // QA requests stream (issue #43); non-streaming endpoints fall
        // back through the Content-Type check.
        assert_eq!(body["stream"], true);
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
        // Streamed since issue #43; the reasoning-effort field is orthogonal.
        assert_eq!(body["stream"], true);
    }

    /// Issue #44: with no reasoning-effort selection the body is byte-
    /// identical to a request from before the field existed — exactly the
    /// historical key set, no `reasoning_effort`.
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
        config.qa.idle_timeout_secs = 7;
        config.mmlu.request_timeout_secs = 99;

        let qa = MmluClient::from_qa_config(&config).expect("endpoint configured");
        assert_eq!(qa.endpoint, "http://localhost:8080/v1");
        assert_eq!(qa.api_key.as_deref(), Some("k"));
        assert_eq!(
            qa.request_timeout,
            Duration::from_secs(42),
            "from_qa_config must read qa.request_timeout_secs"
        );
        assert_eq!(
            qa.idle_timeout,
            Some(Duration::from_secs(7)),
            "from_qa_config must wire the qa.idle_timeout_secs liveness tier"
        );

        let mmlu = MmluClient::from_config(&config).expect("endpoint configured");
        assert_eq!(mmlu.endpoint, "http://localhost:8080/v1");
        assert_eq!(mmlu.api_key.as_deref(), Some("k"));
        assert_eq!(
            mmlu.request_timeout,
            Duration::from_secs(99),
            "from_config must keep reading mmlu.request_timeout_secs"
        );
        assert_eq!(
            mmlu.idle_timeout, None,
            "MMLU keeps the total backstop alone — the idle tier is QA-scoped"
        );
    }

    #[test]
    fn from_qa_config_defaults_the_idle_tier_to_the_config_default() {
        let config = Config {
            inference_endpoint: Some("http://localhost:8080/v1".to_string()),
            ..Config::default()
        };
        let client = MmluClient::from_qa_config(&config).expect("endpoint configured");
        assert_eq!(
            client.idle_timeout,
            Some(Duration::from_secs(300)),
            "the idle tier defaults to qa.idle_timeout_secs = 300"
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

    // ------------------------------------------------------------------
    // Streaming (issue #43): SSE accumulation, the JSON fallback, the
    // two timeout tiers, retry/cancellation semantics, progress events.
    // ------------------------------------------------------------------

    /// A QA client against a mock endpoint with both timeout tiers set
    /// explicitly (issue #43): `total_secs` the backstop, `idle_secs` the
    /// liveness tier — built through `from_qa_config`, so the knob wiring
    /// itself is under test.
    fn qa_client(endpoint: &str, total_secs: u64, idle_secs: u64) -> MmluClient {
        let config = Config {
            inference_endpoint: Some(endpoint.to_string()),
            qa: benchmark_types::config::QaConfig {
                request_timeout_secs: total_secs,
                idle_timeout_secs: idle_secs,
            },
            ..Config::default()
        };
        MmluClient::from_qa_config(&config).expect("endpoint configured")
    }

    #[tokio::test]
    async fn streaming_response_accumulates_content_across_chunks() {
        let (endpoint, calls, received) = spawn_mock(vec![Scripted::sse(vec![
            (None, &sse_content("The ")),
            (None, &sse_content("answer ")),
            (None, &sse_content("is (B)")),
            (None, SSE_DONE),
        ])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));

        let reply = client
            .chat("m", "p", None, None)
            .await
            .expect("streamed reply");
        assert_eq!(reply, "The answer is (B)");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The request asks for a streamed response (issue #43).
        let req = received.lock().unwrap().remove(0);
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["stream"], true);
    }

    #[tokio::test]
    async fn done_sentinel_ends_the_stream_ignoring_later_bytes() {
        // Bytes after [DONE] must be ignored: the stream is complete there.
        let (endpoint, _, _) = spawn_mock(vec![Scripted::sse(vec![
            (None, &sse_content("B")),
            (None, SSE_DONE),
            (None, &sse_content("TRUNCATED-MUST-NOT-APPEAR")),
        ])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let reply = client
            .chat("m", "p", None, None)
            .await
            .expect("streamed reply");
        assert_eq!(reply, "B");
    }

    #[tokio::test]
    async fn sse_comments_and_blank_lines_are_ignored() {
        let (endpoint, _, _) = spawn_mock(vec![Scripted::sse(vec![
            (None, ": keep-alive\n\n"),
            (None, &sse_content("B")),
            (None, "\n"),
            (None, SSE_DONE),
        ])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let reply = client
            .chat("m", "p", None, None)
            .await
            .expect("streamed reply");
        assert_eq!(reply, "B");
    }

    #[tokio::test]
    async fn json_body_is_parsed_when_content_type_is_not_sse() {
        // The graceful fallback keys on the Content-Type alone (issue #43):
        // an endpoint that answers JSON — whatever the content type — is
        // parsed as a complete chat completion.
        let (endpoint, _, _) = spawn_mock(vec![Scripted::ok("B").with_content_type("text/plain")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let reply = client
            .chat("m", "p", None, None)
            .await
            .expect("fallback reply");
        assert_eq!(reply, "B");
    }

    #[tokio::test]
    async fn idle_timeout_fails_a_stream_stalled_mid_stream() {
        // The endpoint answers the head and the first chunk, then stalls 30s
        // with zero bytes on the wire. The 1s idle tier must fire long
        // before the stall ends (issue #43).
        let (endpoint, calls, _) = spawn_mock(vec![Scripted::sse(vec![
            (None, &sse_content("B")),
            (Some(Duration::from_secs(30)), SSE_DONE),
        ])]);
        let client = qa_client(&endpoint, 60, 1);
        let started = std::time::Instant::now();
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        match err {
            MmluClientError::Transport(msg) => {
                assert!(msg.contains("idle timeout"), "got: {msg}");
            }
            other => panic!("expected Transport(idle), got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the idle tier must fire within seconds, not await the 30s stall"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "an idle timeout is a mid-stream failure: not retried"
        );
    }

    #[tokio::test]
    async fn idle_timeout_fails_a_json_body_withheld_past_the_idle_budget() {
        // The fallback path is under the same liveness tier: a body withheld
        // past the idle budget fails exactly like a stalled stream.
        let (endpoint, calls, _) = spawn_mock(vec![
            Scripted::ok("B").with_body_delay(Duration::from_secs(30))
        ]);
        let client = qa_client(&endpoint, 60, 1);
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        match err {
            MmluClientError::Transport(msg) => {
                assert!(msg.contains("idle timeout"), "got: {msg}");
            }
            other => panic!("expected Transport(idle), got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn truncated_stream_without_done_is_a_protocol_failure_and_not_retried() {
        // The stream starts (bytes flow) then dies without [DONE]: a
        // mid-stream failure — surfaced, never retried (issue #43).
        let (endpoint, calls, _) =
            spawn_mock(vec![Scripted::sse(vec![(None, &sse_content("The "))])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        match err {
            MmluClientError::Protocol(msg) => {
                assert!(msg.contains("[DONE]"), "got: {msg}");
            }
            other => panic!("expected Protocol, got {other:?}"),
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a mid-stream failure is not retried"
        );
    }

    #[tokio::test]
    async fn malformed_sse_chunk_is_a_protocol_failure_and_not_retried() {
        let (endpoint, calls, _) =
            spawn_mock(vec![Scripted::sse(vec![(None, "data: {not json}\n\n")])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        assert!(matches!(err, MmluClientError::Protocol(_)), "got {err:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a mid-stream failure is not retried"
        );
    }

    #[tokio::test]
    async fn cancellation_mid_stream_aborts_the_request() {
        // The endpoint streams a chunk every 300ms; the token fires at
        // ~150ms — mid-stream, between chunks. The request must abort, not
        // await out the ~900ms stream (issue #43).
        let (endpoint, _, _) = spawn_mock(vec![Scripted::sse(vec![
            (None, &sse_content("The ")),
            (Some(Duration::from_millis(300)), &sse_content("answer ")),
            (Some(Duration::from_millis(300)), &sse_content("is (B)")),
            (Some(Duration::from_millis(300)), SSE_DONE),
        ])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(30));
        let token = token();
        let tok = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            tok.cancel();
        });
        let started = std::time::Instant::now();
        let err = client.chat("m", "p", Some(&token), None).await.unwrap_err();
        assert_eq!(err, MmluClientError::Cancelled);
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "cancellation must abort mid-stream, not await the rest (took {:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn empty_content_after_a_complete_stream_is_a_protocol_failure() {
        // A complete stream ([DONE] seen) with no content delta at all:
        // the same protocol error the buffered parse fires (issue #43).
        let (endpoint, _, _) = spawn_mock(vec![Scripted::sse(vec![
            (
                None,
                &sse_chunk(&serde_json::json!({
                    "choices": [{"delta": {"role": "assistant"}}]
                })),
            ),
            (None, SSE_DONE),
        ])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let err = client.chat("m", "p", None, None).await.unwrap_err();
        assert!(
            matches!(
                err,
                MmluClientError::Protocol(ref msg)
                    if msg == "response has no choices[0].message.content"
            ),
            "got {err:?}"
        );

        // Empty content deltas count for nothing either.
        let (endpoint2, _, _) = spawn_mock(vec![Scripted::sse(vec![
            (None, &sse_content("")),
            (None, SSE_DONE),
        ])]);
        let client2 = MmluClient::new(&endpoint2, None, Duration::from_secs(5));
        let err2 = client2.chat("m", "p", None, None).await.unwrap_err();
        assert!(matches!(err2, MmluClientError::Protocol(_)), "got {err2:?}");
    }

    #[tokio::test]
    async fn progress_events_report_first_token_counts_and_done() {
        // Reasoning deltas surface as Reasoning events (the preview shows
        // the model's full output); the returned reply is still content
        // only — reasoning never reaches the graded answer.
        let (endpoint, _, _) = spawn_mock(vec![Scripted::sse(vec![
            (None, &sse_reasoning("SECRET-REASONING-TEXT")),
            (None, &sse_content("B")),
            (None, &sse_reasoning("MORE-SECRET")),
            (None, SSE_DONE),
        ])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let mut events: Vec<QaProgressEvent> = Vec::new();
        let reply = client
            .chat_with_progress("m", "p", None, None, |event| events.push(event))
            .await
            .expect("streamed reply");
        assert_eq!(reply, "B", "reasoning text must never reach the reply");

        // Sequence: FirstToken → per-chunk Reasoning/Content → per-chunk
        // Tokens → Done.
        assert!(
            matches!(
                events.first(),
                Some(QaProgressEvent::FirstToken { latency }) if *latency < Duration::from_secs(5)
            ),
            "got {events:?}"
        );
        let content: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                QaProgressEvent::Content(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(
            content,
            vec![&"B".to_string()],
            "only the content delta surfaces, verbatim"
        );
        let totals: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                QaProgressEvent::Tokens { total } => Some(*total),
                _ => None,
            })
            .collect();
        assert_eq!(
            totals,
            vec![1, 2, 3],
            "reasoning deltas count toward liveness"
        );
        assert!(
            matches!(events.last(), Some(QaProgressEvent::Done { tokens: 3, .. })),
            "got {events:?}"
        );
        // Reasoning text surfaces verbatim as Reasoning events (it is
        // observability only — the reply above stays content-only).
        let reasoning: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                QaProgressEvent::Reasoning(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning,
            vec![
                &"SECRET-REASONING-TEXT".to_string(),
                &"MORE-SECRET".to_string()
            ],
            "reasoning text is surfaced verbatim"
        );
    }

    #[tokio::test]
    async fn content_deltas_are_emitted_in_order() {
        // Multiple content chunks (interleaved with a reasoning chunk) emit
        // one Content event each, in arrival order; the reasoning chunk
        // emits a Reasoning event, never a Content event.
        let (endpoint, _, _) = spawn_mock(vec![Scripted::sse(vec![
            (None, &sse_content("Hel")),
            (None, &sse_reasoning("SECRET-R")),
            (None, &sse_content("lo world")),
            (None, SSE_DONE),
        ])]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let mut events: Vec<QaProgressEvent> = Vec::new();
        let reply = client
            .chat_with_progress("m", "p", None, None, |event| events.push(event))
            .await
            .expect("streamed reply");
        assert_eq!(reply, "Hello world");
        let content: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                QaProgressEvent::Content(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            content,
            vec!["Hel".to_string(), "lo world".to_string()],
            "content deltas arrive in order"
        );
        let reasoning: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                QaProgressEvent::Reasoning(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning,
            vec!["SECRET-R".to_string()],
            "the reasoning chunk surfaces as a Reasoning event"
        );
    }

    #[tokio::test]
    async fn json_fallback_surfaces_the_whole_reply() {
        // The fallback path (endpoint ignored `stream: true`) emits the
        // complete reply as a single Content event before Done, so the
        // preview shows the answer there too.
        let (endpoint, _, _) = spawn_mock(vec![Scripted::ok("Answer: C")]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let mut events: Vec<QaProgressEvent> = Vec::new();
        let reply = client
            .chat_with_progress("m", "p", None, None, |event| events.push(event))
            .await
            .expect("fallback reply");
        assert_eq!(reply, "Answer: C");
        assert_eq!(events.len(), 2, "got {events:?}");
        assert!(
            matches!(&events[0], QaProgressEvent::Content(text) if text == "Answer: C"),
            "got {events:?}"
        );
        assert!(
            matches!(&events[1], QaProgressEvent::Done { tokens, .. } if *tokens == 0),
            "got {events:?}"
        );
    }

    #[tokio::test]
    async fn json_fallback_surfaces_reasoning_too() {
        // A fallback reply that carries reasoning alongside the answer shows
        // both: the Reasoning event first, then the whole Content.
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "The hidden deliberation",
                    "content": "Answer: C"
                }
            }]
        })
        .to_string();
        let (endpoint, _, _) = spawn_mock(vec![Scripted::status(200, &body)]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let mut events: Vec<QaProgressEvent> = Vec::new();
        let reply = client
            .chat_with_progress("m", "p", None, None, |event| events.push(event))
            .await
            .expect("fallback reply");
        assert_eq!(reply, "Answer: C", "reasoning is never part of the reply");
        assert_eq!(events.len(), 3, "got {events:?}");
        assert!(
            matches!(&events[0], QaProgressEvent::Reasoning(t) if t == "The hidden deliberation"),
            "got {events:?}"
        );
        assert!(
            matches!(&events[1], QaProgressEvent::Content(t) if t == "Answer: C"),
            "got {events:?}"
        );
        assert!(
            matches!(&events[2], QaProgressEvent::Done { tokens, .. } if *tokens == 0),
            "got {events:?}"
        );
    }

    #[tokio::test]
    async fn retries_a_429_before_the_first_byte_then_streams() {
        // The retry happens at the status level — before any body byte —
        // so it stays transparent with streaming (issue #43).
        let (endpoint, calls, _) = spawn_mock(vec![
            Scripted::status(429, r#"{"error":"rate limited"}"#),
            Scripted::sse(vec![(None, &sse_content("B")), (None, SSE_DONE)]),
        ]);
        let client = MmluClient::new(&endpoint, None, Duration::from_secs(5));
        let reply = client
            .chat("m", "p", None, None)
            .await
            .expect("retries past 429");
        assert_eq!(reply, "B");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn progress_throttle_gates() {
        let throttle = ProgressThrottle::new(Duration::from_secs(5), 256);
        // Neither gate crossed: silent.
        assert!(!throttle.should_emit(Duration::from_secs(1), 10));
        // The time gate: five quiet seconds of reasoning deltas still earn
        // a liveness line.
        assert!(throttle.should_emit(Duration::from_secs(5), 10));
        // The token gate: a fast burst earns a count line without waiting.
        assert!(throttle.should_emit(Duration::from_secs(0), 256));
        // The QA default is the documented 5s/256 pair.
        let default = ProgressThrottle::qa_default();
        assert!(!default.should_emit(Duration::from_secs(4), 255));
        assert!(default.should_emit(Duration::from_secs(5), 255));
        assert!(default.should_emit(Duration::from_secs(0), 256));
    }
}
