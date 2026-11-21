use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{body_partial_json, header, header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zoder_core::{
    backoff_delay, classify_err, Auth, BillingMode, ChatRequest, Classification, ErrKind,
    HealthStore, Message, OpenAiProvider, Provider, ProviderError,
};

fn provider_cfg(base_url: &str) -> Provider {
    Provider {
        id: "test".into(),
        engine_provider_ref: None,
        base_url: base_url.to_string(),
        kind: "openai-chat".into(),
        auth: Auth::None,
        paid: false,
        billing: BillingMode::Metered,
        subscription: None,
        serves: Vec::new(),
        azure_api_version: None,
        max_context_tokens: None,
        overload_backoff_min_s: None,
        first_token_timeout_s: None,
        stream: None,
        rate_limit_group: None,
        max_concurrent: None,
        max_requests_per_minute: None,
        model_aliases: Vec::new(),
    }
}

fn provider(base_url: &str) -> OpenAiProvider {
    OpenAiProvider::new(&provider_cfg(base_url)).unwrap()
}

/// A provider whose endpoint is still the host-free unset sentinel has no
/// reachable endpoint. zoder must refuse to build a client for it rather
/// than send a request to a name that cannot resolve, and it must not treat
/// it as a local route.
#[test]
fn an_unset_provider_endpoint_is_never_dialed() {
    let cfg = provider_cfg(zoder_core::config::UNSET_PROVIDER_ENDPOINT);
    assert!(
        !cfg.endpoint_is_configured(),
        "the unset sentinel is not a configured endpoint"
    );
    assert!(
        !cfg.is_local_route(),
        "an unset endpoint names no host, so it is not a local route"
    );
    let Err(err) = OpenAiProvider::new(&cfg) else {
        panic!("an unset endpoint must never be dialed");
    };
    let message = err.to_string();
    assert!(
        message.contains("no endpoint configured"),
        "the operator must be told to set base_url: {message}"
    );
}

mod pool_isolation {
    //! The connection-pool regression behind this file's historical ~50%
    //! failure rate at default parallelism.
    //!
    //! `zoder-core` keeps one `reqwest::Client` per provider base URL for the
    //! process. A keep-alive connection is not just a socket: hyper drives it
    //! from a task ("dispatch task") on the runtime that opened it. Each
    //! `#[tokio::test]` gets its own runtime, and the wiremock pool recycles
    //! ports, so two tests can meet on one base URL; the second then checked
    //! the first one's connection out of the pool, its dispatch task was never
    //! polled again, and the call failed with
    //!
    //! ```text
    //! error sending request for url (http://127.0.0.1:PORT/...)
    //! └─ client error (SendRequest)
    //!    └─ dispatch task is gone
    //!       └─ runtime dropped the dispatch task
    //! ```
    //!
    //! The fix scopes the pool by runtime, so a finished runtime's connections
    //! are unreachable to the next one while production (one runtime per
    //! process) keeps pooling exactly as it was.

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use zoder_core::{ClientKey, OpenAiProvider};

    use super::provider;

    fn new_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    /// Build a provider inside `runtime` and report the pooled-client identity
    /// `zoder-core` gives it. The caller drops the runtime afterwards, which
    /// is the point of the exercise.
    fn identity_inside(runtime: &tokio::runtime::Runtime, base_url: &str) -> ClientKey {
        runtime.block_on(async move {
            let p: OpenAiProvider = provider(base_url);
            p.client_key().clone()
        })
    }

    /// Two sequential runtimes on one base URL must not share a pool.
    ///
    /// This is the shape of the flake: runtime A builds a provider (and, when
    /// it dials, parks its keep-alive connection in the shared pool), runtime
    /// A is dropped, runtime B asks for the same base URL. Before the fix both
    /// runtimes got the same pooled client — owned by a runtime that no longer
    /// exists.
    #[test]
    fn a_finished_runtime_never_hands_its_connections_to_the_next_one() {
        // A throwaway listener mints the base URL; nothing is dialed.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let base_url = format!("http://{}/v1", listener.local_addr().expect("addr"));
        drop(listener);

        let first = {
            let runtime = new_runtime();
            identity_inside(&runtime, &base_url)
        };

        let second = {
            let runtime = new_runtime();
            identity_inside(&runtime, &base_url)
        };

        assert!(
            !first.same_as(&second),
            "each runtime must get its own pooled client: sharing one hands the \
             second runtime keep-alive connections whose dispatch task died with \
             the first (keys {first:?} and {second:?})"
        );
    }

    /// The wire-level half of the same regression.
    ///
    /// A keep-alive server is called from two sequential runtimes on one base
    /// URL. Runtime A's connection is idle in the pool when A dies. With a
    /// per-runtime pool B dials again and the server sees exactly two
    /// connections.
    ///
    /// This test does NOT on its own prove the keying fix: on the old
    /// `base_url`-only key it also passes, because `reqwest`'s pool discards
    /// a connection whose dispatch task has already been dropped rather than
    /// handing it out, so B simply dials anyway. It is kept as the wire-level
    /// companion (the server really is dialed twice, so pooling did not start
    /// leaking across runtimes); [`super::pool_isolation::
    /// a_finished_runtime_never_hands_its_connections_to_the_next_one`] is the
    /// test that fails on the old behaviour and is the actual regression pin.
    #[test]
    fn a_second_runtime_dials_instead_of_reusing_a_dead_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};

        let accepts = Arc::new(AtomicUsize::new(0));
        let counter = accepts.clone();
        let (uri_tx, uri_rx) = mpsc::channel::<String>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        // Everything async lives on this server runtime (its workers keep the
        // accepted sockets polled); `block_on` only waits for the stop signal.
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("server runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                uri_tx
                    .send(format!("http://{}", listener.local_addr().unwrap()))
                    .unwrap();
                let accept_loop = tokio::spawn(async move {
                    loop {
                        let Ok((mut socket, _)) = listener.accept().await else {
                            return;
                        };
                        counter.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(async move {
                            loop {
                                let mut buf = [0u8; 1024];
                                let n = match socket.read(&mut buf).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => n,
                                };
                                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                                    let _ = socket
                                        .write_all(
                                            b"HTTP/1.1 200 OK\r\n\
                                              content-type: application/json\r\n\
                                              content-length: 2\r\n\r\n[]",
                                        )
                                        .await;
                                }
                            }
                        });
                    }
                });
                // Park until the test has its answers, then stop the loop.
                tokio::task::spawn_blocking(move || stop_rx.recv().ok())
                    .await
                    .ok();
                accept_loop.abort();
            })
        });
        let uri = uri_rx.recv().expect("server uri");

        let mut outcomes = Vec::new();
        for _ in 0..2 {
            let uri = uri.clone();
            outcomes.push(
                std::thread::spawn(move || {
                    let runtime = new_runtime();
                    let result = runtime.block_on(async move {
                        provider(&uri)
                            .list_models()
                            .await
                            .map(|models| models.len())
                    });
                    // Runtime A is gone here, with its dispatch tasks.
                    drop(runtime);
                    result.map_err(|e| e.to_string())
                })
                .join()
                .expect("client thread"),
            );
        }
        // Let the accept loop observe the second connection, then end it.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let seen = accepts.load(Ordering::SeqCst);
        let _ = stop_tx.send(());
        let _ = server.join();

        assert_eq!(
            outcomes[0].as_ref().map(|n| *n),
            Ok(0),
            "the first call must succeed"
        );
        assert_eq!(
            outcomes[1].as_ref().map(|n| *n),
            Ok(0),
            "the second runtime must dial its own connection, not inherit one \
             whose dispatch task died with the first"
        );
        assert_eq!(
            seen, 2,
            "a pool shared across runtimes would reuse the dead connection"
        );
    }
}

fn req(model: &str, stream: bool) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![Message::new("user", "hi")],
        max_tokens: 16,
        temperature: Some(0.0),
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

#[tokio::test]
async fn streaming_sse_is_assembled() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = provider(&server.uri());
    let res = p.stream_chat(&req("m", true), None).await.unwrap();
    assert_eq!(res.content, "Hello");
    assert_eq!(res.completion_tokens, Some(2));
    assert_eq!(res.prompt_tokens, Some(3));
}

#[tokio::test]
async fn streaming_sse_eof_before_done_is_decode_error() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let err = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Truncation, "got: {err}");
    assert!(err.message.contains("terminal [DONE] marker"), "got: {err}");
}

/// Regression pin: when the SSE stream terminates without ever emitting a
/// terminal marker (`[DONE]` or a `finish_reason`-bearing chunk), the parser
/// MUST return a `Truncation` error whose message **explicitly names `[DONE]`**.
/// This gives operators and engineers the most precise diagnostic for triage —
/// omitting `[DONE]` from the message would mask legitimate disconnect issues
/// (see MR !1 finding 1 on gitlab.com/ncz-os/zoder).
#[tokio::test]
async fn eof_before_terminal_marker_error_message_mentions_done() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let err = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Truncation, "got: {err}");
    // CRITICAL: the error message must include `[DONE]` so engineers can
    // quickly diagnose a premature disconnect from the message alone.
    assert!(
        err.message.contains("[DONE]"),
        "error message must mention [DONE] for triage; got: {err}"
    );
    // Also confirm the message references "terminal marker" / "disconnect"
    // so the full diagnostic is preserved.
    assert!(
        err.message.contains("terminal") || err.message.contains("disconnect"),
        "error message must be diagnostic; got: {err}"
    );
}

/// Y-2 regression: a streaming response whose last chunk carries
/// `finish_reason: "stop"` MUST be accepted as a complete response,
/// even when no `[DONE]` sentinel is present. The OpenAI chat-completions
/// stream protocol uses `finish_reason` to signal completion, so the
/// stream parser must treat it as a terminal marker alongside `[DONE]`.
/// Without this guard a well-formed stream that ends via
/// `finish_reason` is incorrectly flagged as truncated/incomplete.
#[tokio::test]
async fn streaming_sse_finish_reason_as_terminal_marker() {
    let server = MockServer::start().await;
    // Final chunk carries finish_reason: "stop" but no [DONE] sentinel.
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}],\
                \"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let res = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap();
    assert_eq!(res.content, "Hello");
    assert_eq!(res.completion_tokens, Some(2));
    assert_eq!(res.prompt_tokens, Some(3));
}

/// Y-2: `finish_reason: "length"` must also terminate the stream
/// (it signals the model hit a token limit). The stream parser should
/// treat any non-None `finish_reason` as terminal — the caller decides
/// semantics downstream.
#[tokio::test]
async fn streaming_sse_finish_reason_length_terminates_stream() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}\n\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"B\"},\"finish_reason\":\"length\"}],\
                \"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let res = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap();
    assert_eq!(res.content, "AB");
}

#[tokio::test]
async fn non_streaming_object_is_parsed() {
    let server = MockServer::start().await;
    let body = serde_json::json!({
        "choices": [{"message": {"content": "full answer"}}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 7}
    });
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;

    let p = provider(&server.uri());
    let res = p.stream_chat(&req("m", false), None).await.unwrap();
    assert_eq!(res.content, "full answer");
    assert_eq!(res.completion_tokens, Some(7));
}

#[tokio::test]
async fn non_streaming_success_without_choices_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [],
            "usage": {"prompt_tokens": 5, "completion_tokens": 0}
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
    assert!(error.message.contains("no completion choices"), "{error}");
}

