//! Provider layer: OpenAI-compatible chat calls with streaming + LiteLLM
//! telemetry extraction (exact per-call cost, served backend, fallbacks).

use crate::config::{Auth, Provider, DEFAULT_ACCOUNT_ID};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::time::{timeout, Instant};

static TEMPERATURE_REJECTIONS: OnceLock<Mutex<std::collections::HashSet<(String, String)>>> =
    OnceLock::new();
static TOKEN_PARAMETER_OVERRIDES: OnceLock<Mutex<HashMap<(String, String), bool>>> =
    OnceLock::new();
static COMPATIBILITY_RETRIES: OnceLock<Mutex<std::collections::HashSet<(String, String, String)>>> =
    OnceLock::new();

/// Whether a provider/model pair accepts a temperature field.
pub fn model_accepts_temperature(provider_kind: &str, model_id: &str) -> bool {
    let model = model_id.to_ascii_lowercase();
    if provider_kind == "anthropic" {
        let Some(rest) = model.strip_prefix("claude-") else {
            return true;
        };
        let Some(rest) = ["opus-", "sonnet-", "haiku-", "fable-"]
            .iter()
            .find_map(|p| rest.strip_prefix(p))
        else {
            return true;
        };
        // Version segments are one or two digits; an 8-digit segment is a
        // date suffix (claude-sonnet-4-20250514), not a minor version.
        let mut segs = rest.split('-');
        let Some(major) = segs.next().and_then(|p| p.parse::<u32>().ok()) else {
            return true;
        };
        let minor = segs
            .next()
            .filter(|p| p.len() <= 2)
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(0);
        return !(major >= 5 || (major == 4 && minor >= 6));
    }
    if matches!(
        provider_kind,
        "openai-chat" | "openai-responses" | "azure-openai" | "custom"
    ) {
        let m = model.strip_prefix("openai/").unwrap_or(&model);
        if ["o1", "o3", "o4"].iter().any(|p| {
            m == *p
                || m.strip_prefix(p)
                    .is_some_and(|s| s.starts_with('-') || s.starts_with('_'))
        }) {
            return false;
        }
        if gpt_5_plus_rest(m).is_some_and(|rest| !rest.starts_with("-chat")) {
            return false;
        }
    }
    true
}

/// The part of a `gpt-5`/`gpt-6` family id after the major version, when it
/// is a real version boundary: empty, `-sol`, `_x`, or a dotted minor such as
/// `.1-mini`. `gpt-50` and `gpt-4.1` are not in the family.
fn gpt_5_plus_rest(m: &str) -> Option<&str> {
    let rest = m
        .strip_prefix("gpt-")
        .and_then(|s| s.strip_prefix('5').or_else(|| s.strip_prefix('6')))?;
    let versioned = rest.is_empty()
        || rest.starts_with('-')
        || rest.starts_with('_')
        || rest
            .strip_prefix('.')
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
    versioned.then_some(rest)
}

/// A 400 body that rejects a request parameter outright, as opposed to
/// complaining about its value (for example a temperature out of range).
fn is_parameter_rejection(lower: &str) -> bool {
    [
        "unsupported",
        "not supported",
        "not permitted",
        "does not support",
        "deprecated",
        "only the default",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Whether OpenAI-style requests for this provider/model currently send
/// `max_completion_tokens` (true) or `max_tokens` (false): a learned override
/// wins over the static model rule, and applies to every provider kind that
/// speaks the chat-completions wire (an OpenAI-compatible `custom` gateway
/// learns it too). The static rule only covers the OpenAI kinds.
fn token_param_is_completion(provider_id: &str, model_id: &str, openai_kind: bool) -> bool {
    TOKEN_PARAMETER_OVERRIDES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(&(provider_id.to_string(), model_id.to_string()))
        .copied()
        .unwrap_or_else(|| openai_kind && uses_completion_tokens(model_id))
}

/// Model-only version of the compatibility check for provider-neutral probes.
pub fn model_id_accepts_temperature(model_id: &str) -> bool {
    model_accepts_temperature("anthropic", model_id)
        && model_accepts_temperature("openai-chat", model_id)
}

#[cfg(test)]
mod reliability_deadline_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn delayed_server(
        header_delay: u64,
        body_delay: u64,
        first: &str,
        last: &str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let first = first.to_owned();
        let last = last.to_owned();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&buf[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let len: usize = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .unwrap_or("0")
                        .trim()
                        .parse()
                        .unwrap();
                    if request.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(header_delay)).await;
            let header = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", first.len() + last.len());
            if socket.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            if socket.write_all(first.as_bytes()).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(body_delay)).await;
            let _ = socket.write_all(last.as_bytes()).await;
        });
        (uri, task)
    }

    fn fixture(uri: &str, total_ms: u64, idle_ms: u64) -> (OpenAiProvider, ChatRequest) {
        fixture_kind(uri, total_ms, idle_ms, "openai-chat")
    }

    fn fixture_kind(
        uri: &str,
        total_ms: u64,
        idle_ms: u64,
        kind: &str,
    ) -> (OpenAiProvider, ChatRequest) {
        let config = Provider {
            model_aliases: Vec::new(),
            id: "deadline-test".into(),
            engine_provider_ref: None,
            base_url: uri.into(),
            kind: kind.into(),
            auth: Auth::None,
            paid: false,
            billing: crate::BillingMode::Metered,
            subscription: None,
            serves: vec![],
            azure_api_version: None,
            max_context_tokens: None,
            overload_backoff_min_s: None,
            first_token_timeout_s: None,
            stream: None,
            rate_limit_group: None,
            max_concurrent: None,
            max_requests_per_minute: None,
        };
        let mut p = OpenAiProvider::new(&config).unwrap();
        p.request_timeout = Duration::from_millis(total_ms);
        p.idle_timeout = Duration::from_millis(idle_ms);
        let request = ChatRequest {
            model: "model".into(),
            messages: vec![crate::Message::new("user", "review")],
            max_tokens: 32,
            temperature: None,
            stream: true,
            show_reasoning: false,
            reasoning_effort: None,
            top_p: None,
            top_k: None,
            presence_penalty: None,
            chat_template_kwargs: None,
            response_format: None,
        };
        (p, request)
    }

    const DELTA: &str =
        "data: {\"model\":\"model\",\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n";
    const REASONING_DELTA: &str =
        "data: {\"model\":\"model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n";
    const DONE: &str = "data: [DONE]\n\n";

    #[test]
    fn cut_off_nonempty_chat_completion_is_not_success() {
        let choice: super::CompletionChoice = serde_json::from_str(
            r#"{"message":{"content":"{\"verdict\":\"approve\"}"},"finish_reason":"length"}"#,
        )
        .unwrap();
        assert!(!choice.has_meaningful_message());
    }

    #[tokio::test]
    async fn provider_retries_once_without_rejected_temperature() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                loop {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                        let len = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .unwrap()
                            .trim()
                            .parse::<usize>()
                            .unwrap();
                        if data.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let end = data.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let headers = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                let len = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse::<usize>()
                    .unwrap();
                let request: serde_json::Value =
                    serde_json::from_slice(&data[end + 4..end + 4 + len]).unwrap();
                tx.send(request).await.unwrap();
                let (status, body) = if attempt == 0 {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"temperature is unsupported"}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#,
                    )
                };
                let response = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let (provider, mut request) = fixture(&uri, 5000, 5000);
        request.model = "retry-temperature-test".into();
        request.temperature = Some(0.1);
        request.stream = false;
        let result = provider.stream_chat(&request, None).await.unwrap();
        assert_eq!(result.content, "ok");
        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert!((first["temperature"].as_f64().unwrap() - 0.1).abs() < 1e-6);
        assert!(second.get("temperature").is_none());
        server.await.unwrap();
    }

    /// A per-model budget must move THIS call's deadline and nothing else: the
    /// cached client another model on the same provider uses keeps its own
    /// budget. Measured 2026-10-21: MiniMax-M3 needed more than the 120s
    /// default on a ~650-line review chunk, and its fast panel neighbours must
    /// not have inherited that budget.
    #[test]
    fn per_model_budget_retimes_a_copy_and_leaves_the_shared_client_alone() {
        let (shared, _request) = fixture("http://127.0.0.1:1/v1", 1000, 50);
        let slow = shared
            .with_request_timeout_s(600)
            .expect("a positive per-model budget must be accepted");
        assert_eq!(
            slow.request_timeout(),
            Duration::from_secs(600),
            "the per-model copy must carry the model's own budget"
        );
        assert_eq!(
            shared.request_timeout(),
            Duration::from_millis(1000),
            "the shared client other models on this provider use must be untouched"
        );
        assert!(shared
            .with_request_timeout_s(0)
            .err()
            .expect("a zero budget must be rejected")
            .to_string()
            .contains("greater than zero"));
    }

    /// D5.8: `OpenAiProvider::new` must not build a `reqwest::Client` per
    /// dispatch. Two providers on the same base URL share one pooled client
    /// (same `ClientKey`), so a second call reuses the keep-alive connection
    /// instead of paying a fresh TCP + TLS handshake; a provider on a
    /// different base URL gets a different one.
    #[test]
    fn providers_sharing_a_base_url_share_one_pooled_client() {
        let (first, _) = fixture("http://127.0.0.1:1/v1", 1000, 50);
        let (second, _) = fixture("http://127.0.0.1:1/v1", 1000, 50);
        let (elsewhere, _) = fixture("http://127.0.0.1:2/v1", 1000, 50);
        assert!(
            first.client_key().same_as(second.client_key()),
            "two dispatches to the same base URL must share one pooled client"
        );
        assert!(
            !first.client_key().same_as(elsewhere.client_key()),
            "different base URLs must not share a connection pool"
        );
        // A per-model retime returns a CLONE of the same handle, so it keeps
        // using the shared pool (only the deadline moves).
        let retimed = first.with_request_timeout_s(600).expect("positive");
        assert!(retimed.client_key().same_as(first.client_key()));
    }

    #[tokio::test]
    async fn second_dispatch_reuses_the_first_connection() {
        // Count accepted TCP connections. With a per-dispatch client each call
        // opens its own; with the process-wide pool the second reuses the
        // keep-alive socket.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    loop {
                        let mut buf = [0u8; 1024];
                        let n = match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                                      content-length: 2\r\n\r\n[]",
                                )
                                .await;
                        }
                    }
                });
            }
        });

        let (first, _) = fixture(&uri, 5000, 5000);
        let _ = first.list_models().await.expect("first /models");
        let (second, _) = fixture(&uri, 5000, 5000);
        let _ = second.list_models().await.expect("second /models");

        server.abort();
        let _ = server.await;
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second call must reuse the first one's connection, not open another"
        );
    }

    /// D5.8: the pool must hand out ONE client per base URL, not build a
    /// second one under a concurrent first use. Drive many `OpenAiProvider::new`
    /// calls from several runtime threads at a cold URL and assert they all
    /// observe the same identity: the pool builds under its lock, so nothing
    /// can slip past the emptiness check and construct a private client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_construction_shares_one_client_per_base_url() {
        let uri = "http://127.0.0.1:9/v1"; // never dialed; only client identity
        let started = std::sync::Arc::new(tokio::sync::Barrier::new(32));
        let mut tasks = Vec::new();
        for _ in 0..32 {
            let started = started.clone();
            tasks.push(tokio::spawn(async move {
                started.wait().await;
                fixture(uri, 1000, 50).0.client_key().clone()
            }));
        }
        let mut keys = Vec::new();
        for task in tasks {
            keys.push(task.await.expect("constructor task"));
        }
        let first = keys.first().expect("at least one key").clone();
        assert!(
            keys.iter().all(|k| k.same_as(&first)),
            "concurrent construction for one base URL must yield one client"
        );
    }

    /// D5.8: the pool key is the TRIMMED base URL, so a config that spells the
    /// same gateway with and without a trailing slash still shares one client
    /// (and therefore one connection pool). Without the trim before keying,
    /// `…/v1` and `…/v1/` would each build a client.
    #[tokio::test]
    async fn trailing_slash_spellings_share_the_pooled_client() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    loop {
                        let mut buf = [0u8; 1024];
                        let n = match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                                      content-length: 2\r\n\r\n[]",
                                )
                                .await;
                        }
                    }
                });
            }
        });

        let (plain, _) = fixture(&uri, 5000, 5000);
        let (slashed, _) = fixture(&format!("{uri}/"), 5000, 5000);
        assert!(
            plain.client_key().same_as(slashed.client_key()),
            "base URLs differing only by a trailing slash must share one client"
        );
        let _ = plain.list_models().await.expect("first /models");
        let _ = slashed.list_models().await.expect("second /models");

        server.abort();
        let _ = server.await;
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second dispatch must reuse the first one's connection"
        );
    }

    #[tokio::test]
    async fn slow_prefill_gets_request_budget_not_stream_idle_budget() {
        let body = format!("{DELTA}{DONE}");
        let (uri, task) = delayed_server(0, 150, "", &body).await;
        let (p, request) = fixture(&uri, 1000, 50);
        let result = p.stream_chat(&request, None).await.unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.telemetry.response_model.as_deref(), Some("model"));
        task.await.unwrap();
    }

    /// A finished runtime must never hand its pooled connections to the next
    /// one: that is the `dispatch task is gone` / `runtime dropped the
    /// dispatch task` failure the provider loopback tests hit when two
    /// runtimes shared one `base_url` (wiremock recycles ports, so they do).
    ///
    /// Two runtimes on one base URL must get different pooled clients, while
    /// two providers inside ONE runtime keep sharing one (the pooling the
    /// change must not take away).
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_finished_runtime_never_hands_its_pools_to_the_next_one() {
        fn identity(uri: &str) -> ClientKey {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            let key =
                runtime.block_on(async move { fixture(uri, 1000, 50).0.client_key().clone() });
            drop(runtime); // its dispatch tasks die here
            key
        }

        let first = identity("http://127.0.0.1:1/v1");
        let second = identity("http://127.0.0.1:1/v1");
        assert!(
            !first.same_as(&second),
            "two runtimes on one base URL must not share a pooled client"
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let (a, b) = runtime.block_on(async {
            (
                fixture("http://127.0.0.1:2/v1", 1000, 50)
                    .0
                    .client_key()
                    .clone(),
                fixture("http://127.0.0.1:2/v1", 1000, 50)
                    .0
                    .client_key()
                    .clone(),
            )
        });
        assert!(
            a.same_as(&b),
            "within one runtime one base URL must still share one pooled client"
        );
    }

    #[tokio::test]
    async fn header_latency_cannot_restart_overall_request_budget() {
        let body = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
        let (uri, task) = delayed_server(150, 180, "", body).await;
        let (p, mut request) = fixture(&uri, 250, 1000);
        request.stream = false;
        let error = p.stream_chat(&request, None).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout);
        assert!(!error.emitted);
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn total_deadline_preserves_emitted_no_replay_flag() {
        let (uri, task) = delayed_server(0, 1000, DELTA, DONE).await;
        let (p, request) = fixture(&uri, 150, 1000);
        let mut sink = Vec::new();
        let error = p.stream_chat(&request, Some(&mut sink)).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout);
        assert!(error.emitted);
        assert!(!error.retryable());
        assert_eq!(sink, b"hello");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn generated_answer_still_has_idle_stall_guard() {
        let (uri, task) = delayed_server(0, 1000, DELTA, DONE).await;
        let (p, request) = fixture(&uri, 2000, 100);
        let mut sink = Vec::new();
        let error = p.stream_chat(&request, Some(&mut sink)).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout);
        assert!(error.message.contains("stream stalled"));
        assert!(error.emitted);
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn reasoning_only_stream_still_has_idle_stall_guard() {
        // A reasoning model that emits only `reasoning_content` (never answer
        // content) and then goes silent must trip the *idle* guard, not ride
        // the much longer overall request budget. `first` is a reasoning-only
        // delta; the terminal frame is delayed far past the idle budget while
        // the overall budget stays generous.
        let (uri, task) = delayed_server(0, 1000, REASONING_DELTA, DONE).await;
        let (p, request) = fixture(&uri, 5000, 100);
        let mut sink = Vec::new();
        let error = p.stream_chat(&request, Some(&mut sink)).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout);
        assert!(error.message.contains("stream stalled"));
        // No answer bytes reached the sink: the stall fired on reasoning alone.
        assert!(!error.emitted);
        assert!(sink.is_empty());
        assert!(
            error.message.contains("still reasoning"),
            "reasoning-only stall must say so: {}",
            error.message
        );
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn answer_stall_message_says_answer_had_begun() {
        let (uri, task) = delayed_server(0, 1000, DELTA, DONE).await;
        let (p, request) = fixture(&uri, 5000, 100);
        let error = p.stream_chat(&request, None).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout);
        assert!(error.message.starts_with("stream stalled:"));
        assert!(error.message.contains("after answer output began"));
        task.abort();
        let _ = task.await;
    }

    /// Queue visibility: a slow first token with notices on is reported as a
    /// notice (not an error) and measured in `first_token_ms`.
    #[tokio::test]
    async fn slow_first_token_with_notices_succeeds_and_is_measured() {
        let body = format!("{DELTA}{DONE}");
        let (uri, task) = delayed_server(0, 400, "", &body).await;
        let (mut p, request) = fixture(&uri, 5000, 100);
        p.wait_notice_interval = Some(Duration::from_millis(50));
        let result = p.stream_chat(&request, None).await.unwrap();
        assert_eq!(result.content, "hello");
        let first = result.telemetry.first_token_ms.expect("first_token_ms");
        assert!(first >= 350, "first_token_ms={first}");
        assert!(result.telemetry.headers_ms.expect("headers_ms") < first);
        task.await.unwrap();
    }

    /// Non-streaming calls (the reviewer path) wait inside `send()`; with
    /// notices on, the same request keeps going past several notice slices
    /// and still succeeds, and the request budget still bounds it.
    #[tokio::test]
    async fn non_streaming_wait_with_notices_succeeds_and_stays_bounded() {
        let body = r#"{"model":"model","choices":[{"message":{"content":"hello"}}]}"#;
        let (uri, task) = delayed_server(300, 0, "", body).await;
        let (mut p, mut request) = fixture(&uri, 5000, 100);
        request.stream = false;
        p.wait_notice_interval = Some(Duration::from_millis(50));
        let result = p.stream_chat(&request, None).await.unwrap();
        assert_eq!(result.content, "hello");
        assert!(result.telemetry.headers_ms.expect("headers_ms") >= 250);
        task.await.unwrap();

        let (uri, task) = delayed_server(5000, 0, "", body).await;
        let (mut p, mut request) = fixture(&uri, 300, 100);
        request.stream = false;
        p.wait_notice_interval = Some(Duration::from_millis(50));
        let started = Instant::now();
        let error = p.stream_chat(&request, None).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout);
        assert!(started.elapsed() < Duration::from_millis(2000));
        task.abort();
        let _ = task.await;
    }

    /// Notices never turn a dead stream into an endless wait: the request
    /// budget still ends it.
    #[tokio::test]
    async fn notices_do_not_extend_the_request_budget() {
        let (uri, task) = delayed_server(0, 5000, "", DONE).await;
        let (mut p, request) = fixture(&uri, 300, 100);
        p.wait_notice_interval = Some(Duration::from_millis(50));
        let started = Instant::now();
        let error = p.stream_chat(&request, None).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout);
        assert!(started.elapsed() < Duration::from_millis(2000));
        task.abort();
        let _ = task.await;
    }

    /// A11 (Anthropic wire format): a stream that emits only extended-thinking
    /// deltas and then hangs must trip the idle guard, not ride the overall
    /// request budget.
    #[tokio::test]
    async fn anthropic_thinking_only_stream_has_idle_stall_guard() {
        let first = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"model\",\"usage\":{\"input_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n";
        let last = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let (uri, task) = delayed_server(0, 1500, first, last).await;
        let (p, request) = fixture_kind(&uri, 8000, 100, "anthropic");
        let started = Instant::now();
        let error = p.stream_chat(&request, None).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout, "{}", error.message);
        assert!(
            error.message.contains("still reasoning"),
            "{}",
            error.message
        );
        assert!(started.elapsed() < Duration::from_millis(1200));
        task.abort();
        let _ = task.await;
    }

    /// A11 (Responses wire format): reasoning-summary deltas alone arm the
    /// idle guard.
    #[tokio::test]
    async fn responses_reasoning_only_stream_has_idle_stall_guard() {
        let first = "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"hmm\"}\n\n";
        let last = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
        let (uri, task) = delayed_server(0, 1500, first, last).await;
        let (p, request) = fixture_kind(&uri, 8000, 100, "openai-responses");
        let started = Instant::now();
        let error = p.stream_chat(&request, None).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Timeout, "{}", error.message);
        assert!(
            error.message.contains("still reasoning"),
            "{}",
            error.message
        );
        assert!(started.elapsed() < Duration::from_millis(1200));
        task.abort();
        let _ = task.await;
    }
}

/// Preserve the no-replay boundary when the overall deadline drops a stream
/// consumer before it can return its own emitted flag.
struct TrackedSink<'a> {
    sink: &'a mut dyn Write,
    emitted: bool,
}

impl Write for TrackedSink<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.sink.write(bytes)?;
        self.emitted |= n > 0;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.sink.flush()
    }
}

/// Anthropic Messages API version header. Pinned to the value the wire
/// adapter always sends; Anthropic's docs guarantee this version is honored
/// indefinitely. The constant lives here so the request builder and the
/// tests share the exact same string.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Anthropic Messages API wire suffix (the `/v1/messages` path). The
/// existing `endpoint_url` helper adds the `/v1` segment when the configured
/// `base_url` does not already include one, so passing `"messages"` here
/// yields the spec-correct `{base_url}/v1/messages` URL for both
/// `https://api.anthropic.com` and `https://api.anthropic.com/v1`.
const ANTHROPIC_MESSAGES_SUFFIX: &str = "messages";

/// OpenAI Responses API wire suffix (the `/v1/responses` path). Same
/// `/v1`-injection contract as [`ANTHROPIC_MESSAGES_SUFFIX`]: passing
/// `"responses"` to the shared `endpoint_url` helper yields the
/// spec-correct `{base_url}/v1/responses` URL for both
/// `https://api.openai.com` and `https://api.openai.com/v1`. The
/// constant is only used by the `kind == "openai-responses"` branch;
/// the chat-completions branch stays on the literal `"chat/completions"`
/// suffix it was hard-coded to before this slice landed.
const RESPONSES_SUFFIX: &str = "responses";

/// Default overall request budget (seconds). This timer starts before the
/// HTTP request is sent, so gateways such as LiteLLM/vLLM spend it while the
/// request waits in the server queue as well as while the model generates.
/// Override precedence at CLI call sites is `--request-timeout`, then
/// `request_timeout_s` config, then `ZODER_TIMEOUT_S`, then this default.
pub const DEFAULT_REQUEST_TIMEOUT_S: u64 = 120;
/// Default stream inactivity budget (seconds). A model that stops emitting for
/// this long is treated as stalled. Override: ZODER_IDLE_S.
const DEFAULT_IDLE_TIMEOUT_S: u64 = 25;
/// Default interval for "still waiting for the first token" notices.
const DEFAULT_WAIT_NOTICE_S: u64 = 30;

/// Post-`finish_reason` read grace (seconds) for the chat-completions
/// stream reader: once a choice carries `finish_reason`, the provider may
/// still send the usage-only chunk that `stream_options.include_usage`
/// promises (plus the final `data: [DONE]`) before closing. We keep
/// reading for up to this long with no new bytes; on a keep-alive
/// connection that sends neither, the stream ends as a success — the
/// answer is already complete. Override in tests via
/// [`OpenAiProvider::with_post_finish_grace`].
const POST_FINISH_GRACE_S: u64 = 2;

/// Error text for an idle-stall timeout. Keeps the stable `stream stalled:`
/// prefix that callers and health classification match on, and says whether
/// the stall happened while the model was still reasoning (no answer text
/// yet) so a reasoning-only hang is distinguishable from a mid-answer hang.
fn stream_stall_message(idle: Duration, answer_started: bool) -> String {
    if answer_started {
        format!("stream stalled: no data for {idle:?} after answer output began")
    } else {
        format!(
            "stream stalled: no data for {idle:?} while the model was still reasoning \
             (no answer text yet); raise ZODER_IDLE_S if this model legitimately \
             pauses longer mid-reasoning"
        )
    }
}
/// Max bytes for a single SSE line before we treat the stream as hostile.
const MAX_LINE_BYTES: usize = 1 << 20; // 1 MiB
/// Max bytes buffered without a line terminator before we bail.
const MAX_BUFFER_BYTES: usize = 16 << 20; // 16 MiB
/// Maximum wire bytes accepted on any provider response path.
const MAX_RESPONSE_BYTES: usize = 16 << 20; // 16 MiB
/// Independent ceiling for decoded answer text accumulated across SSE frames.
const MAX_CONTENT_BYTES: usize = 8 << 20; // 8 MiB

fn env_secs(var: &str, default: u64) -> u64 {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub fn request_timeout_s_from_env() -> Option<u64> {
    std::env::var("ZODER_TIMEOUT_S")
        .ok()
        .and_then(|v| v.parse().ok())
}

/// Classified failure mode of a single provider call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrKind {
    /// Connect/overall/idle deadline exceeded.
    Timeout,
    /// HTTP 429 (rate-limited / quota).
    RateLimit,
    /// HTTP 5xx (server-side, usually transient).
    Server,
    /// Transport/connection error.
    Network,
    /// HTTP 4xx other than 429 (caller error; not retryable).
    Http,
    /// Malformed/undecodable response.
    Decode,
    /// Stream ended before terminal marker (truncation). Retryable if nothing emitted.
    Truncation,
}

impl Default for ErrKind {
    /// Decode is the most neutral "we don't know what happened" default —
    /// it's a no-information outcome that resolve to `Classification::Error`
    /// via `classify_err`, which is exactly the right fallback when a caller
    /// has to construct a `ProviderError` via `..Default::default()`. Picking
    /// a more specific variant (Timeout / Server / Network) would silently
    /// bias the breaker signal for the "no information" code paths, so we
    /// deliberately pick the most-generic one.
    fn default() -> Self {
        ErrKind::Decode
    }
}

/// A provider call failure with enough structure to drive retries + fallback.
#[derive(Debug, Clone, Default, thiserror::Error)]
#[error("{message}")]
pub struct ProviderError {
    pub message: String,
    pub kind: ErrKind,
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
    /// True when answer bytes were already streamed to the sink: a retry of the
    /// SAME model would duplicate visible output, so the caller must not retry
    /// it (it may still fall back to a different model).
    pub emitted: bool,
    /// True when this 429 is a MiniMax Token Plan (M Plan) wall —
    /// `{"type":"rate_limit_error", "message":"…(2056)"}`. A plan wall is
    /// NOT transient: the call is refused until the rolling window resets,
    /// so callers must fall through to the next configured route instead of
    /// retrying the same provider. Set on the HTTP-error path and on the
    /// mid-stream SSE error-frame path.
    pub token_plan_limit: bool,
    /// When the exhausted Token Plan window resets, per a concurrent live
    /// `GET /v1/token_plan/remains` read. `None` when the API did not
    /// provide one (the 429 body carries no reset time).
    pub token_plan_resets_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Y-14: raw payload from an Anthropic mid-stream `event: error` frame.
    /// The Anthropic wire protocol surfaces 401/429/529 rejections as an SSE
    /// error frame carried by a 200 response, so the HTTP status we attach
    /// to the *chat* call is `None`. Without carrying the typed envelope
    /// alongside the error, `classify_err` can only see `ErrKind::Http` /
    /// `status: None` and lumps `overloaded_error` and `rate_limit_error`
    /// into the breaker-tripping `Error` bucket. `classify_err` checks this
    /// field FIRST (before `classify_err_kind`) so an
    /// `overloaded_error` envelope classifies as `Capacity` instead of
    /// `Error`, the same way a 529 from the headers does.
    ///
    /// `Some` only when the Anthropic SSE parser surfaced an inline error
    /// frame; `None` for every other path (HTTP headers, OpenAI-style
    /// envelopes, network failures, etc.). Boxed for the same size reason
    /// as `reasoning`.
    pub anthropic_error_body: Option<Box<String>>,
    /// Reasoning returned without a final answer. Kept separate so callers
    /// may diagnose or persist an incomplete response without promoting
    /// private reasoning to successful answer content. Boxed: the reasoning
    /// text can be large (a full reasoning trace), and `ProviderError` sits
    /// at the `result_large_err` size boundary — an inline `String` would
    /// push it over.
    pub reasoning: Option<Box<String>>,
    /// True when the failure is a provider overload: an HTTP 503, an HTTP
    /// 529, or an Anthropic-style `overloaded_error` SSE frame carried by a
    /// 200 response. Retry loops honour the provider's `overload_backoff_min_s`
    /// floor for these.
    pub overload: bool,
    /// True when the provider reported `finish_reason: "length"` for a
    /// completion whose choice carries NO final answer content: the model
    /// spent the whole `max_tokens` budget (typically on hidden reasoning)
    /// and the response was cut off before any answer appeared. This is a
    /// BUDGET problem, not malformed wire data — the body parsed cleanly
    /// and the stream terminated on purpose — so it must not be lumped in
    /// with schema-invalid 2xx traffic. Callers that control the budget
    /// (the reviewer doubled-budget repair) can retry once with a larger
    /// `max_tokens`; every other path surfaces the message as-is.
    pub length_exhausted: Option<EmptyLengthUsage>,
}

/// Usage carried by a completion that ended empty at `finish_reason:
/// "length"`. Fields are `None` when the provider published no usage block
/// (or published an empty one): the caller then records the call with
/// unknown usage, exactly as for any other failed call.
///
/// This type must stay small: `ProviderError` carries it inline, and the
/// provider's error type is already large enough that clippy's
/// `result_large_err` threshold sits right at its boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmptyLengthUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
}

