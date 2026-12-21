mod support;
use support::mock_provider::{MockProvider, Reply};

use std::time::{Duration, Instant};

use amber_router::proxy::{proxy_stream, ProxyError};
use amber_router::routes::build_router;
use amber_router::sse::first_frame_is_error;
use amber_router::state::AppState;
use router_core::config::Config;
use serde_json::json;

#[test]
fn error_frames_are_detected_and_normal_frames_are_not() {
    assert!(first_frame_is_error(r#"{"error":{"message":"quota"}}"#));
    assert!(!first_frame_is_error(
        r#"{"choices":[{"delta":{"content":"hi"}}]}"#
    ));
    assert!(!first_frame_is_error("[DONE]"));
    assert!(!first_frame_is_error(""));
    assert!(!first_frame_is_error("not json"));
}

async fn serve(cfg: Config) -> String {
    let app = build_router(AppState::new(cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn serve_with_state(
    cfg: Config,
) -> (String, std::sync::Arc<amber_router::selector::Selector>) {
    let state = AppState::new(cfg);
    let selector = state.selector.clone();
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), selector)
}

/// A config with explicit total/first-byte budgets, for deadline tests whose
/// whole point is one budget being far smaller than the other.
fn cfg_timed(urls: &[(&str, &str)], total_timeout_ms: u64, first_byte_timeout_ms: u64) -> Config {
    let providers: String = urls
        .iter()
        .map(|(name, url)| {
            format!("\n[[provider]]\nname = \"{name}\"\nbase_url = \"{url}\"\nkeys = [\"k\"]\ntotal_timeout_ms = {total_timeout_ms}\nfirst_byte_timeout_ms = {first_byte_timeout_ms}\ndefault_cooldown_ms = 50\n")
        })
        .collect();
    let chain: String = urls
        .iter()
        .map(|(name, _)| format!("  {{ provider = \"{name}\", model = \"real-{name}\" }},\n"))
        .collect();
    Config::load_str(
        &format!("[server]\n{providers}\n[[alias]]\nname = \"smart\"\nchain = [\n{chain}]\n"),
        &|_| None,
    )
    .unwrap()
}

/// Poll `cond` for up to ~2s; cancellation release is asynchronous, so a
/// fixed sleep would either flake or slow the suite down.
async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const HI_FRAME: &str = r#"{"choices":[{"delta":{"content":"hi"}}]}"#;

async fn stream_post_text(base: &str) -> (u16, String) {
    let r = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.text().await.unwrap())
}

fn cfg_for(urls: &[(&str, &str)]) -> Config {
    let providers: String = urls
        .iter()
        .map(|(name, url)| {
            format!("\n[[provider]]\nname = \"{name}\"\nbase_url = \"{url}\"\nkeys = [\"k\"]\nfirst_byte_timeout_ms = 500\ndefault_cooldown_ms = 50\n")
        })
        .collect();
    let chain: String = urls
        .iter()
        .map(|(name, _)| format!("  {{ provider = \"{name}\", model = \"real-{name}\" }},\n"))
        .collect();
    Config::load_str(
        &format!("[server]\n{providers}\n[[alias]]\nname = \"smart\"\nchain = [\n{chain}]\n"),
        &|_| None,
    )
    .unwrap()
}

#[tokio::test]
async fn http_400_fails_over_to_next_provider() {
    let bad = MockProvider::start(vec![Reply::Status {
        code: 400,
        body: "model not found here".into(),
        retry_after: None,
    }]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
            "[DONE]".into(),
        ],
    }]);

    let base = serve(cfg_for(&[
        ("bad", &bad.base_url()),
        ("good", &good.base_url()),
    ]))
    .await;
    let r = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap();

    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(
        body.contains("hi"),
        "a lone HTTP 400 must walk to the next provider"
    );
    assert_eq!(bad.hits(), 1);
    assert_eq!(good.hits(), 1);
}