/// Regression for the task's pinned open item: a 2xx non-streaming body
/// whose `choices` array contains only an empty `{}` placeholder used to
/// parse successfully because `CompletionChoice.message` was
/// `#[serde(default)]`, returning an empty `""` from `pick_text` and
/// crediting the call as a 0-token success. That let `--no-stream` /
/// reviewer / health-probe runs exit 0 with a billable reservation
/// reconciled as a no-op — exactly the failure mode the streaming SSE
/// path's `saw_choice` guard rejects. The non-streaming path must now
/// reject the same shape with `ErrKind::Decode` and a message that names
/// the cause.
#[tokio::test]
async fn non_streaming_schema_invalid_empty_choice_is_decode_error() {
    // The empty-choice shape: top-level `choices: [{}]` — no `message`
    // at all. Mirrors the streaming equivalent of `data: {"choices":[{}]}`.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 0}
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.kind,
        ErrKind::Decode,
        "schema-invalid 2xx body must surface as a Decode error (emitted={})",
        error.emitted
    );
    assert!(
        error.message.contains("empty completion choice"),
        "error must name the cause, got: {error}"
    );
    assert!(
        !error.emitted,
        "no answer bytes can have been written for an empty choice"
    );
}

/// `{"choices":[{"message":{}}]}` — the *other* half of the regression:
/// a `message` placeholder is present but carries no parseable content.
/// Without the `has_meaningful_message` guard this would, like `{}`,
/// produce an empty ChatResult and silently reconcile. It must also
/// surface as a Decode error.
#[tokio::test]
async fn non_streaming_empty_message_with_present_key_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 0}
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode, "emitted={}", error.emitted);
    assert!(
        error.message.contains("empty completion choice"),
        "got: {error}"
    );
}

/// And `{"choices":[{"message":{"content":null}}]}` — an *explicitly
/// null* `content`. `pick_text` would also fall through to `""` here,
/// so this is in the same failure family and must trip the same guard.
#[tokio::test]
async fn non_streaming_null_content_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": null}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 0}
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode, "emitted={}", error.emitted);
    assert!(
        error.message.contains("empty completion choice"),
        "got: {error}"
    );
}

/// Whitespace-only content is also content-shaped but carries no real
/// answer — it must NOT reconcile as a successful call. The guard looks
/// at `chars().any(|c| !c.is_whitespace())`, so this trips the same
/// branch as the empty-placeholder cases above.
#[tokio::test]
async fn non_streaming_whitespace_only_content_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "   \n\t  "}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 0}
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode, "emitted={}", error.emitted);
    assert!(
        error.message.contains("empty completion choice"),
        "got: {error}"
    );
}

/// The fix must not regress the legitimate "content present" path —
/// a normal OpenAI-shaped reply still parses through unchanged.
#[tokio::test]
async fn non_streaming_meaningful_choice_still_parses() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {
                "content": "ok",
                "reasoning_content": "thinking aloud"
            }}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1}
        })))
        .mount(&server)
        .await;

    for show_reasoning in [false, true] {
        let mut request = req("m", false);
        request.show_reasoning = show_reasoning;
        let result = provider(&server.uri())
            .stream_chat(&request, None)
            .await
            .unwrap();
        assert_eq!(result.content, "ok");
        assert_eq!(result.reasoning.as_deref(), Some("thinking aloud"));
        assert_eq!(result.completion_tokens, Some(1));
    }
}

/// A reasoning-only OpenAI-compatible terminal message is incomplete under
/// both display settings. Preserve the reasoning on the decode error so it is
/// not lost or promoted into the final-answer surface.
#[tokio::test]
async fn non_streaming_reasoning_only_is_decode_error_for_both_display_settings() {
    for show_reasoning in [false, true] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {
                    "content": null,
                    "reasoning_content": "thinking aloud"
                }}]
            })))
            .mount(&server)
            .await;

        let mut request = req("m", false);
        request.show_reasoning = show_reasoning;
        let error = provider(&server.uri())
            .stream_chat(&request, None)
            .await
            .unwrap_err();
        assert_eq!(
            error.kind,
            ErrKind::Decode,
            "show_reasoning={show_reasoning}"
        );
        assert_eq!(
            error.reasoning.as_ref().map(|b| b.as_str()),
            Some("thinking aloud"),
            "show_reasoning={show_reasoning}"
        );
        assert!(!error.emitted, "show_reasoning={show_reasoning}");
    }
}

#[tokio::test]
async fn stream_with_only_malformed_frames_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("data: definitely-not-json\n\ndata: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
    assert!(
        error.message.contains("malformed provider stream JSON"),
        "{error}"
    );
}

#[tokio::test]
async fn malformed_frame_after_emitted_choice_is_decode_error() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n\
                data: definitely-not-json\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let mut sink = Vec::new();
    let error = provider(&server.uri())
        .stream_chat(&req("m", true), Some(&mut sink))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
    assert!(error.emitted);
    assert_eq!(sink, b"partial");
}

#[tokio::test]
async fn schema_invalid_frame_after_valid_choice_is_decode_error() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n\
                data: {\"choices\":\"not-an-array\"}\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
    assert!(error.message.contains("malformed provider stream frame"));
    assert!(!error.emitted, "nothing was written without a sink");
}

#[tokio::test]
async fn choice_without_delta_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("data: {\"choices\":[{}]}\n\ndata: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
    // `{"choices":[{}]}` no longer fails deserialization: 25e1b10d made
    // `choices` and each choice's `delta` default when absent so a usage-only
    // frame that spells `choices: []` (or omits the key) is accepted. An inert
    // choice now parses and is rejected at the end of the stream instead,
    // which is still a Decode error.
    assert!(error.message.contains("no content delta"));
}

#[tokio::test]
async fn bare_object_after_valid_choice_is_decode_error() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n\
                data: {}\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
    assert!(error.message.contains("malformed provider stream frame"));
}

#[tokio::test]
async fn meaningful_usage_only_frame_is_accepted() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n\
                data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let result = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap();
    assert_eq!(result.content, "ok");
    assert_eq!(result.prompt_tokens, Some(3));
    assert_eq!(result.completion_tokens, Some(1));
}

#[tokio::test]
async fn stream_with_valid_json_but_no_choices_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3}}\n\ndata: [DONE]\n\n",
        ))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
}

/// Z-9: a streaming OpenAI response that yields one or more `choices`
/// frames but never emits a non-empty `delta.content` MUST surface as
/// `ErrKind::Decode`, not a successful empty completion. Without this
/// guard the stream would tick `saw_choice = true`, `pick_text` would
/// return `""`, and the call would be reconciled as a 0-token paid
/// success — exactly the failure mode the non-streaming
/// `has_meaningful_message()` guard at ~1205 already prevents. We
/// exercise the real streaming parser end-to-end through
/// `OpenAiProvider::stream_chat` with a wiremock SSE body whose
/// `choices[].delta.content` is absent / empty / whitespace-only.
#[tokio::test]
async fn stream_with_choices_but_no_content_is_decode_error() {
    // Three independent shapes that must all be rejected. Any one of
    // them reaching the success branch is the bug the task pins.
    let bodies = [
        // 1) choices present, delta has NO `content` field at all.
        "data: {\"choices\":[{\"delta\":{}}]}\n\n\
         data: [DONE]\n\n",
        // 2) choices present, delta content is the empty string.
        "data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}\n\n\
         data: [DONE]\n\n",
        // 3) choices present, delta content is whitespace-only.
        "data: {\"choices\":[{\"delta\":{\"content\":\"   \\n \"}}]}\n\n\
         data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":0}}\n\n\
         data: [DONE]\n\n",
    ];

    for (idx, body) in bodies.iter().enumerate() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(*body))
            .mount(&server)
            .await;

        let mut sink = Vec::new();
        let result = provider(&server.uri())
            .stream_chat(&req("m", true), Some(&mut sink))
            .await;
        let error = match result {
            Ok(r) => panic!(
                "case {idx}: empty-completion stream must NOT return Ok; got content={:?} completion_tokens={:?}",
                r.content, r.completion_tokens
            ),
            Err(e) => e,
        };
        assert_eq!(
            error.kind,
            ErrKind::Decode,
            "case {idx}: empty-completion stream must surface as Decode, got: {error}"
        );
        // The reservation must not be reconciled as a paid success:
        // the failure mode the task names is exactly an `Ok` with empty
        // `content`. The error message must name the cause so a
        // downstream classifier can pick it apart from a transport
        // or timeout error.
        assert!(
            error.message.contains("empty completion")
                || error.message.contains("no content")
                || error.message.contains("empty content"),
            "case {idx}: error must name the empty-completion cause, got: {error}"
        );
    }
}

/// Mirror of `stream_with_choices_but_no_content_is_decode_error`:
/// a stream whose choices DO produce a non-empty content delta must
/// still succeed (fail-open on the guard, not fail-closed on real
/// output). Pinned so a follow-up tightening of the Z-9 guard
/// doesn't accidentally swallow real content.
#[tokio::test]
async fn stream_with_real_content_delta_still_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n\
             data: [DONE]\n\n",
        ))
        .mount(&server)
        .await;

    let mut sink = Vec::new();
    let res = provider(&server.uri())
        .stream_chat(&req("m", true), Some(&mut sink))
        .await
        .unwrap();
    assert_eq!(res.content, "Hello");
    assert_eq!(sink, b"Hello");
    assert_eq!(res.completion_tokens, Some(2));
}

#[tokio::test]
async fn invalid_utf8_sse_is_decode_error() {
    let server = MockServer::start().await;
    let body = b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: \xff\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode);
    assert!(error.message.contains("invalid UTF-8"), "{error}");
}

#[tokio::test]
async fn rate_limit_is_classified_and_retry_after_parsed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "7"))
        .mount(&server)
        .await;

    let p = provider(&server.uri());
    let err = p.stream_chat(&req("m", true), None).await.unwrap_err();
    assert_eq!(err.kind, ErrKind::RateLimit);
    assert_eq!(err.status, Some(429));
    assert_eq!(err.retry_after, Some(Duration::from_secs(7)));
    assert!(err.retryable());
}

#[tokio::test]
async fn server_error_is_retryable_client_error_is_not() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let p = provider(&server.uri());
    let err = p.stream_chat(&req("m", true), None).await.unwrap_err();
    assert_eq!(err.kind, ErrKind::Server);
    assert!(err.retryable());

    let server2 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server2)
        .await;
    let p2 = provider(&server2.uri());
    let err2 = p2.stream_chat(&req("m", true), None).await.unwrap_err();
    assert_eq!(err2.kind, ErrKind::Http);
    assert!(!err2.retryable());
}

#[tokio::test]
async fn list_models_extracts_ids() {
    let server = MockServer::start().await;
    let body = serde_json::json!({"data": [{"id": "a/one"}, {"id": "b/two"}]});
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    let p = provider(&server.uri());
    let ids = p.list_models().await.unwrap();
    assert_eq!(ids, vec!["a/one".to_string(), "b/two".to_string()]);
}

#[tokio::test]
async fn response_size_ceiling_covers_completions_models_and_error_bodies() {
    for (method_name, route, status, stream) in [
        ("POST", "/v1/chat/completions", 200, false),
        ("GET", "/v1/models", 200, false),
        ("POST", "/v1/chat/completions", 500, true),
    ] {
        let server = MockServer::start().await;
        Mock::given(method(method_name))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status).set_body_bytes(vec![b'x'; 16_777_217]))
            .mount(&server)
            .await;
        let provider = provider(&server.uri());
        let error = if route.ends_with("models") {
            provider.list_models().await.unwrap_err()
        } else {
            provider
                .stream_chat(&req("m", stream), None)
                .await
                .unwrap_err()
        };
        assert!(error.message.contains("response ceiling"), "{error}");
    }
}

