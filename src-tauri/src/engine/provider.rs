use crate::engine::{Completion, Msg, Part, ToolCall};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::{json, Value};
use std::collections::{hash_map::RandomState, HashMap};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

mod responses;

/// How many times a throttled or overloaded request is retried before the
/// failure is surfaced. Retrying is only ever attempted *before* the first
/// token has been streamed, so a retry can never duplicate visible output.
const MAX_RETRIES: u32 = BACKOFF_STEPS.len() as u32;
/// What each successive wait is worth. A rate limit is usually a per-minute
/// window, so the schedule escalates to straddle one rather than doubling from
/// a value too small to outlast it: a quick retry catches a momentary spike,
/// and the later steps wait the window out.
const BACKOFF_STEPS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];
/// Long waits are surfaced as errors, including the requested delay.
const BACKOFF_CAP: Duration = Duration::from_secs(60);
/// How long a connected-but-silent provider is given before we call it dead.
/// `connect_timeout` only covers getting the socket up; once a provider has
/// accepted the connection nothing else bounds how long it may say nothing,
/// and a stall there used to hang the run forever. Generous on purpose:
/// reasoning models can legitimately think for minutes before their first
/// token, and that silence is indistinguishable from a dead socket until the
/// first byte lands.
const STALL_TIMEOUT: Duration = Duration::from_secs(300);
/// How often a pending network await is interrupted to look at the cancel
/// flag. Short enough that Stop feels immediate, long enough to be free.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Chats (and their compactions) have separate clients and runtimes. Share
/// cooldowns for the same endpoint, credential and model, without retaining
/// a key in the map or blocking unrelated models.
struct RateLimits {
    scope: RandomState,
    deadlines: Mutex<HashMap<u64, Instant>>,
}

static RATE_LIMITS: LazyLock<RateLimits> = LazyLock::new(|| RateLimits {
    scope: RandomState::new(),
    deadlines: Mutex::new(HashMap::new()),
});

impl RateLimits {
    fn delay(&self, scope: u64) -> Duration {
        self.deadlines.lock().expect("rate limit deadlines")
            .get(&scope)
            .map(|until| until.saturating_duration_since(Instant::now()))
            .unwrap_or_default()
    }

    fn defer(&self, scope: u64, delay: Duration) {
        if delay.is_zero() {
            return;
        }
        let now = Instant::now();
        let Some(until) = now.checked_add(delay) else { return };
        let mut deadlines = self.deadlines.lock().expect("rate limit deadlines");
        deadlines.retain(|_, deadline| *deadline > now);
        let deadline = deadlines.entry(scope).or_insert(until);
        *deadline = (*deadline).max(until);
    }
}

/// Outcome of awaiting a network future that must stay interruptible.
enum Guarded<T> {
    Ready(T),
    /// The user pressed Stop while we were waiting.
    Cancelled,
    /// Nothing arrived for [`STALL_TIMEOUT`].
    Stalled,
}

/// Await `fut`, but wake up regularly to honour Stop and to notice a provider
/// that has gone silent.
///
/// A bare `.await` on a network future is uninterruptible: the cancel flag is
/// only ever read between chunks, so a connection that accepts and then says
/// nothing pins the run thread indefinitely and makes Stop a no-op. The future
/// is pinned once and polled in slices, so this neither drops nor restarts the
/// request — it just refuses to wait blindly.
async fn guarded<F: std::future::Future>(fut: F, cancelled: &AtomicBool) -> Guarded<F::Output> {
    tokio::pin!(fut);
    let mut waited = Duration::ZERO;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Guarded::Cancelled;
        }
        match tokio::time::timeout(POLL_INTERVAL, &mut fut).await {
            Ok(v) => return Guarded::Ready(v),
            Err(_) => {
                waited += POLL_INTERVAL;
                if waited >= STALL_TIMEOUT {
                    return Guarded::Stalled;
                }
            }
        }
    }
}

async fn next_chunk<S, B>(stream: &mut S, cancelled: &AtomicBool) -> Result<Option<B>, String>
where
    S: futures_util::Stream<Item = reqwest::Result<B>> + Unpin,
{
    use futures_util::StreamExt;

    match guarded(stream.next(), cancelled).await {
        Guarded::Ready(item) => item.transpose().map_err(|_| "provider stream interrupted".into()),
        Guarded::Cancelled => Ok(None),
        Guarded::Stalled => Err(format!(
            "provider stopped responding after {}s",
            STALL_TIMEOUT.as_secs()
        )),
    }
}

fn empty_completion() -> Completion {
    Completion {
        text: String::new(),
        tool_calls: vec![],
        usage: (0, 0),
        cost: None,
        reasoning: String::new(),
        response_items: vec![],
    }
}

fn reported_cost(usage: &Value) -> Option<f64> {
    usage["cost"]
        .as_f64()
        .or_else(|| Some(usage["input_cost"].as_f64()? + usage["output_cost"].as_f64()?))
}

/// A throttled attempt that is about to be slept off, reported so the UI can
/// say what is happening and how long the wait is instead of freezing on
/// "thinking…".
pub struct RetryNotice {
    /// How many attempts have been made, zero if waiting to send the first.
    pub attempt: u32,
    /// Total attempts this request gets, including the first.
    pub max_attempts: u32,
    /// How long we are about to wait before trying again.
    pub delay: Duration,
    /// HTTP status that triggered the retry, or 0 when no response arrived at
    /// all (transport failure).
    pub status: u16,
    /// Short human-readable cause, e.g. "rate limited".
    pub reason: String,
}

/// A streaming OpenAI-compatible provider, defaulting to Chat Completions.
#[derive(Clone)]
pub struct ChatProvider {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f64,
    /// Explicitly selected for a supporting route. Never switch protocols on error.
    pub responses: bool,
    /// Reasoning level to ask for. `None` leaves the field out of the request
    /// entirely, so providers that don't take one are never sent it.
    pub reasoning_effort: Option<String>,
    /// The conversation this provider calls for, sent as a session header so a
    /// gateway can group a chat's requests together. A stable-per-process
    /// default covers callers that have no chat of their own.
    pub session: String,
    client: reqwest::Client,
}