#[tokio::test]
async fn three_consecutive_http_400s_stop_the_stream_chain() {
    let a = MockProvider::start(vec![Reply::Status {
        code: 400,
        body: r#"{"error":{"message":"context too long a"}}"#.into(),
        retry_after: None,
    }]);
    let b = MockProvider::start(vec![Reply::Status {
        code: 400,
        body: r#"{"error":{"message":"context too long b"}}"#.into(),
        retry_after: None,
    }]);
    let c = MockProvider::start(vec![Reply::Status {
        code: 400,
        body: r#"{"error":{"message":"context too long c"}}"#.into(),
        retry_after: None,
    }]);
    let d = MockProvider::start(vec![Reply::SseOk {
        frames: vec![
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
            "[DONE]".into(),
        ],
    }]);

    let base = serve(cfg_for(&[
        ("a", &a.base_url()),
        ("b", &b.base_url()),
        ("c", &c.base_url()),
        ("d", &d.base_url()),
    ]))
    .await;
    let r = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap();

    assert_eq!(r.status(), 400);
    let body = r.text().await.unwrap();
    assert!(
        body.contains("context too long a"),
        "return the first of the consecutive 400s, got {body}"
    );
    assert!(!body.contains("hi"), "healthy tail must not be committed");
    assert_eq!(d.hits(), 0, "fourth provider must never be tried");
}

#[tokio::test]
async fn two_hundred_then_sse_error_fails_over_before_committing() {
    let bad = MockProvider::start(vec![Reply::SseErrorFirst {
        message: "quota exceeded".into(),
    }]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
            "[DONE]".into(),
        ],
    }]);

    let base = serve(cfg_for(&[
        ("bad", &bad.base_url()),
        ("good", &good.base_url()),
    ]))
    .await;
    let r = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap();

    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(
        body.contains("hi"),
        "client must receive the good provider's stream"
    );
    assert!(
        !body.contains("quota exceeded"),
        "the bad provider's error must never reach the client"
    );
    assert_eq!(bad.hits(), 1);
    assert_eq!(good.hits(), 1);
}

#[tokio::test]
async fn first_frame_is_replayed_not_swallowed() {
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![
            r#"{"choices":[{"delta":{"content":"one"}}]}"#.into(),
            r#"{"choices":[{"delta":{"content":"two"}}]}"#.into(),
            "[DONE]".into(),
        ],
    }]);
    let base = serve(cfg_for(&[("good", &good.base_url())])).await;
    let body = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert!(
        body.contains("one"),
        "gate must not consume the first frame"
    );
    assert!(body.contains("two"));
    assert!(body.contains("[DONE]"));
}

#[tokio::test]
async fn stream_lease_is_released_when_the_stream_ends() {
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![
            r#"{"choices":[{"delta":{"content":"x"}}]}"#.into(),
            "[DONE]".into(),
        ],
    }]);
    let app_cfg = cfg_for(&[("good", &good.base_url())]);
    let state = AppState::new(app_cfg);
    let selector = state.selector.clone();
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let _ = reqwest::Client::new()
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        state_in_flight(&selector),
        0,
        "permit released after stream completion"
    );
}

fn state_in_flight(selector: &std::sync::Arc<amber_router::selector::Selector>) -> usize {
    selector.snapshot().iter().map(|k| k.in_flight).sum()
}