#[tokio::test]
async fn cumulative_streamed_content_has_independent_ceiling() {
    let server = MockServer::start().await;
    let piece = "x".repeat(1024);
    let mut body = String::new();
    for _ in 0..8_193 {
        body.push_str("data: {\"choices\":[{\"delta\":{\"content\":\"");
        body.push_str(&piece);
        body.push_str("\"}}]}\n");
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert!(
        error.message.contains("decoded content exceeded"),
        "{error}"
    );
}

#[tokio::test]
async fn streaming_wire_bytes_have_total_response_ceiling() {
    let server = MockServer::start().await;
    let mut body = Vec::with_capacity(16_778_000);
    let comment = vec![b'x'; 1023];
    while body.len() <= 16_777_216 {
        body.extend_from_slice(&comment);
        body.push(b'\n');
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
        .mount(&server)
        .await;
    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert!(error.message.contains("stream exceeded"), "{error}");
}

#[test]
fn backoff_honors_retry_after_floor() {
    // With a 10s server hint, the delay must be at least 10s regardless of attempt.
    let d = backoff_delay(0, Some(Duration::from_secs(10)), None);
    assert!(d >= Duration::from_secs(10));
    // Without a hint, attempt 0 is sub-second-ish (<= ~1s with jitter).
    let d0 = backoff_delay(0, None, None);
    assert!(d0 <= Duration::from_millis(1200));
}

// =====================================================================
// Anthropic Messages API adapter — wire-level integration tests.
//
// These tests pin the four properties the Anthropic slice promised:
//   * endpoint + headers (path, `x-api-key`, `anthropic-version`),
//   * body shape (system lifted to top-level, no `temperature` field,
//     streaming flag propagated),
//   * openai-chat byte-identical behavior (the non-anthropic path
//     never sees this fork),
//   * non-streaming response parser,
//   * streaming SSE decoder,
//   * typed error envelope on a 401 (no `auth_error`, just the
//     authentication_error JSON — surface as ErrKind::Http / 401).
// =====================================================================

/// Build an `OpenAiProvider` configured to hit the given base_url with
/// Anthropic wire shape. `auth` is whatever `Auth` variant the test
/// wants to exercise — `Bearer { token }` to assert the leading
/// `Bearer ` is stripped, `ApiKeyHeader { … }` to assert a verbatim
/// header passthrough, `None` to assert the empty-credential shape.
fn anthropic_provider(base_url: &str, auth: Auth) -> OpenAiProvider {
    let cfg = Provider {
        id: "anthropic".into(),
        engine_provider_ref: None,
        base_url: base_url.to_string(),
        kind: "anthropic".into(),
        auth,
        paid: false,
        billing: BillingMode::Metered,
        subscription: None,
        serves: Vec::new(),
        azure_api_version: None,
        max_context_tokens: None,
        overload_backoff_min_s: None,
        first_token_timeout_s: None,
        stream: None,
        rate_limit_group: None,
        max_concurrent: None,
        max_requests_per_minute: None,
        model_aliases: Vec::new(),
    };
    OpenAiProvider::new(&cfg).unwrap()
}

/// Same as `req()` but uses an Anthropic-shaped model id.
fn anthropic_req(model: &str, stream: bool) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![
            // Two system messages so we also exercise the
            // concat-with-blank-line behavior of the system-lift.
            Message::new("system", "You are concise."),
            Message::new("system", "Answer in one sentence."),
            Message::new("user", "hi"),
        ],
        max_tokens: 16,
        temperature: Some(0.5),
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

/// Task-pinned test (item 4a): an Anthropic provider POSTs to the
/// `/v1/messages` endpoint with the spec-correct `x-api-key` +
/// `anthropic-version: 2023-06-01` headers, lifts any leading
/// `role: "system"` message(s) into the top-level `system` string,
/// passes the rest of the messages through, and lifts the leading
/// system-role messages into the top-level `system` string rather
/// than the OpenAI-shaped `messages[0].role == "system"` body. The
/// `Bearer ` prefix from a `Bearer { token }` auth is stripped
/// before the `x-api-key` header is set. The Anthropic Messages API
/// accepts its own `temperature` field (not the OpenAI-shaped
/// `messages[0]` row), so the wire adapter now forwards
/// `req.temperature = Some(_)` and omits the field on `None` — see
/// the dedicated `anthropic_body_forwards_some_temperature` /
/// `anthropic_body_omits_temperature_when_none` unit tests.
#[tokio::test]
async fn anthropic_request_hits_v1_messages_with_correct_headers_and_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("anthropic-version", "2023-06-01"))
        .and(header("x-api-key", "raw-token-no-bearer"))
        .and(header_exists("x-api-key"))
        // The OpenAI-shaped `messages[0].role == "system"` body MUST
        // NOT appear — the system message must be lifted into the
        // top-level `system` string. The Anthropic `temperature`
        // field is independent of the OpenAI-shaped one (a separate
        // test pins its forwarding on the wire), so we only assert
        // the structural keys here.
        .and(body_partial_json(serde_json::json!({
            "model": "claude-3-5-sonnet",
            "max_tokens": 16,
            "stream": false,
            "system": "You are concise.\n\nAnswer in one sentence.",
            "messages": [
                { "role": "user", "content": "hi" }
            ]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 3, "output_tokens": 1}
        })))
        .mount(&server)
        .await;

    let p = anthropic_provider(
        &server.uri(),
        Auth::Bearer {
            token: "raw-token-no-bearer".into(),
        },
    );
    // Build a request with `temperature: None` so this test stays
    // focused on the structural keys (the dedicated unit tests pin
    // the `temperature` forwarding end-to-end and on the wire).
    let mut req = anthropic_req("claude-3-5-sonnet", false);
    req.temperature = None;
    let res = p.stream_chat(&req, None).await.unwrap();
    assert_eq!(res.content, "ok");
}

/// Z-10 wire-level pin: a reviewer / health-probe call that asks
/// for `temperature = Some(0.0)` MUST put `"temperature": 0.0` on the
/// wire so the deterministic contract the caller depends on actually
/// reaches the backend. Companion to the unit test
/// `anthropic_body_forwards_some_temperature`; this one drives the
/// full `OpenAiProvider::stream_chat` path so a refactor that moves
/// the `body()` dispatch is also covered. The mock matches any
/// POST so we can inspect the actual request body the adapter
/// sent.
#[tokio::test]
async fn anthropic_request_forwards_some_temperature_on_wire() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 3, "output_tokens": 1}
        })))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let mut req = anthropic_req("claude", false);
    req.temperature = Some(0.0);
    let res = p.stream_chat(&req, None).await.unwrap();
    assert_eq!(res.content, "ok");

    // Inspect the actual wire body. Pre-fix this would have omitted
    // `temperature` entirely (the Anthropic branch silently dropped
    // the field), so the request would have fallen back to the model
    // default and the deterministic `temperature = 0` contract the
    // caller asked for would have been lost.
    let received = server.received_requests().await.unwrap_or_default();
    assert_eq!(received.len(), 1, "expected exactly one POST");
    let body: serde_json::Value =
        serde_json::from_slice(&received[0].body).expect("wire body must be valid JSON");
    assert_eq!(
        body.get("temperature"),
        Some(&serde_json::json!(0.0)),
        "Some(0.0) must round-trip as `temperature: 0.0` on the wire: {body}"
    );
}

/// Z-10 wire-level pin: `temperature = None` MUST NOT emit a
/// `temperature` field at all — the Anthropic Messages API treats
/// the absence of the field as "use the model default", and a stale
/// `temperature: 0.0` from a previous request would silently
/// downgrade the call. Companion to the unit test
/// `anthropic_body_omits_temperature_when_none`.
#[tokio::test]
async fn anthropic_request_omits_temperature_on_wire_when_none() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 3, "output_tokens": 1}
        })))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let mut req = anthropic_req("claude", false);
    req.temperature = None;
    let res = p.stream_chat(&req, None).await.unwrap();
    assert_eq!(res.content, "ok");

    let received = server.received_requests().await.unwrap_or_default();
    assert_eq!(received.len(), 1, "expected exactly one POST");
    let body: serde_json::Value =
        serde_json::from_slice(&received[0].body).expect("wire body must be valid JSON");
    assert!(
        body.get("temperature").is_none(),
        "None must not emit a temperature field on the wire: {body}"
    );
}

/// Task-pinned test (item 4b): the openai-chat path must remain
/// byte-identical to before — a `kind = "openai-chat"` provider
/// never sees the `is_anthropic()` branch, never sends the
/// `anthropic-version` header, and never lifts system messages. We
/// exercise this by hitting a path that the Anthropic branch would
/// ALSO accept and asserting the wire mock matched the OpenAI
/// `/v1/chat/completions` route instead of `/v1/messages`.
#[tokio::test]
async fn openai_chat_path_remains_byte_identical_after_anthropic_fork() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        // The OpenAI path passes `temperature` straight through and
        // carries system messages inline — the Anthropic branch would
        // have removed both. A passing assertion here proves the
        // OpenAI route is still the only route taken for
        // `kind = "openai-chat"`. No `stream_options` because this is
        // a non-streaming call; the Anthropic branch would have also
        // stripped `temperature`.
        .and(body_partial_json(serde_json::json!({
            "model": "gpt-4o",
            "messages": [
                { "role": "system", "content": "be terse" },
                { "role": "user", "content": "hi" }
            ],
            "max_tokens": 16,
            "temperature": 0.0,
            "stream": false
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "hello"}}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 1}
        })))
        .mount(&server)
        .await;

    let p = provider(&server.uri());
    let req = ChatRequest {
        model: "gpt-4o".into(),
        messages: vec![
            Message::new("system", "be terse"),
            Message::new("user", "hi"),
        ],
        max_tokens: 16,
        temperature: Some(0.0),
        stream: false,
        show_reasoning: false,
        reasoning_effort: None,
        top_p: None,
        top_k: None,
        presence_penalty: None,
        chat_template_kwargs: None,
        response_format: None,
    };
    let res = p.stream_chat(&req, None).await.unwrap();
    assert_eq!(res.content, "hello");
}

/// Task-pinned test (item 4c): the non-streaming Anthropic response
/// parser lifts the first `type: "text"` block, translates
/// `usage.input_tokens` -> `prompt_tokens` and
/// `usage.output_tokens` -> `completion_tokens`, and includes
/// `cache_read_input_tokens` + `cache_creation_input_tokens` in the
/// cache telemetry. A schema-invalid 2xx body (e.g. empty `content`)
/// MUST surface as ErrKind::Decode — same contract the OpenAI path
/// enforces.
#[tokio::test]
async fn anthropic_non_streaming_response_is_parsed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "msg_01",
            "content": [
                {"type": "text", "text": "Hello "},
                {"type": "text", "text": "world"},
                {"type": "tool_use", "id": "x", "name": "y", "input": {}}
            ],
            "usage": {
                "input_tokens": 7,
                "output_tokens": 4,
                "cache_read_input_tokens": 3,
                "cache_creation_input_tokens": 2
            }
        })))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let res = p
        .stream_chat(&anthropic_req("claude", false), None)
        .await
        .unwrap();
    // joined_text() concatenates consecutive text blocks with `\n`.
    // The expected output therefore carries the inter-block separator
    // the parser inserts, not the implicit "no separator" the OpenAI
    // path uses for its single `message.content` string.
    assert_eq!(res.content, "Hello \nworld");
    assert_eq!(res.prompt_tokens, Some(7));
    assert_eq!(res.completion_tokens, Some(4));
    // cache_read + cache_creation = 3 + 2 = 5
    assert_eq!(res.cached_prompt_tokens, Some(5));
}

/// Schema-invalid 2xx guard for the non-streaming Anthropic path: a
/// response whose `content` array is empty (or contains only non-text
/// entries, or has only whitespace text) MUST surface as
/// ErrKind::Decode. This mirrors the OpenAI `{"choices":[{}]}`
/// guard.
#[tokio::test]
async fn anthropic_non_streaming_empty_content_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 0}
        })))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&anthropic_req("claude", false), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Decode, "got: {err}");
    assert!(err.message.contains("empty content"), "got: {err}");
}