impl ProviderError {
    fn new(kind: ErrKind, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind,
            status: None,
            retry_after: None,
            emitted: false,
            token_plan_limit: false,
            token_plan_resets_at: None,
            anthropic_error_body: None,
            reasoning: None,
            overload: false,
            length_exhausted: None,
        }
    }
    /// Transient and safe to retry on the same model (nothing emitted yet).
    ///
    /// An overload (`overload == true`) is retryable even when its `kind` is
    /// `Http`: the Anthropic wire surfaces a 529-equivalent `overloaded_error`
    /// frame inside a 200 response, which the parser can only classify as
    /// `Http` — retrying it (with the overload backoff floor) is exactly the
    /// behaviour the header-borne 503/529 gets.
    pub fn retryable(&self) -> bool {
        // A budget exhaustion is a Truncation by kind, but a blind same-model
        // retry repeats the failure: the model needs MORE budget, not another
        // shot at the same budget. The budget-aware call site (the reviewer
        // doubled-budget repair) retries deliberately; everything else must
        // surface the clear "spent the whole budget" message instead.
        !self.emitted
            && self.length_exhausted.is_none()
            && (matches!(
                self.kind,
                ErrKind::Timeout
                    | ErrKind::RateLimit
                    | ErrKind::Server
                    | ErrKind::Network
                    | ErrKind::Truncation
            ) || (self.overload && self.kind == ErrKind::Http))
    }
}

/// Backoff before retry `attempt` (0-based): exponential (base 500ms) capped at
/// 16s, with +/-20% jitter, but never less than a server-provided `Retry-After`.
///
/// `overload_floor` is a configured lower bound (seconds) for the delay after a
/// provider overload (HTTP 503/529 or an Anthropic-style `overloaded_error`
/// frame). A free shared endpoint that is "overloaded" stays overloaded for
/// seconds, so retrying after the 500 ms base only bursts it into more 503s;
/// the floor is applied in every retry loop through this one helper.
pub fn backoff_delay(
    attempt: u32,
    retry_after: Option<Duration>,
    overload_floor: Option<Duration>,
) -> Duration {
    use rand::Rng;
    let base_ms = 500u64.saturating_mul(1u64 << attempt.min(5));
    let capped = base_ms.min(16_000);
    let jitter = rand::thread_rng().gen_range(0.8..1.2);
    let mut delay = Duration::from_millis((capped as f64 * jitter) as u64);
    if let Some(floor) = overload_floor {
        if floor > delay {
            delay = floor;
        }
    }
    if let Some(ra) = retry_after {
        let bounded = ra.min(Duration::from_secs(MAX_RETRY_AFTER_SECS));
        if bounded > delay {
            delay = bounded;
        }
    }
    delay
}

/// Upper bound on an honored `Retry-After`: a hostile/misconfigured backend
/// could send an enormous value and pin the CLI in `sleep` for ~forever, so we
/// never wait longer than this (we just retry early / fall back instead). A
/// 429 whose Retry-After exceeds the cap waits the cap, then falls through as
/// today.
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// Parse one `Retry-After` header value: the numeric-seconds form first, then
/// the HTTP-date form (RFC 7231 `date`, i.e. IMF-fixdate). Returns the wait
/// duration, capped at [`MAX_RETRY_AFTER_SECS`].
pub fn retry_after_value(v: &str) -> Option<Duration> {
    let v = v.trim();
    if let Ok(s) = v.parse::<u64>() {
        return Some(Duration::from_secs(s.min(MAX_RETRY_AFTER_SECS)));
    }
    // HTTP-date form: `Thu, 01 Jan 1970 00:00:10 GMT` and friends. chrono's
    // `date` parser handles IMF-fixdate/RFC 1123, which is what HTTP uses.
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(v) {
        let dt_utc = dt.with_timezone(&chrono::Utc);
        let now = chrono::Utc::now();
        let secs = (dt_utc - now)
            .num_seconds()
            .clamp(0, MAX_RETRY_AFTER_SECS as i64) as u64;
        return Some(Duration::from_secs(secs));
    }
    None
}

fn retry_after_header(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    retry_after_value(v)
}

fn classify_reqwest(e: reqwest::Error) -> ProviderError {
    let kind = if e.is_timeout() {
        ErrKind::Timeout
    } else if e.is_connect() {
        ErrKind::Network
    } else if e.is_decode() {
        ErrKind::Decode
    } else {
        ErrKind::Network
    };
    ProviderError::new(kind, e.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
    /// The `tool_call_id` a `role = "tool"` message must carry.
    ///
    /// A provider that validates the chat-completions schema REJECTS a tool
    /// message without one ("missing field `tool_call_id`"), so a client
    /// that cannot express it cannot send a tool result at all. The field is
    /// omitted when it is absent, so every other message serialises exactly
    /// as it did before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_call_id: None,
        }
    }

    /// A tool result, bound to the tool call that produced it.
    ///
    /// `id` is the `tool_call_id` from the assistant turn that requested the
    /// call. A provider that validates the schema rejects a tool message
    /// without one.
    pub fn tool_result(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_call_id: Some(id.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    /// Optional sampling temperature. `Some(v)` forwards `v` to the
    /// wire so a deterministic reviewer / health-probe call can pin
    /// `Some(0.0)`. `None` lets the model pick its own default
    /// temperature — the Anthropic Messages API, for example, treats
    /// the absence of the field as "use the model default", and a
    /// stale literal `0.0` from a previous request would silently
    /// downgrade the call. The Responses and OpenAI chat paths
    /// forward `Some(_)` verbatim and omit the field on `None` to
    /// match the Anthropic contract.
    pub temperature: Option<f32>,
    pub stream: bool,
    /// Surface model reasoning/thinking in the returned content. Off by default
    /// so the answer surface stays codex-compatible.
    pub show_reasoning: bool,
    /// Requested reasoning effort passed through to the backend (OpenAI-style
    /// `reasoning_effort`: e.g. `minimal` | `low` | `medium` | `high`, or
    /// `none` to ask the model to skip thinking). `None` leaves it unset so the
    /// model uses its own default.
    pub reasoning_effort: Option<String>,
    /// Nucleus-sampling cutoff. `None` omits `top_p` entirely, matching the
    /// `temperature` contract above: absent means "model default", not 1.0.
    pub top_p: Option<f32>,
    /// Top-k cutoff. `None` omits the field.
    pub top_k: Option<u32>,
    /// Presence penalty. `None` omits the field.
    ///
    /// Qwen3.8 publishes materially different presets per mode -- presence
    /// penalty 0.0 when thinking, 1.5 when not -- so one hardcoded value
    /// cannot serve both.
    pub presence_penalty: Option<f32>,
    /// Verbatim `chat_template_kwargs` for backends whose chat template gates
    /// behaviour on them (vLLM forwards this to the Jinja template). `None`
    /// omits the field.
    pub chat_template_kwargs: Option<serde_json::Value>,
    /// Optional OpenAI-style `response_format` object forwarded verbatim on the
    /// chat-completions / Azure wire. Operators set this in the engine's
    /// `provider_extra.response_format` (mirroring `reasoning_effort`) so a
    /// structured reviewer can be asked for `json_object`. `None` omits the
    /// field entirely; the Anthropic and Responses branches ignore it because
    /// neither API has a `response_format` field.
    pub response_format: Option<serde_json::Value>,
}

/// Telemetry parsed from LiteLLM response headers (authoritative, no guessing).
#[derive(Debug, Clone, Default, Serialize)]
pub struct CallTelemetry {
    pub served_model: Option<String>,
    /// Literal model reported in the completion body, distinct from a proxy's
    /// opaque x-litellm-model-id deployment identifier.
    pub response_model: Option<String>,
    pub api_base: Option<String>,
    pub attempted_fallbacks: Option<i64>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<f64>,
    pub key_spend: Option<f64>,
    /// Milliseconds from sending the request to receiving response headers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers_ms: Option<u64>,
    /// Milliseconds from sending the request to the first generation delta
    /// (answer or reasoning) on a streamed call. Large values mean the server
    /// queued or prefilled for that long -- the queueing signal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatResult {
    pub content: String,
    /// Provider reasoning, when supplied separately from the final answer.
    /// This never substitutes for `content` when validating completion.
    pub reasoning: Option<String>,
    /// Best-effort output token count: real `completion_tokens` from usage when
    /// the backend reports it, otherwise a streamed-chunk count (see
    /// `completion_tokens` for the authoritative value).
    pub tokens_out: u64,
    /// Authoritative prompt token count from the response `usage`, if present.
    pub prompt_tokens: Option<u64>,
    /// Authoritative completion token count from the response `usage`, if present.
    pub completion_tokens: Option<u64>,
    /// Prompt tokens served from a provider cache, when usage telemetry
    /// reports them. This is a subset of `prompt_tokens`.
    pub cached_prompt_tokens: Option<u64>,
    /// Prompt tokens the provider did NOT serve from its cache, when the
    /// provider publishes the miss count directly. `None` for a provider
    /// that publishes no cache counter at all, and for one that publishes
    /// only a hit count (the miss is then derived as `prompt - hit`).
    ///
    /// A published miss can be LARGER than `prompt - hit`: a provider that
    /// re-bills the whole prompt after a cache break reports the full
    /// prompt as a miss. The reported figure is kept verbatim so the
    /// discrepancy is visible rather than silently normalised away.
    pub cache_miss_tokens: Option<u64>,
    pub telemetry: CallTelemetry,
}

fn header_f64(h: &reqwest::header::HeaderMap, k: &str) -> Option<f64> {
    h.get(k)?.to_str().ok()?.trim().parse().ok()
}
fn header_i64(h: &reqwest::header::HeaderMap, k: &str) -> Option<i64> {
    h.get(k)?.to_str().ok()?.trim().parse().ok()
}
fn header_str(h: &reqwest::header::HeaderMap, k: &str) -> Option<String> {
    Some(h.get(k)?.to_str().ok()?.to_string())
}

fn telemetry_from_headers(h: &reqwest::header::HeaderMap) -> CallTelemetry {
    CallTelemetry {
        served_model: header_str(h, "x-litellm-model-id")
            .or_else(|| header_str(h, "x-hanzo-served")),
        response_model: None,
        api_base: header_str(h, "x-litellm-model-api-base"),
        attempted_fallbacks: header_i64(h, "x-litellm-attempted-fallbacks"),
        cost_usd: header_f64(h, "x-litellm-response-cost-original"),
        duration_ms: header_f64(h, "x-litellm-response-duration-ms"),
        key_spend: header_f64(h, "x-litellm-key-spend"),
        headers_ms: None,
        first_token_ms: None,
    }
}

#[derive(Deserialize, Default)]
struct Usage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    /// Anthropic-compatible gateways commonly expose this at the usage root.
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    /// Providers that publish the prompt-cache split at the usage root
    /// report the hit count here. This is the only place a provider
    /// states how much of the prompt it served from cache, so it is read
    /// before the OpenAI-shaped subset below.
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    /// The matching miss count, when the provider publishes one.
    #[serde(default)]
    prompt_cache_miss_tokens: Option<u64>,
}

#[derive(Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

impl Usage {
    fn is_meaningful(&self) -> bool {
        self.prompt_tokens.is_some()
            || self.completion_tokens.is_some()
            || self.cached_prompt_tokens().is_some()
            || self.cache_miss_tokens().is_some()
    }

    fn cached_prompt_tokens(&self) -> Option<u64> {
        self.prompt_cache_hit_tokens
            .or_else(|| {
                self.prompt_tokens_details
                    .as_ref()
                    .and_then(|details| details.cached_tokens)
            })
            .or(self.cache_read_input_tokens)
    }

    /// The published miss count, if the provider publishes one.
    fn cache_miss_tokens(&self) -> Option<u64> {
        self.prompt_cache_miss_tokens
    }
}

/// One SSE frame of an OpenAI-style chat stream. `choices` and `delta` are
/// optional on the wire: a usage-only frame may omit `choices` entirely
/// (not just send `[]`), and a terminal `finish_reason` frame may omit
/// `delta`. Both shapes are served by OpenAI-compatible gateways in the
/// wild; rejecting them at deserialization failed the whole call (or, after
/// `finish_reason`, silently dropped the usage). The frame-level guard below
/// (`choices.is_empty() && !usage.is_meaningful()`) still rejects `{}` and
/// other inert frames, and the end-of-stream checks still require a choice
/// with content.
#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<Usage>,
}
#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}
#[derive(Deserialize, Default)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<serde_json::Value>>,
}

/// Non-streaming chat-completion response shape (subset we consume).
#[derive(Deserialize)]
struct ChatCompletion {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<CompletionChoice>,
    #[serde(default)]
    usage: Option<Usage>,
}
#[derive(Deserialize)]
struct CompletionChoice {
    // The inner `message` field is `Option<CompletionMessage>` so the
    // two invalid shapes serialize/deserialize into distinct values,
    // letting [`CompletionChoice::has_meaningful_message`] reject both:
    //  - absent or `null` -> `message = None`
    //  - present but `{}` -> `message = Some(CompletionMessage::default())`
    //    (every content / reasoning field is None, so the validate
    //    helper still returns false)
    // This mirrors the streaming path's `saw_choice` guard: a 2xx body
    // whose choices array contains only `{}` placeholders MUST surface
    // as a Decode error rather than a successful empty completion, so a
    // `--no-stream` / reviewer / health-probe call cannot exit Ok with
    // empty content and let a billable reservation be reconciled as a
    // no-op.
    #[serde(default)]
    message: Option<CompletionMessage>,
    /// The provider's terminal signal for this choice (`"stop"`,
    /// `"length"`, `"content_filter"`, …). Read on the empty-answer guard:
    /// an empty choice that finished at `length` is a budget exhaustion,
    /// not a malformed body.
    #[serde(default)]
    finish_reason: Option<String>,
}
#[derive(Deserialize, Default)]
struct CompletionMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
}

impl CompletionChoice {
    /// True when this choice carries a nonempty final answer. Reasoning is
    /// retained separately, but cannot substitute for answer content. Used by the
    /// non-streaming path as the analogue of the streaming `saw_choice`
    /// guard so a 2xx body whose choices array contains only `{}`
    /// placeholders surfaces as a `Decode` error rather than a successful
    /// empty completion.
    fn has_meaningful_message(&self) -> bool {
        if self
            .finish_reason
            .as_deref()
            .is_some_and(|reason| reason != "stop")
        {
            return false;
        }
        let Some(msg) = self.message.as_ref() else {
            return false;
        };
        msg.content
            .as_deref()
            .is_some_and(|content| content.chars().any(|c| !c.is_whitespace()))
    }
}

/// Pick the answer text honoring the codex-compatible default (no reasoning).
fn pick_text(
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    show_reasoning: bool,
) -> String {
    if show_reasoning {
        content
            .or(reasoning_content)
            .or(reasoning)
            .unwrap_or_default()
    } else {
        content.unwrap_or_default()
    }
}

/// Cap a server-returned string and scrub anything that looks like a secret, so
/// HTTP error bodies / stream-error frames can't leak prompts or credentials
/// into logs/stderr. Best-effort: caps length + replaces common token shapes.
fn redact(s: &str) -> String {
    let capped: String = s.chars().take(200).collect();
    let mut out = String::with_capacity(capped.len());
    for word in capped.split_whitespace() {
        let core = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let looks_secret = word.starts_with("sk-")
            || word.starts_with("Bearer")
            || (core.len() >= 24
                && core
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        out.push_str(if looks_secret { "[REDACTED]" } else { word });
        out.push(' ');
    }
    out.trim_end().to_string()
}

/// Normalize an endpoint URL: the configured base may or may not already carry
/// the `/v1` version segment, so we never emit `/v1/v1/...`. `azure-openai`
/// uses its own deployment route + `?api-version`.
///
/// For `kind == "azure-openai"`, the `api_version` argument (when `Some`) is
/// the explicit per-provider override (the `Provider::azure_api_version`
/// field, which already won over the env var at [`OpenAiProvider`] construction
/// time). When `None`, the helper falls back to the `AZURE_OPENAI_API_VERSION`
/// env var, then to the built-in default `"2024-10-21"`. The non-Azure
/// branches ignore this argument.
fn endpoint_url(base_url: &str, kind: &str, suffix: &str, api_version: Option<&str>) -> String {
    let base = base_url.trim_end_matches('/');
    if kind == "azure-openai" {
        let ver = api_version
            .map(|s| s.to_string())
            .or_else(|| std::env::var("AZURE_OPENAI_API_VERSION").ok())
            .unwrap_or_else(|| "2024-10-21".to_string());
        return format!("{base}/{suffix}?api-version={ver}");
    }
    if base.ends_with("/v1") || base.contains("/v1/") {
        format!("{base}/{suffix}")
    } else {
        format!("{base}/v1/{suffix}")
    }
}

/// Strip a `Bearer ` prefix (case-insensitive) from a header value so a
/// `kind == "anthropic"` provider can re-use an [`Auth`] whose
/// [`Auth::header_pair`] returns `Authorization: Bearer <token>`. The
/// Anthropic Messages API wants `x-api-key: <token>` with NO `Bearer `
/// prefix. Pure &str -> &str so callers can decide what to do on a None.
fn strip_bearer_prefix(value: &str) -> &str {
    let trimmed = value.trim_start();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        &trimmed[7..]
    } else if trimmed.eq_ignore_ascii_case("bearer") {
        ""
    } else {
        value
    }
}

/// Build the Anthropic Messages API wire body. Anthropic's `messages` array
/// only allows role `user`/`assistant` (no `system` inline), so any leading
/// system-role message in `req.messages` is pulled out and rendered as the
/// top-level `system` string field. All other messages pass through with
/// the same `(role, content)` shape OpenAI uses — the field names line up,
/// so the JSON is structurally compatible. `stream` is preserved so the
/// SSE path can request `stream: true` end-to-end.
///
/// `req.temperature` is forwarded when `Some` so a deterministic reviewer
/// / health-probe call that asks for `temperature = 0` actually gets
/// `temperature = 0` on the wire; `None` omits the field entirely so the
/// model picks its own default (matching the Responses / OpenAI chat
/// contract, which also omit the field on `None`).
///
/// `req.reasoning_effort` is dropped for Anthropic: the Messages API has no
/// `reasoning_effort` field, and silently injecting an OpenAI-shaped key
/// would either be ignored or rejected depending on the gateway. The
/// `show_reasoning` surface is also dropped for the same reason — Anthropic
/// exposes thinking content via `content_block_delta.type == "thinking_delta"`
/// and a separate `thinking` block at the request level, which the wire
/// adapter in this slice does not surface (it is a deliberate out-of-scope
/// follow-up so the slice stays focused on parity with the OpenAI path).
fn anthropic_body(req: &ChatRequest) -> serde_json::Value {
    // Split system vs non-system; preserve the original ordering of the
    // user/assistant half (Anthropic rejects an unsorted messages array
    // only if a `system` string appears AFTER a message, but does reject an
    // inline `role: "system"` entry, so the cleanest contract is "lift
    // every leading system message into the top-level string and concat
    // the rest verbatim").
    let mut system_parts: Vec<&str> = Vec::new();
    let mut rest: Vec<&Message> = Vec::new();
    for msg in &req.messages {
        if msg.role == "system" && rest.is_empty() {
            system_parts.push(&msg.content);
        } else {
            rest.push(msg);
        }
    }
    let mut body = serde_json::json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "messages": rest,
        "stream": req.stream,
    });
    if !system_parts.is_empty() {
        // Anthropic accepts a plain string OR a structured
        // `[{"type":"text","text":"..."}]` array; the string form is the
        // common case and keeps the JSON identical to what most SDKs send.
        body["system"] = serde_json::Value::String(system_parts.join("\n\n"));
    }
    if let Some(temp) = req
        .temperature
        .filter(|_| model_accepts_temperature("anthropic", &req.model))
    {
        body["temperature"] = serde_json::json!(temp);
    }
    body
}

/// Anthropic Messages API non-streaming response: pull the first text
/// block out of `content` and translate `usage.input_tokens` /
/// `usage.output_tokens` into the OpenAI-shaped `prompt_tokens` /
/// `completion_tokens` fields that [`ChatResult`] already knows how to
/// surface. The schema-invalid-2xx guard from the OpenAI path is preserved
/// here: a response with no `content` array, or a `content` array whose
/// entries all carry non-text types and therefore leave the answer empty,
/// MUST surface as `ErrKind::Decode` (see `consume_full` for the failure
/// mode the streaming path's `saw_choice` guard rejects).
#[derive(Deserialize)]
struct AnthropicResponse {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    content: Vec<AnthropicContent>,
    #[serde(default)]
    usage: Option<AnthropicUsage>,
    /// `stop_reason` is parsed for parity with future caller code that may
    /// want to surface why Anthropic ended the turn (`end_turn`,
    /// `max_tokens`, `stop_sequence`, `tool_use`); the current wire adapter
    /// does not need it. Allowed-dead-code so the field stays documented
    /// and ready without silencing the warning at the call site.
    #[serde(default)]
    #[allow(dead_code)]
    stop_reason: Option<String>,
}
#[derive(Deserialize)]
struct AnthropicContent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}
#[derive(Deserialize, Default)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    /// Anthropic-specific cache telemetry: `cache_creation_input_tokens`
    /// plus `cache_read_input_tokens` are reported on every cache hit and
    /// map cleanly onto the OpenAI-shaped `cached_prompt_tokens` field the
    /// existing utilization capture paths already aggregate.
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
}

impl AnthropicResponse {
    fn has_meaningful_text(&self) -> bool {
        self.content.iter().any(|block| {
            block.kind == "text"
                && block
                    .text
                    .as_deref()
                    .map(|t| t.chars().any(|c| !c.is_whitespace()))
                    .unwrap_or(false)
        })
    }
    fn joined_text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if block.kind == "text" {
                if let Some(text) = &block.text {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
        }
        out
    }
    fn cached_prompt_tokens(&self) -> Option<u64> {
        match (
            self.usage.as_ref().and_then(|u| u.cache_read_input_tokens),
            self.usage
                .as_ref()
                .and_then(|u| u.cache_creation_input_tokens),
        ) {
            (Some(read), Some(create)) => Some(read.saturating_add(create)),
            (Some(read), None) => Some(read),
            (None, Some(create)) => Some(create),
            (None, None) => None,
        }
    }
}

/// Build the OpenAI Responses API wire body. The Responses API uses
/// `input` instead of `messages`, `max_output_tokens` instead of
/// `max_tokens`, and a `reasoning: {effort: "..."}` object instead of the
/// top-level `reasoning_effort` string the chat-completions path emits.
/// `temperature` and `stream` keep their field names.
///
/// System-role handling: a leading system message in `req.messages` is
/// emitted inline as a `role: "system"` item in `input` rather than
/// promoted to a top-level `instructions` string. Both shapes are
/// spec-valid for the Responses API; the inline `input[]` shape is
/// chosen because:
///   * it keeps a single message-processing path with the chat branch
///     (no special-case extraction pass),
///   * it survives a follow-up that decides to support multi-system
///     prompts the same way the chat branch already does
///     (concat → item list), and
///   * operators inspecting the wire body see the same `(role, content)`
///     structure the chat-completions branch emits.
///
/// `developer` messages are passed through the same way — the Responses
/// API treats them as a sibling of `system` and accepts them inline.
///
/// `reasoning_effort` (when set) is emitted as a top-level
/// `reasoning: {effort: "..."}` object (NOT `{"summary":"auto", ...}` —
/// the existing chat path passes the raw string and we mirror that
/// minimal contract here so a future change to either branch touches
/// only one place).
///
/// `show_reasoning` is dropped: the Responses API has no `reasoning_content`
/// field in the same shape the chat-completions response emits, and
/// silently injecting an OpenAI-shaped key would either be ignored or
/// rejected depending on the gateway. The `reasoning` summary block is a
/// separate out-of-scope follow-up (mirrors the deliberate
/// `show_reasoning` drop on the Anthropic branch).
fn responses_body(req: &ChatRequest) -> serde_json::Value {
    let input: Vec<serde_json::Value> = req
        .messages
        .iter()
        .map(|m| {
            // The Responses API accepts `role: "developer"` and
            // `role: "system"` interchangeably — map the chat-style
            // `system` role onto `system` (the spec default) and pass
            // user / assistant through verbatim.
            let role = match m.role.as_str() {
                "system" | "developer" => "system",
                "user" => "user",
                "assistant" => "assistant",
                // Anything else (rare tool-role messages) gets passed
                // through unchanged so the wire adapter doesn't silently
                // drop information the operator explicitly encoded.
                other => other,
            };
            serde_json::json!({
                "role": role,
                "content": m.content,
            })
        })
        .collect();
    let mut body = serde_json::json!({
        "model": req.model,
        "input": input,
        "max_output_tokens": req.max_tokens.max(16),
        "stream": req.stream,
    });
    if let Some(temp) = req
        .temperature
        .filter(|_| model_accepts_temperature("openai-responses", &req.model))
    {
        body["temperature"] = serde_json::json!(temp);
    }
    if let Some(eff) = &req.reasoning_effort {
        body["reasoning"] = serde_json::json!({ "effort": eff });
    }
    body
}

/// OpenAI Responses API non-streaming response shape (subset we consume).
/// Mirrors the [`AnthropicResponse`] / [`ChatCompletion`] structure: pull
/// the assistant text out of every `output[]` entry whose
/// `content[].type == "output_text"`, and translate the Responses-shaped
/// `usage.input_tokens` / `usage.output_tokens` into the OpenAI-shaped
/// `prompt_tokens` / `completion_tokens` fields the [`ChatResult`]
/// surface already aggregates. The same schema-invalid-2xx guard the
/// Anthropic and chat paths enforce applies: a response whose `output`
/// array is empty (or carries only non-`output_text` content blocks and
/// therefore leaves the answer empty) MUST surface as `ErrKind::Decode`.
#[derive(Deserialize)]
struct ResponsesResponse {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    output: Vec<ResponsesOutputItem>,
    #[serde(default)]
    usage: Option<ResponsesUsage>,
    #[serde(default)]
    #[allow(dead_code)]
    status: Option<String>,
}
#[derive(Deserialize)]
struct ResponsesOutputItem {
    #[serde(default)]
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    #[serde(rename = "role")]
    role: Option<String>,
    #[serde(default)]
    content: Vec<ResponsesContent>,
}
#[derive(Deserialize)]
struct ResponsesContent {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
}
#[derive(Deserialize, Default)]
struct ResponsesUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    /// Some Responses-shaped bodies also report `total_tokens`; we
    /// ignore it (the wire adapter only ever exposes prompt + completion
    /// upstream) but parse it for future-compat.
    #[serde(default)]
    #[allow(dead_code)]
    total_tokens: Option<u64>,
}

impl ResponsesResponse {
    fn joined_text(&self) -> String {
        let mut out = String::new();
        for item in &self.output {
            // Only `message`-typed items carry the conversational
            // assistant text (`reasoning`-typed items hold reasoning
            // summaries and would require a separate `show_reasoning`
            // contract — see the `responses_body` doc comment for why
            // that is a deliberate out-of-scope follow-up). The
            // `role: "assistant"` filter is belt-and-braces: every
            // well-formed Responses body tags the assistant message
            // item with role `assistant`, and ignoring anything else
            // keeps the parser robust against a future Responses-shaped
            // body that adds an extra non-message output entry.
            if item.kind.as_deref() != Some("message") {
                continue;
            }
            if item.role.as_deref().is_some_and(|r| r != "assistant") {
                continue;
            }
            for block in &item.content {
                if block.kind.as_deref() == Some("output_text") {
                    if let Some(text) = &block.text {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(text);
                    }
                }
            }
        }
        out
    }
    fn has_meaningful_text(&self) -> bool {
        // Whitespace-only text counts as nothing: same contract the
        // Anthropic / chat branches enforce so a billable reservation
        // cannot silently reconcile as a no-op.
        self.joined_text().chars().any(|c| !c.is_whitespace())
    }
}

/// Process-wide [`reqwest::Client`] pool, one entry per base URL (and, under
/// the `integration-tests` feature, per Tokio runtime — see
/// [`current_pool_scope`]).
///
/// A `reqwest::Client` owns its connection pool (keep-alive sockets, TLS
/// sessions, DNS cache). Building one per dispatch threw all of that away, so
/// every short call — a confirmer, a reviewer — paid a fresh TCP + TLS
/// handshake. The pool is keyed by the trimmed `base_url`, so providers that
/// point at the same gateway share connections while two providers on
/// different hosts never do.
fn shared_clients() -> &'static Mutex<HashMap<String, reqwest::Client>> {
    static CLIENTS: OnceLock<Mutex<HashMap<String, reqwest::Client>>> = OnceLock::new();
    CLIENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Extra component of the pool key: the Tokio runtime the pooled client's