impl ChatProvider {
    pub fn new(
        base_url: String,
        api_key: String,
        model: String,
        temperature: f64,
        reasoning_effort: Option<String>,
    ) -> Self {
        Self::with_session(
            base_url,
            api_key,
            model,
            temperature,
            reasoning_effort,
            crate::engine::identity::anonymous_session().to_string(),
        )
    }

    /// Like ChatProvider::new, but for a caller that knows which conversation
    /// it serves. Every header that identifies us to the provider is set once
    /// here, on the client, so no request path can forget one.
    pub fn with_session(
        base_url: String,
        api_key: String,
        model: String,
        temperature: f64,
        reasoning_effort: Option<String>,
        session: String,
    ) -> Self {
        let local = reqwest::Url::parse(&base_url).is_ok_and(|u| matches!(u.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")));
        let client = reqwest::Client::builder();
        let client = if local { client.no_proxy() } else { client };
        ChatProvider {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            model,
            temperature,
            responses: false,
            reasoning_effort: reasoning_effort.map(|e| e.trim().to_string()).filter(|e| !e.is_empty()),
            session,
            client: client
                .connect_timeout(std::time::Duration::from_secs(30))
                // A 307/308 can forward the whole conversation, even from a
                // loopback endpoint. Only the configured route may receive it.
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(crate::engine::identity::agent())
                // Half-open pooled connections outlive the provider's NAT entry
                // and resurface as "error sending request" on the next turn of
                // a long session; keepalive refreshes them and the idle timeout
                // retires them before the far end forgets they exist.
                .tcp_keepalive(std::time::Duration::from_secs(60))
                .pool_idle_timeout(std::time::Duration::from_secs(90))
                .build()
                .expect("reqwest client"),
        }
    }

    fn url(&self) -> String {
        let endpoint = if self.responses { "responses" } else { "chat/completions" };
        format!("{}/{endpoint}", self.base_url)
    }

    fn to_openai(&self, msgs: &[Msg], tools: &[Value]) -> Value {
        let mut out: Vec<Value> = Vec::new();
        for m in msgs {
            match m.role.as_str() {
                "system" => {
                    let t = m.plain_text_parts();
                    if !t.is_empty() {
                        out.push(json!({ "role": "system", "content": t }));
                    }
                }
                "user" => {
                    let t = m.plain_text_parts();
                    let imgs: Vec<&str> = m
                        .parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::ImageData(u) => Some(u.as_str()),
                            _ => None,
                        })
                        .collect();
                    if imgs.is_empty() {
                        out.push(json!({ "role": "user", "content": t }));
                    } else {
                        let mut content: Vec<serde_json::Value> = Vec::new();
                        if !t.is_empty() {
                            content.push(json!({ "type": "text", "text": t }));
                        }
                        for u in imgs {
                            content.push(json!({
                                "type": "image_url",
                                "image_url": { "url": u }
                            }));
                        }
                        out.push(json!({ "role": "user", "content": content }));
                    }
                }
                "assistant" => {
                    let mut text = String::new();
                    let mut tcs: Vec<Value> = Vec::new();
                    for p in &m.parts {
                        match p {
                            Part::Text(t) => text.push_str(t),
                            Part::ImageData(_) => {}
                            Part::Reasoning(_) | Part::ResponseItem(_) => {}
                            Part::ToolCall(tc) => {
                                tcs.push(json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": { "name": tc.name, "arguments": tc.arguments.to_string() }
                                }));
                            }
                            Part::ToolResult { .. } => {}
                            // Our own record of a failed run — never replayed
                            // back to the model.
                            Part::Error(_) => {}
                        }
                    }
                    // An assistant turn with no content and no calls is either
                    // reasoning-only or an error marker; providers reject the
                    // empty message, so drop it rather than send it.
                    if text.is_empty() && tcs.is_empty() {
                        continue;
                    }
                    let mut o = json!({ "role": "assistant", "content": text });
                    if !tcs.is_empty() {
                        o["tool_calls"] = Value::Array(tcs);
                    }
                    out.push(o);
                }
                "tool" => {
                    for p in &m.parts {
                        if let Part::ToolResult { id, content, .. } = p {
                            out.push(json!({ "role": "tool", "tool_call_id": id, "content": content }));
                        }
                    }
                }
                _ => {}
            }
        }
        let mut body = json!({
            "model": self.model,
            "messages": out,
            "temperature": self.temperature,
            "stream": true,
        });
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools.to_vec());
        }
        // Only ever sent when a level was actually chosen for this model:
        // providers that don't know the field reject the whole request, so an
        // always-present default would break every non-reasoning model.
        if let Some(effort) = &self.reasoning_effort {
            body["reasoning_effort"] = Value::String(effort.clone());
        }
        body
    }
}