/// Task-pinned test (item 4d): the streaming Anthropic SSE decoder
/// walks the `event: …` / `data: {…}` envelope, accumulates
/// `content_block_delta.delta.text` into the `content` string,
/// captures `message_start.usage.input_tokens` as `prompt_tokens`,
/// captures `message_delta.usage.output_tokens` as the authoritative
/// `completion_tokens`, treats `message_stop` as the terminal event,
/// and rejects streams that close without producing any text delta.
#[tokio::test]
async fn anthropic_streaming_sse_is_assembled() {
    let server = MockServer::start().await;
    // Build the SSE body from the exact Anthropic event shape the
    // parser was written against.
    let body = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\
\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_partial_json(serde_json::json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let mut sink = Vec::new();
    let res = p
        .stream_chat(&anthropic_req("claude", true), Some(&mut sink))
        .await
        .unwrap();
    assert_eq!(res.content, "Hello");
    assert_eq!(sink, b"Hello");
    // input_tokens from message_start, output_tokens from message_delta.
    assert_eq!(res.prompt_tokens, Some(5));
    assert_eq!(res.completion_tokens, Some(2));
}

#[tokio::test]
async fn anthropic_streaming_eof_before_message_stop_is_decode_error() {
    let server = MockServer::start().await;
    let body = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_partial_json(serde_json::json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&anthropic_req("claude", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Truncation, "got: {err}");
    assert!(
        err.message.contains("terminal message_stop marker"),
        "got: {err}"
    );
}

/// Stream that closes via `message_stop` without producing any text
/// delta — same schema-invalid-2xx contract as the non-streaming
/// Z-23 placeholder start marker
#[tokio::test]
async fn anthropic_streaming_with_no_text_delta_is_decode_error() {
    let server = MockServer::start().await;
    let body = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\
\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&anthropic_req("claude", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Decode, "got: {err}");
    assert!(err.message.contains("no text content"), "got: {err}");
}

/// Z-23: the SSE parser's blank-line branch (event-dispatch point)
/// must reset `current_event` to its default. Pre-fix the parser
/// tracked the most recent `event:` line in `current_event` but NEVER
/// reset it on the blank line that terminated each frame, so a
/// subsequent frame that OMITS the `event:` line would inherit the
/// previous event type and be silently mis-parsed under whichever arm
/// of the `match` the previous event had selected. The comment
/// immediately above the blank-line branch literally says "Reset for
/// the next frame; the next `event:` line will re-populate
/// `current_event`" but no reset ever happened.
///
/// Drives the real `OpenAiProvider::stream_chat` SSE decoder
/// end-to-end through a wiremock Anthropic-shaped stream whose first
/// event sets `prompt_tokens` via `message_start`, and whose SECOND
/// event OMITS `event:` but carries a data payload shaped like a
/// `message_start` with a different `input_tokens`. With the bug,
/// `current_event` stays "message_start" across the blank line, the
/// second data is parsed as `message_start`, and `prompt_tokens` is
/// silently overwritten to 999. With the fix, the blank-line dispatch
/// point resets `current_event` to `None`, the second data falls
/// through the `match` to `_ => {}`, and `prompt_tokens` stays at 5.
///
/// Non-regression: the rest of the well-formed Anthropic event
/// sequence still produces the expected content + completion_tokens.
#[tokio::test]
async fn anthropic_streaming_resets_current_event_on_blank_line() {
    let server = MockServer::start().await;
    let body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"usage\":{\"input_tokens\":999,\"output_tokens\":1}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let mut sink = Vec::new();
    let res = p
        .stream_chat(&anthropic_req("claude", true), Some(&mut sink))
        .await
        .unwrap();
    assert_eq!(
        res.prompt_tokens,
        Some(5),
        "second SSE frame omitted `event:` and must NOT inherit message_start; got prompt_tokens={:?}",
        res.prompt_tokens
    );
    assert_eq!(res.content, "hi");
    assert_eq!(sink, b"hi");
    assert_eq!(res.completion_tokens, Some(2));
}

/// Typed Anthropic error envelope on a 401 must surface as
/// ErrKind::Http (the existing classify_err path picks the
/// `Unauthorized` classification off the status code 401 — the
/// envelope parsing for the *body* is wired into
/// `model_health::Classification::from_anthropic_error_body` and is
/// exercised by the model-health unit tests). This integration test
/// pins the wire side: the 401 response body is read verbatim and
/// surfaced through `ProviderError::message`.
#[tokio::test]
async fn anthropic_401_with_typed_error_envelope_is_classified_as_http() {
    let server = MockServer::start().await;
    let body =
        r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).set_body_string(body))
        .mount(&server)
        .await;

    let p = anthropic_provider(
        &server.uri(),
        Auth::Bearer {
            token: "bogus".into(),
        },
    );
    let err = p
        .stream_chat(&anthropic_req("claude", false), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Http);
    assert_eq!(err.status, Some(401));
    // The body must round-trip through `ProviderError::message` so a
    // downstream classifier can pick the typed envelope apart.
    assert!(err.message.contains("authentication_error"), "got: {err}");
}

/// Y-14: an Anthropic mid-stream SSE `event: error` carrying a typed
/// `overloaded_error` envelope (the wire shape Anthropic uses to surface
/// a 529 / capacity rejection after a 200 has been written to the
/// stream) MUST:
///   * populate `ProviderError::anthropic_error_body` with the raw frame
///     payload (so `classify_err` can route through
///     `from_anthropic_error_body`),
///   * classify as `Capacity` via `classify_err` (NOT `Error`), so the
///     breaker backs off instead of tripping on a perfectly fine model
///     that's currently being rate-limited / overloaded.
///
/// Pre-fix the live SSE parser hard-coded `ErrKind::Http` /
/// `status: None` on this branch and dumped the payload into
/// `message`, so the existing `classify_err` saw only
/// `kind: Http, status: None` and fell through to
/// `classify_err_kind(ErrKind::Http) = Classification::Error` —
/// breaking the breaker on every overload. Post-fix the typed
/// envelope carries through `anthropic_error_body` and routes to
/// `Capacity`.
///
/// The unit-level assertion (`classify_err_anthropic_*`) lives in
/// `health_probe.rs`; this integration test drives the full
/// `OpenAiProvider::stream_chat` -> `consume_stream_anthropic` path so a
/// future refactor that drops the `anthropic_error_body.set(...)` call
/// also fails this test.
#[tokio::test]
async fn anthropic_streaming_overloaded_error_frame_classifies_as_capacity() {
    use zoder_core::{classify_err, Classification};

    let server = MockServer::start().await;
    let body = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\
\n\
event: error\n\
data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded, try again\"}}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&anthropic_req("claude", true), None)
        .await
        .unwrap_err();

    // Wire-side pins: kind/status show the underlying transport level
    // signal.
    assert_eq!(err.kind, ErrKind::Http);
    assert!(
        err.status.is_none(),
        "mid-stream SSE error arrives on a 200 stream; status must stay None: got status={:?} err={}",
        err.status,
        err
    );

    // Y-14: the typed envelope must round-trip through
    // `anthropic_error_body` so `classify_err` can reach
    // `from_anthropic_error_body`. Without the field, the body would
    // be lost -- the existing `consume_stream_anthropic` docstring
    // explicitly notes that the body was previously in `message`
    // only, which `classify_err` cannot read.
    let body_str = err.anthropic_error_body.as_deref().unwrap_or_else(|| {
        panic!("Y-14: anthropic_error_body must be populated for the SSE error frame; got: {err}")
    });
    assert!(
        body_str.contains("overloaded_error"),
        "anthropic_error_body must carry the original typed envelope: got {body_str}"
    );

    // Critical classification assertion: `Capacity`, NOT `Error`.
    // This is the exact failure mode Y-14 names -- a 529-style
    // overload tripping the breaker on a healthy model behind
    // temporary provider pressure.
    let cls = classify_err(&err);
    assert_eq!(
        cls,
        Classification::Capacity,
        "Anthropic mid-stream `overloaded_error` envelope must classify as Capacity \
         so the breaker does NOT trip on a healthy model (Y-14): got {cls:?}, err={err}"
    );
    assert_ne!(
        cls,
        Classification::Error,
        "Y-14 contract: must NOT regress to Error (would trip the breaker on overload)"
    );
}

/// Y-14 companion: a mid-stream `authentication_error` SSE frame
/// classifies as `Unauthorized` (never trip the breaker on a model
/// whose only problem is the operator's API key).
#[tokio::test]
async fn anthropic_streaming_authentication_error_frame_classifies_as_unauthorized() {
    use zoder_core::{classify_err, Classification};

    let server = MockServer::start().await;
    let body = "\
event: error\n\
data: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"bad api key\"}}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = anthropic_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&anthropic_req("claude", true), None)
        .await
        .unwrap_err();
    assert!(
        err.anthropic_error_body
            .as_deref()
            .is_some_and(|b| b.contains("authentication_error")),
        "Y-14: authentication_error envelope must survive into anthropic_error_body; err={err}"
    );
    assert_eq!(classify_err(&err), Classification::Unauthorized);
}

// =====================================================================
// OpenAI Responses API adapter — wire-level integration tests.
//
// These tests pin the same properties the Anthropic slice pinned,
// scoped to the OpenAI Responses wire shape:
//   * endpoint + headers (`.../v1/responses`, `Authorization: Bearer …`),
//   * body shape (`input` array + `max_output_tokens` + system item +
//     `reasoning: {effort: …}` translation),
//   * openai-chat byte-identical behavior (the openai-responses branch
//     never triggers for `kind = "openai-chat"` — see
//     `openai_chat_path_remains_byte_identical_after_responses_fork`),
//   * non-streaming response parser,
//   * streaming SSE decoder,
//   * `Authorization: Bearer …` + the standard OpenAI `{"error":…}` 401
//     envelope surfaces as `ErrKind::Http`. The OpenAI-shaped error
//     body is intentionally NOT classified specially in model-health:
//     `Classification::from_status(401)` already lands on
//     `Unauthorized` so no per-provider branch is needed (this is the
//     no-new-classification-code contract the spec calls out — see the
//     existing `Classification::from_anthropic_error_body` OpenAI-shape
//     tests, which already defer to `from_status`).
// =====================================================================

/// Build an `OpenAiProvider` configured to hit the given base_url with
/// the OpenAI Responses API wire shape. Mirrors `anthropic_provider`.
fn responses_provider(base_url: &str, auth: Auth) -> OpenAiProvider {
    let cfg = Provider {
        id: "responses".into(),
        engine_provider_ref: None,
        base_url: base_url.to_string(),
        kind: "openai-responses".into(),
        auth,
        paid: false,
        billing: BillingMode::Metered,
        subscription: None,
        serves: Vec::new(),
        azure_api_version: None,
        max_context_tokens: None,
        overload_backoff_min_s: None,
        first_token_timeout_s: None,
        stream: None,
        rate_limit_group: None,
        max_concurrent: None,
        max_requests_per_minute: None,
        model_aliases: Vec::new(),
    };
    OpenAiProvider::new(&cfg).unwrap()
}

/// Same as `req()` but uses a Responses-shaped request, including a
/// `reasoning_effort` so we also assert the `{effort: "..."}`
/// translation the adapter applies.
fn responses_req(model: &str, stream: bool) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![
            Message::new("system", "You are concise."),
            Message::new("user", "hi"),
        ],
        max_tokens: 32,
        temperature: Some(0.25),
        stream,
        show_reasoning: false,
        reasoning_effort: Some("low".into()),
        top_p: None,
        top_k: None,
        presence_penalty: None,
        chat_template_kwargs: None,
        response_format: None,
    }
}