/// sockets belong to.
///
/// A keep-alive connection is not just a socket: hyper keeps the future that
/// drives it ("dispatch task") on the runtime that opened it. A client pooled
/// by `base_url` alone can therefore outlive its runtime — a later caller
/// running on a *different* runtime then checks the stale connection out of
/// the pool, its dispatch task is never polled again, and the request fails
/// with `error sending request … / client error (SendRequest) / dispatch task
/// is gone / runtime dropped the dispatch task`.
///
/// In production there is one runtime per process, so the scope is the
/// constant `"process"` and the pool behaves exactly as before: one client
/// per base URL, connections and TLS sessions reused across calls. Under the
/// `integration-tests` feature the scope is the current runtime's id, so every
/// test runtime (each `#[tokio::test]` gets its own) gets its own clients and
/// can never inherit a connection owned by a finished runtime.
///
/// The gate is the feature alone, deliberately *not* `cfg(test)`: Cargo sets
/// `cfg(test)` only for the crate under test, so when `tests/provider.rs`
/// compiles `zoder-core` as a dependency `cfg(test)` is off there. Gating on
/// `all(test, feature = ...)` would leave the integration-test binary on the
/// process-wide key and the flake would remain. This is a keying change only —
/// idle pooling stays on in both cases.
fn current_pool_scope() -> String {
    #[cfg(feature = "integration-tests")]
    {
        // A plain `#[test]` that only inspects a provider has no runtime; for
        // those the pool degrades to its old process-wide key. Such a test
        // must not be concurrent with a `#[tokio::test]` on the same base
        // URL — the provider fixtures there dial `127.0.0.1:1`/`:2`/`:9`,
        // which never is a wiremock port — so the two never meet.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => format!("runtime:{:?}", handle.id()),
            Err(_) => "no-runtime".to_string(),
        }
    }
    #[cfg(not(feature = "integration-tests"))]
    {
        "process".to_string()
    }
}

/// Keep-alive window for pooled connections: 90s.
///
/// The tests use the shipped value rather than a truncated one: zeroing it —
/// the obvious "just disable pooling in tests" move — makes `reqwest` build a
/// client with `max_idle_per_host(0)`, and then the pooled-client identity and
/// connection-reuse assertions stop proving anything. Tests stay isolated by
/// the pool key instead (see [`current_pool_scope`]), with pooling untouched.
const IDLE_POOL_TIMEOUT: Duration = Duration::from_secs(90);

/// Full pool key: [`current_pool_scope`] + the base URL, so two runtime
/// scopes can never hand each other a client.
fn pool_key(base_url: &str) -> String {
    format!("{}\u{1f}{base_url}", current_pool_scope())
}

/// Stable identity of the client a provider with this `base_url` uses, so a
/// test can prove two dispatches shared one client without exposing the
/// `reqwest::Client` itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientKey(Option<u64>);

impl ClientKey {
    /// Whether both keys name the same pooled client. `false` when either
    /// side has no client (a provider that failed to build).
    pub fn same_as(&self, other: &Self) -> bool {
        matches!((self.0, other.0), (Some(a), Some(b)) if a == b)
    }
}