#[tokio::test(flavor = "multi_thread")]
async fn committed_stream_is_not_cut_off_after_first_byte_timeout() {
    let good = MockProvider::start(vec![Reply::SseDelayedRest {
        first: r#"{"choices":[{"delta":{"content":"hello"}}]}"#.into(),
        rest: vec![
            r#"{"choices":[{"delta":{"content":" world"}}]}"#.into(),
            "[DONE]".into(),
        ],
        delay: std::time::Duration::from_millis(800),
    }]);
    let base = serve(cfg_for(&[("good", &good.base_url())])).await;
    let body = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert!(body.contains("hello"), "first frame must arrive");
    assert!(
        body.contains(" world"),
        "later frames after first_byte_timeout_ms must still be delivered"
    );
    assert!(body.contains("[DONE]"));
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_alives_do_not_reset_first_byte_gate() {
    let keep = MockProvider::start(vec![Reply::SseKeepAlives {
        interval: std::time::Duration::from_millis(50),
    }]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
            "[DONE]".into(),
        ],
    }]);

    let base = serve(cfg_for(&[
        ("keep", &keep.base_url()),
        ("good", &good.base_url()),
    ]))
    .await;
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reqwest::Client::new()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "smart", "messages": [], "stream": true }))
            .send(),
    )
    .await
    .expect("keep-alives must not hang the first-byte gate")
    .unwrap();

    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(
        body.contains("hi"),
        "after keep-alive timeout the next provider must be used"
    );
    assert_eq!(keep.hits(), 1);
    assert_eq!(good.hits(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_before_headers_releases_the_lease_without_retrying() {
    let hung = MockProvider::start(vec![Reply::Hang]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![HI_FRAME.into(), "[DONE]".into()],
    }]);
    // Generous first-byte budget: the cancel must land while the router is
    // still waiting on headers, not race its 500ms timeout into a failover.
    let (base, selector) = serve_with_state(cfg_timed(
        &[("hung", &hung.base_url()), ("good", &good.base_url())],
        60_000,
        5_000,
    ))
    .await;

    // The client vanishes while the router is still waiting for the hung
    // provider's headers: no failover attempt may be billed afterwards and
    // the selector lease must come back.
    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        let _ = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "smart", "messages": [], "stream": true }))
            .send()
            .await;
    });
    wait_until(|| hung.hits() == 1).await;
    assert_eq!(hung.hits(), 1, "request must reach the hung provider first");
    request.abort();
    let _ = request.await;

    wait_until(|| state_in_flight(&selector) == 0).await;
    assert_eq!(
        state_in_flight(&selector),
        0,
        "lease must be released on client cancellation before headers"
    );
    assert_eq!(good.hits(), 0, "cancellation must not fail over or rebill");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_after_the_first_frame_releases_the_lease_without_failing_over() {
    // The tail is delayed far beyond the assertion window: if the lease
    // drops, it is because the client cancelled, not because the stream ended.
    let slow = MockProvider::start(vec![Reply::SseDelayedRest {
        first: r#"{"choices":[{"delta":{"content":"hello"}}]}"#.into(),
        rest: vec![
            r#"{"choices":[{"delta":{"content":" world"}}]}"#.into(),
            "[DONE]".into(),
        ],
        delay: Duration::from_secs(10),
    }]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![HI_FRAME.into(), "[DONE]".into()],
    }]);
    let (base, selector) = serve_with_state(cfg_for(&[
        ("slow", &slow.base_url()),
        ("good", &good.base_url()),
    ]))
    .await;

    let client = reqwest::Client::new();
    let mut resp = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let first = resp.chunk().await.unwrap().expect("committed first chunk");
    assert!(
        String::from_utf8_lossy(&first).contains("hello"),
        "first frame must be committed before the cancel"
    );

    drop(resp);
    drop(client);

    wait_until(|| state_in_flight(&selector) == 0).await;
    assert_eq!(
        state_in_flight(&selector),
        0,
        "lease must be released promptly on client cancellation after first bytes"
    );
    assert_eq!(slow.hits(), 1);
    assert_eq!(
        good.hits(),
        0,
        "a committed stream is owned by one provider: never fail over after cancel"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_stream_without_a_first_frame_fails_over() {
    let stalled = MockProvider::start(vec![Reply::SseStalled]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![HI_FRAME.into(), "[DONE]".into()],
    }]);
    let base = serve(cfg_for(&[
        ("stalled", &stalled.base_url()),
        ("good", &good.base_url()),
    ]))
    .await;

    let (status, body) = tokio::time::timeout(Duration::from_secs(5), stream_post_text(&base))
        .await
        .expect("a stalled first frame must fail over, not hang");
    assert_eq!(status, 200);
    assert!(body.contains("hi"), "good provider must answer, got {body}");
    assert_eq!(stalled.hits(), 1);
    assert_eq!(good.hits(), 1);
}

#[tokio::test]
async fn empty_stream_fails_over_before_committing() {
    let empty = MockProvider::start(vec![Reply::SseOk { frames: vec![] }]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![HI_FRAME.into(), "[DONE]".into()],
    }]);
    let base = serve(cfg_for(&[
        ("empty", &empty.base_url()),
        ("good", &good.base_url()),
    ]))
    .await;

    let r = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "smart", "messages": [], "stream": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let attempts = r
        .headers()
        .get("x-router-attempts")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = r.text().await.unwrap();
    assert!(body.contains("hi"), "empty 200 must fail over, got {body}");
    assert!(
        attempts.contains("empty_stream"),
        "attempt log must name the empty gate failure, got {attempts}"
    );
    assert_eq!(empty.hits(), 1);
    assert_eq!(good.hits(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn rate_limit_cools_the_key_until_the_provider_recovers() {
    // `retry-after: 1` is honored verbatim (no clamp below it in health).
    let limited = MockProvider::start(vec![
        Reply::Status {
            code: 429,
            body: "limit".into(),
            retry_after: Some("1".into()),
        },
        Reply::SseOk {
            frames: vec![
                r#"{"choices":[{"delta":{"content":"recovered"}}]}"#.into(),
                "[DONE]".into(),
            ],
        },
    ]);
    let fallback = MockProvider::start(vec![Reply::SseOk {
        frames: vec![
            r#"{"choices":[{"delta":{"content":"fallback"}}]}"#.into(),
            "[DONE]".into(),
        ],
    }]);
    let base = serve(cfg_for(&[
        ("limited", &limited.base_url()),
        ("fallback", &fallback.base_url()),
    ]))
    .await;

    let (status, body) = stream_post_text(&base).await;
    assert_eq!(status, 200);
    assert!(body.contains("fallback"), "429 must fail over, got {body}");
    assert_eq!((limited.hits(), fallback.hits()), (1, 1));

    // Inside the retry-after window the cooled key must be skipped entirely.
    let (status, body) = stream_post_text(&base).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("fallback"),
        "cooling key must be skipped, got {body}"
    );
    assert_eq!(
        (limited.hits(), fallback.hits()),
        (1, 2),
        "429 cooldown must be honored without flagging the provider dead"
    );

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let (status, body) = stream_post_text(&base).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("recovered"),
        "after the cooldown the recovered provider is first in chain again, got {body}"
    );
    assert_eq!((limited.hits(), fallback.hits()), (2, 2));
}