/// Task-pinned test (item 1a): a `kind == "openai-responses"`
/// provider POSTs to the `/v1/responses` endpoint with the
/// `Authorization: Bearer …` header (NOT `x-api-key`), converts the
/// chat-shaped `messages` array into the Responses-shaped `input`
/// array, replaces `max_tokens` with `max_output_tokens`, lifts the
/// leading system message inline as a `role: "system"` item in
/// `input`, and translates `reasoning_effort` into a top-level
/// `reasoning: {effort: "..."}` object.
#[tokio::test]
async fn responses_request_hits_v1_responses_with_correct_headers_and_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("Authorization", "Bearer raw-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "resp_01",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "ok"}]
            }],
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}
        })))
        .mount(&server)
        .await;

    let p = responses_provider(
        &server.uri(),
        Auth::Bearer {
            token: "raw-token".into(),
        },
    );
    let res = p
        .stream_chat(&responses_req("gpt-5", false), None)
        .await
        .unwrap();
    assert_eq!(res.content, "ok");
    // The Bodies the OpenAI Responses wire contract REQUIRES these
    // fields — pin them through a follow-up mock that exercises the
    // exact wire body, not just the response.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("Authorization", "Bearer raw-token"))
        .and(body_partial_json(serde_json::json!({
            "model": "gpt-5",
            "input": [
                { "role": "system", "content": "You are concise." },
                { "role": "user", "content": "hi" }
            ],
            "max_output_tokens": 32,
            "stream": false,
            "reasoning": { "effort": "low" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "ok"}]
            }],
            "usage": {"input_tokens": 3, "output_tokens": 1}
        })))
        .mount(&server)
        .await;
    let p2 = responses_provider(
        &server.uri(),
        Auth::Bearer {
            token: "raw-token".into(),
        },
    );
    let res = p2
        .stream_chat(&responses_req("gpt-5", false), None)
        .await
        .unwrap();
    assert_eq!(res.content, "ok");
    // gpt-5 is a reasoning model: the request must not carry a sampling
    // temperature even though the caller set one.
    let sent = server.received_requests().await.unwrap();
    let body: serde_json::Value = sent[0].body_json().unwrap();
    assert!(
        body.get("temperature").is_none(),
        "temperature sent to a reasoning model: {body}"
    );
}

/// Task-pinned test (item 1b): the openai-chat path must remain
/// byte-identical to before — a `kind = "openai-chat"` provider
/// never sees the `is_responses()` branch, never sends the
/// `input` / `max_output_tokens` / `reasoning: {effort: …}` body,
/// and still POSTs to `/v1/chat/completions`. We exercise this by
/// hitting the OpenAI Chat Completions shape and asserting the wire
/// mock matched that route instead of `/v1/responses`.
#[tokio::test]
async fn openai_chat_path_remains_byte_identical_after_responses_fork() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        // The OpenAI Chat path passes `messages` straight through
        // and uses `max_tokens` — the Responses branch would have
        // translated these to `input` and `max_output_tokens`.
        // A passing assertion here proves the Chat route is still
        // the only route taken for `kind = "openai-chat"`.
        .and(body_partial_json(serde_json::json!({
            "model": "gpt-4o",
            "messages": [
                { "role": "system", "content": "be terse" },
                { "role": "user", "content": "hi" }
            ],
            "max_tokens": 16,
            "temperature": 0.0,
            "stream": false
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "hello"}}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 1}
        })))
        .mount(&server)
        .await;

    let p = provider(&server.uri());
    let req = ChatRequest {
        model: "gpt-4o".into(),
        messages: vec![
            Message::new("system", "be terse"),
            Message::new("user", "hi"),
        ],
        max_tokens: 16,
        temperature: Some(0.0),
        stream: false,
        show_reasoning: false,
        reasoning_effort: None,
        top_p: None,
        top_k: None,
        presence_penalty: None,
        chat_template_kwargs: None,
        response_format: None,
    };
    let res = p.stream_chat(&req, None).await.unwrap();
    assert_eq!(res.content, "hello");
}

/// Task-pinned test (item 1c): the non-streaming Responses response
/// parser concatenates every `output[].content[].type == "output_text"`
/// block into the `content` string and translates
/// `usage.input_tokens` -> `prompt_tokens` and `usage.output_tokens`
/// -> `completion_tokens`. Multi-text-block output, a non-text item
/// (tool-call style), and a reasoning item must all be handled.
#[tokio::test]
async fn responses_non_streaming_response_is_parsed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "resp_01",
            "output": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "thinking"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "Hello "},
                        {"type": "output_text", "text": "world"}
                    ]
                }
            ],
            "usage": {"input_tokens": 7, "output_tokens": 4, "total_tokens": 11}
        })))
        .mount(&server)
        .await;

    let p = responses_provider(&server.uri(), Auth::None);
    let res = p
        .stream_chat(&responses_req("gpt-5", false), None)
        .await
        .unwrap();
    // Concat with a single `\n` separator (matching the Anthropic
    // branch's joined_text contract). Reasoning items are filtered
    // out — `show_reasoning: false` is the default.
    assert_eq!(res.content, "Hello \nworld");
    assert_eq!(res.prompt_tokens, Some(7));
    assert_eq!(res.completion_tokens, Some(4));
}

/// Schema-invalid 2xx guard for the non-streaming Responses path:
/// a response whose `output` array is empty (or carries only
/// non-`message` items, or only whitespace text) MUST surface as
/// `ErrKind::Decode`. Same contract the OpenAI Chat and Anthropic
/// branches enforce.
#[tokio::test]
async fn responses_non_streaming_empty_output_text_is_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "output": [],
            "usage": {"input_tokens": 1, "output_tokens": 0}
        })))
        .mount(&server)
        .await;

    let p = responses_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&responses_req("gpt-5", false), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Decode, "got: {err}");
    assert!(err.message.contains("empty output text"), "got: {err}");
}

/// Task-pinned test (item 1d): the streaming Responses SSE decoder
/// walks the `event: …` / `data: {…}` envelope, accumulates
/// `response.output_text.delta` `delta` strings into `content`,
/// captures `response.completed.response.usage.input_tokens` as
/// `prompt_tokens` and `output_tokens` as `completion_tokens`,
/// treats `response.completed` as the terminal event, and rejects
/// streams that close without producing any `output_text.delta`.
#[tokio::test]
async fn responses_streaming_sse_is_assembled() {
    let server = MockServer::start().await;
    // Build the SSE body from the exact Responses event shape the
    // parser was written against. `event:` lines are followed by a
    // `data:` line with the typed JSON envelope.
    let body = "\
event: response.created\n\
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\"}}\n\
\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\
\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\"}\n\
\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(body_partial_json(serde_json::json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = responses_provider(&server.uri(), Auth::None);
    let mut sink = Vec::new();
    let res = p
        .stream_chat(&responses_req("gpt-5", true), Some(&mut sink))
        .await
        .unwrap();
    assert_eq!(res.content, "Hello");
    assert_eq!(sink, b"Hello");
    // input_tokens from response.completed.response.usage,
    // output_tokens from the same envelope.
    assert_eq!(res.prompt_tokens, Some(5));
    assert_eq!(res.completion_tokens, Some(2));
}

#[tokio::test]
async fn responses_streaming_eof_before_completed_is_decode_error() {
    let server = MockServer::start().await;
    let body = "\
event: response.created\n\
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\"}}\n\
\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(body_partial_json(serde_json::json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = responses_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&responses_req("gpt-5", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Truncation, "got: {err}");
    assert!(
        err.message.contains("terminal response.completed marker"),
        "got: {err}"
    );
}

/// Stream that closes via `response.completed` without producing any
/// `response.output_text.delta` — same schema-invalid-2xx contract
/// as the non-streaming empty-output-text case. The decoder must
/// surface ErrKind::Decode.
#[tokio::test]
async fn responses_streaming_with_no_text_delta_is_decode_error() {
    let server = MockServer::start().await;
    let body = "\
event: response.created\n\
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\"}}\n\
\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":3,\"output_tokens\":0,\"total_tokens\":3}}}\n\
\n";
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let p = responses_provider(&server.uri(), Auth::None);
    let err = p
        .stream_chat(&responses_req("gpt-5", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Decode, "got: {err}");
    assert!(err.message.contains("no output text"), "got: {err}");
}

/// OpenAI-shaped `{"error":{...}}` envelope on a 401 must surface
/// as `ErrKind::Http`. Same contract the OpenAI-chat and Anthropic
/// wire tests pin: the HTTP status code drives the classification
/// (the existing `classify_err` -> `from_status(401)` pipeline maps
/// it onto Unauthorized without any provider-specific branch).
/// `model_health::Classification::from_anthropic_error_body` already
/// documents that an OpenAI-style envelope defers to `from_status`,
/// confirming the wire adapter here does NOT need new
/// classification code.
#[tokio::test]
async fn responses_401_with_openai_error_envelope_is_classified_as_http() {
    let server = MockServer::start().await;
    let body = r#"{"error":{"code":"invalid_api_key","message":"bad token"}}"#;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(401).set_body_string(body))
        .mount(&server)
        .await;

    let p = responses_provider(
        &server.uri(),
        Auth::Bearer {
            token: "bogus".into(),
        },
    );
    let err = p
        .stream_chat(&responses_req("gpt-5", false), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Http);
    assert_eq!(err.status, Some(401));
    // The body must round-trip through `ProviderError::message` so a
    // downstream classifier can pick the typed envelope apart.
    assert!(err.message.contains("invalid_api_key"), "got: {err}");
}

// =====================================================================
// Native Azure OpenAI wire adapter — wire-level integration tests.
//
// These tests pin the four properties the Azure slice promises:
//
//   * endpoint + headers (`POST {base}/chat/completions?api-version=…`
//     with `api-key: <token>` — NOT `Authorization: Bearer …`),
//   * body shape (the openai-chat-completions body — Azure returns the
//     same wire shape, so no parallel `azure_body()` helper is needed;
//     the body builder falls through to the chat branch),
//   * openai-chat byte-identical behavior (the `azure-openai` branch
//     never triggers for `kind = "openai-chat"` — see
//     `openai_chat_path_remains_byte_identical_after_azure_fork`),
//   * non-streaming response parser (Azure returns
//     `chat.completion` shapes — the existing OpenAI response parser
//     handles them unchanged),
//   * streaming SSE decoder (Azure returns `chat.completion.chunk`
//     shapes — the existing OpenAI SSE decoder handles them unchanged),
//   * OpenAI-shape `{"error": …}` envelope on a 401 surfaces as
//     `ErrKind::Http` — same as every other OpenAI-compatible branch;
//     the existing `classify_err -> from_status(401)` pipeline picks
//     it up without any provider-specific code.
//
// Like the Anthropic / Responses slices, the regression guard tests
// pin the openai-chat byte-for-byte contract: nothing about the
// `azure-openai` branch may leak into the openai-chat branch.
// =====================================================================

// The tests below that touch `AZURE_OPENAI_API_VERSION` (and their own
// `ZODER_TEST_AZURE_API_KEY_HEADER*` variable) hold one
// `zoder_test_support::EnvGuard` for the whole test: it takes the
// workspace-wide ENV_LOCK, so they serialize with each other and with any
// other env-mutating test in this binary, and it restores every variable
// (also on panic) before releasing the lock. `#[tokio::test]` is a
// current-thread runtime, so holding the guard across the awaits is sound.

/// Build an `OpenAiProvider` configured to hit the given base_url with
/// the Azure OpenAI native wire shape. `auth` exercises every `Auth`
/// variant the operator can use against Azure — `ApiKeyHeader { header:
/// "api-key", … }` (the recommended shape in `config.microsoft.toml`),
/// `Env { var }` (Azure key in an env var), and `None` (no credential,
/// to assert the empty-credential shape).
fn azure_provider(base_url: &str, auth: Auth, azure_api_version: Option<&str>) -> OpenAiProvider {
    let cfg = Provider {
        id: "azure".into(),
        engine_provider_ref: None,
        base_url: base_url.to_string(),
        kind: "azure-openai".into(),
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
        model_aliases: Vec::new(),
    };
    OpenAiProvider::new(&cfg).unwrap()
}

/// Same as `req()` but uses an Azure-friendly model id.
fn azure_req(model: &str, stream: bool) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![
            Message::new("system", "be terse"),
            Message::new("user", "hi"),
        ],
        max_tokens: 16,
        temperature: Some(0.5),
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

/// Task-pinned test (item Azure-1a): a `kind == "azure-openai"` provider
/// POSTs to the deployment-route path
/// (`{base}/openai/deployments/<deployment>/chat/completions`) with the
/// `api-key: <token>` header (NOT `Authorization: Bearer …`) and the
/// `?api-version=<v>` query string. The body is the openai-chat
/// `messages` / `max_tokens` / `temperature` / `stream` shape — Azure
/// reuses the chat-completions body verbatim, so the wire adapter
/// does NOT carry a parallel `azure_body()` builder (the body builder
/// falls through to the chat branch for `kind == "azure-openai"`,
/// documented in the `body()` helper).
#[tokio::test]
async fn azure_request_hits_deployment_route_with_api_key_header_and_chat_body() {
    let mut env = zoder_test_support::EnvGuard::new();
    env.set("ZODER_TEST_AZURE_API_KEY_HEADER", "raw-azure-key");
    env.set("AZURE_OPENAI_API_VERSION", "2024-10-21");
    let server = MockServer::start().await;
    let p = azure_provider(
        &format!("{}/openai/deployments/gpt4o", server.uri()),
        Auth::ApiKeyHeader {
            header: "api-key".into(),
            var: "ZODER_TEST_AZURE_API_KEY_HEADER".into(),
        },
        Some("2024-10-21"),
    );

    Mock::given(method("POST"))
        .and(path("/openai/deployments/gpt4o/chat/completions"))
        .and(query_param("api-version", "2024-10-21"))
        .and(header("api-key", "raw-azure-key"))
        .and(header_exists("api-key"))
        // CRITICAL: the Azure branch must NOT send `Authorization: Bearer`.
        // The mock matches on `api-key` only (so `Authorization` would
        // not cause a rejection), but the body must carry the
        // openai-chat shape and MUST NOT carry the Responses-only
        // fields (`input`, `max_output_tokens`, `reasoning`) or the
        // Anthropic-only `system` string.
        .and(body_partial_json(serde_json::json!({
            "model": "gpt-4o",
            "max_tokens": 16,
            "temperature": 0.5,
            "stream": false,
            "messages": [
                { "role": "system", "content": "be terse" },
                { "role": "user", "content": "hi" }
            ]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "ok"}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1}
        })))
        .mount(&server)
        .await;

    let res = p
        .stream_chat(&azure_req("gpt-4o", false), None)
        .await
        .unwrap();
    assert_eq!(res.content, "ok");
}