/// The shared client for `base_url`, building it once per pool scope.
///
/// The build is done while holding the pool lock: `reqwest::Client::builder()`
/// only assembles config (no IO), and holding the lock means two concurrent
/// dispatches cannot each build, and then race to store, two clients.
fn shared_client(base_url: &str) -> anyhow::Result<reqwest::Client> {
    let key = pool_key(base_url);
    let mut pool = shared_clients()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(client) = pool.get(&key) {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(IDLE_POOL_TIMEOUT)
        .build()?;
    pool.insert(key, client.clone());
    Ok(client)
}

/// Identity of a pooled client: the address of an `Arc`-like clone target.
/// `reqwest::Client` is a shallow handle, so we key the identity on the pool
/// entry itself rather than on the clone we hand out.
fn client_identity(base_url: &str) -> ClientKey {
    static IDS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    let key = pool_key(base_url);
    let ids = IDS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut ids = ids.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let next = ids.len() as u64 + 1;
    ClientKey(Some(*ids.entry(key).or_insert(next)))
}

/// A configured provider client. `Clone` is cheap and shares the underlying
/// [`reqwest::Client`] connection pool, which is what makes a per-call
/// request budget ([`Self::with_request_timeout_s`]) practical on routes that
/// serve several models from one provider.
#[derive(Clone)]
pub struct OpenAiProvider {
    base_url: String,
    /// Provider wire kind: `openai-chat` | `openai-responses` | `azure-openai`
    /// | `anthropic` | `custom`. Drives endpoint routing (Azure uses a
    /// deployment path + `?api-version`, Anthropic uses the `/v1/messages`
    /// Messages API with `x-api-key` + `anthropic-version` headers, OpenAI
    /// `chat/completions` and Responses variants both use the OpenAI
    /// `/v1/...` convention with `Authorization: Bearer …`).
    ///
    /// `openai-responses` targets the OpenAI Responses API
    /// (`POST {base}/v1/responses`): it replaces the chat `messages` array
    /// with `input`, the `max_tokens` field with `max_output_tokens`, and
    /// the chat-completion `reasoning_effort` top-level string with a
    /// top-level `reasoning: {effort: "..."}` object. System-role messages
    /// are emitted inline as a `role: "system"` item in `input` (the same
    /// way the Responses API spec supports and the goose reference
    /// adapter also does) rather than promoted to a top-level
    /// `instructions` string; this keeps a single message-processing path
    /// and avoids carrying a leading non-message field that operators then
    /// have to reason about when inspecting what the wire adapter sent.
    ///
    /// `custom` still falls through to the `openai-chat` request shape
    /// (documented follow-up; the wire adapter in this slice does not
    /// silently invent behavior for kinds it does not implement).
    kind: String,
    /// Pre-resolved auth header `(name, value)` — `Authorization: Bearer …`
    /// for bearer styles, or a custom `api-key`-style header for enterprise
    /// gateways. `None` when the provider needs no credential.
    auth_header: Option<(String, String)>,
    /// Original [`Auth`] (cloned from the config). Kept alongside
    /// `auth_header` so a `kind == "anthropic"` request can re-resolve the
    /// raw credential into Anthropic's `x-api-key: <token>` shape (the
    /// pre-resolved `auth_header` already wraps a bearer token in
    /// `Authorization: Bearer …`, which Anthropic's wire protocol does not
    /// accept). The `openai-responses` kind keeps the same bearer-shaped
    /// authorization as `openai-chat` (the Responses API uses
    /// `Authorization: Bearer …` verbatim), so it does NOT need to
    /// re-resolve the credential. Anthropic-auth users who configure
    /// `Auth::ApiKeyHeader { header: "x-api-key", … }` see the same header
    /// pair either way, but the bearer path needs the re-resolution.
    auth: Auth,
    /// Provider id from the config (e.g. `"minimax"`). Used by the
    /// counter-fed utilization wire-up to decide whether a response
    /// belongs to a MiniMax provider (which publishes no rate-limit
    /// headers, so its usage has to be counted locally).
    provider_id: String,
    /// Plan label used as the `plan` key in the utilization store. The
    /// catalog tier when the provider has a `subscription.tier`; the
    /// provider id otherwise. Always set so the store key is stable.
    plan_label: String,
    /// KNEMON per-account identity for KNEMON capture paths (header-fed
    /// snapshot recording + counter-fed token accounting). Resolved once
    /// at construction from the configured
    /// [`crate::config::SubscriptionPlan::effective_account_id`] so every
    /// `(provider, account_id, plan)` key the runtime writes is the one
    /// the routing reader looks up. Defaults to [`DEFAULT_ACCOUNT_ID`]
    /// when the provider has no `subscription` (free / metered providers
    /// still produce a stable key, but no record is ever written under
    /// it because capture paths bail before reaching the store).
    account_id: String,
    client: reqwest::Client,
    /// Identity of the pooled client in `client` (see [`ClientKey`]).
    client_key: ClientKey,
    request_timeout: Duration,
    idle_timeout: Duration,
    /// Time-to-first-token budget for streamed calls: abort (retryable
    /// timeout) when no generation delta (answer or reasoning) arrives within
    /// this many seconds of sending the request. `None` keeps the historical
    /// behaviour — the overall request budget is the only bound before the
    /// first token. Configured per provider via `first_token_timeout_s`.
    first_token_timeout: Option<Duration>,
    /// Floor for the retry delay after a provider overload (503/529 or an
    /// Anthropic-style `overloaded_error` frame), applied through
    /// [`backoff_delay`]. Configured per provider via `overload_backoff_min_s`.
    overload_backoff_min: Option<Duration>,
    /// True when the provider is configured with `stream = true`: every
    /// OpenAI-style chat request is sent on the streaming wire so first-token
    /// time is measured even on call paths that build non-streaming requests.
    request_stream: bool,

    /// When set, a streamed call that has produced no generation yet prints a
    /// "still waiting" notice on stderr at this interval instead of waiting
    /// silently for the whole request budget. Off by default; CLI callers
    /// opt in via [`OpenAiProvider::with_wait_notices`].
    wait_notice_interval: Option<Duration>,
    /// Optional loop/review activity signal, notified for every received body chunk.
    activity: Option<std::sync::Arc<tokio::sync::Notify>>,
    activity_seen: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Test-only override for the post-`finish_reason` read grace
    /// (see [`Self::post_finish_grace`]); `None` in production.
    post_finish_grace_override: Option<Duration>,
    /// Resolved Azure OpenAI Data Plane `api-version` for
    /// `kind == "azure-openai"` providers. Populated at construction time
    /// from the precedence documented on [`crate::config::Provider::azure_api_version`]:
    ///   1. `Provider::azure_api_version` (per-provider),
    ///   2. `AZURE_OPENAI_API_VERSION` env var (host-wide),
    ///   3. built-in default `"2024-10-21"`.
    ///
    /// For non-Azure providers this is `None` (the helper still resolves
    /// the same precedence at call time, but storing the resolved value
    /// here keeps `endpoint()` allocation-free for every Azure call once
    /// the provider is constructed).
    azure_api_version: Option<String>,
}

impl OpenAiProvider {
    pub fn new(p: &Provider) -> anyhow::Result<Self> {
        Self::new_with_request_timeout_s(p, None)
    }

    pub fn new_with_request_timeout_s(
        p: &Provider,
        request_timeout_s: Option<u64>,
    ) -> anyhow::Result<Self> {
        if !p.endpoint_is_configured() {
            anyhow::bail!(
                "provider {:?} has no endpoint configured: set its `base_url` to the API base your \
                 provider publishes (the shipped template leaves it as the host-free {:?} \
                 sentinel until you do)",
                p.id,
                crate::config::UNSET_PROVIDER_ENDPOINT
            );
        }
        if request_timeout_s.is_some_and(|secs| secs == 0) {
            anyhow::bail!("request_timeout_s must be greater than zero");
        }
        let plan_label = p
            .subscription
            .as_ref()
            .map(|s| s.tier.clone().unwrap_or_else(|| "explicit".to_string()))
            .unwrap_or_else(|| p.id.clone());
        // KNEMON per-account identity: thread the configured
        // `effective_account_id()` through every capture path so two
        // accounts on the same `(provider, tier)` never collide on the
        // literal `"default"` key. Providers with no `subscription`
        // (free / metered) still resolve to `DEFAULT_ACCOUNT_ID` — the
        // capture paths short-circuit before writing anything in that
        // case, so the choice is observable only on subscription wires.
        let account_id = p
            .subscription
            .as_ref()
            .map(|s| s.effective_account_id())
            .unwrap_or_else(|| DEFAULT_ACCOUNT_ID.to_string());
        // Azure Data Plane `api-version` resolution at construction time:
        // per-provider `Provider::azure_api_version` wins, then the
        // host-wide `AZURE_OPENAI_API_VERSION` env var, then the built-in
        // default. Non-Azure providers leave this as `None` — the env-var
        // fallback in `endpoint_url` only fires when `kind == "azure-openai"`
        // anyway, so storing the resolved value (or `None`) here keeps the
        // hot path branch-free for the openai-chat / anthropic / responses
        // cases. Resolved once so every chat call carries the same wire
        // string and a config-field change is picked up on the next
        // `OpenAiProvider::new(&cfg)` cycle (the long-lived provider cache
        // is keyed by `Provider.id`, so a config reload triggers a rebuild).
        let azure_api_version = if p.kind == "azure-openai" {
            Some(
                p.azure_api_version
                    .as_deref()
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("AZURE_OPENAI_API_VERSION").ok())
                    .unwrap_or_else(|| "2024-10-21".to_string()),
            )
        } else {
            None
        };
        // One pooled client per base URL for the whole process: a fresh
        // client per dispatch meant no connection, TLS session or DNS entry
        // was ever reused.
        let base_url = p.base_url.trim_end_matches('/').to_string();
        let client = shared_client(&base_url)?;
        let client_key = client_identity(&base_url);
        Ok(Self {
            base_url,
            kind: p.kind.clone(),
            auth_header: p.auth.header_pair(),
            // Cloned so the Anthropic path can re-resolve the raw
            // credential into `x-api-key: <token>` without going back
            // through the bearer wrapper that `auth_header_pair` applies.
            // The `header_pair` value above is still the OpenAI/Azure
            // default; the Anthropic branch ignores it entirely.
            auth: p.auth.clone(),
            provider_id: p.id.clone(),
            plan_label,
            account_id,
            client,
            client_key,
            request_timeout: Duration::from_secs(
                request_timeout_s
                    .or_else(request_timeout_s_from_env)
                    .unwrap_or(DEFAULT_REQUEST_TIMEOUT_S),
            ),
            idle_timeout: Duration::from_secs(env_secs("ZODER_IDLE_S", DEFAULT_IDLE_TIMEOUT_S)),
            first_token_timeout: p.first_token_timeout_s.map(Duration::from_secs),
            overload_backoff_min: p.overload_backoff_min_s.map(Duration::from_secs),
            request_stream: p.stream.unwrap_or(false),
            wait_notice_interval: None,
            activity: None,
            activity_seen: None,
            post_finish_grace_override: None,
            azure_api_version,
        })
    }

    /// Notify a caller-owned no-progress watchdog whenever response bytes arrive.
    pub fn with_activity(mut self, activity: std::sync::Arc<tokio::sync::Notify>) -> Self {
        self.activity = Some(activity);
        self
    }

    /// Track whether any response body bytes have arrived for a caller-owned watchdog.
    pub fn with_activity_seen(
        mut self,
        seen: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.activity_seen = Some(seen);
        self
    }

    fn note_activity(&self) {
        if let Some(activity) = &self.activity {
            activity.notify_one();
        }
        if let Some(seen) = &self.activity_seen {
            seen.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn note_meaningful_activity(&self, text: &str) -> bool {
        if text.chars().any(|c| !c.is_whitespace()) {
            self.note_activity();
            true
        } else {
            false
        }
    }

    /// Set the time-to-first-token budget (see `first_token_timeout_s` in
    /// provider config). Replaces the value resolved from the config.
    pub fn with_first_token_timeout_s(mut self, secs: Option<u64>) -> Self {
        self.first_token_timeout = secs.map(Duration::from_secs);
        self
    }

    /// Set the overload backoff floor (see `overload_backoff_min_s`).
    pub fn with_overload_backoff_min_s(mut self, secs: Option<u64>) -> Self {
        self.overload_backoff_min = secs.map(Duration::from_secs);
        self
    }

    /// The configured overload backoff floor, for use in retry loops.
    pub fn overload_backoff_min(&self) -> Option<Duration> {
        self.overload_backoff_min
    }

    /// The configured time-to-first-token budget.
    pub fn first_token_timeout(&self) -> Option<Duration> {
        self.first_token_timeout
    }

    /// Force (or clear) the `stream: true` wire for OpenAI-style requests,
    /// mirroring the provider config's `stream = true|false` key.
    pub fn with_request_stream(mut self, force: Option<bool>) -> Self {
        self.request_stream = force.unwrap_or(false);
        self
    }

    /// Opt in to periodic stderr notices while a streamed call waits for its
    /// first token (interval `ZODER_WAIT_NOTICE_S`, default 30s). Long silent
    /// waits on a busy shared server were indistinguishable from a hang.
    pub fn with_wait_notices(mut self, on: bool) -> Self {
        self.wait_notice_interval = on.then(|| {
            Duration::from_secs(env_secs("ZODER_WAIT_NOTICE_S", DEFAULT_WAIT_NOTICE_S).max(1))
        });
        self
    }

    /// Copy of this client carrying a different overall request budget.
    ///
    /// One provider can serve models with completely different latency
    /// profiles (a local 8B reviewer answers a review chunk in seconds;
    /// MiniMax-M3 needed over 120s on the same chunk, measured 2026-10-21), so
    /// the budget that bounds a call is a property of the MODEL, not only of
    /// the provider. Sharing the connection pool makes this cheap enough to
    /// apply per call: the route identity, auth, kind and endpoint are
    /// unchanged, only the deadline moves.
    ///
    /// Zero is rejected exactly as in [`Self::new_with_request_timeout_s`]: a
    /// zero budget is a configuration mistake, and silently substituting a
    /// default would hide it until a slow model failed again.
    pub fn with_request_timeout_s(&self, request_timeout_s: u64) -> anyhow::Result<Self> {
        if request_timeout_s == 0 {
            anyhow::bail!("request_timeout_s must be greater than zero");
        }
        let mut retimed = self.clone();
        retimed.request_timeout = Duration::from_secs(request_timeout_s);
        Ok(retimed)
    }

    /// The overall request budget currently applied to calls on this client.
    /// Exposed for tests and for diagnostics that report the budget in use.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Identity of the process-wide pooled [`reqwest::Client`] this provider
    /// uses. Two providers with the same `base_url` report the same key,
    /// which is how a test proves a dispatch did not build its own client.
    pub fn client_key(&self) -> &ClientKey {
        &self.client_key
    }

    /// Read step for a stream loop: the idle budget once generation began;
    /// before that, the remaining request budget, sliced by the notice
    /// interval when notices are on.
    /// The post-`finish_reason` read grace (see [`POST_FINISH_GRACE_S`]);
    /// tests can shorten it with [`Self::with_post_finish_grace`].
    fn post_finish_grace(&self) -> Duration {
        self.post_finish_grace_override
            .unwrap_or_else(|| Duration::from_secs(POST_FINISH_GRACE_S))
    }

    /// Test-only: override the post-`finish_reason` read grace.
    pub fn with_post_finish_grace(mut self, grace: Duration) -> Self {
        self.post_finish_grace_override = Some(grace);
        self
    }

    /// Read step for a stream loop: the idle budget once generation began;
    /// before that, the remaining request budget, sliced by the notice
    /// interval when notices are on. `post_finish` (the chat-completions
    /// reader, once `finish_reason` was seen) caps the step on the
    /// post-finish grace: the model is no longer generating, so waiting
    /// for the trailing usage chunk should not hold the connection open
    /// for the idle budget.
    fn stream_read_step(
        &self,
        saw_generation: bool,
        post_finish: bool,
        remaining: Duration,
    ) -> Duration {
        if post_finish {
            return self.post_finish_grace().min(remaining);
        }
        if saw_generation {
            self.idle_timeout.min(remaining)
        } else if let Some(every) = self.wait_notice_interval {
            every.min(remaining)
        } else {
            remaining
        }
    }

    /// Send the request, bounded by the request budget. With wait notices on,
    /// the SAME in-flight request is polled in slices and a notice is printed
    /// at each slice, so a non-streaming call (reviewers use one) that waits
    /// on a busy server is visible instead of silent. Never re-sends.
    async fn send_with_wait_notices(
        &self,
        req: &ChatRequest,
        sent: Instant,
    ) -> Result<Result<reqwest::Response, reqwest::Error>, tokio::time::error::Elapsed> {
        let Some(every) = self.wait_notice_interval else {
            return timeout(self.request_timeout, self.request(req).send()).await;
        };
        let deadline = sent + self.request_timeout;
        let send = self.request(req).send();
        tokio::pin!(send);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match timeout(every.min(remaining), &mut send).await {
                Ok(result) => return Ok(result),
                Err(elapsed) => {
                    if Instant::now() >= deadline {
                        return Err(elapsed);
                    }
                    self.wait_notice(sent.elapsed());
                }
            }
        }
    }

    fn wait_notice(&self, waited: Duration) {
        eprintln!(
            "[zoder] still waiting for {} after {}s (server busy, queueing, prefilling or \
             generating; request budget {}s)",
            self.provider_id,
            waited.as_secs(),
            self.request_timeout.as_secs()
        );
    }

    /// KNEMON per-account identity resolved at construction time from
    /// the configured [`crate::config::SubscriptionPlan::effective_account_id`].
    /// Exposed for tests + the few callers (CLI routes / reports) that
    /// want to key utilization-store lookups by the same id the live
    /// capture path uses, instead of hard-coding the literal `"default"`.
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    /// The configured provider id (the `provider` name in the config), which
    /// is what the ledger records as the provider that served a call.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Plan label resolved at construction time from
    /// [`Provider::subscription`] (catalog tier when present, the
    /// configured plan label `"explicit"` when absent, or the provider
    /// id when the provider has no subscription at all). Stable per
    /// provider so the store key survives re-reads.
    pub fn plan_label(&self) -> &str {
        &self.plan_label
    }

    /// Build an endpoint URL for `suffix` (e.g. `"chat/completions"`,
    /// `"models"`), normalizing so we never emit `/v1/v1/...`. The configured
    /// `base_url` may or may not already include the `/v1` version segment;
    /// `azure-openai` uses its own deployment route (the base already carries
    /// the deployment path) with a `?api-version` (override via
    /// `AZURE_OPENAI_API_VERSION`).
    fn endpoint(&self, suffix: &str) -> String {
        endpoint_url(
            &self.base_url,
            &self.kind,
            suffix,
            self.azure_api_version.as_deref(),
        )
    }

    async fn read_limited_body(
        &self,
        resp: reqwest::Response,
        label: &str,
    ) -> Result<Vec<u8>, ProviderError> {
        if resp
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(ProviderError::new(
                ErrKind::Decode,
                format!("{label} exceeded {MAX_RESPONSE_BYTES} byte response ceiling"),
            ));
        }
        let deadline = Instant::now() + self.request_timeout;
        let mut stream = resp.bytes_stream();
        let mut body = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ProviderError::new(
                    ErrKind::Timeout,
                    format!("request timeout reading {label}"),
                ));
            }
            let next = timeout(remaining, stream.next()).await.map_err(|_| {
                ProviderError::new(ErrKind::Timeout, format!("request timeout reading {label}"))
            })?;
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.map_err(classify_reqwest)?;
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(ProviderError::new(
                    ErrKind::Decode,
                    format!("{label} exceeded {MAX_RESPONSE_BYTES} byte response ceiling"),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Fetch the live set of served model ids from the provider's models route.
    ///
    /// Y-19: `kind == "azure-openai"` is intentionally short-circuited. The
    /// configured `base_url` is the deployment route
    /// (`…/openai/deployments/<dep>`), but the OpenAI-compatible `/models`
    /// endpoint lives at the account scope (`{account}/openai/models`) — so
    /// naively composing `endpoint_url(base, "azure-openai", "models", …)`
    /// would emit the malformed
    /// `…/openai/deployments/<dep>/models?api-version=…` URL and Azure would
    /// 404 it. Until we resolve the account-scope base explicitly, callers
    /// fall back to the operator-configured `model_ids` (probe + consult
    /// already handle an `Err` here as "use configured ids").
    pub async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        if self.is_azure() {
            return Err(ProviderError::new(
                ErrKind::Http,
                "list_models not supported for azure-openai (deployment-scoped \
                 base_url has no /models route; configure model_ids instead)",
            ));
        }
        let mut rb = self.client.get(self.endpoint("models"));
        if let Some((name, value)) = &self.auth_header {
            rb = rb.header(name.as_str(), value.as_str());
        }
        let resp = match timeout(self.request_timeout, rb.send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(classify_reqwest(e)),
            Err(_) => return Err(ProviderError::new(ErrKind::Timeout, "models list timeout")),
        };
        let status = resp.status();
        if !status.is_success() {
            return Err(ProviderError {
                message: format!("models HTTP {status}"),
                kind: if status.as_u16() == 429 {
                    ErrKind::RateLimit
                } else if status.is_server_error() {
                    ErrKind::Server
                } else {
                    ErrKind::Http
                },
                status: Some(status.as_u16()),
                retry_after: retry_after_header(resp.headers()),
                emitted: false,
                token_plan_limit: false,
                token_plan_resets_at: None,
                anthropic_error_body: None,
                reasoning: None,
                overload: status.as_u16() == 503 || status.as_u16() == 529,
                length_exhausted: None,
            });
        }
        let body = self.read_limited_body(resp, "models list").await?;
        let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
            ProviderError::new(ErrKind::Decode, format!("malformed models list: {e}"))
        })?;
        let ids = v
            .get("data")
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(String::from))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(ids)
    }

    fn body(&self, req: &ChatRequest) -> serde_json::Value {
        if self.is_anthropic() {
            // Anthropic Messages API has no `temperature` default at the
            // request level (it does — but the wire shape differs from
            // OpenAI's), and the system prompt extraction lives in
            // [`anthropic_body`]. Branching here keeps the OpenAI path
            // byte-for-byte unchanged for any non-anthropic provider.
            return anthropic_body(req);
        }
        if self.is_responses() {
            // OpenAI Responses API: `input` instead of `messages`,
            // `max_output_tokens` instead of `max_tokens`,
            // `reasoning: {effort: "..."}` instead of `reasoning_effort`,
            // and an inline `role: "system"` item for any system
            // message. The body helper lives in [`responses_body`].
            // Keeping it behind its own branch preserves the
            // `openai-chat` byte-for-byte contract for every other
            // kind (including `custom` and `azure-openai`).
            if self.request_stream {
                let mut req = req.clone();
                req.stream = true;
                return responses_body(&req);
            }
            return responses_body(req);
        }
        // Azure OpenAI intentionally falls through to the openai-chat
        // body builder: Azure's chat-completions body (`model`,
        // `messages`, `max_tokens`, `temperature`, `stream`,
        // `stream_options.include_usage`, `reasoning_effort`) is
        // structurally identical to OpenAI's, so a parallel
        // `azure_body()` helper would just duplicate the openai-chat
        // builder. The Azure wire adapter therefore differs from the
        // openai-chat branch ONLY in endpoint + auth header (see
        // [`Self::request`]) — every body field is shared.
        let openai_kind = matches!(
            self.kind.as_str(),
            "openai-chat" | "openai-responses" | "azure-openai"
        );
        let completion_limit =
            token_param_is_completion(&self.provider_id, &req.model, openai_kind);
        // OpenAI refuses fewer than 16 output tokens; other providers keep
        // exactly the limit the caller asked for.
        let token_limit = if openai_kind {
            req.max_tokens.max(16)
        } else {
            req.max_tokens
        };
        let mut body = serde_json::json!({
            "model": req.model,
            "messages": req.messages,
            (if completion_limit { "max_completion_tokens" } else { "max_tokens" }): token_limit,
            "stream": req.stream || self.request_stream,
        });
        let temperature_rejected = TEMPERATURE_REJECTIONS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .contains(&(self.provider_id.clone(), req.model.clone()));
        if let Some(temp) = req
            .temperature
            .filter(|_| model_accepts_temperature(&self.kind, &req.model) && !temperature_rejected)
        {
            body["temperature"] = serde_json::json!(temp);
        }
        if let Some(top_p) = req.top_p {
            body["top_p"] = serde_json::json!(top_p);
        }
        if let Some(top_k) = req.top_k {
            body["top_k"] = serde_json::json!(top_k);
        }
        if let Some(pp) = req.presence_penalty {
            body["presence_penalty"] = serde_json::json!(pp);
        }
        // Forwarded verbatim: vLLM hands these to the chat template, and some
        // templates gate whether the model emits usable content at all.
        if let Some(kwargs) = &req.chat_template_kwargs {
            body["chat_template_kwargs"] = kwargs.clone();
        }
        // Ask the backend to emit a final usage chunk so we can record real
        // prompt/completion token counts instead of guessing.
        if req.stream || self.request_stream {
            body["stream_options"] = serde_json::json!({ "include_usage": true });
        }
        // Pass reasoning effort straight through (LiteLLM/free-tier translate it to the
        // served model). Left unset => the model's own default behavior.
        if let Some(eff) = &req.reasoning_effort {
            body["reasoning_effort"] = serde_json::json!(eff);
        }
        // Forward `response_format` verbatim (OpenAI chat / Azure share this
        // body). Left unset => the provider's default text response.
        if let Some(response_format) = &req.response_format {
            body["response_format"] = response_format.clone();
        }
        body
    }

    fn request(&self, req: &ChatRequest) -> reqwest::RequestBuilder {
        if self.is_anthropic() {
            // Anthropic Messages API:
            //   * endpoint: POST {base}/v1/messages
            //   * headers: `x-api-key: <token>` + `anthropic-version: 2023-06-01`
            //   * body: `anthropic_body(req)`
            // No `Authorization: Bearer …` header — Anthropic's wire protocol
            // rejects it with 401. The credential resolution strips a
            // leading `Bearer ` from a pre-resolved `auth_header` value
            // (covers the `Env { var }` / `Bearer { token }` paths); an
            // `ApiKeyHeader { header: "x-api-key", … }` config re-uses its
            // already-stripped value verbatim.
            let mut rb = self
                .client
                .post(self.endpoint(ANTHROPIC_MESSAGES_SUFFIX))
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&self.body(req));
            if let Some(token) = self.anthropic_api_key() {
                rb = rb.header("x-api-key", token);
            }
            return rb;
        }
        if self.is_responses() {
            // OpenAI Responses API:
            //   * endpoint: POST {base}/v1/responses
            //   * headers: `Authorization: Bearer …` (same as
            //     chat-completions — the Responses API does not use
            //     `x-api-key` or any custom header), so the
            //     pre-resolved `auth_header` is applied verbatim.
            //   * body: `responses_body(req)`.
            // `reasoning_effort` mapping (`{"effort":"…"}` object)
            // lives inside `responses_body` so the helper stays a
            // pure `ChatRequest -> serde_json::Value` transformer.
            let mut rb = self
                .client
                .post(self.endpoint(RESPONSES_SUFFIX))
                .json(&self.body(req));
            if let Some((name, value)) = &self.auth_header {
                rb = rb.header(name.as_str(), value.as_str());
            }
            return rb;
        }
        if self.is_azure() {
            // Native Azure OpenAI wire adapter:
            //   * endpoint: POST {base}/chat/completions?api-version=…
            //     (the base already encodes the deployment route per the
            //     Azure OpenAI wire contract — `endpoint_url` adds the
            //     `?api-version` from the resolved `azure_api_version`).
            //   * headers: `api-key: <key>` (NOT `Authorization: Bearer …`).
            //     Azure authenticates with the literal `api-key` header on
            //     every Data Plane request; the bearer-shape credential the
            //     pre-resolved `auth_header` would emit is rejected with 401.
            //     `azure_api_key()` resolves the configured credential
            //     verbatim and strips a defensive `Bearer ` prefix if an
            //     operator copy-pasted a JWT into the env var (matches the
            //     Anthropic branch's safety net).
            //   * body: the openai-chat shape — Azure's chat-completions
            //     body is structurally identical to OpenAI's, so `body()`
            //     falls through to the chat-completions builder for
            //     `kind == "azure-openai"` (no parallel `azure_body()`
            //     helper to keep the wire surface in lockstep with the
            //     chat branch — mirrors how the openai-responses slice
            //     avoided duplicating code for the byte-for-byte-shared
            //     auth path).
            let mut rb = self
                .client
                .post(self.endpoint("chat/completions"))
                .json(&self.body(req));
            if let Some(key) = self.azure_api_key() {
                rb = rb.header("api-key", key);
            }
            return rb;
        }
        let mut rb = self
            .client
            .post(self.endpoint("chat/completions"))
            .json(&self.body(req));
        if let Some((name, value)) = &self.auth_header {
            rb = rb.header(name.as_str(), value.as_str());
        }
        rb
    }

    /// `true` when this provider is configured to use the Anthropic
    /// Messages API wire shape. Treats an empty/unset `kind` (the
    /// pre-`#[serde(default = "default_kind")]` legacy shape) as
    /// `openai-chat` so a config that never declared `kind` keeps the
    /// legacy behavior bit-for-bit.
    fn is_anthropic(&self) -> bool {
        self.kind == "anthropic"
    }

    /// `true` when this provider is configured to use the OpenAI
    /// Responses API wire shape (`POST {base}/v1/responses`). Sibling of
    /// [`Self::is_anthropic`]; checked after the Anthropic branch so a
    /// config that wants either shape gets the right wire format and
    /// the `openai-chat` byte-identical contract is preserved for the
    /// default / empty / unset / `azure-openai` / `custom` kinds.
    fn is_responses(&self) -> bool {
        self.kind == "openai-responses"
    }

    /// `true` when this provider is configured to use the native Azure
    /// OpenAI wire shape (`POST {base}/chat/completions?api-version=...`
    /// with an `api-key: <key>` header — NOT `Authorization: Bearer …`).
    /// Sibling of [`Self::is_anthropic`] and [`Self::is_responses`]; the
    /// body builder falls through to the openai-chat shape (Azure's
    /// chat-completions body is structurally identical to OpenAI's — see
    /// [`Self::body`] for the "azure reuses the chat body" contract), and
    /// only the endpoint + auth header differ. The deployment itself is
    /// encoded in the configured `base_url`
    /// (`…/openai/deployments/<deployment>`) per the Azure OpenAI wire
    /// contract, so the adapter does NOT maintain a separate deployment
    /// field — every SDK / curl example builds the URL the same way.
    fn is_azure(&self) -> bool {
        self.kind == "azure-openai"
    }

    /// Resolve the raw credential for an Anthropic provider call. Returns
    /// `None` when no credential is configured (Anthropic will respond 401
    /// with the same classification as an OpenAI 401 — the request still
    /// carries `x-api-key:` with an empty string in that case so the
    /// response shape stays uniform for tests).
    ///
    /// For `Env { var }` / `Bearer { token }` this strips the `Bearer `
    /// wrapper that [`Auth::header_pair`] applies; for `ApiKeyHeader { … }`
    /// the configured header name is irrelevant (Anthropic only honors
    /// `x-api-key`) so we use the raw resolved value directly.
    fn anthropic_api_key(&self) -> Option<String> {
        match &self.auth {
            Auth::None => None,
            Auth::Env { .. } | Auth::Bearer { .. } => self
                .auth
                .resolve()
                .map(|tok| strip_bearer_prefix(&tok).to_string()),
            Auth::ApiKeyHeader { .. } => self.auth.resolve(),
        }
    }

    /// Resolve the raw credential for an Azure OpenAI provider call.
    /// Azure authenticates with an `api-key: <key>` HEADER (NOT
    /// `Authorization: Bearer …`), and the configured credential is the
    /// api-key value verbatim — no `Bearer ` prefix to strip and no
    /// header-name remap. `ApiKeyHeader { header: "api-key", … }` (the
    /// recommended shape in `config.microsoft.toml`) sends the value
    /// as-is. `Env { var }` / `Bearer { token }` also feed the same raw
    /// value through — an operator who stored the Azure key in
    /// `AZURE_OPENAI_API_KEY` and configured `Env { var }` is supported
    /// without ceremony. Returns `None` when no credential is configured
    /// (Azure will respond 401 with the same classification an OpenAI 401
    /// would surface; the existing `classify_err -> from_status(401)`
    /// path picks it up).
    fn azure_api_key(&self) -> Option<String> {
        // `strip_bearer_prefix` is a no-op for the canonical
        // `api-key <32-hex-chars>` shape but is called defensively so a
        // future operator who copy-pastes a `Bearer eyJ...` JWT into the
        // env var still gets the bare token sent to Azure. Mirrors the
        // safety net the Anthropic branch applies for the same reason.
        self.auth
            .resolve()
            .map(|tok| strip_bearer_prefix(&tok).to_string())
    }

    /// Chat call. If `sink` is Some, decoded content is written to it live
    /// (e.g. stdout for `exec`). Streams when `req.stream`, otherwise reads the
    /// full body. Returns the full content + telemetry + usage, or a classified
    /// `ProviderError` the caller can use to drive retries + fallback.
    pub async fn stream_chat(
        &self,
        req: &ChatRequest,
        sink: Option<&mut dyn Write>,
    ) -> Result<ChatResult, ProviderError> {
        let mut tracked = sink.map(|sink| TrackedSink {
            sink,
            emitted: false,
        });
        let _permit = if crate::hanzo::is_hanzo_provider(&self.provider_id, &self.base_url) {
            Some(crate::hanzo::acquire_call_slot().await)
        } else {
            None
        };
        let result = timeout(
            self.request_timeout,
            self.stream_chat_inner(req, tracked.as_mut().map(|s| s as &mut dyn Write)),
        )
        .await;
        match result {
            Ok(result) => result,
            Err(_) => {
                let mut error = ProviderError::new(
                    ErrKind::Timeout,
                    format!(
                        "request timeout after {:?} (headers and body combined)",
                        self.request_timeout
                    ),
                );
                error.emitted = tracked.is_some_and(|s| s.emitted);
                Err(error)
            }
        }
    }

    async fn stream_chat_inner(
        &self,
        req: &ChatRequest,
        sink: Option<&mut dyn Write>,
    ) -> Result<ChatResult, ProviderError> {
        tracing::debug!(model = %req.model, stream = req.stream, max_tokens = req.max_tokens, "chat call");
        // A provider configured with `stream = true` forces the OpenAI-style
        // wire onto the streaming path (the body builders already send
        // `stream: true`), so first-token time is measured on call paths that
        // otherwise request non-streaming completions.
        let effective_stream = req.stream || self.request_stream;
        let sent = Instant::now();
        let resp = match self.send_with_wait_notices(req, sent).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(classify_reqwest(e)),
            Err(_) => {
                return Err(ProviderError::new(
                    ErrKind::Timeout,
                    format!("request timeout: no response in {:?}", self.request_timeout),
                ))
            }
        };
        let status = resp.status();
        let mut telemetry = telemetry_from_headers(resp.headers());
        telemetry.headers_ms = Some(sent.elapsed().as_millis() as u64);
        // Direct providers (not fronted by a LiteLLM proxy) don't emit the
        // `x-litellm-model-api-base` served-backend header. Fall back to this
        // provider's configured base_url so the served host is still known —
        // the policy gate verifies it against the free-host set (which includes
        // operator-declared-free providers), instead of failing strict mode for
        // lack of any api_base telemetry.
        if telemetry.api_base.is_none() {
            telemetry.api_base = Some(self.base_url.clone());
        }
        // KNEMON live capture: parse rate-limit headers off this response
        // and persist a snapshot to ~/.zoder/utilization.json. The route
        // planner reads that store on the next turn to gate subscriptions
        // against headroom. BEST-EFFORT — any parse / IO error must not
        // poison the request. The snapshot's `account_id` is the configured
        // plan's `effective_account_id` (not the literal `"default"`) so
        // two accounts on the same `(provider, tier)` never collide.
        capture_rate_limit_snapshot(
            resp.headers(),
            &self.base_url,
            &self.kind,
            &self.plan_label,
            &self.account_id,
        );
        // Plan-wall signal for the success path: a MiniMax gateway may
        // deliver the 2056 wall as a 2xx error frame instead of a 429, so
        // the consume_* parsers re-detect it there too.
        let mut token_plan_limit = false;
        if !status.is_success() {
            let code = status.as_u16();
            let retry_after = retry_after_header(resp.headers());
            let kind = match code {
                429 => ErrKind::RateLimit,
                500..=599 => ErrKind::Server,
                // Hanzo's gateway returns intermittent 401s (and the odd 408)
                // with a valid key. `hanzo::classify_http` calls those
                // transient, so retry them like a 5xx instead of failing the
                // call or tripping the breaker as a caller error.
                _ if crate::hanzo::is_hanzo_provider(&self.provider_id, &self.base_url)
                    && crate::hanzo::classify_http(code, "")
                        == crate::hanzo::CallClass::Transient =>
                {
                    ErrKind::Server
                }
                _ => ErrKind::Http,
            };
            let body = self
                .read_limited_body(resp, "HTTP error body")
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|error| format!("[{}]", error.message));
            if code == 400 {
                let lower = body.to_ascii_lowercase();
                let key = (self.provider_id.clone(), req.model.clone());
                if lower.contains("temperature")
                    && is_parameter_rejection(&lower)
                    && req.temperature.is_some()
                    && COMPATIBILITY_RETRIES
                        .get_or_init(Default::default)
                        .lock()
                        .unwrap()
                        .insert((key.0.clone(), key.1.clone(), "temperature".into()))
                {
                    TEMPERATURE_REJECTIONS
                        .get_or_init(Default::default)
                        .lock()
                        .unwrap()
                        .insert(key.clone());
                    return Box::pin(self.stream_chat_inner(req, sink)).await;
                }
                if !self.is_anthropic()
                    && !self.is_responses()
                    && is_parameter_rejection(&lower)
                    && (lower.contains("max_tokens") || lower.contains("max_completion_tokens"))
                {
                    // OpenAI's message names both parameters ("'max_tokens' is
                    // not supported ... use 'max_completion_tokens'"), so flip
                    // whichever one this request actually sent.
                    let sent_completion = token_param_is_completion(
                        &self.provider_id,
                        &req.model,
                        matches!(
                            self.kind.as_str(),
                            "openai-chat" | "openai-responses" | "azure-openai"
                        ),
                    );
                    if COMPATIBILITY_RETRIES
                        .get_or_init(Default::default)
                        .lock()
                        .unwrap()
                        .insert((key.0.clone(), key.1.clone(), "token_limit".into()))
                    {
                        TOKEN_PARAMETER_OVERRIDES
                            .get_or_init(Default::default)
                            .lock()
                            .unwrap()
                            .insert(key, !sent_completion);
                        return Box::pin(self.stream_chat_inner(req, sink)).await;
                    }
                }
            }
            // MiniMax M Plan wall (2026-10-17 quota incident): a 429 whose
            // body is the `rate_limit_error`/2056 envelope is a plan-limit
            // exhaustion, not transient throttling. Mark the error and
            // record the state persistently so routing skips this provider
            // until the window resets instead of retrying into the wall.
            token_plan_limit = code == 429 && crate::minimax::is_token_plan_limit_error(&body);
            if token_plan_limit {
                match crate::minimax::observe_token_plan_limit(
                    &self.provider_id,
                    &self.base_url,
                    &self.auth,
                )
                .await
                {
                    Ok(Some(limit)) => {
                        tracing::info!(
                            provider = %self.provider_id,
                            resets_at = ?limit.resets_at,
                            "Token Plan limit (2056) hit; provider skipped until window reset"
                        );
                    }
                    Ok(None) => {}
                    Err(e) => {
                        // Persistence failed: the state on disk is unchanged
                        // and a later observation can retry. Never block the
                        // chat call's fallback on it.
                        tracing::warn!(
                            provider = %self.provider_id,
                            "could not persist the Token Plan limit (2056): {e}"
                        );
                    }
                }
            }
            if code == 429 && crate::hanzo::is_hanzo_provider(&self.provider_id, &self.base_url) {
                crate::hanzo::observe_rate_limit_default();
            }
            return Err(ProviderError {
                message: format!("provider HTTP {status}: {}", redact(&body)),
                kind,
                status: Some(code),
                retry_after,
                emitted: false,
                token_plan_limit,
                token_plan_resets_at: token_plan_limit
                    .then(|| crate::minimax::observed_reset_at(&self.provider_id))
                    .flatten(),
                anthropic_error_body: None,
                reasoning: None,
                overload: code == 503 || code == 529,
                length_exhausted: None,
            });
        }
        if effective_stream {
            let r = self
                .consume_stream(req, resp, telemetry, sink, token_plan_limit)
                .await?;
            // Counter-fed KNEMON capture (Layer 3B) runs after the body
            // is consumed so we have prompt+completion to count. The
            // header-fed capture above already ran on the response
            // headers; for MiniMax that path is a clean no-op, so this
            // is the only signal that provider contributes. Best-effort.
            // `account_id` is the configured `effective_account_id` —
            // NOT the literal `"default"` — so two MiniMax accounts on
            // the same tier keep separate counter buckets.
            capture_counter_usage(
                &self.provider_id,
                &self.base_url,
                &self.plan_label,
                &self.account_id,
                r.prompt_tokens,
                r.completion_tokens,
                chrono::Utc::now(),
            );
            Ok(r)
        } else {
            let r = self
                .consume_full(req, resp, telemetry, sink, token_plan_limit)
                .await?;
            capture_counter_usage(
                &self.provider_id,
                &self.base_url,
                &self.plan_label,
                &self.account_id,
                r.prompt_tokens,
                r.completion_tokens,
                chrono::Utc::now(),
            );
            Ok(r)
        }
    }

    /// Non-streaming path: read the whole body and parse the completion object.
    /// `token_plan_limit` is the MiniMax plan-wall signal (429 body with
    /// code 2056) detected by [`Self::request`]. Only the Responses parser
    /// re-detects the wall on a 2xx body, and only when that body fails to
    /// parse; the chat-completions path relies on the 429 status.
    async fn consume_full(
        &self,
        req: &ChatRequest,
        resp: reqwest::Response,
        mut telemetry: CallTelemetry,
        sink: Option<&mut dyn Write>,
        token_plan_limit: bool,
    ) -> Result<ChatResult, ProviderError> {
        if self.is_anthropic() {
            return self.consume_full_anthropic(resp, telemetry, sink).await;
        }
        if self.is_responses() {
            return self
                .consume_full_responses(resp, telemetry, sink, token_plan_limit)
                .await;
        }
        let body = self.read_limited_body(resp, "chat completion").await?;
        let parsed: ChatCompletion = serde_json::from_slice(&body).map_err(|e| {
            ProviderError::new(
                ErrKind::Decode,
                format!("malformed chat-completion response: {e}"),
            )
        })?;
        telemetry.response_model = parsed.model;
        // Schema-invalid 2xx body guard: a response is not "successful" just
        // because the HTTP layer returned 2xx. We require at least one choice
        // whose `message` carries a nonempty final answer — mirroring the
        // streaming path's `saw_choice` check. Without this `{"choices":[{}]}`
        // would parse, `pick_text` would silently return `""`, the call would
        // succeed with no content, and a `--no-stream` / reviewer / health-
        // probe run could exit 0 while a billable reservation is reconciled
        // as a paid no-op. That is the failure mode the task pins: schema-
        // invalid wire traffic must surface as a Decode error.
        let choice = parsed.choices.into_iter().next().ok_or_else(|| {
            ProviderError::new(
                ErrKind::Decode,
                "malformed chat-completion response: no completion choices",
            )
        })?;
        if !choice.has_meaningful_message() {
            let reasoning = choice.message.as_ref().and_then(|msg| {
                msg.reasoning_content
                    .clone()
                    .or_else(|| msg.reasoning.clone())
            });
            // A choice that finished at `length` without any answer content
            // is NOT malformed wire data: the body parsed cleanly, the
            // choice is well-formed, and the provider terminated on purpose
            // because the `max_tokens` budget ran out (typically after the
            // model spent it all on hidden reasoning). Rejecting it as
            // "malformed" would hide the budget cause AND make the
            // reviewer's doubled-budget repair unreachable — that repair
            // only runs on an invalid-verdict completion, and this error
            // used to abort the chunk before the verdict parser could run.
            // Surface it as a distinct, non-retryable truncation so
            // budget-aware callers can retry once with a bigger budget
            // while every other path (oneshot exec, health probes) sees a
            // clear "spent the whole budget" message. A choice with NO
            // `finish_reason` is schema-invalid for the same reason as
            // before: keep the Decode error.
            if choice.finish_reason.as_deref() == Some("length") {
                let usage = parsed.usage.filter(Usage::is_meaningful);
                let mut error = ProviderError::new(
                    ErrKind::Truncation,
                    format!(
                        "completion ended at finish_reason \"length\" with no answer: \
the model spent the whole {}-token budget before producing any content",
                        req.max_tokens
                    ),
                );
                error.reasoning = reasoning.map(Box::new);
                error.length_exhausted = Some(EmptyLengthUsage {
                    prompt_tokens: usage.as_ref().and_then(|u| u.prompt_tokens),
                    completion_tokens: usage.as_ref().and_then(|u| u.completion_tokens),
                });
                return Err(error);
            }
            let mut error = ProviderError::new(
                ErrKind::Decode,
                "malformed chat-completion response: empty completion choice/message",
            );
            error.reasoning = reasoning.map(Box::new);
            return Err(error);
        }
        let msg = choice
            .message
            .expect("has_meaningful_message guarantees Some(_)");
        let content = msg
            .content
            .expect("has_meaningful_message guarantees nonempty content");
        let reasoning = msg.reasoning_content.or(msg.reasoning);
        if content.len() > MAX_CONTENT_BYTES {
            return Err(ProviderError::new(
                ErrKind::Decode,
                format!("decoded content exceeded {MAX_CONTENT_BYTES} byte ceiling"),
            ));
        }
        if let Some(s) = sink {
            let _ = s.write_all(content.as_bytes());
            let _ = s.flush();
        }
        let (prompt_tokens, completion_tokens, cached_prompt_tokens, cache_miss_tokens) =
            match parsed.usage {
                Some(u) => {
                    let cached_prompt_tokens = u.cached_prompt_tokens();
                    let cache_miss_tokens = u.cache_miss_tokens();
                    (
                        u.prompt_tokens,
                        u.completion_tokens,
                        cached_prompt_tokens,
                        cache_miss_tokens,
                    )
                }
                None => (None, None, None, None),
            };
        // No usage block (or an empty one): the answer stands, the counts are
        // unknown and the ledger records the call as cost-unknown. Say so.
        if prompt_tokens.is_none() && completion_tokens.is_none() {
            tracing::warn!(
                model = %req.model,
                "chat completion carried no usage block; token counts unknown, cost recorded as unknown"
            );
        }
        let tokens_out = completion_tokens.unwrap_or(0);
        Ok(ChatResult {
            content,
            reasoning,
            tokens_out,
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            cache_miss_tokens,
            telemetry,
        })
    }

    /// Anthropic non-streaming response: parse the Messages API JSON body
    /// (`{"content": [...], "usage": {...}}`) and translate the result into
    /// the same [`ChatResult`] shape the OpenAI path returns. Mirrors the
    /// schema-invalid-2xx guard: a body whose `content` array has no text
    /// block (e.g. only `type: "tool_use"`, or an empty array) MUST surface
    /// as `ErrKind::Decode` so a `--no-stream` / reviewer / health-probe
    /// call cannot exit Ok with an empty content and let a billable
    /// reservation reconcile as a no-op.
    async fn consume_full_anthropic(
        &self,
        resp: reqwest::Response,
        mut telemetry: CallTelemetry,
        sink: Option<&mut dyn Write>,
    ) -> Result<ChatResult, ProviderError> {
        let body = self.read_limited_body(resp, "anthropic message").await?;
        let parsed: AnthropicResponse = serde_json::from_slice(&body).map_err(|e| {
            ProviderError::new(
                ErrKind::Decode,
                format!("malformed anthropic response: {e}"),
            )
        })?;
        // A cut-off or refused answer cannot establish a completed review.
        if parsed
            .stop_reason
            .as_deref()
            .is_some_and(|reason| reason != "end_turn" && reason != "stop_sequence")
        {
            return Err(ProviderError::new(
                ErrKind::Truncation,
                format!(
                    "anthropic completion ended with stop reason {:?}",
                    parsed.stop_reason
                ),
            ));
        }
        // Same schema-invalid-2xx contract the OpenAI path enforces.
        if !parsed.has_meaningful_text() {
            return Err(ProviderError::new(
                ErrKind::Decode,
                "malformed anthropic response: empty content",
            ));
        }
        telemetry.response_model = parsed.model.clone();
        let content = parsed.joined_text();
        if content.len() > MAX_CONTENT_BYTES {
            return Err(ProviderError::new(
                ErrKind::Decode,
                format!("decoded content exceeded {MAX_CONTENT_BYTES} byte ceiling"),
            ));
        }
        if let Some(s) = sink {
            let _ = s.write_all(content.as_bytes());
            let _ = s.flush();
        }
        let (prompt_tokens, completion_tokens) = match parsed.usage {
            Some(ref u) => (u.input_tokens, u.output_tokens),
            None => (None, None),
        };
        let cached_prompt_tokens = parsed.cached_prompt_tokens();
        let tokens_out = completion_tokens.unwrap_or(0);
        Ok(ChatResult {
            content,
            reasoning: None,
            tokens_out,
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            cache_miss_tokens: None,
            telemetry,
        })
    }

    /// OpenAI Responses API non-streaming response: parse the
    /// `{"output": [...], "usage": {...}}` body and translate into the
    /// same [`ChatResult`] shape the chat and Anthropic paths return.
    /// Mirrors the schema-invalid-2xx guard both other paths enforce:
    /// a body whose `output` array has no `output_text` content block
    /// (e.g. an empty array, only `reasoning`-typed items, or only
    /// whitespace text) MUST surface as `ErrKind::Decode` so a
    /// `--no-stream` / reviewer / health-probe run cannot exit Ok with
    /// an empty content and let a billable reservation reconcile as a
    /// no-op. The Responses API surface has no analogue of
    /// `cached_prompt_tokens` (no `prompt_tokens_details.cached_tokens`
    /// block); `cached_prompt_tokens` is left `None` for the Responses
    /// path, matching the byte-level contract an OpenAI Codex
    /// `openai-responses` proxy would publish.
    /// `token_plan_limit`: the 429 body was the MiniMax plan wall (2056) —
    /// MiniMax's OpenAI-compatible endpoints can deliver it on a 200 as a
    /// typed error frame instead of a 429 status. The parameter exists so
    /// the `fail` closure (captured once, no mutable cell) can carry the
    /// flag onto every error this path produces. Anthropic callers pass
    /// `false`; the Anthropic wire never emits the 2056 envelope.
    async fn consume_full_responses(
        &self,
        resp: reqwest::Response,
        mut telemetry: CallTelemetry,
        sink: Option<&mut dyn Write>,
        token_plan_limit: bool,
    ) -> Result<ChatResult, ProviderError> {
        let body = self.read_limited_body(resp, "responses message").await?;
        // The plan wall can arrive as a 200 with an error envelope (the
        // 429-status arm already caught the common shape); re-detect it
        // here so the flag never depends on which status the gateway used.
        let token_plan_limit = token_plan_limit
            || crate::minimax::is_token_plan_limit_error(&String::from_utf8_lossy(&body));
        let parsed: ResponsesResponse = serde_json::from_slice(&body).map_err(|e| {
            let mut err = ProviderError::new(
                ErrKind::Decode,
                format!("malformed responses response: {e}"),
            );
            if token_plan_limit {
                err.token_plan_limit = true;
                err.token_plan_resets_at = crate::minimax::observed_reset_at(&self.provider_id);
            }
            err
        })?;
        if parsed
            .status
            .as_deref()
            .is_some_and(|status| status != "completed")
        {
            return Err(ProviderError::new(
                ErrKind::Truncation,
                format!("responses completion ended with status {:?}", parsed.status),
            ));
        }
        // Same schema-invalid-2xx contract as the other two branches.
        if !parsed.has_meaningful_text() {
            return Err(ProviderError::new(
                ErrKind::Decode,
                "malformed responses response: empty output text",
            ));
        }
        telemetry.response_model = parsed.model.clone();
        let content = parsed.joined_text();
        if content.len() > MAX_CONTENT_BYTES {
            return Err(ProviderError::new(
                ErrKind::Decode,
                format!("decoded content exceeded {MAX_CONTENT_BYTES} byte ceiling"),
            ));
        }
        if let Some(s) = sink {
            let _ = s.write_all(content.as_bytes());
            let _ = s.flush();
        }
        let (prompt_tokens, completion_tokens) = match parsed.usage {
            Some(ref u) => (u.input_tokens, u.output_tokens),
            None => (None, None),
        };
        let tokens_out = completion_tokens.unwrap_or(0);
        Ok(ChatResult {
            content,
            reasoning: None,
            tokens_out,
            prompt_tokens,
            completion_tokens,
            // The Responses API doesn't expose an OpenAI-shaped
            // `cached_tokens` block on a non-streaming response; the
            // cached-prompt telemetry cap stays at `None` for this
            // branch (see the doc comment for rationale).
            cached_prompt_tokens: None,
            cache_miss_tokens: None,
            telemetry,
        })
    }

    /// Streaming path: parse newline-delimited SSE frames as they arrive.
    /// Dispatched on `kind`: Anthropic events use a different envelope
    /// (`event: …` lines and `data: {...}` with `type: "content_block_delta"`
    /// / `message_delta` etc.) than OpenAI's `data: {"choices":[…]}` chunks,
    /// so the two paths run entirely separate parsers rather than sharing a
    /// single loop. The OpenAI loop below is byte-for-byte unchanged from
    /// the pre-Anthropic-adapter version.
    async fn consume_stream(
        &self,
        req: &ChatRequest,
        resp: reqwest::Response,
        mut telemetry: CallTelemetry,
        mut sink: Option<&mut dyn Write>,
        token_plan_limit: bool,
    ) -> Result<ChatResult, ProviderError> {
        if self.is_anthropic() {
            return self.consume_stream_anthropic(resp, telemetry, sink).await;
        }
        if self.is_responses() {
            return self
                .consume_stream_responses(resp, telemetry, sink, token_plan_limit)
                .await;
        }
        let deadline = Instant::now() + self.request_timeout;
        let mut content = String::new();
        let mut chunk_count: u64 = 0;
        let mut prompt_tokens: Option<u64> = None;
        let mut completion_tokens: Option<u64> = None;
        let mut cached_prompt_tokens: Option<u64> = None;
        let mut cache_miss_tokens: Option<u64> = None;
        // True once answer bytes have been written to the sink: a retry of this
        // same model would duplicate visible output.
        let mut emitted = false;
        let mut stream = resp.bytes_stream();
        let mut response_bytes = 0usize;
        // Accumulate raw bytes; split on the 0x0A byte so multibyte UTF-8 chars
        // that straddle network chunks are never corrupted.
        let mut buf: Vec<u8> = Vec::new();
        let fail = |kind: ErrKind, msg: String, emitted: bool| ProviderError {
            message: msg,
            kind,
            status: None,
            retry_after: None,
            emitted,
            token_plan_limit,
            token_plan_resets_at: None,
            anthropic_error_body: None,
            reasoning: None,
            overload: false,
            length_exhausted: None,
        };
        let mut done = false;
        let mut saw_choice = false;
        // True once a choice frame reported `finish_reason: "length"`. Like
        // `saw_choice`, the value is only read at the bottom of the
        // function, after the last frame has been consumed.
        let mut saw_length_finish = false;
        // Z-9: a stream that yields one or more `choices` frames but never
        // pushes a non-empty content delta must NOT be reconciled as a
        // successful completion — the billable reservation would otherwise
        // be paid out as a no-op. Mirrors the non-streaming
        // `has_meaningful_message()` guard at ~1205. Set when any non-empty
        // `pick_text` fragment is appended to `content`; a `choices: [{}]`
        // or `{"choices":[{"delta":{"content":""}}]}` stream leaves this
        // false and surfaces as `ErrKind::Decode` at the bottom of the
        // function, with `emitted` unchanged so the caller knows nothing
        // was written to the sink.
        let mut saw_content = false;
        // True once the model has emitted *any* non-empty generation delta —
        // answer text OR private reasoning. A reasoning model can spend its
        // whole stream emitting `reasoning_content` (dropped from `content`
        // unless `show_reasoning`) before it ever produces answer text; the
        // idle guard must arm on that first reasoning delta, otherwise a
        // provider that thinks for a while and then silently hangs is only
        // bounded by the much longer overall request budget instead of the
        // idle budget (the reported "no idle-stall guard while only reasoning
        // tokens stream" gap). Distinct from `saw_content`, which keeps its
        // Z-9 terminal meaning (a non-empty *answer* delta is required for
        // success).
        let mut saw_generation = false;
        let loop_started = Instant::now();
        let headers_wait = Duration::from_millis(telemetry.headers_ms.unwrap_or(0));
        // Armed when a `finish_reason` frame is seen: the post-finish
        // grace (see `POST_FINISH_GRACE_S`) then bounds the follow-up
        // reads that wait for the include_usage chunk + `[DONE]`.
        let post_finish_grace = self.post_finish_grace();
        let mut post_finish_deadline: Option<Instant> = None;
        // `data: [DONE]` is the end of the stream: stop reading at once
        // instead of waiting for the connection to close.
        let mut saw_done_marker = false;
        // Time-to-first-token budget: when set, a stream that produces no
        // generation delta (answer or reasoning) within this window fails as
        // a retryable timeout instead of riding the whole request budget.
        let first_token_deadline = self.first_token_timeout.map(|d| Instant::now() + d);
        loop {
            // Stall guard: bound each read by the smaller of idle budget and
            // remaining overall budget so a silently-hanging model fails fast
            // (-> recorded as a health failure -> breaker -> reroute).
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(fail(
                    ErrKind::Timeout,
                    format!("request timeout after {:?}", self.request_timeout),
                    emitted,
                ));
            }
            if !saw_generation {
                if let Some(ft) = first_token_deadline {
                    if Instant::now() >= ft {
                        return Err(fail(
                            ErrKind::Timeout,
                            format!(
                                "first-token timeout after {:?} (no token before response)",
                                self.first_token_timeout.expect("deadline set")
                            ),
                            emitted,
                        ));
                    }
                }
            }
            // Prompt prefill/queue latency is covered by the overall request
            // budget. The idle guard applies once generation begins — which
            // includes a stream that has so far emitted only reasoning.
            let step = match post_finish_deadline {
                // Measured from when `finish_reason` was seen, not per read:
                // the total post-finish wait is bounded by the grace.
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => {
                    let step = self.stream_read_step(saw_generation, false, remaining);
                    if saw_generation {
                        step
                    } else {
                        first_token_deadline.map_or(step, |ft| {
                            ft.saturating_duration_since(Instant::now()).min(step)
                        })
                    }
                }
            }
            .min(remaining);
            let next = match timeout(step, stream.next()).await {
                Ok(n) => n,
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Err(fail(
                            ErrKind::Timeout,
                            format!("request timeout after {:?}", self.request_timeout),
                            emitted,
                        ));
                    }
                    if !saw_generation {
                        if let Some(ft) = first_token_deadline {
                            if Instant::now() >= ft {
                                return Err(fail(
                                    ErrKind::Timeout,
                                    format!(
                                        "first-token timeout after {:?} (no token before response)",
                                        self.first_token_timeout.expect("deadline set")
                                    ),
                                    emitted,
                                ));
                            }
                        }
                        if self.wait_notice_interval.is_some() {
                            self.wait_notice(loop_started.elapsed() + headers_wait);
                            continue;
                        }
                    }
                    // Post-`finish_reason`: the grace expired without a
                    // `[DONE]` or a usage frame (a keep-alive connection
                    // that never closes). The answer is complete — end the
                    // stream as a success instead of failing the call.
                    if done {
                        break;
                    }
                    return Err(fail(
                        ErrKind::Timeout,
                        stream_stall_message(self.idle_timeout, saw_content),
                        emitted,
                    ));
                }
            };
            let Some(chunk) = next else {
                break;
            };
            let bytes = chunk.map_err(|e| {
                let mut pe = classify_reqwest(e);
                pe.emitted = emitted;
                pe
            })?;
            response_bytes = response_bytes.saturating_add(bytes.len());
            if response_bytes > MAX_RESPONSE_BYTES {
                return Err(fail(
                    ErrKind::Decode,
                    format!("stream exceeded {MAX_RESPONSE_BYTES} byte response ceiling"),
                    emitted,
                ));
            }
            buf.extend_from_slice(&bytes);
            if buf.len() > MAX_BUFFER_BYTES {
                return Err(fail(
                    ErrKind::Decode,
                    format!("stream buffer exceeded {MAX_BUFFER_BYTES} byte ceiling"),
                    emitted,
                ));
            }
            // SSE frames are newline-delimited "data: {...}" lines.
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                if nl > MAX_LINE_BYTES {
                    return Err(fail(
                        ErrKind::Decode,
                        format!("stream line exceeded {MAX_LINE_BYTES} byte ceiling"),
                        emitted,
                    ));
                }
                let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                let raw = std::str::from_utf8(&line_bytes[..nl]).map_err(|error| {
                    fail(
                        ErrKind::Decode,
                        format!("stream contained invalid UTF-8: {error}"),
                        emitted,
                    )
                })?;
                let line = raw.trim();
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload == "[DONE]" {
                    done = true;
                    saw_done_marker = true;
                    break;
                }
                // Post-`finish_reason`: the model is done generating. Only
                // `data: [DONE]` (handled above) and the usage-only chunk
                // an `include_usage` provider sends matter now. A content
                // frame arriving here is provider misbehavior — log it and
                // drop it (never appended to the answer); a
                // `{"error":...}` frame is still a hard error; malformed
                // post-finish JSON is ignored (the answer is complete and
                // the stream ends at `[DONE]`, EOF, or the grace).
                if done {
                    let val: Option<serde_json::Value> = serde_json::from_str(payload).ok();
                    tracing::debug!(?val, "post-finish frame parsed");
                    if let Some(err) = val.as_ref().and_then(|v| v.get("error")) {
                        return Err(fail(
                            ErrKind::Http,
                            format!("provider stream error: {}", redact(&err.to_string())),
                            emitted,
                        ));
                    }
                    if let Some(parsed) = val
                        .as_ref()
                        .and_then(|v| serde_json::from_value::<StreamChunk>(v.clone()).ok())
                    {
                        if parsed.choices.iter().any(|c| {
                            c.delta.content.as_deref().is_some_and(|t| !t.is_empty())
                                || c.delta
                                    .reasoning_content
                                    .as_deref()
                                    .is_some_and(|t| !t.is_empty())
                                || c.delta.reasoning.as_deref().is_some_and(|t| !t.is_empty())
                        }) {
                            tracing::debug!(
                                "ignoring content-bearing stream frame after finish_reason"
                            );
                        }
                        if let Some(u) = parsed.usage {
                            if u.prompt_tokens.is_some() {
                                prompt_tokens = u.prompt_tokens;
                            }
                            if u.completion_tokens.is_some() {
                                completion_tokens = u.completion_tokens;
                            }
                            if let Some(cached) = u.cached_prompt_tokens() {
                                cached_prompt_tokens = Some(cached);
                            }
                            if let Some(miss) = u.cache_miss_tokens() {
                                cache_miss_tokens = Some(miss);
                            }
                        }
                    }
                    continue;
                }
                let val: serde_json::Value = serde_json::from_str(payload).map_err(|error| {
                    fail(
                        ErrKind::Decode,
                        format!("malformed provider stream JSON: {error}"),
                        emitted,
                    )
                })?;
                // A streamed `{"error": ...}` frame is a real provider failure —
                // surfacing it (rather than skipping) prevents an error from
                // masquerading as an empty successful response.
                if let Some(err) = val.get("error") {
                    return Err(fail(
                        ErrKind::Http,
                        format!("provider stream error: {}", redact(&err.to_string())),
                        emitted,
                    ));
                }
                let parsed = serde_json::from_value::<StreamChunk>(val).map_err(|error| {
                    fail(
                        ErrKind::Decode,
                        format!("malformed provider stream frame: {error}"),
                        emitted,
                    )
                })?;
                if let Some(model) = parsed.model {
                    if telemetry
                        .response_model
                        .as_ref()
                        .is_some_and(|prior| prior != &model)
                    {
                        return Err(fail(
                            ErrKind::Decode,
                            "provider changed model during stream".into(),
                            emitted,
                        ));
                    }
                    telemetry.response_model = Some(model);
                }
                // Y-2: accept `finish_reason` in a choice delta as a terminal
                // marker alongside `[DONE]` — a final chunk carrying
                // `finish_reason: "stop"` (or `"length"`, `"content_filter"`,
                // etc.) means the model is done generating. Without this, a
                // well-formed stream that ends via `finish_reason` is
                // incorrectly flagged as truncated/incomplete.
                if parsed.choices.iter().any(|c| c.finish_reason.is_some()) {
                    done = true;
                    if post_finish_deadline.is_none() {
                        post_finish_deadline = Some(Instant::now() + post_finish_grace);
                    }
                }
                // Every successful frame must advance one of the two pieces of
                // stream state we understand: completion choices, or concrete
                // usage telemetry. `choices` and `delta` default when absent,
                // so this check is what rejects `{}` and inert frames such as
                // `{"choices":[],"usage":{}}`, while accepting a usage-only
                // frame whether it spells `choices: []` or omits the key. A
                // `{"choices":[{}]}` placeholder passes here and is rejected
                // at the end of the stream (no content delta).
                if parsed.choices.is_empty()
                    && !parsed.usage.as_ref().is_some_and(Usage::is_meaningful)
                {
                    return Err(fail(
                        ErrKind::Decode,
                        "malformed provider stream frame: expected a completion choice or meaningful usage telemetry"
                            .to_string(),
                        emitted,
                    ));
                }
                if let Some(u) = parsed.usage {
                    if u.prompt_tokens.is_some() {
                        prompt_tokens = u.prompt_tokens;
                    }
                    if u.completion_tokens.is_some() {
                        completion_tokens = u.completion_tokens;
                    }
                    if let Some(cached) = u.cached_prompt_tokens() {
                        cached_prompt_tokens = Some(cached);
                    }
                    if let Some(miss) = u.cache_miss_tokens() {
                        cache_miss_tokens = Some(miss);
                    }
                }
                if let Some(choice) = parsed.choices.into_iter().next() {
                    saw_choice = true;
                    if choice.finish_reason.as_deref() == Some("length") {
                        saw_length_finish = true;
                    }
                    if choice
                        .finish_reason
                        .as_deref()
                        .is_some_and(|reason| reason != "stop" && reason != "length")
                    {
                        return Err(fail(
                            ErrKind::Truncation,
                            format!(
                                "completion ended with finish reason {:?}",
                                choice.finish_reason
                            ),
                            emitted,
                        ));
                    }
                    let StreamChoice { delta, .. } = choice;
                    let meaningful_text = [
                        delta.content.as_deref(),
                        delta.reasoning_content.as_deref(),
                        delta.reasoning.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|text| text.chars().any(|c| !c.is_whitespace()));
                    let meaningful_tool = delta
                        .tool_calls
                        .as_ref()
                        .is_some_and(|calls| !calls.is_empty());
                    if meaningful_text || meaningful_tool {
                        self.note_activity();
                    }
                    // Arm the idle guard on the first non-empty delta of any
                    // kind — answer content or reasoning. See
                    // `saw_generation`; this is what closes the
                    // reasoning-only stall gap.
                    if delta.content.as_deref().is_some_and(|s| !s.is_empty())
                        || delta
                            .reasoning_content
                            .as_deref()
                            .is_some_and(|s| !s.is_empty())
                        || delta.reasoning.as_deref().is_some_and(|s| !s.is_empty())
                    {
                        if !saw_generation {
                            telemetry.first_token_ms =
                                Some((headers_wait + loop_started.elapsed()).as_millis() as u64);
                        }
                        saw_generation = true;
                    }
                    let piece = pick_text(
                        delta.content,
                        delta.reasoning_content,
                        delta.reasoning,
                        req.show_reasoning,
                    );
                    if !piece.is_empty() {
                        if content.len().saturating_add(piece.len()) > MAX_CONTENT_BYTES {
                            return Err(fail(
                                ErrKind::Decode,
                                format!(
                                    "decoded content exceeded {MAX_CONTENT_BYTES} byte ceiling"
                                ),
                                emitted,
                            ));
                        }
                        // Mirror the non-streaming `has_meaningful_message`
                        // contract: whitespace-only deltas do not count as
                        // a real answer, so a stream that pushes only
                        // whitespace (or a single non-content frame) is
                        // still schema-invalid and must surface as Decode
                        // at the bottom of the function. This stops a
                        // billable reservation from being reconciled as a
                        // paid no-op when the model "answered" with just
                        // a newline.
                        if piece.chars().any(|c| !c.is_whitespace()) {
                            saw_content = true;
                            self.note_meaningful_activity(&piece);
                        }
                        chunk_count += 1;
                        content.push_str(&piece);
                        if let Some(s) = sink.as_deref_mut() {
                            let _ = s.write_all(piece.as_bytes());
                            let _ = s.flush();
                            emitted = true;
                        }
                    }
                }
            }
            if saw_done_marker {
                break;
            }
        }
        if !done {
            if !buf.iter().all(|byte| byte.is_ascii_whitespace()) {
                return Err(fail(
                    ErrKind::Decode,
                    "stream ended with an incomplete SSE frame".to_string(),
                    emitted,
                ));
            }
            // NOTE: The error message deliberately names `[DONE]` specifically.
            // `finish_reason` is also accepted as a terminal signal on each
            // individual SSE chunk (see the Y-2 guard above that sets `done =
            // true` when `finish_reason` is present), but `[DONE]` is the
            // canonical OpenAI chat-stream terminator — the one every well-formed
            // response emits as the final SSE frame. Leading with `[DONE]` in the
            // error message gives operators and engineers the most precise signal
            // for triage (see gitlab.com/ncz-os/zoder MR !1 finding 1).
            return Err(fail(
                ErrKind::Truncation,
                "stream ended before terminal [DONE] marker - likely a premature disconnect"
                    .to_string(),
                emitted,
            ));
        }
        if !saw_choice {
            return Err(fail(
                ErrKind::Decode,
                "malformed completion stream: no valid completion choice".to_string(),
                emitted,
            ));
        }
        // Z-9 guard: a stream that carries a choice but no non-empty
        // content delta is schema-invalid in the same sense the
        // non-streaming `has_meaningful_message()` guard catches. We
        // must NOT credit the call as a 0-token success — a billable
        // reservation would be paid out as a no-op, and a
        // `--no-stream` / reviewer / health-probe run on the same
        // model would have surfaced as a Decode error on the
        // non-streaming path. The `emitted` flag stays at its
        // accumulated value so the caller (and the retry/fallback
        // classifier) can tell whether any bytes reached the sink.
        // The one exception: a stream that reported `finish_reason:
        // "length"` on an empty choice is the streaming analogue of the
        // non-streaming budget exhaustion — the provider terminated ON
        // PURPOSE because the `max_tokens` budget ran out (typically
        // after hidden reasoning). It is not malformed wire data; the
        // caller must be able to tell it apart so a budget-aware call
        // site can retry once with a bigger budget.
        if !saw_content {
            if saw_length_finish {
                let mut error = fail(
                    ErrKind::Truncation,
                    format!(
                        "completion ended at finish_reason \"length\" with no answer: \
the model spent the whole {}-token budget before producing any content",
                        req.max_tokens
                    ),
                    emitted,
                );
                error.length_exhausted = Some(EmptyLengthUsage {
                    prompt_tokens,
                    completion_tokens,
                });
                return Err(error);
            }
            return Err(fail(
                ErrKind::Decode,
                "malformed completion stream: empty completion choice (no content delta)"
                    .to_string(),
                emitted,
            ));
        }
        if saw_length_finish {
            return Err(fail(
                ErrKind::Truncation,
                "completion ended at finish_reason length".to_string(),
                emitted,
            ));
        }
        // Prefer authoritative usage; fall back to the streamed-chunk count.
        // A stream that never carried a usage frame is still a complete
        // answer: the token counts stay `None` (the ledger records the call
        // as cost-unknown) and the gap is logged so a $0 row is never read
        // as a free call.
        if prompt_tokens.is_none() && completion_tokens.is_none() {
            tracing::warn!(
                model = %req.model,
                chunks = chunk_count,
                "stream ended without a usage frame; token counts unknown, cost recorded as unknown"
            );
        }
        let tokens_out = completion_tokens.unwrap_or(chunk_count);
        Ok(ChatResult {
            content,
            reasoning: None,
            tokens_out,
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            cache_miss_tokens,
            telemetry,
        })
    }

    /// Anthropic SSE streaming parser. Mirrors the shape of the OpenAI
    /// streaming loop but consumes Anthropic's distinct event envelope:
    ///
    /// ```text
    /// event: message_start
    /// data: {"type":"message_start","message":{"id":"…","usage":{"input_tokens":N,"output_tokens":1}}}
    ///
    /// event: content_block_start
    /// data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}
    ///
    /// event: content_block_delta
    /// data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}
    ///
    /// event: content_block_stop
    /// data: {"type":"content_block_stop","index":0}
    ///
    /// event: message_delta
    /// data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":K}}
    ///
    /// event: message_stop
    /// data: {"type":"message_stop"}
    /// ```
    ///
    /// The parser accumulates `delta.text` fragments into the same
    /// `content` string the OpenAI path produces, captures the
    /// `input_tokens` / `output_tokens` usage off the appropriate events
    /// (`message_start` carries `input_tokens`; `message_delta` carries
    /// the final `output_tokens` so we don't need to guess), and treats
    /// `message_stop` as the terminal event. A mid-stream `event: error`
    /// (the only Anthropic-side way to surface an auth / rate-limit /
    /// overload rejection on a 2xx connection) is mapped onto the same
    /// `ErrKind::Http` shape the OpenAI streaming-error path uses, so
    /// downstream classification does not silently swallow it.
    async fn consume_stream_anthropic(
        &self,
        resp: reqwest::Response,
        mut telemetry: CallTelemetry,
        mut sink: Option<&mut dyn Write>,
    ) -> Result<ChatResult, ProviderError> {
        let deadline = Instant::now() + self.request_timeout;
        let mut content = String::new();
        let mut chunk_count: u64 = 0;
        let mut prompt_tokens: Option<u64> = None;
        let mut completion_tokens: Option<u64> = None;
        let mut cached_prompt_tokens: Option<u64> = None;
        let mut emitted = false;
        let mut stream = resp.bytes_stream();
        let mut response_bytes = 0usize;
        let mut buf: Vec<u8> = Vec::new();
        // Y-14: the Anthropic SSE parser attaches the typed error frame's
        // raw payload (`anthropic_error_body`) so `classify_err` can route an
        // `overloaded_error` / `rate_limit_error` to `Capacity` and an
        // `authentication_error` to `Unauthorized` -- identical to how a
        // 529 / 401 in the HTTP headers would classify. The default `None`
        // for non-Anthropic / non-error code paths keeps every other
        // caller's classification pipeline unchanged. Using a `Cell` lets
        // the existing 3-arg `fail` closure shape pick up the typed body
        // without having to retrofit the signature at every call site.
        let anthropic_error_body: std::cell::Cell<Option<Box<String>>> = std::cell::Cell::new(None);
        // The Anthropic wire carries 529-equivalent rejections as a mid-stream
        // `event: error` frame with `type: "overloaded_error"`. Mark that frame
        // so the error surfaces with `overload: true` and retry loops apply the
        // provider's overload backoff floor to it, exactly as they do for a
        // header-borne 503/529.
        let overload_flag = std::cell::Cell::new(false);
        let fail = |kind: ErrKind, msg: String, emitted: bool| ProviderError {
            anthropic_error_body: anthropic_error_body.take(),
            message: msg,
            kind,
            status: None,
            retry_after: None,
            emitted,
            token_plan_limit: false,
            token_plan_resets_at: None,
            reasoning: None,
            overload: overload_flag.get(),
            length_exhausted: None,
        };
        let mut done = false;
        let mut saw_text = false;
        // Arms the idle (stall) guard on the first generation event of any
        // kind -- answer text, extended-thinking / reasoning deltas, or tool
        // argument deltas -- not only on answer text. See `saw_generation`
        // in the chat-completions loop.
        let mut saw_generation = false;
        let loop_started = Instant::now();
        let headers_wait = Duration::from_millis(telemetry.headers_ms.unwrap_or(0));
        // Track the most recent `event:` line so the next `data:` line is
        // paired with the right envelope. SSE resets per-event, so we keep
        // the LAST seen event name until a new one arrives. A missing
        // `event:` line defaults to `"message"` (the spec's default event
        // type), which Anthropic never uses in practice for the messages
        // API — every real frame carries an explicit `event:` line.
        let mut current_event: Option<String> = None;
        let first_token_deadline = self.first_token_timeout.map(|d| Instant::now() + d);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(fail(
                    ErrKind::Timeout,
                    format!("request timeout after {:?}", self.request_timeout),
                    emitted,
                ));
            }
            if !saw_generation {
                if let Some(ft) = first_token_deadline {
                    if Instant::now() >= ft {
                        return Err(fail(
                            ErrKind::Timeout,
                            format!(
                                "first-token timeout after {:?} (no token before response)",
                                self.first_token_timeout.expect("deadline set")
                            ),
                            emitted,
                        ));
                    }
                }
            }
            let step = if !saw_generation {
                let step = self.stream_read_step(saw_generation, done, remaining);
                first_token_deadline.map_or(step, |ft| {
                    ft.saturating_duration_since(Instant::now()).min(step)
                })
            } else {
                self.stream_read_step(saw_generation, done, remaining)
            };
            let next = match timeout(step, stream.next()).await {
                Ok(n) => n,
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Err(fail(
                            ErrKind::Timeout,
                            format!("request timeout after {:?}", self.request_timeout),
                            emitted,
                        ));
                    }
                    if !saw_generation {
                        if let Some(ft) = first_token_deadline {
                            if Instant::now() >= ft {
                                return Err(fail(
                                    ErrKind::Timeout,
                                    format!(
                                        "first-token timeout after {:?} (no token before response)",
                                        self.first_token_timeout.expect("deadline set")
                                    ),
                                    emitted,
                                ));
                            }
                        }
                        if self.wait_notice_interval.is_some() {
                            self.wait_notice(loop_started.elapsed() + headers_wait);
                            continue;
                        }
                    }
                    return Err(fail(
                        ErrKind::Timeout,
                        stream_stall_message(self.idle_timeout, saw_text),
                        emitted,
                    ));
                }
            };
            let Some(chunk) = next else {
                break;
            };
            let bytes = chunk.map_err(|e| {
                let mut pe = classify_reqwest(e);
                pe.emitted = emitted;
                pe
            })?;
            response_bytes = response_bytes.saturating_add(bytes.len());
            if response_bytes > MAX_RESPONSE_BYTES {
                return Err(fail(
                    ErrKind::Decode,
                    format!("stream exceeded {MAX_RESPONSE_BYTES} byte response ceiling"),
                    emitted,
                ));
            }
            buf.extend_from_slice(&bytes);
            if buf.len() > MAX_BUFFER_BYTES {
                return Err(fail(
                    ErrKind::Decode,
                    format!("stream buffer exceeded {MAX_BUFFER_BYTES} byte ceiling"),
                    emitted,
                ));
            }
            // Anthropic SSE frames are CRLF- or LF-delimited, terminated by
            // a blank line. Process one frame at a time: a frame is a
            // sequence of `field: value` lines (we only care about
            // `event:` and `data:`) followed by an empty line.
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                if nl > MAX_LINE_BYTES {
                    return Err(fail(
                        ErrKind::Decode,
                        format!("stream line exceeded {MAX_LINE_BYTES} byte ceiling"),
                        emitted,
                    ));
                }
                let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                let raw = std::str::from_utf8(&line_bytes[..nl]).map_err(|error| {
                    fail(
                        ErrKind::Decode,
                        format!("stream contained invalid UTF-8: {error}"),
                        emitted,
                    )
                })?;
                let line = raw.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    // Blank line = end of frame. Nothing to dispatch —
                    // the per-line `event`/`data` updates above already
                    // happened. Reset `current_event` to its default
                    // (None) for the next frame, per the SSE spec
                    // (each event stands alone; the event type from a
                    // previous frame MUST NOT leak into a subsequent
                    // frame that omits its own `event:` line). The next
                    // `event:` line will re-populate `current_event`
                    // before the next `data:` line is dispatched.
                    current_event = None;
                    continue;
                }
                if let Some(ev) = line.strip_prefix("event:") {
                    current_event = Some(ev.trim().to_string());
                    continue;
                }
                if let Some(payload) = line.strip_prefix("data:") {
                    let payload = payload.trim();
                    if payload.is_empty() {
                        continue;
                    }
                    if payload == "[DONE]" {
                        // Anthropic never sends `[DONE]`; ignore (don't
                        // mark `done`) so we keep waiting for the
                        // terminal `message_stop` event.
                        continue;
                    }
                    let val: serde_json::Value =
                        serde_json::from_str(payload).map_err(|error| {
                            fail(
                                ErrKind::Decode,
                                format!("malformed anthropic stream JSON: {error}"),
                                emitted,
                            )
                        })?;
                    // Top-level `error` envelope: Anthropic emits
                    // `event: error` with a body shaped like
                    // `{"type":"error","error":{"type":"authentication_error",...}}`.
                    //
                    // Y-14: the typed envelope is the ONLY signal we get for
                    // an Anthropic 401/429/529 mid-stream rejection (the HTTP
                    // 200 that carried the body has no status to anchor on).
                    // Carry the raw payload through `anthropic_error_body`
                    // so `classify_err` routes an `overloaded_error` /
                    // `rate_limit_error` to `Capacity` (consult skips, no
                    // breaker trip) and an `authentication_error` /
                    // `permission_error` to `Unauthorized` (key rejected,
                    // no breaker trip), instead of the historical
                    // hard-coded `Error` that benches a healthy model
                    // behind a bad key or temporary overload.
                    if current_event.as_deref() == Some("error")
                        || val.get("type").and_then(|t| t.as_str()) == Some("error")
                    {
                        if val
                            .get("error")
                            .and_then(|e| e.get("type"))
                            .and_then(|t| t.as_str())
                            == Some("overloaded_error")
                        {
                            overload_flag.set(true);
                        }
                        anthropic_error_body.set(Some(Box::new(payload.to_string())));
                        return Err(fail(
                            ErrKind::Http,
                            format!("anthropic stream error: {}", redact(payload)),
                            emitted,
                        ));
                    }
                    match current_event.as_deref() {
                        Some("message_start") => {
                            // Carries `message.usage.input_tokens` (and
                            // `output_tokens` = 1 placeholder; we ignore
                            // the placeholder and wait for `message_delta`
                            // to set the authoritative output_tokens).
                            if let Some(input) = val
                                .get("message")
                                .and_then(|m| m.get("usage"))
                                .and_then(|u| u.get("input_tokens"))
                                .and_then(|n| n.as_u64())
                            {
                                prompt_tokens = Some(input);
                            }
                            if let Some(usage) = val
                                .get("message")
                                .and_then(|m| m.get("usage"))
                                .and_then(|u| u.get("cache_read_input_tokens"))
                                .and_then(|n| n.as_u64())
                            {
                                cached_prompt_tokens = Some(usage);
                            }
                        }
                        Some("content_block_delta") => {
                            // text_delta, thinking_delta and input_json_delta
                            // all prove the model is generating.
                            if !saw_generation {
                                telemetry.first_token_ms = Some(
                                    (headers_wait + loop_started.elapsed()).as_millis() as u64,
                                );
                            }
                            saw_generation = true;
                            // The deltas carry `delta.type` ∈
                            // {"text_delta","input_json_delta","thinking_delta"}.
                            // We only surface `text_delta` for parity
                            // with the OpenAI path's `content` field.
                            let piece = val
                                .get("delta")
                                .and_then(|d| d.get("text"))
                                .and_then(|t| t.as_str())
                                .unwrap_or_default();
                            let delta = val.get("delta");
                            let thinking = delta
                                .and_then(|d| d.get("thinking"))
                                .and_then(|v| v.as_str())
                                .unwrap_or_default();
                            let input_json = delta
                                .and_then(|d| d.get("partial_json"))
                                .and_then(|v| v.as_str())
                                .unwrap_or_default();
                            if [piece, thinking, input_json]
                                .into_iter()
                                .any(|text| text.chars().any(|c| !c.is_whitespace()))
                            {
                                self.note_activity();
                            }
                            if !piece.is_empty() {
                                self.note_meaningful_activity(piece);
                                saw_text = true;
                                if content.len().saturating_add(piece.len()) > MAX_CONTENT_BYTES {
                                    return Err(fail(
                                        ErrKind::Decode,
                                        format!(
                                            "decoded content exceeded {MAX_CONTENT_BYTES} byte ceiling"
                                        ),
                                        emitted,
                                    ));
                                }
                                chunk_count += 1;
                                content.push_str(piece);
                                if let Some(s) = sink.as_deref_mut() {
                                    let _ = s.write_all(piece.as_bytes());
                                    let _ = s.flush();
                                    emitted = true;
                                }
                            }
                        }
                        Some("message_delta") => {
                            // Carries the authoritative final
                            // `usage.output_tokens` (and optionally a
                            // stop_reason / stop_sequence, which we
                            // ignore for parity with the OpenAI path).
                            if let Some(out) = val
                                .get("usage")
                                .and_then(|u| u.get("output_tokens"))
                                .and_then(|n| n.as_u64())
                            {
                                completion_tokens = Some(out);
                            }
                            // Cache-read updates can also arrive here on
                            // long streams; sum with the value from
                            // `message_start` so a multi-block run keeps
                            // the running tally.
                            if let Some(extra) = val
                                .get("usage")
                                .and_then(|u| u.get("cache_read_input_tokens"))
                                .and_then(|n| n.as_u64())
                            {
                                cached_prompt_tokens =
                                    Some(cached_prompt_tokens.unwrap_or(0).saturating_add(extra));
                            }
                        }
                        Some("message_stop") => {
                            done = true;
                        }
                        // content_block_start / content_block_stop /
                        // ping / unknown: informational only, ignore.
                        _ => {}
                    }
                }
            }
            if done {
                break;
            }
        }
        if !buf.iter().all(|byte| byte.is_ascii_whitespace()) {
            return Err(fail(
                ErrKind::Decode,
                "stream ended with an incomplete SSE frame".to_string(),
                emitted,
            ));
        }
        if !done {
            return Err(fail(
                ErrKind::Truncation,
                "anthropic stream ended before terminal message_stop marker - likely a premature disconnect"
                    .to_string(),
                emitted,
            ));
        }
        // Schema-invalid-2xx guard for the streaming path: a successful
        // Anthropic stream MUST carry at least one text delta; a body
        // that connects, handshakes, and then closes with `message_stop`
        // having produced no `content_block_delta` with a text payload
        // is just as empty as the `{"choices":[{}]}` shape the OpenAI
        // path rejects.
        if !saw_text {
            return Err(fail(
                ErrKind::Decode,
                "malformed anthropic stream: no text content".to_string(),
                emitted,
            ));
        }
        let tokens_out = completion_tokens.unwrap_or(chunk_count);
        Ok(ChatResult {
            content,
            reasoning: None,
            tokens_out,
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            // The Anthropic stream publishes `cache_read_input_tokens`, which is
            // already folded into `cached_prompt_tokens`; it publishes no
            // miss count of its own.
            cache_miss_tokens: None,
            telemetry,
        })
    }

    /// OpenAI Responses API SSE streaming parser. Mirrors the shape of
    /// [`Self::consume_stream_anthropic`] but consumes the Responses
    /// API's distinct event envelope:
    ///
    /// ```text
    /// event: response.created
    /// data: {"type":"response.created","response":{"id":"…","model":"…"}}
    ///
    /// event: response.output_text.delta
    /// data: {"type":"response.output_text.delta","delta":"Hel"}
    ///
    /// event: response.output_text.delta
    /// data: {"type":"response.output_text.delta","delta":"lo"}
    ///
    /// event: response.completed
    /// data: {"type":"response.completed","response":{"usage":{"input_tokens":N,"output_tokens":K,"total_tokens":N+K}}}
    /// ```
    ///
    /// Text pieces arrive on `response.output_text.delta` (carrying a
    /// single `delta` string per event). Usage arrives on the terminal
    /// `response.completed` event under `response.usage.{input_tokens,
    /// output_tokens, total_tokens}`. Errors arrive as either an
    /// `event: error` or a typed `{"type":"response.failed", …}`
    /// envelope; both surface as `ErrKind::Http` (mirrors the way the
    /// Anthropic branch surfaces an inline stream error and the way
    /// the OpenAI-branch stream parser surfaces a `{"error":…}` data
    /// frame).
    ///
    /// `response.created` / `response.in_progress` /
    /// `response.output_item.added` / `response.content_part.added` /
    /// `response.output_text.done` / `response.content_part.done` /
    /// `response.output_item.done` / ping are recognized but ignored
    /// (the wire adapter does not surface any state from them, they
    /// exist to give a desktop-style consumer hooks for cursor +
    /// completion rendering). The Responses API uses typed
    /// `sequence_number` ordering rather than data-fragment ordering,
    /// which is fine for the byte-level text assembly this parser
    /// does.
    async fn consume_stream_responses(
        &self,
        resp: reqwest::Response,
        mut telemetry: CallTelemetry,
        mut sink: Option<&mut dyn Write>,
        token_plan_limit: bool,
    ) -> Result<ChatResult, ProviderError> {
        // The endpoint URL is read in `request()`; we accept the same
        // stall / idle / buffer / line ceilings the chat and
        // Anthropic branches accept so a hostile / misconfigured
        // backend cannot pin us in a read loop. (The dispatch site in
        // `consume_stream` forwards `&ChatRequest` for symmetry with
        // the chat branch; the Responses parser does not need it
        // because text deltas arrive as plain strings, not under
        // `pick_text`'s reasoning-content fan-out.)
        let deadline = Instant::now() + self.request_timeout;
        let mut content = String::new();
        let mut chunk_count: u64 = 0;
        let mut prompt_tokens: Option<u64> = None;
        let mut completion_tokens: Option<u64> = None;
        // Responses API emits no cache-token surface on its SSE
        // terminal event (the chat branch's `cached_prompt_tokens`
        // comes from `prompt_tokens_details.cached_tokens`, which
        // the Responses stream does not publish). Leave it
        // unconditionally `None` so the wire adapter doesn't carry
        // a phantom value an operator inspecting the run log
        // would otherwise assume came from a typed envelope.
        let mut emitted = false;
        let mut stream = resp.bytes_stream();
        let mut response_bytes = 0usize;
        let mut buf: Vec<u8> = Vec::new();
        let fail = |kind: ErrKind, msg: String, emitted: bool| ProviderError {
            message: msg,
            kind,
            status: None,
            retry_after: None,
            emitted,
            token_plan_limit,
            token_plan_resets_at: None,
            anthropic_error_body: None,
            reasoning: None,
            overload: false,
            length_exhausted: None,
        };
        let mut done = false;
        let mut saw_text = false;
        // Arms the idle (stall) guard on the first generation event of any
        // kind -- answer text, extended-thinking / reasoning deltas, or tool
        // argument deltas -- not only on answer text. See `saw_generation`
        // in the chat-completions loop.
        let mut saw_generation = false;
        let loop_started = Instant::now();
        let headers_wait = Duration::from_millis(telemetry.headers_ms.unwrap_or(0));
        let mut current_event: Option<String> = None;
        let first_token_deadline = self.first_token_timeout.map(|d| Instant::now() + d);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(fail(
                    ErrKind::Timeout,
                    format!("request timeout after {:?}", self.request_timeout),
                    emitted,
                ));
            }
            if !saw_generation {
                if let Some(ft) = first_token_deadline {
                    if Instant::now() >= ft {
                        return Err(fail(
                            ErrKind::Timeout,
                            format!(
                                "first-token timeout after {:?} (no token before response)",
                                self.first_token_timeout.expect("deadline set")
                            ),
                            emitted,
                        ));
                    }
                }
            }
            let step = if !saw_generation {
                let step = self.stream_read_step(saw_generation, done, remaining);
                first_token_deadline.map_or(step, |ft| {
                    ft.saturating_duration_since(Instant::now()).min(step)
                })
            } else {
                self.stream_read_step(saw_generation, done, remaining)
            };
            let next = match timeout(step, stream.next()).await {
                Ok(n) => n,
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Err(fail(
                            ErrKind::Timeout,
                            format!("request timeout after {:?}", self.request_timeout),
                            emitted,
                        ));
                    }
                    if !saw_generation {
                        if let Some(ft) = first_token_deadline {
                            if Instant::now() >= ft {
                                return Err(fail(
                                    ErrKind::Timeout,
                                    format!(
                                        "first-token timeout after {:?} (no token before response)",
                                        self.first_token_timeout.expect("deadline set")
                                    ),
                                    emitted,
                                ));
                            }
                        }
                        if self.wait_notice_interval.is_some() {
                            self.wait_notice(loop_started.elapsed() + headers_wait);
                            continue;
                        }
                    }
                    return Err(fail(
                        ErrKind::Timeout,
                        stream_stall_message(self.idle_timeout, saw_text),
                        emitted,
                    ));
                }
            };
            let Some(chunk) = next else {
                break;
            };
            let bytes = chunk.map_err(|e| {
                let mut pe = classify_reqwest(e);
                pe.emitted = emitted;
                pe
            })?;
            response_bytes = response_bytes.saturating_add(bytes.len());
            if response_bytes > MAX_RESPONSE_BYTES {
                return Err(fail(
                    ErrKind::Decode,
                    format!("stream exceeded {MAX_RESPONSE_BYTES} byte response ceiling"),
                    emitted,
                ));
            }
            buf.extend_from_slice(&bytes);
            if buf.len() > MAX_BUFFER_BYTES {
                return Err(fail(
                    ErrKind::Decode,
                    format!("stream buffer exceeded {MAX_BUFFER_BYTES} byte ceiling"),
                    emitted,
                ));
            }
            // Responses API SSE frames are CRLF- or LF-delimited
            // `field: value` lines separated by a blank line. The
            // frame loop tracks `event:` lines alongside `data:` ones
            // (same contract the Anthropic branch uses) so the next
            // `data:` line is paired with the correct envelope.
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                if nl > MAX_LINE_BYTES {
                    return Err(fail(
                        ErrKind::Decode,
                        format!("stream line exceeded {MAX_LINE_BYTES} byte ceiling"),
                        emitted,
                    ));
                }
                let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                let raw = std::str::from_utf8(&line_bytes[..nl]).map_err(|error| {
                    fail(
                        ErrKind::Decode,
                        format!("stream contained invalid UTF-8: {error}"),
                        emitted,
                    )
                })?;
                let line = raw.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    // Blank line = end of frame. Reset `current_event`
                    // to its default (None) so the next frame's `data:`
                    // line is paired with the correct envelope — the
                    // SSE spec says each event stands alone, and the
                    // Responses API parser uses `current_event` (with a
                    // `val.type` fallback) to choose which dispatch arm
                    // to take, so a stale value from the previous frame
                    // would silently mis-classify a subsequent frame
                    // that omits `event:`.
                    current_event = None;
                    continue;
                }
                if let Some(ev) = line.strip_prefix("event:") {
                    current_event = Some(ev.trim().to_string());
                    continue;
                }
                if let Some(payload) = line.strip_prefix("data:") {
                    let payload = payload.trim();
                    if payload.is_empty() {
                        continue;
                    }
                    // The Responses API doesn't terminate with a
                    // `[DONE]` sentinel the way the chat-completions
                    // stream does; the equivalent is the
                    // `response.completed` typed event handled below.
                    // Ignore any `[DONE]` sentinel defensively in case
                    // a gateway proxy interposes one.
                    if payload == "[DONE]" {
                        continue;
                    }
                    let val: serde_json::Value =
                        serde_json::from_str(payload).map_err(|error| {
                            fail(
                                ErrKind::Decode,
                                format!("malformed responses stream JSON: {error}"),
                                emitted,
                            )
                        })?;
                    let event_type = current_event
                        .as_deref()
                        .or_else(|| val.get("type").and_then(|t| t.as_str()));
                    // Top-level / `event: error` envelope. Mirrors
                    // the same heuristic the Anthropic branch uses
                    // to surface an inline stream error so an
                    // HTTP-200 + error-frame cannot masquerade as a
                    // successful empty response.
                    if event_type == Some("error")
                        || val.get("type").and_then(|t| t.as_str()) == Some("error")
                    {
                        let mut token_plan_limit = token_plan_limit;
                        if !token_plan_limit && crate::minimax::is_token_plan_limit_error(payload) {
                            token_plan_limit = true;
                            if let Err(e) = crate::minimax::observe_token_plan_limit(
                                &self.provider_id,
                                &self.base_url,
                                &self.auth,
                            )
                            .await
                            {
                                // Persistence failed; the state on disk is
                                // unchanged and a later observation can retry.
                                tracing::warn!(
                                    provider = %self.provider_id,
                                    "could not persist the Token Plan limit (2056): {e}"
                                );
                            }
                        }
                        if token_plan_limit {
                            let mut e = fail(
                                ErrKind::RateLimit,
                                format!("provider stream error: {}", redact(payload)),
                                emitted,
                            );
                            e.token_plan_limit = true;
                            e.token_plan_resets_at =
                                crate::minimax::observed_reset_at(&self.provider_id);
                            return Err(e);
                        }
                        return Err(fail(
                            ErrKind::Http,
                            format!("responses stream error: {}", redact(payload)),
                            emitted,
                        ));
                    }
                    // `response.failed` carries the same operational
                    // outcome as an inline `error` event (the
                    // request was rejected by the backend mid-flight
                    // after a 200 had been written) — surface as
                    // `ErrKind::Http`, identical envelope shape.
                    if event_type == Some("response.failed") {
                        return Err(fail(
                            ErrKind::Http,
                            format!("responses stream failed: {}", redact(payload)),
                            emitted,
                        ));
                    }
                    // Any `*.delta` event (output text, reasoning text /
                    // summary, function-call arguments) proves generation
                    // has begun, so the idle guard arms on it.
                    if event_type.is_some_and(|t| t.ends_with(".delta")) {
                        let delta = val
                            .get("delta")
                            .and_then(|delta| delta.as_str())
                            .unwrap_or_default();
                        self.note_meaningful_activity(delta);
                        if !saw_generation {
                            telemetry.first_token_ms =
                                Some((headers_wait + loop_started.elapsed()).as_millis() as u64);
                        }
                        saw_generation = true;
                    }
                    match event_type {
                        // Text deltas: the Responses API carries the
                        // raw fragment in a top-level `delta` string
                        // (NOT inside a `delta: {text: "..."}`
                        // wrapper). Accumulate onto `content` and
                        // write through to the sink byte-for-byte
                        // so `sink` and `content` agree.
                        Some("response.output_text.delta") => {
                            let piece = val
                                .get("delta")
                                .and_then(|d| d.as_str())
                                .unwrap_or_default();
                            if !piece.is_empty() {
                                saw_text = true;
                                if content.len().saturating_add(piece.len()) > MAX_CONTENT_BYTES {
                                    return Err(fail(
                                        ErrKind::Decode,
                                        format!(
                                            "decoded content exceeded {MAX_CONTENT_BYTES} byte ceiling"
                                        ),
                                        emitted,
                                    ));
                                }
                                chunk_count += 1;
                                content.push_str(piece);
                                if let Some(s) = sink.as_deref_mut() {
                                    let _ = s.write_all(piece.as_bytes());
                                    let _ = s.flush();
                                    emitted = true;
                                }
                            }
                        }
                        // Terminal event: `response.completed` carries
                        // the authoritative usage under
                        // `response.usage.{input_tokens,
                        // output_tokens, total_tokens}`. The
                        // `total_tokens` field is accepted for
                        // future-compat but we only ever surface
                        // prompt + completion upstream to match the
                        // chat + Anthropic branch contract.
                        Some("response.completed") => {
                            if let Some(usage) = val.get("response").and_then(|r| r.get("usage")) {
                                if let Some(p) = usage.get("input_tokens").and_then(|n| n.as_u64())
                                {
                                    prompt_tokens = Some(p);
                                }
                                if let Some(c) = usage.get("output_tokens").and_then(|n| n.as_u64())
                                {
                                    completion_tokens = Some(c);
                                }
                            }
                            done = true;
                        }
                        // response.created /
                        // response.in_progress /
                        // response.output_item.added /
                        // response.content_part.added /
                        // response.output_text.done /
                        // response.content_part.done /
                        // response.output_item.done / unknown:
                        // informational only, ignore (the OpenAI
                        // Responses SSE spec calls these lifecycle
                        // events and they don't carry text the
                        // byte-level assembler would otherwise
                        // need).
                        _ => {}
                    }
                }
            }
            if done {
                break;
            }
        }
        if !buf.iter().all(|byte| byte.is_ascii_whitespace()) {
            return Err(fail(
                ErrKind::Decode,
                "stream ended with an incomplete SSE frame".to_string(),
                emitted,
            ));
        }
        if !done {
            return Err(fail(
                ErrKind::Truncation,
                "responses stream ended before terminal response.completed marker - likely a premature disconnect"
                    .to_string(),
                emitted,
            ));
        }
        if !saw_text {
            return Err(fail(
                ErrKind::Decode,
                "malformed responses stream: no output text".to_string(),
                emitted,
            ));
        }
        let tokens_out = completion_tokens.unwrap_or(chunk_count);
        Ok(ChatResult {
            content,
            reasoning: None,
            tokens_out,
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens: None,
            cache_miss_tokens: None,
            telemetry,
        })
    }
}