impl ChatProvider {
    /// Stream one completion. `cancelled` is polled between network chunks so a
    /// Stop takes effect mid-response instead of after the model finishes; the
    /// partial text produced so far is still returned.
    ///
    /// A throttled (429), unavailable (5xx) or transport-failed (connection
    /// reset before any body arrived) request is retried up to [`MAX_RETRIES`]
    /// times on an escalating schedule with jitter, and each wait is announced
    /// through `on_retry` so the caller can tell the user what is going on
    /// rather than showing a stall.
    pub async fn chat<F, G, H>(
        &self,
        msgs: &[Msg],
        tools: &[Value],
        on_delta: F,
        on_reasoning: G,
        on_retry: H,
        cancelled: &AtomicBool,
    ) -> Result<Completion, String>
    where
        F: Fn(&str) + Send + Sync,
        G: Fn(&str) + Send + Sync,
        H: Fn(&RetryNotice) + Send + Sync,
    {
        if cancelled.load(Ordering::SeqCst) {
            return Ok(empty_completion());
        }

        // A fresh install has no provider. Say so plainly — the alternative is
        // posting to a relative URL and reporting a transport error nobody can
        // act on.
        if self.base_url.is_empty() {
            return Err("no provider configured".to_string());
        }

        let body = if self.responses {
            responses::request(self, msgs, tools)?
        } else {
            self.to_openai(msgs, tools)
        };
        let max_attempts = MAX_RETRIES + 1;
        let mut attempt: u32 = 0;
        let scope = RATE_LIMITS.scope.hash_one((&self.base_url, &self.api_key, &self.model));

        // Retries live here, before a single byte of the response body has been
        // read: once tokens start flowing they have already been shown, and
        // replaying the request would duplicate them.
        let resp = loop {
            loop {
                let delay = RATE_LIMITS.delay(scope);
                if delay.is_zero() {
                    break;
                }
                if delay > BACKOFF_CAP {
                    return Err(format!(
                        "provider returned 429 Too Many Requests{}: provider cooldown from an earlier request",
                        retry_after_detail(delay),
                    ));
                }
                // Other chats may be waiting on this same deadline.
                let delay = delay + Duration::from_millis(jitter_ms(250));
                on_retry(&RetryNotice { attempt, max_attempts, delay, status: 429, reason: "rate limited".into() });
                if !sleep_cancellable(delay, cancelled).await {
                    return Ok(empty_completion());
                }
            }
            attempt += 1;
            let mut req = self.client.post(self.url()).header("Accept", "text/event-stream");
            // Identify the conversation on every attempt — retries included —
            // even when this provider has no chat id of its own. The header is
            // spelled by the gateway that requires it; see `identity`.
            req = req.header(crate::engine::identity::SESSION_HEADER, crate::engine::identity::session_id(&self.session));
            if !self.api_key.is_empty() {
                req = req.bearer_auth(&self.api_key);
            }

            let resp = match guarded(req.json(&body).send(), cancelled).await {
                Guarded::Ready(r) => r,
                Guarded::Cancelled => return Ok(empty_completion()),
                Guarded::Stalled => {
                    return Err(format!(
                        "provider did not respond within {}s",
                        STALL_TIMEOUT.as_secs()
                    ))
                }
            };
            // The connection itself failed before any response arrived:
            // reset, TLS drop, DNS blip, or a timeout between request and
            // headers. Same transient class as a 5xx, and retry-safe for the
            // same reason: not one byte of the response has been read. Long
            // streaming requests to a distant edge attract these, and one
            // blip must not kill a turn that has been running for minutes.
            let resp = match resp {
                Ok(r) => r,
                Err(e) if e.is_builder() => return Err("invalid provider request".into()),
                Err(_) => {
                    if attempt >= max_attempts {
                        return Err(format!("provider connection failed after {attempt} attempts"));
                    }
                    let delay = backoff_delay(attempt);
                    on_retry(&RetryNotice {
                        attempt,
                        max_attempts,
                        delay,
                        status: 0,
                        reason: "connection error".into(),
                    });
                    if !sleep_cancellable(delay, cancelled).await {
                        return Ok(empty_completion());
                    }
                    continue;
                }
            };
            let status = resp.status();
            if status.is_success() {
                break resp;
            }

            // Errors become transcript entries. Never echo a body, Location
            // header, or reqwest error (which can include the private URL);
            // the body is read only to classify the failure.
            let code = status.as_u16();
            let throttled = code == 429;
            let headers = diagnostic_headers(resp.headers());
            let asked = if throttled {
                rate_limit_delay(resp.headers())
            } else {
                retry_after(resp.headers())
            };
            let text = match guarded(resp.text(), cancelled).await {
                Guarded::Ready(Ok(text)) => text,
                Guarded::Ready(Err(e)) => format!("could not read provider error: {e}"),
                Guarded::Cancelled => return Ok(empty_completion()),
                Guarded::Stalled => "timed out reading provider error".into(),
            };
            let fail = |detail: &str, said: Option<String>| {
                let retried = attempt - 1;
                let note = if retried > 0 {
                    format!(" after {retried} {}", if retried == 1 { "retry" } else { "retries" })
                } else {
                    String::new()
                };
                let hint = match code {
                    300..=399 => ": redirects are disabled; configure the final endpoint",
                    401 | 403 => ": check provider credentials and access",
                    429 => ": rate limited; slow down and retry later",
                    _ => "",
                };
                match said {
                    Some(m) => Err(format!("provider returned {status}{note}{detail}: {m}{headers}")),
                    None => Err(format!("provider returned {status}{note}{detail}{hint}{headers}")),
                }
            };

            if throttled && quota_exhausted(&text) {
                return fail(" (quota exhausted)", provider_message(&text));
            }
            if !(throttled || status.is_server_error()) {
                return fail("", None);
            }
            let delay = asked.unwrap_or_else(|| backoff_delay(attempt));
            if throttled {
                // Keep the cooldown even when this call gives up. A provider's
                // explicit reset can be longer than we'll keep a chat waiting.
                RATE_LIMITS.defer(scope, asked.unwrap_or(delay.min(BACKOFF_CAP)));
            }
            if let Some(wait) = asked.filter(|d| *d > BACKOFF_CAP) {
                return fail(&retry_after_detail(wait), None);
            }
            if attempt >= max_attempts {
                return fail("", None);
            }
            let delay = if throttled && asked.is_some() && !delay.is_zero() {
                delay + Duration::from_millis(jitter_ms(250))
            } else {
                delay
            };

            on_retry(&RetryNotice {
                attempt,
                max_attempts,
                delay,
                status: code,
                reason: if throttled { "rate limited".into() } else { "provider unavailable".into() },
            });

            if !sleep_cancellable(delay, cancelled).await {
                return Ok(empty_completion());
            }
        };

        let mut stream = resp.bytes_stream();
        if self.responses {
            return responses::read(&mut stream, &body, on_delta, on_reasoning, cancelled).await;
        }

        let mut buf: Vec<u8> = Vec::new();
        let mut text_out = String::new();
        let mut reasoning_out = String::new();
        let mut usage_in: u64 = 0;
        let mut usage_out: u64 = 0;
        let mut cost: Option<f64> = None;
        let mut tc_tmp: std::collections::HashMap<usize, (Option<String>, Option<String>, String)> =
            std::collections::HashMap::new();

        let mut complete = false;
        'events: while let Some(chunk) = next_chunk(&mut stream, cancelled).await? {
            buf.extend_from_slice(&chunk);
            if buf.len() > 8 * 1024 * 1024 { return Err("Provider event is too large.".into()); }
            loop {
                let end = buf.iter().position(|b| *b == b'\n');
                let Some(pos) = end else { break };
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line).to_string();
                for l in line.lines() {
                    let l = l.trim();
                    if !l.starts_with("data:") { continue; }
                    let data = l[5..].trim();
                    if data == "[DONE]" { complete = true; break 'events; }
                    let v: Value = serde_json::from_str(data).map_err(|_| "Invalid provider event.")?;
                    if !v["error"].is_null() { return Err("Provider reported an error in the stream.".into()); }
                    // Some providers report usage on a final event with no choices.
                    if let Some(u) = v.get("usage") {
                        usage_in = u["prompt_tokens"].as_u64().unwrap_or(usage_in);
                        usage_out = u["completion_tokens"].as_u64().unwrap_or(usage_out);
                        cost = cost.or_else(|| reported_cost(u));
                    }
                    let Some(choices) = v.get("choices").and_then(|c| c.as_array()) else { continue };
                    let Some(choice) = choices.first() else { continue };
                    if let Some(reason) = choice["finish_reason"].as_str() {
                        if matches!(reason, "length" | "content_filter" | "error") {
                            return Err("Provider ended the turn before completion.".into());
                        }
                        complete = true;
                    }
                    let Some(delta) = choice.get("delta") else { continue };
                    if let Some(r) = delta
                        .get("reasoning")
                        .or_else(|| delta.get("reasoning_content"))
                        .and_then(|x| x.as_str())
                    {
                        reasoning_out.push_str(r);
                        on_reasoning(r);
                    }
                    if let Some(t) = delta.get("content").and_then(|c| c.as_str()) {
                        text_out.push_str(t);
                        on_delta(t);
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                            let e = tc_tmp.entry(idx).or_insert((None, None, String::new()));
                            if let Some(id) = tc.get("id").and_then(|i| i.as_str()) { e.0 = Some(id.to_string()); }
                            if let Some(fn_) = tc.get("function") {
                                if let Some(n) = fn_.get("name").and_then(|n| n.as_str()) { e.1 = Some(n.to_string()); }
                                if let Some(a) = fn_.get("arguments").and_then(|a| a.as_str()) { e.2.push_str(a); }
                            }
                        }
                    }
                }
            }
        }

        if !cancelled.load(Ordering::SeqCst) && !complete {
            return Err("Provider stream ended without a completion signal.".into());
        }
        if cancelled.load(Ordering::SeqCst) { tc_tmp.clear(); }
        let mut tool_calls = Vec::new();
        let mut indices: Vec<usize> = tc_tmp.keys().cloned().collect();
        indices.sort_unstable();
        for i in indices {
            if let Some((id, name, args)) = tc_tmp.remove(&i) {
                let id = id.unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
                let name = name.filter(|name| !name.is_empty()).ok_or("Missing tool name.")?;
                let parsed: Value = serde_json::from_str(&args).map_err(|_| "Invalid tool arguments.")?;
                if !parsed.is_object() { return Err("Tool arguments must be an object.".into()); }
                tool_calls.push(ToolCall { id, name, arguments: parsed });
            }
        }
        Ok(Completion {
            text: text_out,
            tool_calls,
            usage: (usage_in, usage_out),
            cost,
            reasoning: reasoning_out,
            response_items: vec![],
        })
    }
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    numeric_delay(raw, 1000.0).or_else(|| {
        let until = httpdate::parse_http_date(raw).ok()?;
        Some(until.duration_since(SystemTime::now()).unwrap_or_default())
    })
}

