//! Provider transport behaviour against a real socket. Backoff is the kind of thing
//! that looks right in isolation and still never fires in practice, so these
//! drive `ChatProvider::chat` through an actual HTTP conversation and count the
//! requests the provider receives.

use e_lib::engine::provider::{ChatProvider, RetryNotice};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

fn too_many(retry_after: Option<&str>) -> String {
    let extra = retry_after.map(|v| format!("Retry-After: {v}\r\n")).unwrap_or_default();
    throttled(&extra, r#"{"error":{"message":"slow down"}}"#)
}

fn throttled(headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n{body}",
        body.len()
    )
}

fn streamed(text: &str) -> String {
    let body = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\ndata: [DONE]\n\n");
    event_stream(&body)
}

fn event_stream(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Serve `responses` in order, reusing the last one once they run out, and
/// report how many requests actually arrived.
fn spawn_provider(responses: Vec<String>) -> (String, Arc<AtomicUsize>) {
    let (base, hits, _) = recording_provider(responses);
    (base, hits)
}

fn recording_provider(responses: Vec<String>) -> (String, Arc<AtomicUsize>, mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let (tx, requests) = mpsc::channel();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut sock) = stream else { break };
            let n = counter.fetch_add(1, Ordering::SeqCst);

            // Consume the whole request before replying: closing on a half-sent
            // body would surface as a transport error and hide what's being
            // tested.
            let mut seen: Vec<u8> = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                if let Some(h) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&seen[..h]).to_ascii_lowercase();
                    let len: usize = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    if seen.len() >= h + 4 + len {
                        break;
                    }
                }
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => seen.extend_from_slice(&buf[..k]),
                }
            }

            let _ = tx.send(String::from_utf8_lossy(&seen).into_owned());
            let reply = responses.get(n).or_else(|| responses.last()).cloned().unwrap_or_default();
            let _ = sock.write_all(reply.as_bytes());
            let _ = sock.flush();
        }
    });

    (format!("http://127.0.0.1:{port}"), hits, requests)
}

fn provider(base: &str) -> ChatProvider {
    ChatProvider::with_session(
        base.to_string(),
        String::new(),
        "test-model".into(),
        1.0,
        None,
        "fixture-session".into(),
    )
}

fn prompt() -> Vec<e_lib::engine::Msg> {
    vec![e_lib::engine::Msg::text("user", "hello")]
}

fn local_rpc(base: &str, commands: &[Value]) -> Vec<Value> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_e-rpc"))
        .arg("--local-only")
        .env("E_BASE_URL", base)
        .env("E_MODEL", "fixture")
        .env("E_API_KEY", "do-not-forward-marker")
        .env("E_YOLO", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    for command in commands {
        writeln!(input, "{command}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn rpc_v2_round_trips_a_discovered_tool_without_desktop_authority() {
    let call = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"look","type":"function",
        "function":{"name":"e_find_tools","arguments":"{\"query\":\"local_models\"}"}}]}}]});
    let (base, hits, requests) = recording_provider(vec![
        event_stream(&format!("data: {call}\r\n\r\ndata: [DONE]\r\n\r\n")), streamed("complete")
    ]);
    let transcript = local_rpc(&base, &[
        json!({"type":"capabilities","version":2,"id":"caps"}),
        json!({"type":"send","provider":"local","model":"fixture","id":"task","text":"What is available?"}),
        json!({"type":"send","provider":"other","model":"fixture","id":"wrong","text":"Do not reroute."}),
    ]);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let first = requests.recv().unwrap();
    let next = requests.recv().unwrap();
    assert!(!first.contains("do-not-forward-marker"));
    let body: Value = serde_json::from_str(first.split_once("\r\n\r\n").unwrap().1).unwrap();
    let names: Vec<_> = body["tools"].as_array().unwrap().iter().map(|v| v["function"]["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"e_find_tools") && names.contains(&"e_call_tool"));
    for name in ["powershell", "write_file", "codemode", "ado_build_status", "local_models"] {
        assert!(!names.contains(&name));
    }
    assert!(next.contains("local_models") && !next.contains("azure_connection_status"));
    let events: Vec<_> = transcript.iter().filter(|v| v["type"] == "event").collect();
    assert_eq!(events.iter().filter(|v| v["event"] == "done").count(), 1);
    assert!(events.iter().any(|v| v["event"] == "tool_result" && v["payload"]["ok"] == true));
    let receipt = transcript.iter().find(|v| v["type"] == "response" && v["id"] == "task").unwrap();
    assert_eq!(receipt["outcome"], "completed");
    for (n, event) in events.iter().enumerate() {
        assert_eq!(event["sequence"], n);
        assert_eq!(event["run_id"], receipt["run_id"]);
        assert_eq!(event["id"], "task");
    }
    assert_eq!(transcript.last().unwrap()["ok"], false);
}

#[test]
fn rpc_v2_truncated_stream_never_executes_a_partial_tool_or_claims_success() {
    let partial = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]}}]}\n\n";
    let (base, hits) = spawn_provider(vec![event_stream(partial)]);
    let transcript = local_rpc(&base, &[
        json!({"type":"capabilities","version":2,"id":"caps"}),
        json!({"type":"send","id":"bad","text":"test"}),
    ]);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(!transcript.iter().any(|v| v["event"] == "tool_call"));
    assert_eq!(transcript.last().unwrap()["outcome"], "failed");
}