fn uses_completion_tokens(model_id: &str) -> bool {
    let m = model_id.to_ascii_lowercase();
    let m = m.strip_prefix("openai/").unwrap_or(&m);
    ["o1", "o3", "o4"].iter().any(|p| {
        m == *p
            || m.strip_prefix(p)
                .is_some_and(|s| s.starts_with('-') || s.starts_with('_'))
    }) || gpt_5_plus_rest(m).is_some()
}

/// Heuristic: turn a `reqwest::header::HeaderMap` + configured `base_url`
/// into a [`crate::utilization::Provider`] so we know which key the live
/// snapshot belongs under. The header set is the source of truth — a
/// Codex response always carries `x-codex-*`, an Anthropic response
/// always carries `anthropic-ratelimit-unified-*` / `anthropic-ratelimit-*`.
/// `base_url` is only consulted when no known headroom header is present,
/// in which case we fall back to a host-name lookup so a MiniMax response
/// (no headroom headers at all) classifies correctly as
/// `MiniMax` rather than collapsing into `Other` — the counter-fed wire-up
/// keys off the typed variant.
fn detect_utilization_provider(
    headers: &reqwest::header::HeaderMap,
    base_url: &str,
) -> Option<crate::utilization::Provider> {
    // Fast path: headroom headers beat host heuristics. Use the public
    // detector so we agree with the parser on what counts.
    if let Some(p) = crate::utilization::Provider::detect(&ReqwestHeaderProbe(headers)) {
        return Some(p);
    }
    let lowered = base_url.to_ascii_lowercase();
    if lowered.contains("minimax") {
        // MiniMax does not emit headroom headers; classify as the typed
        // `MiniMax` variant so the counter-fed `record_counter` path
        // can key utilization under its own `(provider, account, plan)`
        // triple and the header-fed path is a clean no-op.
        return Some(crate::utilization::Provider::MiniMax);
    }
    None
}