/// Task-pinned test (item Azure-1b): `Provider::azure_api_version`
/// field overrides the `AZURE_OPENAI_API_VERSION` env var. The mock
/// only matches the FIELD-pinned version, so a passing assertion
/// proves the field wins.
#[tokio::test]
async fn azure_provider_field_api_version_overrides_env_var() {
    // Set the env var to a value the mock would REJECT — if the
    // adapter consults the env var instead of the field, the mock
    // never matches and the test fails.
    let mut env = zoder_test_support::EnvGuard::new();
    env.set("AZURE_OPENAI_API_VERSION", "2024-08-01");
    let server = MockServer::start().await;
    let p = azure_provider(
        &format!("{}/openai/deployments/gpt4o", server.uri()),
        Auth::None,
        // FIELD set to "2024-10-21" — must beat the env var.
        Some("2024-10-21"),
    );

    Mock::given(method("POST"))
        .and(query_param("api-version", "2024-10-21"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })))
        .mount(&server)
        .await;

    let res = p
        .stream_chat(&azure_req("gpt-4o", false), None)
        .await
        .unwrap();
    assert_eq!(res.content, "ok");
}

/// Task-pinned test (item Azure-1c): the openai-chat path must remain
/// byte-identical to before — a `kind = "openai-chat"` provider never
/// sees the `is_azure()` branch, never sends the `api-key` header,
/// and never carries the deployment-route path. We exercise this by
/// hitting a path that the Azure branch would ALSO accept (the mock
/// is scoped to the openai-chat shape) and asserting the wire mock
/// matched the openai-chat shape, not the Azure branch.
#[tokio::test]
async fn openai_chat_path_remains_byte_identical_after_azure_fork() {
    let mut env = zoder_test_support::EnvGuard::new();
    env.unset("AZURE_OPENAI_API_VERSION");
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        // The openai-chat path passes `messages` straight through and
        // uses `max_tokens` — the Azure branch would have done the
        // same on the body (Azure reuses the chat shape). The
        // BYTE-DISTINGUISHING wire difference is the URL: the
        // openai-chat path produces a `/v1/chat/completions` route
        // and an openai-chat path-based base_url would produce a
        // DIFFERENT mock match. We use a base_url WITHOUT a deployment
        // route here so the openai-chat path's normalizer injects
        // `/v1/` (the Azure branch keeps the deployment route intact
        // instead). The mock therefore matches the openai-chat
        // branch ONLY — proving the Azure branch never fires for
        // `kind = "openai-chat"`.
        .and(body_partial_json(serde_json::json!({
            "model": "gpt-4o",
            "messages": [
                { "role": "system", "content": "be terse" },
                { "role": "user", "content": "hi" }
            ],
            "max_tokens": 16,
            "temperature": 0.5,
            "stream": false
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "hello"}}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 1}
        })))
        .mount(&server)
        .await;

    let p = provider(&server.uri());
    let req = ChatRequest {
        model: "gpt-4o".into(),
        messages: vec![
            Message::new("system", "be terse"),
            Message::new("user", "hi"),
        ],
        max_tokens: 16,
        temperature: Some(0.5),
        stream: false,
        show_reasoning: false,
        reasoning_effort: None,
        top_p: None,
        top_k: None,
        presence_penalty: None,
        chat_template_kwargs: None,
        response_format: None,
    };
    let res = p.stream_chat(&req, None).await.unwrap();
    assert_eq!(res.content, "hello");
}

/// Task-pinned test (item Azure-1d): the Azure branch's non-streaming
/// response is parsed by the EXISTING openai-chat response parser
/// (Azure returns OpenAI-standard `chat.completion` shapes). Token
/// usage round-trips through the OpenAI-shaped
/// `prompt_tokens` / `completion_tokens` fields without any
/// Azure-specific branch.
#[tokio::test]
async fn azure_non_streaming_response_is_parsed() {
    let mut env = zoder_test_support::EnvGuard::new();
    env.set("ZODER_TEST_AZURE_API_KEY_HEADER_2", "azure-key");
    env.set("AZURE_OPENAI_API_VERSION", "2024-10-21");
    let server = MockServer::start().await;
    let p = azure_provider(
        &format!("{}/openai/deployments/gpt4o", server.uri()),
        Auth::ApiKeyHeader {
            header: "api-key".into(),
            var: "ZODER_TEST_AZURE_API_KEY_HEADER_2".into(),
        },
        Some("2024-10-21"),
    );

    Mock::given(method("POST"))
        .and(path("/openai/deployments/gpt4o/chat/completions"))
        .and(query_param("api-version", "2024-10-21"))
        .and(header("api-key", "azure-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-azure-01",
            "choices": [{"message": {"content": "Hello from Azure"}}],
            "usage": {
                "prompt_tokens": 7,
                "completion_tokens": 4
            }
        })))
        .mount(&server)
        .await;

    let res = p
        .stream_chat(&azure_req("gpt-4o", false), None)
        .await
        .unwrap();
    assert_eq!(res.content, "Hello from Azure");
    assert_eq!(res.prompt_tokens, Some(7));
    assert_eq!(res.completion_tokens, Some(4));
}