fn numeric_delay(raw: &str, millis_per_unit: f64) -> Option<Duration> {
    let value: f64 = raw.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some(Duration::from_millis((value * millis_per_unit).ceil() as u64))
}

fn retry_after_detail(delay: Duration) -> String {
    format!(" (retry after {}s)", delay.as_secs_f64().ceil())
}

/// Starts the line of provider headers appended to a failed request's error.
pub const HEADERS_NOTE: &str = "\n[provider headers] ";

/// The headers that say which limit a provider applied, and the request id
/// its support needs, so a failure records more than its status line.
fn diagnostic_headers(headers: &HeaderMap) -> String {
    let mut found: Vec<String> = headers
        .iter()
        .filter(|(name, _)| {
            let n = name.as_str();
            ["ratelimit", "rate-limit", "retry-after", "quota"].iter().any(|k| n.contains(k))
                || n.ends_with("request-id")
                || n.ends_with("trace-id")
        })
        .filter_map(|(name, value)| Some(format!("{name}={}", truncate(value.to_str().ok()?.trim(), 120))))
        .take(16)
        .collect();
    if found.is_empty() {
        return String::new();
    }
    found.sort();
    format!("{HEADERS_NOTE}{}", found.join("; "))
}

fn rate_limit_delay(headers: &HeaderMap) -> Option<Duration> {
    ["retry-after-ms", "x-ms-retry-after-ms"].iter().filter_map(|name| {
        numeric_delay(headers.get(*name)?.to_str().ok()?.trim(), 1.0)
    }).chain(retry_after(headers)).max()
}

/// The provider's own error message, for a failure the user must act on
/// (an exhausted plan says when it resets). Only the message field, never the
/// raw body, and nothing that looks like a URL.
fn provider_message(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let m = v["error"]["message"].as_str().or_else(|| v["message"].as_str())?.trim();
    if m.is_empty() || m.contains("://") {
        return None;
    }
    Some(truncate(m, 300))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

fn quota_exhausted(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return false };
    [&v, &v["error"]].iter().any(|error| {
        ["type", "code"].iter().any(|field| matches!(error[*field].as_str(),
            // Z.ai: 1308 = 5-hour/weekly plan limit, 1310 = plan quota spent,
            // 1113 = no balance. None of these clear by retrying.
            Some("GoUsageLimitError" | "insufficient_quota" | "billing_hard_limit_reached" | "usage_limit_reached"
                | "1308" | "1310" | "1113")
        ))
    })
}

/// The wait before `attempt`'s successor, taken from [`BACKOFF_STEPS`] with a
/// little jitter added on top so several clients throttled at the same moment
/// don't all come back on the same tick. The jitter only ever lengthens a wait,
/// so each step is still at least the interval it advertises.
fn backoff_delay(attempt: u32) -> Duration {
    let idx = (attempt.saturating_sub(1) as usize).min(BACKOFF_STEPS.len() - 1);
    let step = BACKOFF_STEPS[idx];
    step + Duration::from_millis(jitter_ms(step.as_millis() as u64 / 10))
}