/// Adapter for the one-shot capture: same case-insensitive lookup the
/// parsers already expect.
struct ReqwestHeaderProbe<'a>(&'a reqwest::header::HeaderMap);

impl<'a> crate::utilization::HeaderLookup for ReqwestHeaderProbe<'a> {
    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(|v| v.to_str().ok())
    }
}

/// Best-effort capture of live subscription telemetry off a chat-call
/// response. Maps the response's headers to a [`crate::utilization::Provider`],
/// parses any headroom window, and persists it via
/// [`crate::utilization::UtilizationStore::record`]. NEVER returns an
/// error — parse or IO failures are logged at debug and swallowed, so a
/// stale disk or a provider that started publishing a brand-new header
/// shape can never fail the in-flight request.
///
/// `account_id` is the configured
/// [`crate::config::SubscriptionPlan::effective_account_id`] of the
/// provider that served this response — KNEMON's per-account identity.
/// The HTTP wire doesn't publish the account, so we read it from the
/// provider config. A legacy provider that omits `account_id` resolves
/// to [`DEFAULT_ACCOUNT_ID`], preserving byte-for-byte the pre-fix
/// behavior on a single-account config. Two providers on the same
/// `(vendor, tier)` with different `account_id`s now keep separate
/// `(provider, account_id, plan)` rows. The configured plan label is
/// passed by `OpenAiProvider` and normalized after parsing so capture
/// and scenario/report lookup use the same tuple even when Codex
/// publishes a different display label.
fn capture_rate_limit_snapshot(
    headers: &reqwest::header::HeaderMap,
    base_url: &str,
    _kind: &str,
    plan: &str,
    account_id: &str,
) {
    let Some(provider) = detect_utilization_provider(headers, base_url) else {
        return;
    };
    let Some(mut snap) =
        crate::utilization::RateLimitSnapshot::from_headers(headers, provider, account_id, plan)
    else {
        return;
    };
    // Codex may publish its own plan label. The utilization-store key must
    // nevertheless use the configured subscription tier, which is what the
    // scenario/report readers resolve. Keep the provider value in the window
    // data, but normalize the storage key to the configured plan.
    snap.plan = plan.to_string();
    let Some(path) = crate::utilization::default_store_path() else {
        return;
    };
    // Open the store (cheap — empty file when missing), upsert, save.
    // We tolerate open failures (corrupt JSON, permission denied) so a
    // stale store on disk can't break the live chat path.
    let Ok(mut store) = crate::utilization::UtilizationStore::open(&path) else {
        tracing::debug!(?path, "utilization store open failed; skipping capture");
        return;
    };
    if !store.record(&snap, chrono::Utc::now()) {
        tracing::debug!(provider = ?snap.provider, "utilization snapshot had no windows");
    }
}