type Notice = (u32, u32, u64, u16, String);

/// Every notice the run reported, flattened so assertions read plainly.
fn recorder() -> (Arc<Mutex<Vec<Notice>>>, impl Fn(&RetryNotice) + Send + Sync) {
    let log: Arc<Mutex<Vec<Notice>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    (log, move |n: &RetryNotice| {
        sink.lock()
            .expect("lock")
            .push((n.attempt, n.max_attempts, n.delay.as_millis() as u64, n.status, n.reason.clone()));
    })
}

#[tokio::test]
async fn a_throttled_request_backs_off_and_then_succeeds() {
    // One throttle only: the first scheduled wait is a second, and the later
    // steps are minutes-scale by design, so the schedule itself is asserted in
    // the unit tests rather than slept through here.
    let (base, hits) = spawn_provider(vec![too_many(None), streamed("hi")]);
    let (log, on_retry) = recorder();
    let never = AtomicBool::new(false);

    let started = Instant::now();
    let got = provider(&base)
        .chat(&prompt(), &[], |_| {}, |_| {}, on_retry, &never)
        .await
        .expect("the second attempt answers");

    assert_eq!(got.text, "hi", "the retried request's own output is what comes back");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "one throttle should cost exactly one extra request");

    let notices = log.lock().expect("lock").clone();
    assert_eq!(notices.len(), 1, "the user has to be told about the wait");
    assert_eq!(notices[0].0, 1, "notices are 1-based on the attempt that failed");
    assert_eq!(notices[0].1, 5, "four retries means five attempts in total");
    assert_eq!(notices[0].3, 429);
    assert_eq!(notices[0].4, "rate limited");
    assert!((1000..=1100).contains(&notices[0].2), "first wait was {}ms, off schedule", notices[0].2);

    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(1000), "backoff was announced but not actually served: {waited:?}");
}

#[tokio::test]
async fn retries_run_out_and_the_error_says_so() {
    // Retry-After: 0 keeps the test quick while exercising the header path.
    let mut responses = vec![too_many(Some("0")); 4];
    responses.push(too_many(Some("30")));
    responses.push(streamed("hi"));
    let (base, hits) = spawn_provider(responses);
    let (log, on_retry) = recorder();
    let never = AtomicBool::new(false);

    let err = provider(&base)
        .chat(&prompt(), &[], |_| {}, |_| {}, on_retry, &never)
        .await
        .expect_err("a provider that never lets up must surface the failure");

    assert_eq!(hits.load(Ordering::SeqCst), 5, "one original attempt plus four retries, and no more");
    assert_eq!(log.lock().expect("lock").len(), 4);
    assert!(err.contains("429"), "the status has to survive for the UI to explain it: {err}");
    assert!(err.contains("after 4 retries"), "the error should own up to the retries: {err}");
    assert!(err.contains("slow down"), "the provider's own words are still the most useful part: {err}");

    // The retry budget belongs to the request; its last cooldown does not.
    let mut other = provider(&base);
    other.session = "another-chat".into();
    let (log, on_retry) = recorder();
    let stop = AtomicBool::new(false);
    let got = other.chat(&prompt(), &[], |_| {}, |_| {}, |n| {
        on_retry(n);
        stop.store(true, Ordering::SeqCst);
    }, &stop).await.expect("Stop during a shared wait is not a failure");

    assert!(got.text.is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 5, "a new chat must not send during the cooldown");
    let notices = log.lock().expect("lock");
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 0, "the new chat has not attempted a request");
}