/// Cheap jitter in `0..=span_ms`. This only has to de-correlate retrying
/// clients, not be unpredictable, so the clock is enough and `rand` stays out
/// of the dependency list.
fn jitter_ms(span_ms: u64) -> u64 {
    if span_ms == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    // Mixed because the fast-moving low bits are the only entropy here, and
    // taking them modulo a span directly leaves them clustered.
    nanos.wrapping_mul(6364136223846793005).rotate_left(17) % (span_ms + 1)
}

/// Sleep, but stay stoppable: a backoff can run into seconds, and a Stop during
/// one has to take effect now rather than after the wait. Returns false when the
/// run was cancelled, in which case the caller must not retry.
async fn sleep_cancellable(d: Duration, cancelled: &AtomicBool) -> bool {
    let deadline = std::time::Instant::now() + d;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return false;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        tokio::time::sleep(left.min(Duration::from_millis(100))).await;
    }
}

// ---------- what a provider says about its own models ----------

/// One entry of a provider's `/models` listing.
///
/// Every field past the id is optional, and `None` means "the listing didn't
/// say" — never "no". Gateways range from OpenAI's bare `{id, object}` to
/// OpenRouter's fully described entries, and a silent listing must not be read
/// as the model refusing a capability.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    pub id: String,
    /// Usable context window in tokens, as advertised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Whether this model takes a reasoning level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    /// The levels it takes, when the listing enumerates them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
}

/// Keys used for the context window in the wild: OpenRouter (`context_length`),
/// GitHub-style capability blocks (`max_context_window_tokens`), vLLM
/// (`max_model_len`), LiteLLM (`max_input_tokens`).
const WINDOW_KEYS: &[&str] = &[
    "context_window",
    "context_length",
    "max_context_window_tokens",
    "max_context_length",
    "max_model_len",
    "max_input_tokens",
];

/// Keys whose presence says something about reasoning. Values may be a bool, a
/// list of levels, or a nested object, so each is inspected rather than cast.
const REASONING_KEYS: &[&str] = &[
    "reasoning",
    "reasoning_effort",
    "supports_reasoning",
    "supports_reasoning_effort",
    "include_reasoning",
    "thinking",
    "supported_reasoning_efforts",
    "reasoning_efforts",
];

/// Request fields a model accepts. An explicit list that omits reasoning is the
/// one case where we can say a model definitely doesn't take a level.
const PARAM_LIST_KEYS: &[&str] = &["supported_parameters", "supported_params"];

/// How deep to hunt for capability keys. Providers nest them under
/// `top_provider`, `capabilities`, `capabilities.limits` or `model_info`, so
/// searching by key beats hard-coding every vendor's path.
const SEARCH_DEPTH: usize = 3;

/// Pull the model list out of a `/models` response, keeping everything the
/// provider chose to tell us about each model instead of only the id.
pub fn parse_models(v: &Value) -> Vec<ModelInfo> {
    let items = v
        .get("data")
        .and_then(|d| d.as_array())
        .or_else(|| v.get("models").and_then(|d| d.as_array()))
        .or_else(|| v.as_array());
    let Some(items) = items else { return Vec::new() };
    let mut out: Vec<ModelInfo> = Vec::new();
    for m in items {
        let Some(info) = model_info(m) else { continue };
        // A gateway that fronts several upstreams can list the same id twice;
        // the picker treats a model id as unique per provider, so must we.
        if out.iter().any(|x| x.id == info.id) {
            continue;
        }
        out.push(info);
    }
    out
}

fn model_info(m: &Value) -> Option<ModelInfo> {
    let id = ["id", "model", "model_name", "name"]
        .iter()
        .find_map(|k| m.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let (reasoning, reasoning_efforts) = reasoning_of(m);
    Some(ModelInfo { id, context_window: window_of(m), reasoning, reasoning_efforts })
}

/// Every value filed under one of `keys`, anywhere in the shallow object tree.
fn collect<'a>(v: &'a Value, keys: &[&str], depth: usize, out: &mut Vec<&'a Value>) {
    let Some(obj) = v.as_object() else { return };
    for k in keys {
        if let Some(found) = obj.get(*k) {
            out.push(found);
        }
    }
    if depth == 0 {
        return;
    }
    for val in obj.values() {
        collect(val, keys, depth - 1, out);
    }
}

/// The smallest window the listing mentions.
///
/// Deliberately the smallest rather than the first match: a listing can quote
/// both a headline window and the smaller one actually served (OpenRouter's
/// `top_provider`), and this number is a budget to stay under. Guessing high
/// overflows the model; guessing low only compacts a little early.
fn window_of(m: &Value) -> Option<u64> {
    let mut found = Vec::new();
    collect(m, WINDOW_KEYS, SEARCH_DEPTH, &mut found);
    found
        .iter()
        .filter_map(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64)))
        .filter(|n| *n > 0)
        .min()
}