/// KNEMON Layer 3B — counter-fed capture for providers (MiniMax) that
/// publish no rate-limit headers. Increment the running token total for
/// the provider's monthly counter window and recompute `used_percent`
/// from the persisted cap. The cap is looked up lazily from the bundled
/// tier catalog on first sight and cached on the store; subsequent calls
/// just increment.
///
/// BEST-EFFORT — never returns an error, never poisons the request. The
/// header-fed [`capture_rate_limit_snapshot`] above runs first and is
/// the path for codex/anthropic; this function is the counterpart that
/// catches the no-header providers so they don't silently leak.
///
/// `account_id` is the configured
/// [`crate::config::SubscriptionPlan::effective_account_id`] of the
/// provider that served the response (see
/// [`capture_rate_limit_snapshot`] for the rationale). Counter rows
/// are keyed on `(provider, account_id, plan, window_name)`, so two
/// MiniMax accounts on the same tier now keep separate buckets instead
/// of colliding on the legacy `"default"` key.
///
/// Only windows with `observability = Counter` are incremented;
/// `PercentOnly` windows are intentionally untouched (the spec is
/// explicit: "Only windows with observability=Counter accumulate token
/// counts; PercentOnly windows are never locally computed").
fn capture_counter_usage(
    provider_id: &str,
    base_url: &str,
    plan: &str,
    account_id: &str,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    now: chrono::DateTime<chrono::Utc>,
) {
    // Detection: "minimax" appears in the provider id OR the base_url.
    // Either signal alone is enough; we OR them so an operator can
    // configure the provider with any id and route via a base_url that
    // names minimax, or vice versa.
    let id_lc = provider_id.to_ascii_lowercase();
    let url_lc = base_url.to_ascii_lowercase();
    if !id_lc.contains("minimax") && !url_lc.contains("minimax") {
        return;
    }
    // Total token count for this response. `usage.total_tokens` would
    // win if it were available, but the wire-shape we currently parse
    // only exposes prompt+completion — the spec explicitly handles this:
    // "carries token usage (usage.total_tokens or prompt+completion)".
    let total_tokens: f64 = match (prompt_tokens, completion_tokens) {
        (Some(p), Some(c)) => (p as f64) + (c as f64),
        (Some(p), None) => p as f64,
        (None, Some(c)) => c as f64,
        (None, None) => return, // No usage to count — the response just
                                // didn't carry it (e.g. streaming without `stream_options.include_usage`).
    };
    if total_tokens <= 0.0 {
        return;
    }
    let Some(path) = crate::utilization::default_store_path() else {
        return;
    };
    let Ok(mut store) = crate::utilization::UtilizationStore::open(&path) else {
        tracing::debug!(
            ?path,
            "utilization store open failed; skipping counter capture"
        );
        return;
    };
    // Cap resolution: look up the catalog once, find the Counter window
    // for the configured plan, and seed the store with the cap. The set is
    // idempotent (subsequent calls overwrite the same value, then
    // `record_counter` recomputes percent from the latest used_tokens).
    //
    // Calendar reset wiring (Finding #4): for every Counter window
    // declared by the catalog, also bind a `period_id` derived from
    // `now` so a later `record_counter` call that crosses a calendar
    // boundary atomically zeros `used_tokens` before applying the
    // increment. We compute the period for the SAME `now` the increment
    // uses (no clock skew between seed and increment), and we honor
    // the catalog's `ResetKind` — only calendar windows are period-
    // bound; rolling windows stay un-bound and never auto-reset.
    let catalog = crate::subscription_tiers::TierCatalog::bundled();
    if let Some(entry) = catalog.tier("minimax", plan) {
        for w in &entry.windows {
            if matches!(w.observability, crate::config::Observability::Counter) {
                store.set_counter_rolling_hours(
                    crate::utilization::Provider::MiniMax,
                    account_id,
                    plan,
                    &w.name,
                    (w.reset == crate::config::ResetKind::Rolling).then_some(w.hours),
                    now,
                );
                store.set_counter_cap(
                    crate::utilization::Provider::MiniMax,
                    account_id,
                    plan,
                    &w.name,
                    w.cap,
                    now,
                );
                let period_id = match w.reset {
                    crate::config::ResetKind::CalendarMonthly => {
                        crate::utilization::period_id_for(now)
                    }
                    crate::config::ResetKind::CalendarDaily => {
                        Some(now.format("%Y-%m-%d").to_string())
                    }
                    crate::config::ResetKind::Rolling => None,
                };
                store.set_counter_period_id(
                    crate::utilization::Provider::MiniMax,
                    account_id,
                    plan,
                    &w.name,
                    period_id,
                    now,
                );
            }
        }
    } else {
        tracing::debug!(
            plan,
            "minimax plan not in catalog; counter capture will run cap-less"
        );
    }
    // Increment the monthly window (the only Counter window the catalog
    // declares for `minimax-max` per the Layer 3B spec). If a future
    // catalog adds more Counter windows (e.g. a weekly counter), this
    // call would need to iterate the same `windows` list the cap-loop
    // just walked; today a single monthly window is enough.
    store.record_counter(
        crate::utilization::Provider::MiniMax,
        account_id,
        plan,
        "monthly",
        total_tokens,
        now,
    );
    // Best-effort persist. Mirror the header path: tolerate IO failure so
    // a transient disk hiccup never breaks a chat call.
    let _ = store.save();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        Auth, BillingMode, Observability, QuotaUnit, QuotaWindow, ResetKind, SubscriptionPlan,
    };

    // -----------------------------------------------------------------------
    // Y-15: Truncation error kind — streaming EOF before terminal marker.
    //
    // The reliability audit (MR !1 finding 1) identified that streaming EOF
    // before [DONE]/finish_reason should be classified as a Truncation error,
    // not a Decode error. A truncation is a transient network/server issue
    // that should be retryable (if nothing was emitted), unlike a decode
    // error which indicates malformed data.
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // Provider client discipline: overload backoff floor + Retry-After forms.
    // -----------------------------------------------------------------------

    #[test]
    fn overload_backoff_floor_raises_the_delay_on_503_and_529() {
        // With a 5 s overload floor, EVERY attempt's delay is >= 5 s — the
        // 500 ms exponential base no longer decides the first retry after a
        // "service overloaded" response.
        for attempt in 0..6u32 {
            let d = backoff_delay(attempt, None, Some(Duration::from_secs(5)));
            assert!(
                d >= Duration::from_secs(5),
                "attempt {attempt}: {d:?} below the 5s overload floor"
            );
        }
        // The floor never overrides a larger server Retry-After.
        let d = backoff_delay(
            0,
            Some(Duration::from_secs(9)),
            Some(Duration::from_secs(5)),
        );
        assert!(d >= Duration::from_secs(9));
        // No floor (standalone default): attempt 0 stays sub-second.
        assert!(backoff_delay(0, None, None) < Duration::from_secs(1));
    }

    #[test]
    fn retry_after_cannot_pin_a_review_attempt_beyond_one_minute() {
        // ProviderError can be constructed by adapters and test providers,
        // bypassing retry_after_value's parser cap. Keep the actual sleep
        // bounded at the common backoff boundary too.
        assert!(
            backoff_delay(0, Some(Duration::from_secs(86_400)), None)
                <= Duration::from_secs(MAX_RETRY_AFTER_SECS)
        );
    }

    #[test]
    fn overload_floor_is_not_capped_by_retry_after_limit() {
        assert!(
            backoff_delay(0, None, Some(Duration::from_secs(86_400)))
                >= Duration::from_secs(86_400)
        );
    }

    #[test]
    fn retry_after_value_parses_numeric_http_date_and_caps_at_60s() {
        use chrono::Utc;
        // Numeric form (legacy behaviour).
        assert_eq!(retry_after_value("3"), Some(Duration::from_secs(3)));
        // Numeric form is capped.
        assert_eq!(retry_after_value("999"), Some(Duration::from_secs(60)));
        // HTTP-date form, a few seconds out.
        let soon = (Utc::now() + chrono::Duration::seconds(8)).to_rfc2822();
        let d = retry_after_value(&soon).expect("HTTP-date must parse");
        assert!((5..=10).contains(&d.as_secs()), "got {d:?}");
        // HTTP-date far in the future is capped at 60 s.
        let far = (Utc::now() + chrono::Duration::hours(3)).to_rfc2822();
        assert_eq!(retry_after_value(&far), Some(Duration::from_secs(60)));
        // A past HTTP-date means "retry now" (0), not "ignore".
        let past = (Utc::now() - chrono::Duration::seconds(5)).to_rfc2822();
        assert_eq!(retry_after_value(&past), Some(Duration::from_secs(0)));
        // Garbage stays rejected.
        assert_eq!(retry_after_value("later"), None);
    }

    #[test]
    fn truncation_error_is_retryable_when_nothing_emitted() {
        let err = ProviderError {
            message: "stream ended before terminal marker".into(),
            kind: ErrKind::Truncation,
            status: None,
            retry_after: None,
            emitted: false,
            token_plan_limit: false,
            token_plan_resets_at: None,
            anthropic_error_body: None,
            reasoning: None,
            overload: false,
            length_exhausted: None,
        };
        assert!(
            err.retryable(),
            "Truncation error with nothing emitted must be retryable"
        );
    }

    #[test]
    fn truncation_error_is_not_retryable_when_emitted() {
        let err = ProviderError {
            message: "stream ended after emitting content".into(),
            kind: ErrKind::Truncation,
            status: None,
            retry_after: None,
            emitted: true,
            token_plan_limit: false,
            token_plan_resets_at: None,
            anthropic_error_body: None,
            reasoning: None,
            overload: false,
            length_exhausted: None,
        };
        assert!(
            !err.retryable(),
            "Truncation error with emitted content must NOT be retryable"
        );
    }

    #[test]
    fn truncation_classifies_as_error_for_breaker() {
        use crate::health_probe::classify_err_kind;
        use crate::Classification;
        assert_eq!(
            classify_err_kind(ErrKind::Truncation),
            Classification::Error,
            "Truncation should classify as Error for circuit breaker"
        );
    }

    #[test]
    fn endpoint_url_never_doubles_v1() {
        assert_eq!(
            endpoint_url(
                "https://api.example.com/v1",
                "openai-chat",
                "chat/completions",
                None
            ),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint_url("https://api.example.com/v1/", "openai-chat", "models", None),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            endpoint_url(
                "https://gw.example.com",
                "openai-chat",
                "chat/completions",
                None
            ),
            "https://gw.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn endpoint_url_azure_uses_deployment_route_no_v1() {
        let _guard = AZURE_API_VERSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var("AZURE_OPENAI_API_VERSION", "2024-10-21");
        let u = endpoint_url(
            "https://res.openai.azure.com/openai/deployments/gpt4o",
            "azure-openai",
            "chat/completions",
            None,
        );
        assert_eq!(
            u,
            "https://res.openai.azure.com/openai/deployments/gpt4o/chat/completions?api-version=2024-10-21"
        );
        assert!(!u.contains("/v1/"), "azure route must not inject /v1");
        std::env::remove_var("AZURE_OPENAI_API_VERSION");
    }

    /// `Provider::azure_api_version` field (when `Some`) wins over both
    /// the env var and the built-in default — that's the per-provider
    /// override path an operator uses when they host multiple Azure
    /// deployments with different pinned Data Plane versions.
    #[test]
    fn endpoint_url_azure_explicit_api_version_overrides_env_var() {
        let _guard = AZURE_API_VERSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var("AZURE_OPENAI_API_VERSION", "2024-08-01");
        let u = endpoint_url(
            "https://res.openai.azure.com/openai/deployments/gpt4o",
            "azure-openai",
            "chat/completions",
            Some("2024-10-21"),
        );
        assert_eq!(
            u,
            "https://res.openai.azure.com/openai/deployments/gpt4o/chat/completions?api-version=2024-10-21",
            "explicit api_version arg must beat the env var override"
        );
        std::env::remove_var("AZURE_OPENAI_API_VERSION");
    }

    /// With neither an explicit arg nor an env var, the helper falls
    /// through to the built-in default `"2024-10-21"`. The default is
    /// pinned here so a future bump is a single, intentional change
    /// rather than a silent drift across every Azure host.
    #[test]
    fn endpoint_url_azure_falls_back_to_builtin_default() {
        let _guard = AZURE_API_VERSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("AZURE_OPENAI_API_VERSION");
        let u = endpoint_url(
            "https://res.openai.azure.com/openai/deployments/gpt4o",
            "azure-openai",
            "chat/completions",
            None,
        );
        assert!(
            u.ends_with("?api-version=2024-10-21"),
            "absent arg + absent env var must yield the built-in default; got {u}"
        );
    }

    /// The api_version argument is azure-only — non-Azure kinds ignore
    /// it entirely (no query string, no behavior change for the
    /// `/v1/...` chat / responses routes).
    #[test]
    fn endpoint_url_ignores_api_version_for_non_azure_kinds() {
        // Even if a future caller passes Some, the non-Azure branches
        // must NOT add `?api-version=…` (only Azure accepts that param
        // — OpenAI / Anthropic would 400).
        let u = endpoint_url(
            "https://api.openai.com/v1",
            "openai-chat",
            "chat/completions",
            Some("2024-10-21"),
        );
        assert_eq!(u, "https://api.openai.com/v1/chat/completions");
        assert!(
            !u.contains("api-version"),
            "non-azure must not leak api-version: {u}"
        );
    }

    // -----------------------------------------------------------------
    // Azure OpenAI native wire adapter — unit tests.
    //
    // These tests pin the wire-shaping helpers
    // (`is_azure` / `azure_api_key` / the resolved `azure_api_version`)
    // in isolation. The end-to-end integration coverage (mocked HTTP
    // path, response decoder, error envelope classification) lives in
    // `tests/provider.rs::azure_*` and reuses the existing OpenAI
    // chat-completions response parser (Azure returns
    // OpenAI-standard `chat.completion` / `chat.completion.chunk`
    // shapes — no Azure-specific response code, by design).
    //
    // The pinned properties mirror the Anthropic / Responses unit-test
    // blocks above:
    //   * `kind == "azure-openai"` resolves `azure_api_version` in the
    //     documented precedence (config field -> env var -> default).
    //   * `is_azure()` discriminates correctly against every other kind.
    //   * `azure_api_key()` resolves the credential verbatim for the
    //     three supported `Auth` variants (None / Env / ApiKeyHeader),
    //     matching the docs in `config.microsoft.toml`.
    //   * The OpenAI-chat body builder is reused for Azure — the
    //     `kind == "azure-openai"` branch falls through to the chat
    //     body without any parallel `azure_body()` helper.
    // -----------------------------------------------------------------

    fn azure_provider_fixture(
        kind: &str,
        auth: Auth,
        azure_api_version: Option<&str>,
    ) -> OpenAiProvider {
        let cfg = Provider {
            model_aliases: Vec::new(),
            id: "azure-test".into(),
            engine_provider_ref: None,
            base_url: "https://res.openai.azure.com/openai/deployments/gpt4o".into(),
            kind: kind.into(),
            auth,
            paid: false,
            billing: BillingMode::Metered,
            subscription: None,
            serves: Vec::new(),
            azure_api_version: azure_api_version.map(|s| s.to_string()),
            max_context_tokens: None,
            overload_backoff_min_s: None,
            first_token_timeout_s: None,
            stream: None,
            rate_limit_group: None,
            max_concurrent: None,
            max_requests_per_minute: None,
        };
        OpenAiProvider::new(&cfg).expect("fixture provider must build")
    }

    /// Mutex that serializes the small number of unit tests in this
    /// module that flip the shared `AZURE_OPENAI_API_VERSION` env
    /// var. Cargo runs tests in parallel by default, and the env-var
    /// read inside `OpenAiProvider::new` is non-atomic against
    /// concurrent `std::env::set_var` calls — without this guard,
    /// the precedence test races with `endpoint_url_azure_*` and
    /// `azure_endpoint_url_*` (each of which mutates the same
    /// variable) and reports spurious failures. Holding the mutex
    /// for the entire `set_var → fixture → assert → remove_var`
    /// window is the lightest acceptable isolation without pulling
    /// in a test-only `serial_test` dependency.
    static AZURE_API_VERSION_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn is_azure_is_true_only_for_azure_openai_kind() {
        let azure = azure_provider_fixture("azure-openai", Auth::None, None);
        assert!(
            azure.is_azure(),
            "azure-openai must enable the Azure branch"
        );

        let chat = azure_provider_fixture("openai-chat", Auth::None, None);
        assert!(
            !chat.is_azure(),
            "openai-chat must NOT take the Azure branch"
        );

        let responses = azure_provider_fixture("openai-responses", Auth::None, None);
        assert!(
            !responses.is_azure(),
            "openai-responses must NOT take the Azure branch (Responses uses Bearer)"
        );

        let anthropic = azure_provider_fixture("anthropic", Auth::None, None);
        assert!(
            !anthropic.is_azure(),
            "anthropic must NOT take the Azure branch"
        );

        // `custom` falls through to the openai-chat byte-for-byte
        // contract — the Azure branch is gated on the exact literal
        // string so a custom gateway operator isn't accidentally
        // routed to the Azure wire shape.
        let custom = azure_provider_fixture("custom", Auth::None, None);
        assert!(!custom.is_azure(), "custom must NOT take the Azure branch");

        // Empty / unset kind defaults to "openai-chat" via
        // `#[serde(default = "default_kind")]` — same byte-identical
        // guarantee, must NOT take the Azure branch.
        let empty = azure_provider_fixture("", Auth::None, None);
        assert!(
            !empty.is_azure(),
            "empty kind must NOT take the Azure branch"
        );
    }

    #[test]
    fn azure_api_version_resolution_precedence() {
        // Pin the resolution precedence the runtime applies at
        // `OpenAiProvider::new` time:
        //
        //   1. `Provider::azure_api_version` (per-provider field)
        //   2. `AZURE_OPENAI_API_VERSION` env var (host-wide)
        //   3. built-in default `"2024-10-21"`
        //
        // The helper-level env-var fallback is also covered by
        // `endpoint_url_azure_*` (which read the var at helper-call
        // time, not at construction); here we focus on the
        // `OpenAiProvider::new` constructor. Holding the
        // `AZURE_API_VERSION_TEST_LOCK` mutex for the duration of
        // each sub-case serializes this test against the other
        // unit tests in the binary that also flip the same env
        // var — without the lock, cargo's parallel test runner
        // would race us.
        let _guard = AZURE_API_VERSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // (a) Provider field wins — the most specific override. Set
        // the env var to a SENTINEL distinct from the field value
        // so a parallel test flipping the var would be observably
        // distinct.
        std::env::set_var("AZURE_OPENAI_API_VERSION", "precedence-a-env");
        let p = azure_provider_fixture("azure-openai", Auth::None, Some("precedence-a-field"));
        assert_eq!(
            p.azure_api_version.as_deref(),
            Some("precedence-a-field"),
            "explicit azure_api_version field must beat the env var"
        );
        std::env::remove_var("AZURE_OPENAI_API_VERSION");

        // (b) Field absent, env var set — env var wins. The
        // helper-level fallback (the actual API-version resolution
        // at wire time) is exercised by `endpoint_url_azure_*`
        // above; here we just confirm the constructor reads the
        // env var under the documented precedence.
        std::env::set_var("AZURE_OPENAI_API_VERSION", "precedence-b-env");
        let p = azure_provider_fixture("azure-openai", Auth::None, None);
        assert_eq!(
            p.azure_api_version.as_deref(),
            Some("precedence-b-env"),
            "absent field must fall through to the env var"
        );
        std::env::remove_var("AZURE_OPENAI_API_VERSION");

        // (c) Both absent — built-in default wins.
        std::env::remove_var("AZURE_OPENAI_API_VERSION");
        let p = azure_provider_fixture("azure-openai", Auth::None, None);
        assert_eq!(
            p.azure_api_version.as_deref(),
            Some("2024-10-21"),
            "absent field + absent env var must yield the built-in default"
        );

        // (d) Non-Azure providers always have `azure_api_version = None`
        // — the field is otherwise dead state, and storing the
        // resolved default on every provider would muddy diffs in
        // serialization snapshots. The env var is set so any
        // parallel test that resolves an Azure provider doesn't
        // accidentally leak into this assertion; the `kind`
        // branch in `OpenAiProvider::new` short-circuits before
        // reading it. (We're holding the test lock so the env
        // var here is the one we set.)
        std::env::set_var("AZURE_OPENAI_API_VERSION", "precedence-d-env");
        let p = azure_provider_fixture("openai-chat", Auth::None, None);
        assert!(
            p.azure_api_version.is_none(),
            "non-azure providers must leave azure_api_version unset"
        );
        let p = azure_provider_fixture("anthropic", Auth::None, None);
        assert!(
            p.azure_api_version.is_none(),
            "anthropic providers must leave azure_api_version unset"
        );
        std::env::remove_var("AZURE_OPENAI_API_VERSION");
    }

    #[test]
    fn azure_api_key_resolves_every_auth_variant() {
        // `None` auth: no credential, no api-key header (Azure will
        // 401 and the existing classification pipeline picks it up —
        // same surface every other kind produces for missing creds).
        let p = azure_provider_fixture("azure-openai", Auth::None, None);
        assert!(
            p.azure_api_key().is_none(),
            "Auth::None must yield no api-key header"
        );

        // `Env { var }`: the canonical Azure config (`auth = { type =
        // "env", var = "AZURE_OPENAI_API_KEY" }` works the same as
        // the explicit `api_key_header` shape, because Azure's
        // credential is the api-key value verbatim — no Bearer
        // prefix.
        let var = "ZODER_TEST_AZURE_API_KEY_ENV";
        std::env::set_var(var, "azure-key-from-env");
        let p = azure_provider_fixture("azure-openai", Auth::Env { var: var.into() }, None);
        assert_eq!(
            p.azure_api_key().as_deref(),
            Some("azure-key-from-env"),
            "Auth::Env must feed the raw credential to the api-key header"
        );
        std::env::remove_var(var);

        // `ApiKeyHeader { header, var }` with `header = "api-key"` —
        // the explicit shape `config.microsoft.toml` recommends. The
        // header name itself is irrelevant on the wire adapter side
        // (Azure requires `api-key` regardless), so the test only
        // verifies the value flows through.
        let var = "ZODER_TEST_AZURE_API_KEY_HEADER";
        std::env::set_var(var, "azure-key-from-header");
        let p = azure_provider_fixture(
            "azure-openai",
            Auth::ApiKeyHeader {
                header: "api-key".into(),
                var: var.into(),
            },
            None,
        );
        assert_eq!(
            p.azure_api_key().as_deref(),
            Some("azure-key-from-header"),
            "Auth::ApiKeyHeader must feed the raw credential to the api-key header"
        );
        std::env::remove_var(var);

        // `Bearer { token }`: not the documented Azure shape, but
        // safe-by-construction — the helper strips a defensive
        // `Bearer ` prefix (matches the Anthropic branch's safety
        // net for an operator who copy-pastes a JWT into the env
        // var) and forwards the bare token.
        let p = azure_provider_fixture(
            "azure-openai",
            Auth::Bearer {
                token: "raw-azure-key".into(),
            },
            None,
        );
        assert_eq!(
            p.azure_api_key().as_deref(),
            Some("raw-azure-key"),
            "Auth::Bearer must strip the leading `Bearer ` for Azure"
        );
        let p = azure_provider_fixture(
            "azure-openai",
            Auth::Bearer {
                token: "Bearer raw-azure-key".into(),
            },
            None,
        );
        assert_eq!(
            p.azure_api_key().as_deref(),
            Some("raw-azure-key"),
            "an explicit `Bearer ` prefix must be stripped before the api-key header"
        );
    }

    #[test]
    fn azure_body_falls_through_to_openai_chat_shape() {
        // Azure's chat-completions body is structurally identical to
        // OpenAI's — there is NO `azure_body()` helper, and the body
        // builder falls through to the chat-completions branch for
        // `kind == "azure-openai"`. Pin the byte-for-byte contract so
        // a future refactor that accidentally introduces a parallel
        // body builder fails this test.
        let p = azure_provider_fixture("azure-openai", Auth::None, None);
        let req = ChatRequest {
            model: "gpt-4o".into(),
            messages: vec![
                Message::new("system", "be terse"),
                Message::new("user", "hi"),
            ],
            max_tokens: 32,
            temperature: Some(0.5),
            stream: true,
            show_reasoning: false,
            reasoning_effort: Some("medium".into()),
            top_p: None,
            top_k: None,
            presence_penalty: None,
            chat_template_kwargs: None,
            response_format: None,
        };
        let body = p.body(&req);
        // The chat-completions shape MUST carry `messages`,
        // `max_tokens`, `temperature`, `stream`, `stream_options`,
        // `reasoning_effort` — and MUST NOT carry the Responses-only
        // `input` / `max_output_tokens` / `reasoning` fields.
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["max_tokens"], 32);
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["stream_options"]["include_usage"], true,
            "streaming Azure calls must request include_usage (chat-shape)"
        );
        assert_eq!(body["reasoning_effort"], "medium");
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 2, "all messages pass through verbatim");
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be terse");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "hi");
        // No Responses-shaped fields leak.
        assert!(
            body.get("input").is_none(),
            "Azure body must not carry Responses `input`: {body}"
        );
        assert!(
            body.get("max_output_tokens").is_none(),
            "Azure body must not carry Responses `max_output_tokens`: {body}"
        );
        assert!(
            body.get("reasoning").is_none(),
            "Azure body must not carry Responses `reasoning` object: {body}"
        );
    }

    #[test]
    fn known_model_temperature_and_token_parameter_compatibility() {
        for model in [
            "claude-haiku-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-fable-5-5-20261101",
            "gpt-5-nano",
        ] {
            let kind = if model.starts_with("claude-") {
                "anthropic"
            } else {
                "openai-chat"
            };
            assert!(!model_accepts_temperature(kind, model), "{model}");
        }
        assert!(model_accepts_temperature("anthropic", "claude-haiku-4-5"));
        for m in ["gpt-5.1", "gpt-6.2-sol", "gpt-5-nano", "o3-mini"] {
            assert!(uses_completion_tokens(m), "{m}");
        }
        for m in ["gpt-4.1", "gpt-4o", "gpt-50", "deepseek-chat"] {
            assert!(!uses_completion_tokens(m), "{m}");
        }
        // Date-suffixed ids are not minor versions: Sonnet 4 and Opus 4.1 accept it.
        assert!(model_accepts_temperature(
            "anthropic",
            "claude-sonnet-4-20250514"
        ));
        assert!(model_accepts_temperature(
            "anthropic",
            "claude-opus-4-1-20250805"
        ));
        assert!(model_accepts_temperature(
            "anthropic",
            "claude-sonnet-4-5-20250929"
        ));
        assert!(!model_accepts_temperature("anthropic", "claude-opus-4-6"));
        assert!(!model_accepts_temperature(
            "anthropic",
            "claude-sonnet-5-5-20261001"
        ));
        assert!(!model_accepts_temperature("anthropic", "claude-opus-5"));
        // Dotted OpenAI generations reject it too; chat-tuned ids and 4.x accept.
        for m in [
            "gpt-5.1",
            "gpt-5.1-mini",
            "gpt-6.2-sol",
            "gpt-5-nano",
            "o3-mini",
        ] {
            assert!(!model_accepts_temperature("openai-chat", m), "{m}");
        }
        for m in ["gpt-5-chat-latest", "gpt-4.1", "gpt-4o", "gpt-50"] {
            assert!(model_accepts_temperature("openai-chat", m), "{m}");
        }
        assert!(model_accepts_temperature("openai-chat", "deepseek-chat"));
        assert!(uses_completion_tokens("gpt-5-nano"));
        assert!(!uses_completion_tokens("gpt-4.1"));
    }

    #[test]
    fn openai_chat_body_omits_temperature_and_uses_completion_limit_for_gpt5() {
        let p = azure_provider_fixture("openai-chat", Auth::None, None);
        let mut req = sampling_req(None, None);
        req.model = "gpt-5-nano".into();
        req.max_tokens = 2;
        let body = p.body(&req);
        assert!(body.get("temperature").is_none());
        assert_eq!(body["max_completion_tokens"], 16);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn token_floor_is_openai_only_and_dotted_gpt_ids_use_completion_tokens() {
        let p = azure_provider_fixture("openai-chat", Auth::None, None);
        let mut req = sampling_req(None, None);
        req.model = "gpt-5.1".into();
        req.max_tokens = 4;
        let body = p.body(&req);
        assert_eq!(body["max_completion_tokens"], 16);
        assert!(body.get("max_tokens").is_none());
        let p = azure_provider_fixture("custom", Auth::None, None);
        req.model = "deepseek-chat".into();
        let body = p.body(&req);
        assert_eq!(body["max_tokens"], 4);
    }

    #[test]
    fn learned_token_parameter_override_applies_to_custom_providers() {
        let p = azure_provider_fixture("custom", Auth::None, None);
        let mut req = sampling_req(None, None);
        req.model = "learned-override-model".into();
        req.max_tokens = 64;
        assert!(p.body(&req).get("max_tokens").is_some());
        TOKEN_PARAMETER_OVERRIDES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert((p.provider_id.clone(), req.model.clone()), true);
        let body = p.body(&req);
        assert_eq!(body["max_completion_tokens"], 64);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn parameter_rejection_needs_a_rejection_marker_not_just_the_word() {
        assert!(is_parameter_rejection(
            "unsupported parameter: 'max_tokens' is not supported with this model. use 'max_completion_tokens' instead."
        ));
        assert!(is_parameter_rejection(
            "`temperature` is deprecated for this model"
        ));
        assert!(!is_parameter_rejection(
            "temperature must be between 0 and 2"
        ));
    }

    #[test]
    fn anthropic_body_omits_temperature_for_all_supported_46_families() {
        for family in ["opus", "sonnet", "haiku", "fable"] {
            let mut req = anthropic_unit_req(Some(0.1));
            req.model = format!("claude-{family}-5-5-20261101");
            assert!(
                anthropic_body(&req).get("temperature").is_none(),
                "{}",
                req.model
            );
        }
        let mut req = anthropic_unit_req(Some(0.1));
        req.model = "claude-haiku-4-5".into();
        assert!((anthropic_body(&req)["temperature"].as_f64().unwrap() - 0.1).abs() < 1e-6);
    }

    /// Azure's resolved endpoint URL must include BOTH the deployment
    /// route (the `base_url` is expected to encode it — Azure's URL
    /// contract treats the deployment as a path segment) AND the
    /// `?api-version=` query string. The `?api-version` is what makes
    /// the request Azure-shaped and byte-distinguishes it from the
    /// openai-chat branch (which carries neither).
    #[test]
    fn azure_endpoint_url_is_deployment_plus_api_version() {
        let _guard = AZURE_API_VERSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Reset the env var for determinism.
        std::env::remove_var("AZURE_OPENAI_API_VERSION");
        let p = azure_provider_fixture("azure-openai", Auth::None, Some("2024-10-21"));
        let url = p.endpoint("chat/completions");
        assert_eq!(
            url,
            "https://res.openai.azure.com/openai/deployments/gpt4o/chat/completions?api-version=2024-10-21",
            "endpoint must keep the deployment in the path and append api-version"
        );
        assert!(
            !url.contains("/v1/"),
            "azure endpoint must not inject /v1: {url}"
        );

        // And the openai-chat path on the SAME base_url must yield a
        // different URL — that's the regression guard against the
        // Azure branch silently falling through to the chat branch.
        // (The Azure-shaped base `…/openai/deployments/gpt4o` doesn't
        // end in `/v1` and doesn't contain `/v1/`, so the openai-chat
        // branch's normalizer DOES inject `/v1/` — a key part of the
        // byte-distinguishing wire shape between the two branches on
        // the same base. The Azure branch keeps the URL
        // deployment-scoped AND adds `?api-version=`. Together that's
        // two independent byte-level distinctions from the chat path.)
        let chat = azure_provider_fixture("openai-chat", Auth::None, None);
        let chat_url = chat.endpoint("chat/completions");
        assert_ne!(
            chat_url, url,
            "openai-chat and azure-openai must produce distinct URLs on the same base"
        );
        assert_eq!(
            chat_url, "https://res.openai.azure.com/openai/deployments/gpt4o/v1/chat/completions",
            "openai-chat on the same Azure-shaped base_url must inject /v1 (no api-version)"
        );
        assert!(
            !chat_url.contains("api-version"),
            "openai-chat branch must NOT carry api-version (Azure-only): {chat_url}"
        );
    }

    #[test]
    fn redact_scrubs_secrets_keeps_prose() {
        let r = redact("error: invalid key sk-abcdef0123456789abcdef please retry");
        assert!(!r.contains("sk-abcdef"), "sk- key must be redacted: {r}");
        assert!(
            r.contains("error:") && r.contains("retry"),
            "prose preserved: {r}"
        );
        assert!(r.contains("[REDACTED]"));
        let r2 = redact("prefix AKIAIOSFODNN7EXAMPLE0123456789 suffix");
        assert!(r2.contains("[REDACTED]") && r2.contains("prefix") && r2.contains("suffix"));
    }

    #[test]
    fn usage_reads_cache_tokens_from_supported_shapes() {
        let openai: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "prompt_tokens_details": { "cached_tokens": 75 }
        }))
        .unwrap();
        assert_eq!(openai.cached_prompt_tokens(), Some(75));

        let anthropic: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "cache_read_input_tokens": 60
        }))
        .unwrap();
        assert_eq!(anthropic.cached_prompt_tokens(), Some(60));
    }

    /// A provider that publishes the prompt-cache split at the usage root
    /// is the only shape that reports BOTH sides of the split. Without this
    /// the per-call telemetry could never say how many tokens were re-billed
    /// on a cache break, because the hit count alone leaves the miss
    /// derived.
    #[test]
    fn usage_reads_the_published_cache_split() {
        let split: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "completion_tokens": 40,
            "prompt_cache_hit_tokens": 900,
            "prompt_cache_miss_tokens": 100
        }))
        .unwrap();
        assert_eq!(split.cached_prompt_tokens(), Some(900));
        assert_eq!(split.cache_miss_tokens(), Some(100));
        assert!(split.is_meaningful());

        // A published miss can exceed `prompt - hit`: a provider that
        // re-bills the whole prompt after a cache break reports the full
        // prompt as a miss. The figure is kept verbatim so the discrepancy
        // stays visible instead of being normalised away.
        let rebilled: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "prompt_cache_hit_tokens": 900,
            "prompt_cache_miss_tokens": 1000
        }))
        .unwrap();
        assert_eq!(rebilled.cache_miss_tokens(), Some(1000));

        // No cache fields at all: neither side is claimed.
        let silent: Usage =
            serde_json::from_value(serde_json::json!({"prompt_tokens": 100})).unwrap();
        assert_eq!(silent.cached_prompt_tokens(), None);
        assert_eq!(silent.cache_miss_tokens(), None);
    }

    /// Companion unit tests to the wire-level integration tests in
    /// `tests/provider.rs`. They pin the `has_meaningful_message` helper
    /// in isolation so the schema-invalid response shape is rejected even
    /// if a future refactor moves the helper. `{}` and `{"message":{}}`
    /// must fail; `{"message":{"content":""}}` must also fail (the
    /// provider was given a turn and returned nothing); whitespace-only
    /// counts as nothing; a real answer counts.
    #[test]
    fn completion_choice_meaningful_message_rejects_schema_invalid_shapes() {
        // `{}` — no `message` at all -> deserialize with `message = None`.
        let placeholder: CompletionChoice = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(
            !placeholder.has_meaningful_message(),
            "an entirely-empty choice object is schema-invalid"
        );

        // `{"message": {}}` — `message` present, every field None.
        let empty_msg: CompletionChoice =
            serde_json::from_value(serde_json::json!({"message": {}})).unwrap();
        assert!(
            !empty_msg.has_meaningful_message(),
            "a present-but-empty message is schema-invalid"
        );

        // `{"message": {"content": null}}` — explicit null.
        let null_content: CompletionChoice =
            serde_json::from_value(serde_json::json!({"message": {"content": null}})).unwrap();
        assert!(
            !null_content.has_meaningful_message(),
            "explicit null content is schema-invalid"
        );

        // `{"message": {"content": "   "}}` — whitespace-only answer.
        let ws: CompletionChoice =
            serde_json::from_value(serde_json::json!({"message": {"content": "   "}})).unwrap();
        assert!(
            !ws.has_meaningful_message(),
            "whitespace-only content is not a meaningful answer"
        );

        // A real `content` succeeds.
        let ok_content: CompletionChoice =
            serde_json::from_value(serde_json::json!({"message": {"content": "hi"}})).unwrap();
        assert!(
            ok_content.has_meaningful_message(),
            "non-empty content is meaningful"
        );

        // Reasoning is not a final answer, regardless of display policy.
        let reasoning_only: CompletionChoice = serde_json::from_value(serde_json::json!({
            "message": {"content": null, "reasoning_content": "thinking aloud"}
        }))
        .unwrap();
        assert!(
            !reasoning_only.has_meaningful_message(),
            "reasoning_content must not substitute for final answer content"
        );
    }

    // -----------------------------------------------------------------
    // OpenAI Responses API — unit tests for the wire-shaping helpers.
    // Companion to the integration tests in `tests/provider.rs`, which
    // exercise the full HTTP path. These pin `responses_body()` and
    // the `ResponsesResponse` parser in isolation so a future refactor
    // that moves them stays covered:
    //   * system message inline as `role: "system"` (not promoted),
    //   * `max_output_tokens` instead of `max_tokens`,
    //   * `temperature` + `stream` passed through verbatim,
    //   * `reasoning_effort` translated to `reasoning: {effort: …}`,
    //   * `input` is an array of `{role, content}` items (never the
    //     chat-shaped `messages`),
    //   * `ResponsesResponse.joined_text` concatenates every
    //     `output[].content[].type == "output_text"` block and ignores
    //     `reasoning` / tool / function-call entries.
    // -----------------------------------------------------------------

    fn responses_unit_req() -> ChatRequest {
        ChatRequest {
            model: "gpt-4.1".into(),
            messages: vec![
                Message::new("system", "be terse"),
                Message::new("developer", "answer in one sentence"),
                Message::new("user", "hi"),
                Message::new("assistant", "hello"),
            ],
            max_tokens: 32,
            temperature: Some(0.25),
            stream: true,
            show_reasoning: false,
            reasoning_effort: Some("medium".into()),
            top_p: None,
            top_k: None,
            presence_penalty: None,
            chat_template_kwargs: None,
            response_format: None,
        }
    }

    #[test]
    fn responses_body_emits_input_array_with_system_dev_user_assistant_items() {
        let body = responses_body(&responses_unit_req());
        // `messages` MUST NOT appear in the Responses body — the
        // chat-shaped field name would reject at the backend or, at
        // best, be silently ignored.
        assert!(
            body.get("messages").is_none(),
            "messages must not appear in a responses body: {body}"
        );
        let input = body
            .get("input")
            .and_then(|v| v.as_array())
            .expect("input array");
        assert_eq!(input.len(), 4, "all messages must pass through: {body}");
        // `system` and `developer` collapse onto the same `system`
        // role in `input` (the Responses API spec treats them as
        // siblings; collapsing them here keeps the wire body
        // deterministic regardless of how the caller labeled the
        // message).
        assert_eq!(input[0]["role"], "system");
        assert_eq!(input[0]["content"], "be terse");
        assert_eq!(input[1]["role"], "system");
        assert_eq!(input[1]["content"], "answer in one sentence");
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[2]["content"], "hi");
        assert_eq!(input[3]["role"], "assistant");
        assert_eq!(input[3]["content"], "hello");
    }

    #[test]
    fn responses_body_uses_max_output_tokens_and_keeps_temperature_stream() {
        let body = responses_body(&responses_unit_req());
        assert_eq!(body["model"], "gpt-4.1");
        assert_eq!(body["max_output_tokens"], 32);
        // `max_tokens` MUST NOT appear — the chat-shaped field name
        // would either be silently ignored or rejected by the
        // Responses API depending on the gateway.
        assert!(
            body.get("max_tokens").is_none(),
            "max_tokens must not appear in a responses body: {body}"
        );
        assert_eq!(body["temperature"], 0.25);
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn responses_body_omits_temperature_for_gpt5() {
        let mut req = responses_unit_req();
        req.model = "gpt-5-nano".into();
        assert!(responses_body(&req).get("temperature").is_none());
    }

    #[test]
    fn responses_body_translates_reasoning_effort_into_reasoning_object() {
        let body = responses_body(&responses_unit_req());
        assert_eq!(
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(|e| e.as_str()),
            Some("medium"),
            "reasoning_effort must be translated to reasoning: {{effort: ...}}: {body}"
        );
        // No top-level `reasoning_effort` field — the Responses API
        // would reject it.
        assert!(
            body.get("reasoning_effort").is_none(),
            "raw reasoning_effort must not appear: {body}"
        );
    }

    #[test]
    fn responses_body_without_reasoning_effort_omits_reasoning_field() {
        let mut req = responses_unit_req();
        req.reasoning_effort = None;
        let body = responses_body(&req);
        assert!(
            body.get("reasoning").is_none(),
            "no reasoning object when reasoning_effort is unset: {body}"
        );
    }

    #[test]
    fn responses_response_joined_text_concatenates_output_text_blocks() {
        let parsed: ResponsesResponse = serde_json::from_value(serde_json::json!({
            "output": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "Hello "},
                        {"type": "output_text", "text": "world"}
                    ]
                }
            ]
        }))
        .unwrap();
        assert_eq!(parsed.joined_text(), "Hello \nworld");
        assert!(parsed.has_meaningful_text());
    }

    #[test]
    fn responses_response_joined_text_ignores_non_message_and_non_text_items() {
        let parsed: ResponsesResponse = serde_json::from_value(serde_json::json!({
            "output": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "thinking"}]
                },
                {
                    "type": "function_call",
                    "name": "lookup",
                    "arguments": "{}"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "refusal", "refusal": "nope"}]
                }
            ]
        }))
        .unwrap();
        assert_eq!(parsed.joined_text(), "");
        assert!(!parsed.has_meaningful_text());
    }

    #[test]
    fn responses_response_joined_text_skips_whitespace_only_text() {
        let parsed: ResponsesResponse = serde_json::from_value(serde_json::json!({
            "output": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "   \n  "}]
                }
            ]
        }))
        .unwrap();
        assert!(!parsed.has_meaningful_text());
    }

    #[test]
    fn responses_response_extracts_input_and_output_token_counts() {
        let parsed: ResponsesResponse = serde_json::from_value(serde_json::json!({
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "x"}]
            }],
            "usage": {"input_tokens": 9, "output_tokens": 4, "total_tokens": 13}
        }))
        .unwrap();
        let (prompt, completion) = match parsed.usage {
            Some(ref u) => (u.input_tokens, u.output_tokens),
            None => (None, None),
        };
        assert_eq!(prompt, Some(9));
        assert_eq!(completion, Some(4));
        // Mirrors the `total_tokens` round-trip — proves the field is
        // accepted even though the wire adapter doesn't surface it
        // upstream.
        assert_eq!(parsed.usage.as_ref().and_then(|u| u.total_tokens), Some(13));
    }

    // -----------------------------------------------------------------
    // Z-10: Anthropic Messages API body — `temperature` forwarding.
    //
    // `anthropic_body()` silently dropped `req.temperature` from the
    // wire body, so a reviewer / health-probe call that requested
    // `temperature = 0` would get the model default and become
    // nondeterministic. The Responses path already forwards
    // `temperature`; mirror it on the Anthropic branch. The pin:
    //   * `temperature = Some(0.0)` MUST emit `"temperature": 0.0` on
    //     the wire (the deterministic-call contract a reviewer or
    //     health probe depends on),
    //   * `temperature = None` MUST NOT emit a `temperature` field at
    //     all (an explicit `None` means "let the model pick its own
    //     default", which is the only correct way to opt back in to
    //     the pre-fix behavior).
    //
    // Tests exercise the REAL `anthropic_body()` function (not a
    // reimplementation) so a future refactor that moves the helper
    // stays covered.
    // -----------------------------------------------------------------

    fn anthropic_unit_req(temperature: Option<f32>) -> ChatRequest {
        ChatRequest {
            model: "claude-3-5-sonnet".into(),
            messages: vec![
                Message::new("system", "be terse"),
                Message::new("user", "hi"),
            ],
            max_tokens: 16,
            temperature,
            stream: false,
            show_reasoning: false,
            reasoning_effort: None,
            top_p: None,
            top_k: None,
            presence_penalty: None,
            chat_template_kwargs: None,
            response_format: None,
        }
    }

    /// `Some(0.0)` MUST round-trip to `"temperature": 0.0` on the wire
    /// so a deterministic reviewer / health-probe call actually gets
    /// the temperature it asked for. Pre-fix this assertion fails
    /// because `anthropic_body` silently drops the field.
    #[test]
    fn anthropic_body_forwards_some_temperature() {
        let body = anthropic_body(&anthropic_unit_req(Some(0.0)));
        assert_eq!(
            body.get("temperature"),
            Some(&serde_json::json!(0.0)),
            "Some(0.0) must round-trip as `\"temperature\": 0.0`: {body}"
        );
    }

    /// `None` MUST NOT emit a `temperature` key at all — the
    /// Anthropic wire protocol treats the absence of the field as
    /// "use the model default", and a stale `temperature: 0.0` from
    /// a previous request would silently downgrade the call. Pre-fix
    /// the field was never emitted regardless of the request, so this
    /// assertion also pins the unchanged None path.
    #[test]
    fn anthropic_body_omits_temperature_when_none() {
        let body = anthropic_body(&anthropic_unit_req(None));
        assert!(
            body.get("temperature").is_none(),
            "None must not emit a temperature field: {body}"
        );
    }

    // -----------------------------------------------------------------
    // KNEMON per-account wiring — regression tests for the follow-up
    // that threaded `SubscriptionPlan::effective_account_id()` through
    // every capture / counter / routing path. The schema-validation
    // half already landed (config.rs); these tests pin the runtime
    // half so a future refactor can't silently re-collapse two
    // configured accounts onto the literal `"default"` key.
    //
    // The three regression cases the task calls out:
    //   (a) two configured accounts on the same `(provider, tier)` keep
    //       separate counter / snapshot rows (no collision);
    //   (b) the report/route rendering for a multi-account provider
    //       shows the distinguishing account label;
    //   (c) a legacy single-default config still resolves to
    //       `DEFAULT_ACCOUNT_ID` end-to-end (byte-identical to before).
    // -----------------------------------------------------------------

    /// Build a `Provider` fixture whose `SubscriptionPlan` carries an
    /// `account_id` (or `None`, for the legacy cases). The provider id,
    /// base_url, kind, and tier are stable across the four regression
    /// tests so only the `account_id` field varies.
    fn fixture_subscription_provider(account_id: Option<&str>) -> Provider {
        Provider {
            model_aliases: Vec::new(),
            id: "minimax".into(),
            engine_provider_ref: None,
            base_url: "https://api.minimax.io/v1".into(),
            kind: "openai-chat".into(),
            auth: Auth::None,
            paid: false,
            billing: BillingMode::Subscription,
            subscription: Some(SubscriptionPlan {
                monthly_fee_usd: 200.0,
                tier: Some("token-plan-2".into()),
                windows: vec![QuotaWindow {
                    name: "monthly".into(),
                    hours: 720,
                    unit: QuotaUnit::Tokens,
                    cap: Some(100.0),
                    models: None,
                    observability: Observability::Counter,
                    reset: ResetKind::CalendarMonthly,
                }],
                account_id: account_id.map(|s| s.to_string()),
            }),
            serves: vec!["MiniMax-".into()],
            azure_api_version: None,
            max_context_tokens: None,
            overload_backoff_min_s: None,
            first_token_timeout_s: None,
            stream: None,
            rate_limit_group: None,
            max_concurrent: None,
            max_requests_per_minute: None,
        }
    }

    /// (c) Legacy single-default config: a provider with no `account_id`
    /// must resolve to `DEFAULT_ACCOUNT_ID` for both the OpenAiProvider
    /// capture wire AND the store-side `effective_account_id` accessor.
    /// This is the byte-identical-to-today guarantee.
    #[test]
    fn knemon_legacy_provider_without_account_id_resolves_to_default() {
        let legacy = fixture_subscription_provider(None);
        let prov = OpenAiProvider::new(&legacy).expect("legacy provider must build");
        assert_eq!(
            prov.account_id(),
            DEFAULT_ACCOUNT_ID,
            "no-account provider must resolve to DEFAULT_ACCOUNT_ID for back-compat"
        );
        // And the same id flows through the `effective_account_id()` accessor
        // on the subscription plan itself — i.e. CLI and provider agree.
        assert_eq!(
            legacy.subscription.as_ref().unwrap().effective_account_id(),
            DEFAULT_ACCOUNT_ID
        );
    }

    /// (c) Provider with a configured non-default `account_id` resolves
    /// to the configured label, NOT the literal `"default"`. Pre-fix
    /// this returned `"default"` and two accounts on the same tier
    /// silently collided.
    #[test]
    fn knemon_provider_with_account_id_resolves_to_configured_label() {
        let personal = fixture_subscription_provider(Some("personal"));
        let team = fixture_subscription_provider(Some("team"));
        let p_prov = OpenAiProvider::new(&personal).expect("build");
        let t_prov = OpenAiProvider::new(&team).expect("build");
        assert_eq!(p_prov.account_id(), "personal");
        assert_eq!(t_prov.account_id(), "team");
        // And the two ids MUST be distinct — the whole point of the
        // fix. Without it, both would have collapsed to "default".
        assert_ne!(p_prov.account_id(), t_prov.account_id());
    }

    /// (a) Two providers configured for the same `(provider, tier)`
    /// but with distinct `account_id`s must NOT collide in the
    /// utilization store. Pre-fix, capture_rate_limit_snapshot and
    /// capture_counter_usage hard-coded the literal `"default"`, so
    /// every account on the same tier overwrote every other. We prove
    /// the fix by feeding each account its own snapshot + counter
    /// increment and reading them back independently through the same
    /// `UtilizationStore` API the CLI uses.
    #[test]
    fn knemon_per_account_counters_do_not_collide_on_same_tier() {
        use crate::utilization::{Provider as UtilProv, UtilizationStore};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utilization.json");
        let mut store = UtilizationStore::open(&path).expect("store open");
        let now = chrono::Utc::now();
        let plan = "token-plan-2";

        // Personal account: 30 tokens used.
        let personal = fixture_subscription_provider(Some("personal"));
        let personal_acct = personal
            .subscription
            .as_ref()
            .unwrap()
            .effective_account_id();
        store.set_counter_cap(
            UtilProv::MiniMax,
            &personal_acct,
            plan,
            "monthly",
            Some(100.0),
            now,
        );
        let p_used = store.record_counter(
            UtilProv::MiniMax,
            &personal_acct,
            plan,
            "monthly",
            30.0,
            now,
        );
        assert_eq!(
            p_used, 30.0,
            "personal counter must record exactly its own 30 tokens"
        );

        // Team account: 70 tokens used, same provider + same tier.
        let team = fixture_subscription_provider(Some("team"));
        let team_acct = team.subscription.as_ref().unwrap().effective_account_id();
        store.set_counter_cap(
            UtilProv::MiniMax,
            &team_acct,
            plan,
            "monthly",
            Some(100.0),
            now,
        );
        let t_used =
            store.record_counter(UtilProv::MiniMax, &team_acct, plan, "monthly", 70.0, now);
        assert_eq!(
            t_used, 70.0,
            "team counter must record exactly its own 70 tokens, untouched by personal"
        );

        // Read back independently: each counter row holds the value
        // for its own account; neither sees the other's increment.
        let p_row = store
            .get_counter(UtilProv::MiniMax, &personal_acct, plan, "monthly")
            .expect("personal counter row");
        let t_row = store
            .get_counter(UtilProv::MiniMax, &team_acct, plan, "monthly")
            .expect("team counter row");
        assert_eq!(p_row.used_tokens, 30.0);
        assert_eq!(t_row.used_tokens, 70.0);
        // CRITICAL: the pre-fix bug collapsed both onto the literal
        // `"default"` key, so the second `record_counter` would have
        // overwritten the first (`used_tokens == 70.0` for BOTH reads).
        // Assert distinctness directly so the test FAILS if either id
        // is mistakenly passed as `"default"`.
        assert_ne!(
            p_row.used_tokens, t_row.used_tokens,
            "two accounts on the same tier must keep separate used_tokens (got collision)"
        );
        assert_eq!(p_row.account_id, "personal");
        assert_eq!(t_row.account_id, "team");
    }

    /// (a) Two snapshots with the same `(provider, plan)` but distinct
    /// `account_id`s must produce independent `UtilizationRecord` rows
    /// — i.e. the header-fed capture path's
    /// `(provider, account_id, plan)` key must include the configured
    /// id, not the literal `"default"`. We drive the public store API
    /// (the same one `capture_rate_limit_snapshot` uses internally) so
    /// a regression in either the call site or the storage key is
    /// caught.
    #[test]
    fn knemon_per_account_snapshots_do_not_collide_on_same_tier() {
        use crate::utilization::{Provider as UtilProv, RateLimitSnapshot, UtilizationStore};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utilization.json");
        let mut store = UtilizationStore::open(&path).expect("store open");
        let now = chrono::Utc::now();
        let plan = "chatgpt-pro";

        // Personal snapshot — 40% primary used.
        let personal_snap = RateLimitSnapshot {
            provider: UtilProv::OpenaiCodex,
            account_id: "personal".into(),
            plan: plan.into(),
            primary: Some(crate::utilization::WindowSnapshot {
                used_percent: Some(40.0),
                reset_at_epoch: None,
                window_minutes: Some(300),
                label: Some("primary".into()),
            }),
            secondary: None,
            has_credits: Some(true),
            observed_at: Some(now),
        };
        assert!(store.record(&personal_snap, now));

        // Team snapshot — 80% primary used, same `(provider, plan)`.
        let team_snap = RateLimitSnapshot {
            provider: UtilProv::OpenaiCodex,
            account_id: "team".into(),
            plan: plan.into(),
            primary: Some(crate::utilization::WindowSnapshot {
                used_percent: Some(80.0),
                reset_at_epoch: None,
                window_minutes: Some(300),
                label: Some("primary".into()),
            }),
            secondary: None,
            has_credits: Some(true),
            observed_at: Some(now),
        };
        assert!(store.record(&team_snap, now));

        // Read back independently: personal sees 40%, team sees 80%.
        let p_rec = store
            .get(UtilProv::OpenaiCodex, "personal", plan)
            .expect("personal record");
        let t_rec = store
            .get(UtilProv::OpenaiCodex, "team", plan)
            .expect("team record");
        assert_eq!(p_rec.primary.as_ref().unwrap().used_percent, Some(40.0));
        assert_eq!(t_rec.primary.as_ref().unwrap().used_percent, Some(80.0));
        assert_eq!(p_rec.account_id, "personal");
        assert_eq!(t_rec.account_id, "team");
    }

    /// (c) End-to-end: a legacy `SubscriptionPlan` with no `account_id`
    /// produces an `OpenAiProvider` whose `account_id()` accessor
    /// matches `DEFAULT_ACCOUNT_ID`, AND whose `plan_label()` matches
    /// the catalog tier. Pre-fix the runtime wrote the literal
    /// `"default"`; this pins the post-fix behavior so a future
    /// regression that re-introduces a hard-coded literal would flip
    /// the assertion and fail the build.
    #[test]
    fn knemon_legacy_provider_pins_default_account_id_and_plan_label() {
        let legacy = fixture_subscription_provider(None);
        let prov = OpenAiProvider::new(&legacy).expect("build");
        assert_eq!(prov.account_id(), DEFAULT_ACCOUNT_ID);
        assert_eq!(prov.plan_label(), "token-plan-2");
    }

    /// (a) End-to-end through the private `capture_rate_limit_snapshot`
    /// helper: feed it real `x-codex-*` headers with one `account_id`,
    /// then again with a different `account_id`, and verify the rows
    /// land under their respective keys instead of colliding on
    /// `"default"`. This pins the integration point where the
    /// `OpenAiProvider` wire-up threads the configured id through the
    /// capture helper, independent of the public `OpenAiProvider` API
    /// surface.
    #[test]
    fn knemon_capture_rate_limit_snapshot_threads_account_id_through() {
        use crate::utilization::{Provider as UtilProv, UtilizationStore};

        // The capture helper writes to `default_store_path()`, which
        // resolves `ZODER_HOME`: point it (and HOME) at a throwaway dir
        // under the shared env lock so the test can neither touch
        // `~/.zoder/utilization.json` nor race another test's
        // `ZODER_HOME`. The guard restores the previous values on drop,
        // including on panic.
        let iso = zoder_test_support::IsolatedHome::new();
        let path = iso.zoder_home().join("utilization.json");

        // Real Codex `x-codex-*` headers — `from_headers` needs at
        // least one of the family to detect the vendor.
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-codex-plan-type", "pro".parse().unwrap());
        headers.insert("x-codex-primary-used-percent", "60".parse().unwrap());
        headers.insert(
            "x-codex-primary-reset-after-seconds",
            "600".parse().unwrap(),
        );

        // Personal account: capture under its own key.
        capture_rate_limit_snapshot(
            &headers,
            "https://chatgpt.com/backend-api/codex",
            "openai-responses",
            "chatgpt-pro",
            "personal",
        );
        // Team account: same provider+plan, distinct id.
        capture_rate_limit_snapshot(
            &headers,
            "https://chatgpt.com/backend-api/codex",
            "openai-responses",
            "chatgpt-pro",
            "team",
        );

        // Read back from the persisted store. Both rows must exist
        // and report the correct account_id.
        let store = UtilizationStore::open(&path).expect("store opens");
        let p = store
            .get(UtilProv::OpenaiCodex, "personal", "chatgpt-pro")
            .expect("personal snapshot persisted under its own account_id");
        let t = store
            .get(UtilProv::OpenaiCodex, "team", "chatgpt-pro")
            .expect("team snapshot persisted under its own account_id");
        assert_eq!(p.account_id, "personal");
        assert_eq!(t.account_id, "team");
        assert_eq!(p.primary.as_ref().unwrap().used_percent, Some(60.0));
        assert_eq!(t.primary.as_ref().unwrap().used_percent, Some(60.0));
        drop(iso);
    }

    fn sampling_req(top_p: Option<f32>, kwargs: Option<serde_json::Value>) -> ChatRequest {
        ChatRequest {
            model: "coder".into(),
            messages: vec![Message::new("user", "hi")],
            max_tokens: 32,
            temperature: Some(1.0),
            stream: false,
            show_reasoning: false,
            reasoning_effort: None,
            top_p,
            top_k: None,
            presence_penalty: None,
            chat_template_kwargs: kwargs,
            response_format: None,
        }
    }

    /// Every sampling knob a model card can specify must reach the wire.
    /// Qwen3.8 publishes top_k 20 and a presence_penalty that differs by mode
    /// (0.0 thinking / 1.5 not), so dropping either silently serves the model
    /// settings its own documentation says not to use.
    #[test]
    fn chat_body_carries_top_k_and_presence_penalty() {
        let p = azure_provider_fixture("openai-chat", Auth::None, None);
        let mut req = sampling_req(None, None);
        req.top_k = Some(20);
        req.presence_penalty = Some(1.5);
        let body = p.body(&req);
        assert_eq!(body["top_k"], serde_json::json!(20));
        let pp = body["presence_penalty"]
            .as_f64()
            .expect("presence_penalty on the wire");
        assert!(
            (pp - 1.5).abs() < 1e-6,
            "presence_penalty should be ~1.5, got {pp}"
        );
    }

    /// `top_p` and `chat_template_kwargs` must reach the wire.
    ///
    /// Not cosmetic: Nemotron 3.5 Lightning returns EMPTY content for
    /// coding-agent work unless `force_nonempty_content` is passed as a
    /// chat-template kwarg (measured: 0 content characters at temperature 0
    /// and 1.0, with and without `enable_thinking`; 4936 characters once the
    /// flag is sent). A silently-dropped kwarg leaves the model looking
    /// healthy while producing nothing usable.
    #[test]
    fn chat_body_carries_top_p_and_template_kwargs() {
        let p = azure_provider_fixture("openai-chat", Auth::None, None);
        let req = sampling_req(
            Some(0.95),
            Some(serde_json::json!({ "force_nonempty_content": true })),
        );
        let body = p.body(&req);
        // Compared with a tolerance: 0.95 is not exactly representable in f32,
        // so it serialises as 0.949999988079071. Asserting equality against the
        // literal would fail on a value that is in fact correct on the wire.
        let sent = body["top_p"].as_f64().expect("top_p must be on the wire");
        assert!(
            (sent - 0.95).abs() < 1e-6,
            "top_p should reach the wire as ~0.95, got {sent}"
        );
        assert_eq!(
            body["chat_template_kwargs"]["force_nonempty_content"],
            serde_json::json!(true)
        );
    }

    /// Unset means ABSENT, not null -- the same contract `temperature` keeps,
    /// so a backend still applies its own defaults.
    #[test]
    fn chat_body_omits_sampling_fields_when_unset() {
        let p = azure_provider_fixture("openai-chat", Auth::None, None);
        let body = p.body(&sampling_req(None, None));
        assert!(
            body.get("top_p").is_none(),
            "top_p must be absent, not null"
        );
        assert!(
            body.get("chat_template_kwargs").is_none(),
            "chat_template_kwargs must be absent, not null"
        );
    }

    /// `response_format` must reach the OpenAI chat wire verbatim when set,
    /// and be absent (not null) when unset — the same contract `temperature`,
    /// `top_p`, and `reasoning_effort` keep.
    #[test]
    fn chat_body_carries_response_format() {
        let p = azure_provider_fixture("openai-chat", Auth::None, None);
        let mut req = sampling_req(None, None);
        req.response_format = Some(serde_json::json!({"type": "json_object"}));
        let body = p.body(&req);
        assert_eq!(body["response_format"]["type"], "json_object");

        let body = p.body(&sampling_req(None, None));
        assert!(
            body.get("response_format").is_none(),
            "response_format must be absent, not null"
        );
    }
}