/// Task-pinned test (item Azure-1e): the Azure branch's streaming SSE
/// decoder walks the OpenAI-standard `chat.completion.chunk` shape
/// (Azure returns the same `data: {"choices":[{"delta":{"content":
/// "..."}}]}` events the openai-chat path consumes). The end-of-stream
/// `[DONE]` sentinel closes the SSE stream and yields the accumulated
/// content + a final usage chunk.
#[tokio::test]
async fn azure_streaming_sse_is_assembled() {
    let mut env = zoder_test_support::EnvGuard::new();
    env.set("ZODER_TEST_AZURE_API_KEY_HEADER_3", "azure-key");
    env.set("AZURE_OPENAI_API_VERSION", "2024-10-21");
    let server = MockServer::start().await;
    let p = azure_provider(
        &format!("{}/openai/deployments/gpt4o", server.uri()),
        Auth::ApiKeyHeader {
            header: "api-key".into(),
            var: "ZODER_TEST_AZURE_API_KEY_HEADER_3".into(),
        },
        Some("2024-10-21"),
    );

    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/openai/deployments/gpt4o/chat/completions"))
        .and(query_param("api-version", "2024-10-21"))
        .and(header("api-key", "azure-key"))
        .and(body_partial_json(serde_json::json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let mut sink = Vec::new();
    let res = p
        .stream_chat(&azure_req("gpt-4o", true), Some(&mut sink))
        .await
        .unwrap();
    assert_eq!(res.content, "Hello");
    assert_eq!(res.completion_tokens, Some(2));
    assert_eq!(res.prompt_tokens, Some(3));
}

/// Typed Azure error envelope on a 401 must surface as ErrKind::Http
/// — Azure returns OpenAI-shape `{"error":{...}}` envelopes (the
/// existing `classify_err -> from_status(401)` pipeline maps it onto
/// Unauthorized without any Azure-specific branch, exactly like the
/// openai-responses test pins for the same shape). No
/// `model_health`-specific Azure code is required; the existing
/// `Classification::from_anthropic_error_body` OpenAI-shape
/// documentation covers the no-new-classification-code contract.
#[tokio::test]
async fn azure_401_with_openai_error_envelope_is_classified_as_http() {
    let mut env = zoder_test_support::EnvGuard::new();
    env.set("ZODER_TEST_AZURE_API_KEY_HEADER_4", "bogus");
    env.set("AZURE_OPENAI_API_VERSION", "2024-10-21");
    let server = MockServer::start().await;
    let p = azure_provider(
        &format!("{}/openai/deployments/gpt4o", server.uri()),
        Auth::ApiKeyHeader {
            header: "api-key".into(),
            var: "ZODER_TEST_AZURE_API_KEY_HEADER_4".into(),
        },
        Some("2024-10-21"),
    );

    let body = r#"{"error":{"code":"401","message":"Access denied due to invalid subscription key or a malformed API key. Please provide a valid key for this resource."}}"#;
    Mock::given(method("POST"))
        .and(path("/openai/deployments/gpt4o/chat/completions"))
        .and(query_param("api-version", "2024-10-21"))
        .and(header("api-key", "bogus"))
        .respond_with(ResponseTemplate::new(401).set_body_string(body))
        .mount(&server)
        .await;

    let err = p
        .stream_chat(&azure_req("gpt-4o", false), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Http);
    assert_eq!(err.status, Some(401));
    // The error body round-trips through `ProviderError::message`.
    assert!(
        err.message.contains("invalid subscription key"),
        "got: {err}"
    );
}

/// Y-19: `kind == "azure-openai"` providers short-circuit on
/// `OpenAiProvider::list_models` and never send the malformed
/// `…/openai/deployments/<dep>/models?api-version=…` URL to the
/// backend. Pre-fix the Azure adapter built that URL by composing
/// `endpoint_url(deployment_route, "azure-openai", "models", …)`, which
/// the production Data Plane 404s — a daily `--probe --all` then prints
/// a scary error for every Azure provider, even when the deployment is
/// healthy. Post-fix `list_models` returns an `Err(...)` immediately on
/// the `is_azure()` branch and callers (probe + consult) fall back to
/// the operator-configured `model_ids`, which is exactly what the rest
/// of the codebase already handles via `match … Err(_) => None` paths.
///
/// We do NOT mount a wiremock `200 /models` on the server: the entire
/// point of the fix is that NO request ever hits the wire. A test that
/// mistakenly hits the catch-all `wiremock` responder — which 404s by
/// default — and inspects the resulting request log to find zero
/// matches against `/openai/deployments/<dep>/models?api-version=…`
/// catches a regression where the guard is removed.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // test-serialization lock; the awaits are MockServer setup, no real contention
async fn azure_list_models_skips_deployment_nested_url() {
    let _guard = zoder_test_support::lock_env();
    // Server has NO mocks mounted — any wire request would 404 in the
    // request log. We assert the local Err path returns WITHOUT
    // consulting the server.
    let server = MockServer::start().await;
    let p = azure_provider(
        &format!("{}/openai/deployments/gpt4o", server.uri()),
        Auth::None,
        Some("2024-10-21"),
    );

    // Err shape pin: Err + ErrKind::Http + status=None. We do NOT match
    // `azure-openai` with a specific Deployment-Nested-URL because the
    // whole contract is "never contact the wire for /models on azure".
    let err = p
        .list_models()
        .await
        .expect_err("list_models on azure must short-circuit (not Ok + dummy)");
    assert_eq!(
        err.kind,
        ErrKind::Http,
        "Azure list_models short-circuit must surface a typed Err: {err}"
    );
    assert!(
        err.status.is_none(),
        "Azure list_models short-circuit must not carry an HTTP status: {err}"
    );
    // And the diagnostic must reference azure-openai so an operator
    // looking at the stderr can tell WHY introspection failed (versus a
    // generic "models list" timeout).
    assert!(
        err.message.to_lowercase().contains("azure"),
        "Azure short-circuit diagnostic must mention 'azure' so the operator knows \
         why introspection was skipped; got: {err}"
    );

    // Wire-side pin: the request log is empty. If the guard is removed,
    // wiremock surfaces the catch-all 404 and the request log will have
    // an entry — the assertions above still pass on the typed Err (the
    // ErrKind::Http + Err from the openai fallback is similar), so the
    // wire-level assertion is what makes this test trustworthy.
    let received = server.received_requests().await.unwrap_or_default();
    assert!(
        received.is_empty(),
        "Azure list_models must NOT contact the wire (deployed under /deployments/<dep>); \
         request log shows {n} request(s): {requests:?}",
        n = received.len(),
        requests = received
            .iter()
            .map(|r| r.url.path().to_string())
            .collect::<Vec<_>>(),
    );
}

// =====================================================================
// Y-8: live error arms must classify before recording.
//
// The CLI's `cmd_exec_oneshot`, `--probe`, reviewer fallback, and
// agentic-turn paths all record provider failures into a shared
// `HealthStore`. Pre-fix every one of those arms used the bare
// `record_failure(model, &e.message)` -- which unconditionally bumps
// `consecutive_failures` -- so a 401/403 from a bad API key OR a
// 429/503/529 capacity signal triped the breaker on a perfectly
// healthy model after three requests, benching it for the 300s
// cooldown. Post-fix the arms route through
// `record_classified_failure(model, msg, provider_id, classify_err(&e))`
// (per the `--probe --all` sweep, which already had this contract).
//
// These tests exercise the live classification + record flow
// end-to-end against a wiremock provider so a future regression
// that swaps back to the bare `record_failure` fails here even when
// the model-health store-level tests still pass (those tests don't
// drive a wire; the bare-vs-classified wiring is invisible from
// `HealthStore`).
// =====================================================================

/// Helper: drive a chat call against a wiremock that returns the
/// given status, then route the resulting `ProviderError` through
/// `classify_err` + `record_classified_failure`. The exact shape the
/// live arm (`cmd_exec_oneshot`, `run_probe_default`, agentic
/// reviewer fallback) uses.
async fn drive_live_arm(
    _p: &OpenAiProvider,
    model: &str,
    status: u16,
    body: &str,
) -> (ProviderError, Classification) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .mount(&server)
        .await;
    // Build the provider pointed at the wiremock server (matches the
    // live arm behavior).
    let cfg = Provider {
        model_aliases: Vec::new(),
        id: "test".into(),
        engine_provider_ref: None,
        base_url: server.uri(),
        kind: "openai-chat".into(),
        auth: Auth::None,
        paid: false,
        billing: BillingMode::Metered,
        subscription: None,
        serves: Vec::new(),
        azure_api_version: None,
        max_context_tokens: None,
        overload_backoff_min_s: None,
        first_token_timeout_s: None,
        stream: None,
        rate_limit_group: None,
        max_concurrent: None,
        max_requests_per_minute: None,
    };
    let p_local = OpenAiProvider::new(&cfg).unwrap();
    // Belt + braces: model is unused on the wire for the openai-chat
    // path (it's in the body), but bind the local var to silence the
    // warning without affecting the test.
    let _ = model;

    let req = ChatRequest {
        model: "m".into(),
        messages: vec![Message::new("user", "hi")],
        max_tokens: 1,
        temperature: Some(0.0),
        stream: false,
        show_reasoning: false,
        reasoning_effort: None,
        top_p: None,
        top_k: None,
        presence_penalty: None,
        chat_template_kwargs: None,
        response_format: None,
    };
    let err = p_local.stream_chat(&req, None).await.unwrap_err();
    let cls = classify_err(&err);
    (err, cls)
}

#[tokio::test]
async fn y8_live_classification_401_does_not_trip_breaker() {
    // Y-8 pinned case: a 401 from the live wire. The classifier must
    // produce `Unauthorized`, and applying it via
    // `record_classified_failure` must NOT trip the breaker after
    // >> BREAKER_THRESHOLD calls (3 is the threshold; we hammer 5).
    let err_body = r#"{"error":{"message":"invalid api key","type":"invalid_request_error"}}"#;
    let (_server, _cfg) = {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_string(err_body))
            .mount(&server)
            .await;
        (server, ())
    };
    let p = provider("http://example.invalid");
    let (err, cls) = drive_live_arm(&p, "openai/gpt-4o", 401, err_body).await;
    assert_eq!(err.status, Some(401));
    assert_eq!(
        cls,
        Classification::Unauthorized,
        "live 401 must classify as Unauthorized (not Error) so the breaker \
         does NOT trip on bad credentials: err={err}"
    );

    // Drive the same path the live arm does: record_classified_failure
    // with this classification. Even after >> BREAKER_THRESHOLD
    // consecutive such calls the breaker must stay closed.
    let _hdir = tempfile::tempdir().unwrap();
    let mut h = HealthStore::load(&_hdir.path().join("health.json"));
    for _ in 0..10 {
        h.record_classified_failure("openai/gpt-4o", &err.message, "openrouter", cls);
    }
    assert!(
        !h.breaker_open("openai/gpt-4o"),
        "Y-8: a 401 path that records via classify_err -> record_classified_failure \
         MUST leave the breaker closed (Unauthorized is a key-rejection, not a model \
         failure); got breaker_open=true after 10 probes"
    );
}

#[tokio::test]
async fn y8_live_classification_529_does_not_trip_breaker() {
    // Anthropic-style 529 (overload) is in the Capacity bucket;
    // consult must skip the model for the cooldown and the breaker
    // MUST stay closed -- a perfectly good model behind temporary
    // provider pressure should not get benched.
    let err_body = r#"{"error":{"message":"site overloaded","type":"overloaded_error"}}"#;
    let p = provider("http://example.invalid");
    let (err, cls) = drive_live_arm(&p, "anthropic/claude-3.7", 529, err_body).await;
    assert_eq!(err.status, Some(529));
    assert_eq!(
        cls,
        Classification::Capacity,
        "live 529 must classify as Capacity (not Error): err={err}"
    );

    let _hdir = tempfile::tempdir().unwrap();
    let mut h = HealthStore::load(&_hdir.path().join("health.json"));
    let mid = "y8-529-breaker-isolation-only/m";
    for _ in 0..10 {
        h.record_classified_failure(mid, &err.message, "anthropic", cls);
    }
    assert!(
        !h.breaker_open(mid),
        "Y-8: a 529 path that records via classify_err -> record_classified_failure \
         MUST leave the breaker closed (Capacity is a transient signal, not a model \
         failure); got breaker_open=true after 10 probes"
    );
}

#[tokio::test]
async fn y8_live_classification_500_still_trips_breaker() {
    // Counter-test: a generic 500 (no typed envelope, no overload tag)
    // MUST still classify as `Error` and trip the breaker after
    // BREAKER_THRESHOLD calls. Without this, the Y-8 fix could be
    // incorrectly over-broad (e.g. always routing to Capacity).
    let err_body = "internal server error";
    let p = provider("http://example.invalid");
    let (err, cls) = drive_live_arm(&p, "broken/model", 500, err_body).await;
    assert_eq!(err.status, Some(500));
    assert_eq!(
        cls,
        Classification::Error,
        "live 500 must still classify as Error (the Y-8 fix is selective): err={err}"
    );

    let _hdir = tempfile::tempdir().unwrap();
    let mut h = HealthStore::load(&_hdir.path().join("health.json"));
    for _ in 0..3 {
        h.record_classified_failure("broken/model", &err.message, "openrouter", cls);
    }
    assert!(
        h.breaker_open("broken/model"),
        "Y-8: a 500 path's consecutive_failures MUST still trip the breaker \
         (we're not silently demoting Errors to Capacity); got breaker_open=false"
    );
}

// =====================================================================
// Provider client discipline (shared, rate-limited free endpoint).
//
// These pin the per-provider keys that make a burst of zoder processes
// behave like one well-mannered client of a scarce free endpoint:
// overload backoff floor, HTTP-date Retry-After, host-wide
// concurrency/rate caps, first-token timeout, and per-provider streaming.
// =====================================================================

fn provider_discipline(
    base_url: &str,
    overload_backoff_min_s: Option<u64>,
    first_token_timeout_s: Option<u64>,
    stream: Option<bool>,
    rate_limit_group: Option<String>,
    max_concurrent: Option<u32>,
    max_requests_per_minute: Option<u32>,
) -> OpenAiProvider {
    let cfg = Provider {
        id: "disc".into(),
        engine_provider_ref: None,
        base_url: base_url.to_string(),
        kind: "openai-chat".into(),
        auth: Auth::None,
        paid: false,
        billing: BillingMode::Metered,
        subscription: None,
        serves: Vec::new(),
        azure_api_version: None,
        max_context_tokens: None,
        overload_backoff_min_s,
        first_token_timeout_s,
        stream,
        rate_limit_group,
        max_concurrent,
        max_requests_per_minute,
        model_aliases: Vec::new(),
    };
    OpenAiProvider::new(&cfg).unwrap()
}

#[test]
fn overload_backoff_floor_applies_to_503_and_529_not_429() {
    use zoder_core::retry_after_value;
    // 503/529 (overload) with a 5 s floor: every attempt's delay is >= 5 s
    // even though the exponential base starts at 500 ms.
    for attempt in 0..6u32 {
        let d = zoder_core::backoff_delay(attempt, None, Some(Duration::from_secs(5)));
        assert!(d >= Duration::from_secs(5), "attempt {attempt}: {d:?}");
    }
    // Retry-After still wins over the floor.
    let d = zoder_core::backoff_delay(
        0,
        Some(Duration::from_secs(10)),
        Some(Duration::from_secs(5)),
    );
    assert!(d >= Duration::from_secs(10));
    // Without the floor (standalone default), attempt 0 stays sub-second.
    let d0 = zoder_core::backoff_delay(0, None, None);
    assert!(d0 < Duration::from_secs(1));
    // Sanity on the shared Retry-After parser: numeric + capped.
    assert_eq!(retry_after_value("2"), Some(Duration::from_secs(2)));
    assert_eq!(retry_after_value("999"), Some(Duration::from_secs(60)));
}