#[tokio::test]
async fn long_cooldowns_fail_fast_without_blocking_other_models_or_keys() {
    let (base, hits) = spawn_provider(vec![too_many(Some("3600")), streamed("hi")]);
    let (log, on_retry) = recorder();
    let never = AtomicBool::new(false);

    let started = Instant::now();
    let err = provider(&base)
        .chat(&prompt(), &[], |_| {}, |_| {}, on_retry, &never)
        .await
        .expect_err("giving up beats a silent hour");

    assert_eq!(hits.load(Ordering::SeqCst), 1, "no point retrying a wait we refused to serve");
    assert!(log.lock().expect("lock").is_empty(), "a wait that never happens must not be announced");
    assert!(started.elapsed() < Duration::from_secs(5), "the caller was made to wait anyway");
    assert!(err.contains("429"), "{err}");
    assert!(err.contains("retry after 3600s"), "{err}");

    let mut other = provider(&base);
    other.session = "another-chat".into();
    let err = other.chat(&prompt(), &[], |_| {}, |_| {}, |_| {}, &never)
        .await.expect_err("the same model and key are still cooling down");
    assert!(err.contains("retry after"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    for (model, key) in [("another-model", ""), ("test-model", "another-key")] {
        let mut unaffected = provider(&base);
        unaffected.model = model.into();
        unaffected.api_key = key.into();
        let got = unaffected.chat(&prompt(), &[], |_| {}, |_| {}, |_| {}, &never)
            .await.expect("other models and credentials have their own cooldown");
        assert_eq!(got.text, "hi");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn millisecond_reset_headers_set_the_minimum_wait() {
    let (base, hits) = spawn_provider(vec![
        throttled("Retry-After: 0\r\nx-ms-retry-after-ms: 150\r\nretry-after-ms: 200\r\n", "slow down"),
        streamed("hi"),
    ]);
    let (log, on_retry) = recorder();
    let never = AtomicBool::new(false);

    let started = Instant::now();
    let got = provider(&base).chat(&prompt(), &[], |_| {}, |_| {}, on_retry, &never)
        .await.expect("the request succeeds after the cooldown");

    assert_eq!(got.text, "hi");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(started.elapsed() >= Duration::from_millis(200));
    let notices = log.lock().expect("lock");
    assert_eq!(notices.len(), 1);
    assert!((200..=450).contains(&notices[0].2), "the longest hint wins, plus jitter");
}

#[tokio::test]
async fn exhausted_quota_preserves_the_provider_reason_without_retrying() {
    let (base, hits) = spawn_provider(vec![throttled(
        "Retry-After: 0\r\nx-ratelimit-remaining-tokens: 0\r\nx-request-id: req-42\r\n",
        r#"{"type":"error","error":{"type":"GoUsageLimitError","message":"Usage limit reached until reset"}}"#,
    )]);
    let (log, on_retry) = recorder();
    let never = AtomicBool::new(false);

    let err = provider(&base).chat(&prompt(), &[], |_| {}, |_| {}, on_retry, &never)
        .await.expect_err("exhausted quota is not a transient throttle");

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(log.lock().expect("lock").is_empty());
    assert!(err.contains("429") && err.contains("(quota exhausted)"), "{err}");
    assert!(err.contains("Usage limit reached until reset"), "{err}");
    let (body, headers) = err.split_once("\n[provider headers] ").expect("the limit headers are recorded");
    assert!(!body.contains("GoUsageLimitError"), "only the message is shown, never the raw body: {err}");
    assert!(headers.contains("x-ratelimit-remaining-tokens=0") && headers.contains("x-request-id=req-42"), "{err}");
}

#[tokio::test]
async fn zai_plan_limit_fails_fast_instead_of_retrying() {
    let (base, hits) = spawn_provider(vec![throttled(
        "",
        r#"{"error":{"code":"1308","message":"Usage limit reached for 5 hour. Your limit will reset at 2026-12-31 03:32:11"}}"#,
    )]);
    let (log, on_retry) = recorder();
    let never = AtomicBool::new(false);

    let err = provider(&base).chat(&prompt(), &[], |_| {}, |_| {}, on_retry, &never)
        .await.expect_err("a spent plan window does not clear by retrying");

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(log.lock().expect("lock").is_empty());
    assert!(err.contains("(quota exhausted)") && err.contains("will reset at 2026-12-31 03:32:11"), "{err}");
}

#[tokio::test]
async fn stop_during_a_backoff_takes_effect_immediately() {
    let (base, hits) = spawn_provider(vec![too_many(None)]);
    let (_log, on_retry) = recorder();
    let cancelled = Arc::new(AtomicBool::new(false));

    let flag = cancelled.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        flag.store(true, Ordering::SeqCst);
    });

    let started = Instant::now();
    let got = provider(&base)
        .chat(&prompt(), &[], |_| {}, |_| {}, on_retry, &cancelled)
        .await
        .expect("a stopped run is not a failed run");

    assert!(got.text.is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 1, "Stop must not be followed by another request");
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "Stop waited out the backoff instead of interrupting it: {:?}",
        started.elapsed()
    );
}

/// Identification is the whole reason a request can be refused at the door:
/// capture the raw request line and headers of a simple call and make sure the
/// client announces itself and its conversation.
#[tokio::test]
async fn every_request_identifies_itself_and_its_session() {
    let final_only = json!({"type":"response.completed", "response":{
        "status":"completed", "output":[{"type":"message", "role":"assistant",
            "content":[{"type":"output_text", "text":"ok"}]}]
    }});
    for (responses, endpoint, success) in [
        (false, "chat/completions", streamed("ok")),
        (true, "responses", event_stream(&format!("data: {final_only}\n\n"))),
    ] {
        let (base, hits, requests) = recording_provider(vec![too_many(Some("0")), success]);
        let mut p = ChatProvider::with_session(
            format!("{base}/v1/"),
            "fixture-key".into(),
            "test-model".into(),
            1.0,
            None,
            "s-chat42".into(),
        );
        if responses {
            p.responses = true;
        }
        let shown = Mutex::new(String::new());
        let got = p
            .chat(
                &prompt(),
                &[],
                |s| shown.lock().unwrap().push_str(s),
                |_| {},
                |_| {},
                &AtomicBool::new(false),
            )
            .await
            .expect("the provider answers");
        assert_eq!(got.text, "ok");
        assert_eq!(*shown.lock().unwrap(), "ok");
        assert_eq!(got.response_items.len(), usize::from(responses));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        for _ in 0..2 {
            let raw = requests.try_recv().expect("recorded attempt");
            let (headers, body) = raw.split_once("\r\n\r\n").expect("HTTP request");
            assert!(headers.starts_with(&format!("POST /v1/{endpoint} ")));
            let headers = headers.to_ascii_lowercase();
            assert!(headers.contains("accept: text/event-stream"));
            assert!(headers.contains("user-agent: e/"));
            assert!(headers.contains("x-opencode-session: s-chat42"));
            assert!(headers.contains("authorization: bearer fixture-key"));
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(body.get("messages").is_none(), responses);
            if responses {
                assert_eq!(body["store"], false);
                assert!(body.get("previous_response_id").is_none());
            }
        }
    }
}

#[tokio::test]
async fn redirects_never_forward_a_conversation_or_disclose_provider_details() {
    let (target, forwarded) = spawn_provider(vec![streamed("unexpected")]);
    for responses in [false, true] {
        let body = r#"{"error":{"message":"PRIVATE_BODY"}}"#;
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}/PRIVATE_PATH\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        let (base, hits) = spawn_provider(vec![redirect]);
        let mut p = provider(&base);
        p.responses = responses;
        let err = p
            .chat(&prompt(), &[], |_| {}, |_| {}, |_| {}, &AtomicBool::new(false))
            .await
            .unwrap_err();
        assert!(err.contains("307"));
        assert!(!err.contains("PRIVATE") && !err.contains(&base) && !err.contains(&target));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(forwarded.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn responses_does_not_retry_after_a_partial_answer_even_if_the_stream_breaks() {
    let partial = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"once\"}\n\n";
    let short_body = event_stream(partial).replace(&format!("Content-Length: {}", partial.len()), "Content-Length: 1000");
    for reply in [
        event_stream(partial),
        event_stream(&format!("{partial}data: [DONE]\n\n")),
        short_body,
    ] {
        let (base, hits) = spawn_provider(vec![reply]);
        let mut p = provider(&format!("{base}/PRIVATE_ROUTE"));
        p.responses = true;
        let shown = Mutex::new(String::new());
        let err = p
            .chat(
                &prompt(),
                &[],
                |s| shown.lock().unwrap().push_str(s),
                |_| {},
                |_| panic!("an accepted stream is not retryable"),
                &AtomicBool::new(false),
            )
            .await
            .unwrap_err();
        assert!(err.contains("incomplete") || err.contains("interrupted"));
        assert!(!err.contains("PRIVATE") && !err.contains(&base));
        assert_eq!(*shown.lock().unwrap(), "once");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn chat_still_streams_reasoning_and_tools_and_reads_a_usage_only_tail() {
    let events = [
        json!({"choices":[{"delta":{"reasoning_content":"checking", "content":"hi", "tool_calls":[{
            "index":0, "id":"call_1", "function":{"name":"read", "arguments":"{\"path\":"}
        }]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0, "function":{"arguments":"\"a\"}"}}]}}]}),
        json!({"choices":[], "usage":{"prompt_tokens":9, "completion_tokens":4, "cost":0.25}}),
    ];
    let mut body: String = events.iter().map(|ev| format!("data: {ev}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    let (base, _) = spawn_provider(vec![event_stream(&body)]);
    let got = provider(&base)
        .chat(&prompt(), &[], |_| {}, |_| {}, |_| {}, &AtomicBool::new(false))
        .await
        .unwrap();
    assert_eq!(got.text, "hi");
    assert_eq!(got.reasoning, "checking");
    assert_eq!(got.tool_calls[0].id, "call_1");
    assert_eq!(got.tool_calls[0].arguments, json!({"path":"a"}));
    assert_eq!(got.usage, (9, 4));
    assert_eq!(got.cost, Some(0.25));
    assert!(got.response_items.is_empty());
}