fn reasoning_of(m: &Value) -> (Option<bool>, Vec<String>) {
    // models.dev's `reasoning_options` enumerates the controls a model takes
    // (`{"type": "effort", "values": [...]}`, `{"type": "toggle"}`). It is the
    // authority when present: a model that only toggles thinking on and off
    // takes no level, however loudly `"reasoning": true` says it reasons.
    let mut options = Vec::new();
    collect(m, &["reasoning_options"], SEARCH_DEPTH, &mut options);
    if let Some(list) = options.iter().find_map(|v| v.as_array()) {
        let mut efforts = Vec::new();
        for o in list.iter().filter(|o| o.get("type").and_then(|t| t.as_str()) == Some("effort")) {
            for e in o.get("values").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|e| e.as_str()) {
                push_effort(&mut efforts, e);
            }
        }
        return (Some(!efforts.is_empty()), efforts);
    }

    let mut efforts: Vec<String> = Vec::new();
    let mut yes = false;
    let mut no = false;

    let mut found = Vec::new();
    collect(m, REASONING_KEYS, SEARCH_DEPTH, &mut found);
    for v in found {
        match v {
            Value::Bool(b) => {
                if *b {
                    yes = true
                } else {
                    no = true
                }
            }
            // A list under one of these keys is the set of levels on offer.
            Value::Array(a) => {
                for e in a.iter().filter_map(|e| e.as_str()) {
                    push_effort(&mut efforts, e);
                }
                yes = true;
            }
            // A described block (`"reasoning": {"effort": [...]}`) is the
            // provider saying the model reasons — unless the block itself says
            // otherwise (`{"supported": false}`), which is a definite no.
            Value::Object(o) => {
                match ["supported", "enabled"].iter().find_map(|k| o.get(*k).and_then(|v| v.as_bool())) {
                    Some(false) => no = true,
                    _ => yes = true,
                }
                for e in o.values().filter_map(|v| v.as_array()).flatten().filter_map(|e| e.as_str()) {
                    push_effort(&mut efforts, e);
                }
            }
            Value::String(s) => {
                let low = s.trim().to_ascii_lowercase();
                if low == "false" || low == "none" || low == "off" {
                    no = true;
                } else if !low.is_empty() {
                    yes = true;
                    push_effort(&mut efforts, s);
                }
            }
            _ => {}
        }
    }

    let mut params = Vec::new();
    collect(m, PARAM_LIST_KEYS, SEARCH_DEPTH, &mut params);
    for list in params.iter().filter_map(|v| v.as_array()) {
        if list
            .iter()
            .filter_map(|x| x.as_str())
            .any(|s| s.eq_ignore_ascii_case("reasoning") || s.eq_ignore_ascii_case("reasoning_effort") || s.eq_ignore_ascii_case("include_reasoning") || s.eq_ignore_ascii_case("thinking"))
        {
            yes = true;
        } else if !list.is_empty() {
            // The provider enumerated what this model accepts and reasoning was
            // not on it — the one honest "no" available to us.
            no = true;
        }
    }

    let verdict = if yes {
        Some(true)
    } else if no {
        Some(false)
    } else {
        None
    };
    if verdict != Some(true) {
        efforts.clear();
    }
    (verdict, efforts)
}

fn push_effort(out: &mut Vec<String>, raw: &str) {
    let e = raw.trim().to_ascii_lowercase();
    // Skip the flag names themselves; only real levels belong in the list.
    if e.is_empty() || e == "true" || e == "false" || e == "reasoning" || e == "reasoning_effort" {
        return;
    }
    if !out.iter().any(|x| *x == e) {
        out.push(e);
    }
}

// ---------- models.dev, for providers whose own listing says nothing ----------

/// A public, community-maintained description of what each provider's models
/// take. Plenty of providers (Z.ai among them) list bare ids from `/models` and
/// document their reasoning levels only on a web page; this is where those
/// levels are written down in a form we can read.
pub const CATALOG_URL: &str = "https://models.dev/api.json";

/// Whether a listing entry leaves something the catalogue could fill in.
pub fn needs_catalog(info: &ModelInfo) -> bool {
    info.context_window.is_none() || info.reasoning.is_none() || (info.reasoning == Some(true) && info.reasoning_efforts.is_empty())
}

/// Cut the catalogue down to what is read from it: each provider's endpoint,
/// and per model its reasoning controls and window. The full file is several
/// megabytes, nearly all of it prices and descriptions.
pub fn trim_catalog(v: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for (pid, p) in v.as_object().into_iter().flatten() {
        let mut models = serde_json::Map::new();
        for (mid, m) in p.get("models").and_then(|m| m.as_object()).into_iter().flatten() {
            let mut e = serde_json::Map::new();
            for k in ["reasoning", "reasoning_options"] {
                if let Some(x) = m.get(k) {
                    e.insert(k.into(), x.clone());
                }
            }
            if let Some(c) = m.get("limit").and_then(|l| l.get("context")) {
                e.insert("context_window".into(), c.clone());
            }
            // A model can be served from an endpoint other than its provider's.
            if let Some(api) = m.get("provider").and_then(|p| p.get("api")) {
                e.insert("api".into(), api.clone());
            }
            models.insert(mid.clone(), Value::Object(e));
        }
        out.insert(pid.clone(), serde_json::json!({ "api": p.get("api").cloned().unwrap_or(Value::Null), "models": models }));
    }
    Value::Object(out)
}