/// Streams that carry their usage telemetry differently from the reference
/// OpenAI wire (or not at all) must still yield their content; only the
/// token counts may be unknown. Each test serves one canned SSE body from a
/// local socket so the exact frame layout is under the test's control.
#[cfg(test)]
mod usage_frame_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve `body` as one `text/event-stream` (or JSON) response to the
    /// first request, then close the connection.
    async fn serve_once(body: &str, content_type: &str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let body = body.to_owned();
        let content_type = content_type.to_owned();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&buf[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let len: usize = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .unwrap_or("0")
                        .trim()
                        .parse()
                        .unwrap();
                    if request.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
        });
        (uri, task)
    }

    fn provider_at(uri: &str) -> OpenAiProvider {
        let config = Provider {
            model_aliases: Vec::new(),
            id: "usage-frame-test".into(),
            engine_provider_ref: None,
            base_url: uri.into(),
            kind: "openai-chat".into(),
            auth: Auth::None,
            paid: false,
            billing: crate::BillingMode::Metered,
            subscription: None,
            serves: vec![],
            azure_api_version: None,
            max_context_tokens: None,
            overload_backoff_min_s: None,
            first_token_timeout_s: None,
            stream: None,
            rate_limit_group: None,
            max_concurrent: None,
            max_requests_per_minute: None,
        };
        let mut p = OpenAiProvider::new(&config).unwrap();
        p.request_timeout = Duration::from_secs(5);
        p.idle_timeout = Duration::from_secs(2);
        p
    }

    fn request(stream: bool) -> ChatRequest {
        ChatRequest {
            model: "model".into(),
            messages: vec![crate::Message::new("user", "hi")],
            max_tokens: 32,
            temperature: None,
            stream,
            show_reasoning: false,
            reasoning_effort: None,
            top_p: None,
            top_k: None,
            presence_penalty: None,
            chat_template_kwargs: None,
            response_format: None,
        }
    }

    fn sse(frames: &[&str]) -> String {
        frames
            .iter()
            .map(|f| format!("data: {f}\n\n"))
            .collect::<String>()
            + "data: [DONE]\n\n"
    }

    const CONTENT: &str = r#"{"id":"c1","model":"model","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"}}],"usage":null}"#;
    const FINISH: &str = r#"{"id":"c1","model":"model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":null}"#;
    const USAGE_EMPTY_CHOICES: &str = r#"{"id":"c1","model":"model","choices":[],"usage":{"prompt_tokens":100,"completion_tokens":7,"total_tokens":107}}"#;
    const USAGE_NO_CHOICES_KEY: &str = r#"{"id":"c1","model":"model","usage":{"prompt_tokens":100,"completion_tokens":7,"total_tokens":107}}"#;

    async fn run_stream(frames: &[&str]) -> Result<ChatResult, ProviderError> {
        let (uri, task) = serve_once(&sse(frames), "text/event-stream").await;
        let result = provider_at(&uri).stream_chat(&request(true), None).await;
        task.await.unwrap();
        result
    }

    #[test]
    fn keepalives_and_whitespace_do_not_count_as_provider_activity() {
        let provider = provider_at("http://127.0.0.1:1");
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let provider = provider.with_activity_seen(seen.clone());
        assert!(!provider.note_meaningful_activity(" \n\t"));
        assert!(!seen.load(std::sync::atomic::Ordering::Relaxed));
        // SSE comments and other keepalives do not call the parsed-delta
        // activity hook; only a non-whitespace content/tool delta does.
        assert!(provider.note_meaningful_activity("text delta"));
        assert!(seen.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn stream_without_usage_frame_keeps_its_content() {
        let result = run_stream(&[CONTENT, FINISH]).await.unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(
            result.prompt_tokens, None,
            "no usage frame: prompt count unknown"
        );
        assert_eq!(
            result.completion_tokens, None,
            "no usage frame: completion count unknown"
        );
        assert_eq!(
            result.tokens_out, 1,
            "falls back to the streamed chunk count"
        );
    }

    #[tokio::test]
    async fn trailing_usage_only_chunk_with_empty_choices_is_consumed() {
        let result = run_stream(&[CONTENT, FINISH, USAGE_EMPTY_CHOICES])
            .await
            .unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.prompt_tokens, Some(100));
        assert_eq!(result.completion_tokens, Some(7));
        assert_eq!(
            result.tokens_out, 7,
            "authoritative usage wins over the chunk count"
        );
    }

    #[tokio::test]
    async fn trailing_usage_only_chunk_without_choices_key_is_consumed() {
        let result = run_stream(&[CONTENT, FINISH, USAGE_NO_CHOICES_KEY])
            .await
            .unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.prompt_tokens, Some(100));
        assert_eq!(result.completion_tokens, Some(7));
    }

    #[tokio::test]
    async fn usage_only_chunk_without_choices_key_before_done_is_consumed() {
        // No `finish_reason` chunk at all: content, then the usage frame,
        // then `[DONE]`.
        let result = run_stream(&[CONTENT, USAGE_NO_CHOICES_KEY]).await.unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.prompt_tokens, Some(100));
        assert_eq!(result.completion_tokens, Some(7));
    }

    #[tokio::test]
    async fn finish_chunk_without_delta_ends_the_stream_cleanly() {
        let finish =
            r#"{"id":"c1","model":"model","choices":[{"index":0,"finish_reason":"stop"}]}"#;
        let result = run_stream(&[CONTENT, finish]).await.unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.prompt_tokens, None);
    }

    #[tokio::test]
    async fn inert_frames_are_still_rejected() {
        // `{}` carries neither a choice nor usage: still malformed.
        let error = run_stream(&[CONTENT, "{}"]).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Decode);
        // An empty usage object is not meaningful usage either.
        let error = run_stream(&[CONTENT, r#"{"choices":[],"usage":{}}"#])
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrKind::Decode);
    }

    #[tokio::test]
    async fn stream_with_only_an_empty_choice_is_still_rejected() {
        let error = run_stream(&[r#"{"choices":[{}]}"#]).await.unwrap_err();
        assert_eq!(error.kind, ErrKind::Decode);
    }

    #[tokio::test]
    async fn non_streaming_body_without_usage_keeps_its_content() {
        let body = r#"{"id":"c1","model":"model","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
        let (uri, task) = serve_once(body, "application/json").await;
        let result = provider_at(&uri)
            .stream_chat(&request(false), None)
            .await
            .unwrap();
        task.await.unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.prompt_tokens, None);
        assert_eq!(result.completion_tokens, None);
    }

    #[tokio::test]
    async fn non_streaming_body_with_null_usage_keeps_its_content() {
        let body = r#"{"id":"c1","model":"model","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":null}"#;
        let (uri, task) = serve_once(body, "application/json").await;
        let result = provider_at(&uri)
            .stream_chat(&request(false), None)
            .await
            .unwrap();
        task.await.unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.prompt_tokens, None);
    }
}