#[test]
fn http_date_retry_after_is_parsed_and_capped() {
    use chrono::Utc;
    use zoder_core::retry_after_value;
    // HTTP-date form: 10 s in the future.
    let future = (Utc::now() + chrono::Duration::seconds(10)).to_rfc2822();
    let d = retry_after_value(&future).expect("HTTP-date Retry-After must parse");
    assert!((7..=11).contains(&d.as_secs()), "expected ~10s, got {d:?}");
    // A far-future HTTP-date is capped at 60 s.
    let far = (Utc::now() + chrono::Duration::hours(2)).to_rfc2822();
    assert_eq!(retry_after_value(&far), Some(Duration::from_secs(60)));
    // A past HTTP-date means "wait 0" (still honored, not ignored).
    let past = (Utc::now() - chrono::Duration::seconds(30)).to_rfc2822();
    assert_eq!(retry_after_value(&past), Some(Duration::from_secs(0)));
    // Garbage is rejected (the legacy numeric path stays).
    assert_eq!(retry_after_value("soon"), None);
    assert_eq!(retry_after_value(""), None);
}

#[tokio::test]
async fn http_date_retry_after_survives_the_wire() {
    use chrono::Utc;
    let server = MockServer::start().await;
    let future = (Utc::now() + chrono::Duration::seconds(10)).to_rfc2822();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", &future))
        .mount(&server)
        .await;
    let err = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::RateLimit);
    let ra = err
        .retry_after
        .expect("HTTP-date Retry-After must be honored");
    assert!((7..=11).contains(&ra.as_secs()), "got {ra:?}");
}

#[tokio::test]
async fn overload_503_529_flag_drives_the_backoff_floor_in_the_retry_loop() {
    // A 529 marks the error `overload`, so the retry loop can apply the
    // provider's floor to it (same as a 503).
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(529))
        .mount(&server)
        .await;
    let err = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrKind::Server);
    assert!(err.overload, "529 must be marked overload");
    assert!(err.retryable());

    let server2 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server2)
        .await;
    let err2 = provider(&server2.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert!(err2.overload, "503 must be marked overload");

    // A 429 is a rate limit, not an overload: the floor must not apply to it.
    let server3 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server3)
        .await;
    let err3 = provider(&server3.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert!(!err3.overload, "429 is not an overload");
}

#[tokio::test]
async fn anthropic_overloaded_error_frame_is_retryable_overload() {
    // The Anthropic wire surfaces a 529-equivalent as a mid-stream error
    // frame inside a 200. It must carry `overload: true` and be retryable,
    // exactly like the header-borne 503/529 (pre-fix it was ErrKind::Http
    // and not retryable).
    let server = MockServer::start().await;
    let body = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let cfg = Provider {
        id: "disc-anthropic".into(),
        engine_provider_ref: None,
        base_url: server.uri(),
        kind: "anthropic".into(),
        auth: Auth::None,
        paid: false,
        billing: BillingMode::Metered,
        subscription: None,
        serves: Vec::new(),
        azure_api_version: None,
        max_context_tokens: None,
        overload_backoff_min_s: Some(5),
        first_token_timeout_s: None,
        stream: None,
        rate_limit_group: None,
        max_concurrent: None,
        max_requests_per_minute: None,
        model_aliases: Vec::new(),
    };
    let p = OpenAiProvider::new(&cfg).unwrap();
    let err = p.stream_chat(&req("m", true), None).await.unwrap_err();
    assert!(
        err.overload,
        "overloaded_error frame must be marked overload"
    );
    assert!(
        err.retryable(),
        "an overloaded_error frame is transient: it must be retryable"
    );
}

#[tokio::test]
async fn first_token_timeout_fires_on_hanging_stream_not_on_streaming_token() {
    use zoder_core::ErrKind::Timeout;
    // A raw TCP server that sends headers, then nothing: the first-token
    // budget must abort the call as a retryable timeout. (wiremock sends
    // headers+body together, so it cannot model a hung body.)
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        // Consume the request until the blank header line.
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let header =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(header.as_bytes()).await;
        // Headers sent, then nothing: hold the connection open.
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });
    let p = provider_discipline(&uri, None, Some(1), None, None, None, None);
    // Shrink the overall request budget so the test is fast if the budget
    // regresses to being the only bound.
    let p = p.with_request_timeout_s(10).unwrap();
    let started = std::time::Instant::now();
    let err = p.stream_chat(&req("m", true), None).await.unwrap_err();
    assert_eq!(err.kind, Timeout);
    assert!(
        err.message.contains("first-token timeout"),
        "expected first-token timeout, got: {}",
        err.message
    );
    assert!(err.retryable());
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    task.abort();

    // A stream that emits a token promptly must NOT trip the budget.
    let server2 = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server2)
        .await;
    let p2 = provider_discipline(&server2.uri(), None, Some(1), None, None, None, None);
    let res = p2.stream_chat(&req("m", true), None).await.unwrap();
    assert_eq!(res.content, "hi");
}

#[tokio::test]
async fn per_provider_stream_key_forces_streaming_wire_and_records_first_token() {
    // With `stream = true` on the provider, a non-streaming ChatRequest goes
    // out as `stream: true` and first-token time is measured.
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"streamed\"}}]}\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;
    let p = provider_discipline(&server.uri(), None, None, Some(true), None, None, None);
    let res = p
        .stream_chat(&req("m", false), None) // caller says non-streaming
        .await
        .unwrap();
    assert_eq!(res.content, "streamed");
    assert!(
        res.telemetry.first_token_ms.is_some(),
        "forced-stream call must record first-token time"
    );
}

#[tokio::test]
async fn per_provider_stream_key_false_keeps_non_streaming_wire() {
    // `stream = false` (explicit) must keep today's non-streaming behaviour.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id":"1","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"full"},"finish_reason":"stop"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let p = provider_discipline(&server.uri(), None, None, Some(false), None, None, None);
    let res = p.stream_chat(&req("m", false), None).await.unwrap();
    assert_eq!(res.content, "full");
    assert!(
        res.telemetry.first_token_ms.is_none(),
        "non-streaming call must not record first-token time"
    );
}

// ---------------------------------------------------------------------------
// Regression: a reasoning model that spends the whole `max_tokens` budget and
// returns `finish_reason: "length"` with NO answer content is a BUDGET
// exhaustion, not a malformed body. It must surface as a distinct,
// non-retryable Truncation carrying the reasoning text (when present) and the
// usage (when present), so the reviewer's doubled-budget repair can run while
// every other path (oneshot exec, health probes) sees a clear "spent the
// whole budget" message.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn non_streaming_empty_length_choice_is_budget_truncation_not_malformed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": "", "reasoning_content": "long hidden reasoning"},
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 7, "completion_tokens": 16, "total_tokens": 23}
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.kind,
        ErrKind::Truncation,
        "an empty finish_reason=length choice is a budget exhaustion, not malformed wire data: {error}"
    );
    assert!(
        error
            .message
            .contains("finish_reason \"length\" with no answer"),
        "the diagnostic must name the cause, got: {error}"
    );
    assert!(
        error.message.contains("16-token budget"),
        "the diagnostic must name the exhausted budget, got: {error}"
    );
    assert_eq!(
        error.reasoning.as_ref().map(|b| b.as_str()),
        Some("long hidden reasoning"),
        "private reasoning must ride along for triage"
    );
    assert_eq!(
        error.length_exhausted,
        Some(zoder_core::EmptyLengthUsage {
            prompt_tokens: Some(7),
            completion_tokens: Some(16),
        }),
        "the usage the provider published must be carried on the error"
    );
    assert!(
        !error.emitted && !error.retryable(),
        "nothing was emitted and a same-model blind retry is not a fix: the \
         budget must be raised by the caller"
    );
}

/// The `content: null` variant: an explicit null answer plus
/// `finish_reason: "length"` is the same budget exhaustion.
#[tokio::test]
async fn non_streaming_null_content_length_choice_is_budget_truncation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": null},
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 4, "completion_tokens": 16}
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Truncation, "got: {error}");
    assert!(
        error
            .message
            .contains("finish_reason \"length\" with no answer"),
        "got: {error}"
    );
    assert!(error.reasoning.is_none(), "no reasoning was published");
    assert_eq!(
        error.length_exhausted,
        Some(zoder_core::EmptyLengthUsage {
            prompt_tokens: Some(4),
            completion_tokens: Some(16),
        })
    );
}

/// No usage block at all: the flag is still set (the `finish_reason` proves
/// the budget ran) and the usage fields stay `None` so the caller records
/// the call as unknown-usage, as for any other failed call.
#[tokio::test]
async fn non_streaming_empty_length_choice_without_usage_carries_none_usage() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": ""},
                "finish_reason": "length"
            }]
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Truncation, "got: {error}");
    assert_eq!(
        error.length_exhausted,
        Some(zoder_core::EmptyLengthUsage {
            prompt_tokens: None,
            completion_tokens: None,
        }),
        "flag set, usage absent -> None fields"
    );
}

/// Streaming variant: a frame with `finish_reason: "length"` on an empty
/// choice (reasoning deltas only) plus `[DONE]` is the same budget
/// exhaustion, with the streamed usage carried on the error.
#[tokio::test]
async fn streaming_empty_length_choice_is_budget_truncation() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n\
                data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":16}}\n\n\
                data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.kind,
        ErrKind::Truncation,
        "a stream that ends at finish_reason length with no content delta is a \
         budget exhaustion, not malformed: {error}"
    );
    assert!(
        error
            .message
            .contains("finish_reason \"length\" with no answer"),
        "got: {error}"
    );
    assert_eq!(
        error.length_exhausted,
        Some(zoder_core::EmptyLengthUsage {
            prompt_tokens: Some(3),
            completion_tokens: Some(16),
        }),
        "the streamed usage must be carried on the error"
    );
    assert!(
        !error.emitted && !error.retryable(),
        "nothing reached the sink and a blind same-model retry would just repeat \
         the exhaustion"
    );
}

// Regression guard: an empty choice with NO finish_reason (and an empty
// choices array) is still schema-invalid traffic — keep today's Decode
// "malformed" errors verbatim.

#[tokio::test]
async fn non_streaming_empty_choice_without_finish_reason_stays_malformed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": ""}}]
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode, "got: {error}");
    assert!(
        error
            .message
            .contains("malformed chat-completion response: empty completion choice/message"),
        "the pre-existing malformed diagnostic must survive, got: {error}"
    );
    assert!(
        error.length_exhausted.is_none(),
        "a body without finish_reason carries no budget signal"
    );
}

#[tokio::test]
async fn non_streaming_no_choices_stays_malformed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": []
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", false), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode, "got: {error}");
    assert!(
        error
            .message
            .contains("malformed chat-completion response: no completion choices"),
        "the pre-existing no-choices diagnostic must survive, got: {error}"
    );
    assert!(error.length_exhausted.is_none());
}

#[tokio::test]
async fn streaming_empty_choice_without_finish_reason_stays_malformed() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let error = provider(&server.uri())
        .stream_chat(&req("m", true), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrKind::Decode, "got: {error}");
    assert!(
        error
            .message
            .contains("malformed completion stream: empty completion choice"),
        "got: {error}"
    );
    assert!(error.length_exhausted.is_none());
}