/// Fill in what a provider's own listing left unsaid, from the catalogue entry
/// for the same endpoint and model. Failing an exact endpoint, entries on the
/// same host are used when they all agree — a vendor's plans (Z.ai's coding
/// plan beside its standard API) serve the same models, but the catalogue only
/// files most of them under one. Another host's entry for the same id is never
/// used: a model can take different levels elsewhere. What the provider did
/// say always wins.
pub fn fill_from_catalog(info: &mut ModelInfo, catalog: &Value, base_url: &str) {
    let norm = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
    let host = |u: &str| u.split("://").nth(1).unwrap_or(u).split('/').next().unwrap_or("").to_string();
    let base = norm(base_url);
    let Some(providers) = catalog.as_object() else { return };
    let entries: Vec<(String, &Value)> = providers
        .values()
        .filter_map(|p| {
            let m = p.get("models")?.get(&info.id)?;
            let api = m.get("api").or_else(|| p.get("api")).and_then(|a| a.as_str())?;
            Some((norm(api), m))
        })
        .collect();
    let parse = |m: &Value| {
        let mut entry = m.clone();
        entry["id"] = Value::String(info.id.clone());
        model_info(&entry)
    };
    let known = match entries.iter().find(|(api, _)| *api == base) {
        Some((_, m)) => parse(m),
        None => {
            let same_host: Vec<ModelInfo> =
                entries.iter().filter(|(api, _)| host(api) == host(&base)).filter_map(|(_, m)| parse(m)).collect();
            match same_host.split_first() {
                Some((first, rest))
                    if rest.iter().all(|o| o.reasoning == first.reasoning && o.reasoning_efforts == first.reasoning_efforts) =>
                {
                    Some(first.clone())
                }
                _ => None,
            }
        }
    };
    let Some(known) = known else { return };
    if info.reasoning.is_none() {
        info.reasoning = known.reasoning;
        info.reasoning_efforts = known.reasoning_efforts;
    } else if info.reasoning == Some(true) && info.reasoning_efforts.is_empty() && known.reasoning == Some(true) {
        info.reasoning_efforts = known.reasoning_efforts;
    }
    if info.context_window.is_none() {
        info.context_window = known.context_window;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn one(v: serde_json::Value) -> ModelInfo {
        parse_models(&v).into_iter().next().expect("one model")
    }

    fn header_map(value: &str) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(reqwest::header::RETRY_AFTER, value.parse().expect("header value"));
        h
    }

    #[test]
    fn backoff_follows_the_schedule_and_only_ever_rounds_up() {
        // Jitter must never shorten a step: 1s has to mean at least 1s.
        for (attempt, step) in [(1u32, 1000u64), (2, 15_000), (3, 30_000), (4, 60_000)] {
            let ms = backoff_delay(attempt).as_millis() as u64;
            assert!(ms >= step, "attempt {attempt} waited {ms}ms, under its advertised {step}ms");
            assert!(ms <= step + step / 10, "attempt {attempt} waited {ms}ms, more than 10% over {step}ms");
        }
    }

    #[test]
    fn backoff_saturates_at_the_last_step() {
        // An attempt past the end of the table must reuse the final wait rather
        // than index out of bounds. Compared against the schedule, not against
        // a second sample: two calls jitter independently.
        let step = BACKOFF_STEPS[BACKOFF_STEPS.len() - 1].as_millis() as u64;
        let ms = backoff_delay(99).as_millis() as u64;
        assert!(
            ms >= step && ms <= step + step / 10,
            "a runaway attempt count waited {ms}ms, off the final {step}ms step"
        );
    }

    #[test]
    fn every_scheduled_step_is_one_we_are_willing_to_wait() {
        for step in BACKOFF_STEPS {
            assert!(step <= BACKOFF_CAP, "{step:?} exceeds the wait we refuse from a provider");
        }
    }

    #[test]
    fn jitter_stays_within_the_span() {
        for span in [0u64, 1, 500, 30_000] {
            assert!(jitter_ms(span) <= span, "jitter escaped its span of {span}ms");
        }
    }

    #[test]
    fn retry_after_seconds_are_honoured() {
        assert_eq!(retry_after(&header_map("7")), Some(Duration::from_secs(7)));
        assert_eq!(retry_after(&header_map(" 1.5 ")), Some(Duration::from_millis(1500)));
    }

    #[test]
    fn an_unparseable_retry_after_falls_back_to_backoff() {
        assert_eq!(retry_after(&header_map("at some point")), None);
        assert_eq!(retry_after(&header_map("-3")), None);
        assert_eq!(retry_after(&reqwest::header::HeaderMap::new()), None);
    }

    #[test]
    fn retry_after_accepts_http_dates_without_retrying_early() {
        let reset = SystemTime::now() + Duration::from_secs(30);
        let after = httpdate::fmt_http_date(reset);
        let got = retry_after(&header_map(&after)).expect("date is a valid Retry-After");
        assert!(got > Duration::from_secs(28) && got <= Duration::from_secs(30), "{got:?}");
    }

    #[test]
    fn a_bare_openai_listing_still_yields_the_model() {
        let got = one(json!({ "data": [{ "id": "gpt-4o", "object": "model", "owned_by": "openai" }] }));
        assert_eq!(got.id, "gpt-4o");
        assert_eq!(got.context_window, None, "a silent listing must not invent a window");
        assert_eq!(got.reasoning, None, "silence is not the same as 'no reasoning'");
    }

    #[test]
    fn openrouter_style_metadata_is_kept() {
        let got = one(json!({ "data": [{
            "id": "openai/gpt-5",
            "context_length": 400_000,
            "top_provider": { "context_length": 272_000, "max_completion_tokens": 128_000 },
            "supported_parameters": ["tools", "reasoning", "include_reasoning", "max_tokens"],
        }] }));
        assert_eq!(got.context_window, Some(272_000), "the window actually served wins over the headline one");
        assert_eq!(got.reasoning, Some(true));
    }

    #[test]
    fn a_nested_capability_block_is_found() {
        let got = one(json!({ "data": [{
            "id": "gpt-4.1",
            "capabilities": {
                "family": "gpt-4.1",
                "limits": { "max_context_window_tokens": 128_000, "max_output_tokens": 16_384 },
                "supports": { "streaming": true, "tool_calls": true },
            },
        }] }));
        assert_eq!(got.context_window, Some(128_000), "hunting by key beats hard-coding vendor paths");
        assert_eq!(got.reasoning, None);
    }

    #[test]
    fn an_enumerated_parameter_list_without_reasoning_is_a_real_no() {
        let got = one(json!({ "data": [{ "id": "small", "supported_parameters": ["tools", "max_tokens"] }] }));
        assert_eq!(got.reasoning, Some(false), "the provider listed what it takes and reasoning wasn't in it");
    }

    #[test]
    fn advertised_levels_are_captured() {
        let got = one(json!({ "data": [{
            "id": "thinker",
            "supported_reasoning_efforts": ["Low", "medium", "HIGH", "low"],
            "max_model_len": 32_768,
        }] }));
        assert_eq!(got.reasoning, Some(true));
        assert_eq!(got.reasoning_efforts, vec!["low", "medium", "high"], "levels are normalised and de-duplicated");
        assert_eq!(got.context_window, Some(32_768));
    }

    #[test]
    fn an_explicit_false_is_respected_over_a_missing_window() {
        let got = one(json!({ "data": [{ "id": "plain", "supports_reasoning": false }] }));
        assert_eq!(got.reasoning, Some(false));
        assert!(got.reasoning_efforts.is_empty(), "a model that doesn't reason offers no levels");
    }

    #[test]
    fn a_capability_block_names_its_levels_or_says_no() {
        let v = json!({ "data": [
            { "id": "glm", "capabilities": { "reasoning": { "supported": true, "effort": ["low", "high", "max"] } } },
            { "id": "haiku", "capabilities": { "reasoning": {
                "supported": true, "default": { "type": "effort", "value": "medium" }, "effort": ["low", "medium", "xhigh"],
            } } },
            { "id": "embed", "capabilities": { "reasoning": { "supported": false } } },
        ] });
        let got = parse_models(&v);
        assert_eq!(got[0].reasoning, Some(true));
        assert_eq!(got[0].reasoning_efforts, vec!["low", "high", "max"], "exactly the levels announced, nothing invented");
        assert_eq!(got[1].reasoning_efforts, vec!["low", "medium", "xhigh"], "a default is not an extra level");
        assert_eq!(got[2].reasoning, Some(false), "a block that says unsupported is a no, not a yes");
        assert!(got[2].reasoning_efforts.is_empty());
    }

    #[test]
    fn a_silent_listing_is_filled_in_from_the_catalogue_entry_for_the_same_endpoint() {
        let full = json!({
            "zai-coding-plan": { "api": "https://api.z.ai/api/coding/paas/v4", "models": {
                "glm-5.4": { "name": "GLM-5.4", "reasoning": true, "cost": { "input": 1 },
                    "reasoning_options": [{ "type": "effort", "values": ["low", "high", "max"] }],
                    "limit": { "context": 1_000_000, "output": 131_072 } },
                "glm-5.1": { "reasoning": true, "reasoning_options": [{ "type": "toggle" }], "limit": { "context": 202_752 } },
            } },
            "zai": { "api": "https://api.z.ai/api/paas/v4", "models": {
                "glm-5.2": { "reasoning": true, "reasoning_options": [{ "type": "toggle" }, { "type": "effort", "values": ["high", "max"] }] },
            } },
            "elsewhere": { "api": "https://other.test/v1", "models": {
                "glm-5.4": { "reasoning": true, "reasoning_options": [{ "type": "effort", "values": ["minimal"] }] },
            } },
        });
        let cat = trim_catalog(&full);
        assert!(cat["zai-coding-plan"]["models"]["glm-5.4"].get("cost").is_none(), "only what is read is kept");

        let listed = parse_models(&json!({ "data": [{ "id": "glm-5.4" }, { "id": "glm-5.1" }, { "id": "unknown" }, { "id": "glm-5.2" }] }));
        let mut got = listed.clone();
        for m in &mut got {
            assert!(needs_catalog(m));
            fill_from_catalog(m, &cat, "https://api.z.ai/api/coding/paas/v4/");
        }
        assert_eq!(got[0].reasoning, Some(true));
        assert_eq!(got[0].reasoning_efforts, vec!["low", "high", "max"], "the levels the provider documents");
        assert_eq!(got[0].context_window, Some(1_000_000));
        assert_eq!(got[1].reasoning, Some(false), "a thinking toggle is not a reasoning level");
        assert_eq!(got[2], listed[2], "a model the catalogue doesn't know stays as listed");
        assert_eq!(got[3].reasoning_efforts, vec!["high", "max"], "the same vendor's other endpoint fills the gap");

        let mut stranger = listed[0].clone();
        fill_from_catalog(&mut stranger, &cat, "https://not-listed.test/v1");
        assert_eq!(stranger, listed[0], "another endpoint's entry for the same id is not evidence");

        let mut spoke = ModelInfo { id: "glm-5.4".into(), reasoning: Some(true), reasoning_efforts: vec!["high".into()], ..Default::default() };
        fill_from_catalog(&mut spoke, &cat, "https://api.z.ai/api/coding/paas/v4");
        assert_eq!(spoke.reasoning_efforts, vec!["high"], "what the provider itself said wins");
    }

    #[test]
    fn other_list_shapes_and_duplicates_are_handled() {
        let v = json!({ "models": [
            { "id": "a", "max_input_tokens": 8_000 },
            { "id": "a", "max_input_tokens": 99 },
            { "name": "b" },
            { "object": "model" },
        ] });
        let got = parse_models(&v);
        assert_eq!(got.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].context_window, Some(8_000), "the first entry for an id wins");
    }

    #[test]
    fn a_reasoning_level_is_sent_only_when_one_was_chosen() {
        let plain = ChatProvider::new("https://x.test/v1".into(), String::new(), "m".into(), 0.7, None);
        let body = plain.to_openai(&[Msg::text("user", "hi")], &[]);
        assert!(body.get("reasoning_effort").is_none(), "a model with no level chosen must not be sent the field");

        let thinking = ChatProvider::new("https://x.test/v1".into(), String::new(), "m".into(), 0.7, Some("high".into()));
        let body = thinking.to_openai(&[Msg::text("user", "hi")], &[]);
        assert_eq!(body["reasoning_effort"], json!("high"));

        let blank = ChatProvider::new("https://x.test/v1".into(), String::new(), "m".into(), 0.7, Some("  ".into()));
        assert!(blank.reasoning_effort.is_none(), "an empty level is no level at all");
    }

    #[tokio::test]
    async fn a_dropped_connection_before_any_response_is_retried_and_the_turn_survives() {
        // A local endpoint that kills the first connection outright and answers
        // the second with a minimal SSE stream. This is the shape of the
        // transport failure that used to abort a whole turn: the socket closes
        // before a single response byte, so there is no status to branch on
        // and not a byte of output to duplicate.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for (i, stream) in listener.incoming().enumerate() {
                let mut s = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                if i == 0 {
                    // Vanish before answering: the client must see a transport
                    // error, not an HTTP status.
                    drop(s);
                } else {
                    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes());
                    drop(s);
                    break;
                }
            }
        });

        let retries: std::sync::Arc<std::sync::Mutex<Vec<(u16, String)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&retries);
        let provider = ChatProvider::new(format!("http://{addr}"), String::new(), "m".into(), 0.7, None);
        let out = provider
            .chat(
                &[Msg::text("user", "hi")],
                &[],
                |_| {},
                |_| {},
                move |n| seen.lock().expect("lock").push((n.status, n.reason.clone())),
                &AtomicBool::new(false),
            )
            .await
            .expect("turn survives a dropped connection");

        assert_eq!(out.text, "hi");
        let seen = retries.lock().expect("lock");
        assert_eq!(seen.len(), 1, "exactly one retry for the dropped connection");
        assert_eq!(seen[0].0, 0, "a transport failure has no HTTP status");
        assert_eq!(seen[0].1, "connection error");
    }
}