#[tokio::test]
async fn auth_failure_kills_the_streaming_key_for_good() {
    let bad = MockProvider::start(vec![Reply::Status {
        code: 401,
        body: "bad key".into(),
        retry_after: None,
    }]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![HI_FRAME.into(), "[DONE]".into()],
    }]);
    let base = serve(cfg_for(&[
        ("bad", &bad.base_url()),
        ("good", &good.base_url()),
    ]))
    .await;

    for _ in 0..3 {
        let (status, body) = stream_post_text(&base).await;
        assert_eq!(status, 200);
        assert!(body.contains("hi"));
    }
    assert_eq!(
        bad.hits(),
        1,
        "a dead key must never be retried while streaming"
    );
    assert_eq!(good.hits(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_deadline_caps_the_header_wait() {
    // Total budget (400ms) is far below first-byte (5s): the header wait on
    // the streaming path must obey the total deadline, like `proxy_once`.
    let hung = MockProvider::start(vec![Reply::Hang]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![HI_FRAME.into(), "[DONE]".into()],
    }]);
    let state = AppState::new(cfg_timed(
        &[("hung", &hung.base_url()), ("good", &good.base_url())],
        400,
        5_000,
    ));

    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        proxy_stream(
            &state,
            "smart",
            json!({ "model": "smart", "messages": [], "stream": true }),
        ),
    )
    .await
    .expect("the total deadline must cap the header wait well under first_byte_timeout_ms");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "deadline overshoot: {:?}",
        started.elapsed()
    );

    match result {
        Err(ProxyError::Exhausted(attempts, _, _)) => {
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0].outcome, "timeout");
            assert_eq!(attempts[0].status, None);
        }
        Err(other) => panic!("expected Exhausted, got {other:?}"),
        Ok(_) => panic!("a hung provider past the deadline must not commit"),
    }
    assert_eq!(good.hits(), 0, "no attempt may start after the deadline");
    assert_eq!(state_in_flight(&state.selector), 0, "no lease may leak");
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_deadline_caps_the_first_frame_wait() {
    // Headers arrive instantly but no frame ever does: the first-frame gate
    // must obey the remaining total deadline, not a fresh first-byte budget.
    let stalled = MockProvider::start(vec![Reply::SseStalled]);
    let good = MockProvider::start(vec![Reply::SseOk {
        frames: vec![HI_FRAME.into(), "[DONE]".into()],
    }]);
    let state = AppState::new(cfg_timed(
        &[("stalled", &stalled.base_url()), ("good", &good.base_url())],
        400,
        5_000,
    ));

    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        proxy_stream(
            &state,
            "smart",
            json!({ "model": "smart", "messages": [], "stream": true }),
        ),
    )
    .await
    .expect("the total deadline must cap the first-frame wait well under first_byte_timeout_ms");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "deadline overshoot: {:?}",
        started.elapsed()
    );

    match result {
        Err(ProxyError::Exhausted(attempts, _, _)) => {
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0].outcome, "timeout");
            assert_eq!(attempts[0].status, Some(200));
        }
        Err(other) => panic!("expected Exhausted, got {other:?}"),
        Ok(_) => panic!("a stalled stream past the deadline must not commit"),
    }
    assert_eq!(good.hits(), 0, "no attempt may start after the deadline");
    assert_eq!(state_in_flight(&state.selector), 0, "no lease may leak");
}
