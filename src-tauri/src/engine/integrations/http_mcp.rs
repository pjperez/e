//! Request-scoped Streamable HTTP for the two bundled MCP services. Every
//! invocation reconnects: no bearer, negotiated session or catalog is shared
//! between connections, and a response stream has exactly one owner.

use futures_util::{Stream, StreamExt};
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE,
};
use reqwest::{Client, Request, StatusCode};
use serde_json::{json, Value};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;

pub(super) const LEARN: &str = "https://learn.microsoft.com/api/mcp";
const DEVOPS: &str = "https://mcp.dev.azure.com/";
const VERSION: &str = "mcp-protocol-version";
const SESSION: &str = "mcp-session-id";
const STATELESS: &str = "2026-07-28";
const INITIALIZED: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const MAX_BODY: usize = 512 * 1024;
const MAX_PAGES: usize = 8;
const MAX_TOOLS: usize = 256;
const DEADLINE: Duration = Duration::from_secs(30);
const INVALID: &str = "Invalid or incomplete MCP response";
const SCHEMA: &str = "Incompatible MCP tool or argument schema";
const UNSUPPORTED: &str = "Unsupported MCP method";
const DENIED: &str = "MCP destination or operation not allowed";
const TOO_LARGE: &str = "MCP response exceeded its limit";
type Checked<T> = Result<T, &'static str>;

static READS: Semaphore = Semaphore::const_new(4);
static WRITES: Semaphore = Semaphore::const_new(1);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(super) async fn call(
    endpoint: &str,
    bearer: Option<&str>,
    readonly: bool,
    tool: &str,
    arguments: Value,
    cancelled: &AtomicBool,
) -> Result<Value, String> {
    check_stop(cancelled)?;
    let _permit = if readonly { &READS } else { &WRITES }
        .try_acquire()
        .map_err(|_| "MCP service busy")?;
    let mut connection = Connection::new(endpoint, bearer, readonly, tool, arguments, cancelled)?;
    let client = connection.client.clone();
    let result = guarded(
        connection.invoke(|post| send(&client, post)),
        cancelled,
        DEADLINE,
    )
    .await;
    result.map_err(|reason| {
        if !readonly && connection.submitted {
            format!("MCP write outcome unknown; reconcile before retrying ({reason})")
        } else {
            reason.to_owned()
        }
    })
}

fn check_stop(cancelled: &AtomicBool) -> Checked<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err("cancelled");
    }
    Ok(())
}

async fn guarded<T>(
    work: impl Future<Output = Checked<T>>,
    cancelled: &AtomicBool,
    deadline: Duration,
) -> Checked<T> {
    check_stop(cancelled)?;
    tokio::select! {
        biased;
        _ = async {
            while !cancelled.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        } => Err("cancelled"),
        result = tokio::time::timeout(deadline, work) => {
            check_stop(cancelled)?;
            result.map_err(|_| "MCP request timed out")?
        }
    }
}

fn service_headers(
    endpoint: &str,
    bearer: Option<&str>,
    readonly: bool,
    tool: &str,
    args: &Value,
) -> Checked<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    if endpoint == LEARN {
        if bearer.is_some() || !readonly || !super::learn::reviewed(tool, args) {
            return Err(DENIED);
        }
        return Ok(headers);
    }

    // Compare the original string, not a parsed/normalized path that might
    // have lost a userinfo, dot segment, escaped separator or explicit port.
    let org = endpoint.strip_prefix(DEVOPS).ok_or(DENIED)?;
    if !(1..=50).contains(&org.len())
        || org.starts_with('-')
        || org.ends_with('-')
        || !org.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || !super::devops::reviewed(readonly, tool, args)
    {
        return Err(DENIED);
    }
    // Only the Entra broker can establish token provenance and audience.
    let token = bearer.ok_or("Azure DevOps Entra sign-in required")?;
    if token.is_empty()
        || token.len() > 16384
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
    {
        return Err(DENIED);
    }
    let mut authorization =
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| DENIED)?;
    authorization.set_sensitive(true);
    headers.insert(AUTHORIZATION, authorization);
    headers.insert(
        "x-mcp-tools",
        HeaderValue::from_str(tool).map_err(|_| DENIED)?,
    );
    if readonly {
        headers.insert("x-mcp-readonly", HeaderValue::from_static("true"));
    }
    Ok(headers)
}

struct Connection<'a> {
    endpoint: &'a str,
    tool: &'a str,
    arguments: Value,
    client: Client,
    headers: HeaderMap,
    cancelled: &'a AtomicBool,
    submitted: bool,
}

struct Post {
    request: Request,
    id: Option<u64>,
}

struct Reply {
    result: Value,
    session: Option<HeaderValue>,
}

impl<'a> Connection<'a> {
    fn new(
        endpoint: &'a str,
        bearer: Option<&str>,
        readonly: bool,
        tool: &'a str,
        arguments: Value,
        cancelled: &'a AtomicBool,
    ) -> Checked<Self> {
        let headers = service_headers(endpoint, bearer, readonly, tool, &arguments)?;
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| "MCP client unavailable")?;
        Ok(Self {
            endpoint,
            tool,
            arguments,
            client,
            headers,
            cancelled,
            submitted: false,
        })
    }

    fn post(&self, method: &'static str, mut params: Value) -> Checked<Post> {
        check_stop(self.cancelled)?;
        let mut headers = self.headers.clone();
        if headers.get(VERSION).is_some_and(|v| v == STATELESS) {
            headers.insert("mcp-method", HeaderValue::from_static(method));
            if method == "tools/call" {
                headers.insert(
                    "mcp-name",
                    HeaderValue::from_str(self.tool).map_err(|_| DENIED)?,
                );
            }
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": STATELESS,
                "io.modelcontextprotocol/clientInfo": client_info(),
                "io.modelcontextprotocol/clientCapabilities": {}
            });
        }
        let mut body = json!({"jsonrpc":"2.0","method":method,"params":params});
        let id = (method != "notifications/initialized")
            .then(|| NEXT_ID.fetch_add(1, Ordering::Relaxed));
        if let Some(id) = id {
            body["id"] = json!(id);
        }
        let request = self
            .client
            .post(self.endpoint)
            .headers(headers)
            .json(&body)
            .build()
            .map_err(|_| "Invalid MCP request")?;
        if request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .is_none_or(|b| b.len() > 16 * 1024)
        {
            return Err("MCP arguments exceeded their limit");
        }
        Ok(Post { request, id })
    }

    async fn invoke<F, Fut>(&mut self, mut send: F) -> Checked<Value>
    where
        F: FnMut(Post) -> Fut,
        Fut: Future<Output = Checked<Reply>>,
    {
        // A method-not-found on the read-only handshake is the only fallback.
        // Never reconnect or renegotiate after dispatching tools/call.
        let init = self.post(
            "initialize",
            json!({
                "protocolVersion": INITIALIZED[0], "capabilities": {}, "clientInfo": client_info()
            }),
        )?;
        match send(init).await {
            Ok(reply) => {
                let version = reply.result["protocolVersion"].as_str().ok_or(INVALID)?;
                if !INITIALIZED.contains(&version)
                    || !reply.result["capabilities"]["tools"].is_object()
                {
                    return Err("Incompatible MCP server version or capabilities");
                }
                self.headers.insert(
                    VERSION,
                    HeaderValue::from_str(version).map_err(|_| INVALID)?,
                );
                if let Some(session) = reply.session {
                    self.headers.insert(SESSION, session);
                }
                send(self.post("notifications/initialized", json!({}))?).await?;
            }
            Err(UNSUPPORTED) => {
                self.headers
                    .insert(VERSION, HeaderValue::from_static(STATELESS));
            }
            Err(reason) => return Err(reason),
        }

        let mut cursors = Vec::new();
        let mut found = false;
        let mut count = 0;
        loop {
            let params = match cursors.last() {
                Some(cursor) => json!({"cursor":cursor}),
                None => json!({}),
            };
            let page = send(self.post("tools/list", params)?).await?.result;
            let tools = page["tools"].as_array().ok_or(SCHEMA)?;
            count += tools.len();
            if count > MAX_TOOLS {
                return Err(TOO_LARGE);
            }
            for tool in tools {
                if tool["name"].as_str().ok_or(SCHEMA)? == self.tool {
                    if found || !compatible(self.tool, &tool["inputSchema"], &self.arguments) {
                        return Err(SCHEMA);
                    }
                    found = true;
                }
            }
            match page.get("nextCursor") {
                None | Some(Value::Null) => break,
                Some(Value::String(cursor))
                    if !cursor.is_empty()
                        && cursor.len() <= 1024
                        && !cursor.chars().any(char::is_control)
                        && cursors.len() + 1 < MAX_PAGES
                        && !cursors.contains(cursor) =>
                {
                    cursors.push(cursor.clone());
                }
                _ => return Err("Invalid or excessive MCP pagination"),
            }
        }
        if !found {
            return Err(SCHEMA);
        }
        let call = self.post(
            "tools/call",
            json!({"name":self.tool,"arguments":self.arguments}),
        )?;
        check_stop(self.cancelled)?;
        self.submitted = true;
        let reply = send(call).await?;
        check_stop(self.cancelled)?;
        tool_result(reply.result)
    }
}

fn client_info() -> Value {
    json!({"name":"e", "version":env!("CARGO_PKG_VERSION")})
}

fn compatible(name: &str, schema: &Value, args: &Value) -> bool {
    let (Some(properties), Some(required)) = (
        schema["properties"].as_object(),
        schema["required"].as_array(),
    ) else {
        return false;
    };
    if name.starts_with("microsoft_") {
        let key = if name == "microsoft_docs_fetch" {
            "url"
        } else {
            "query"
        };
        if required.as_slice() != [key]
            || properties.iter().any(|(k, v)| {
                k != key
                    && !(name == "microsoft_code_sample_search"
                        && k == "language"
                        && schema_type(v) == Some("string"))
            })
        {
            return false;
        }
    } else if args.get("action").is_some() {
        let action = &schema["properties"]["action"];
        if !required.iter().any(|k| k == "action")
            || (action.get("enum").is_none() && action.get("const").is_none())
        {
            return false;
        }
        if name == "wit_work_item_write" && args["action"] == "update" {
            // A free-form patch operation is not evidence that the server
            // supports the revision precondition on the reviewed update.
            let ops = &schema["properties"]["updates"]["items"]["properties"]["op"]["enum"];
            if !ops.as_array().is_some_and(|ops| {
                ops.iter().any(|v| v == "test") && ops.iter().any(|v| v == "replace")
            }) {
                return false;
            }
        }
    }
    matches_schema(schema, args, 0)
}

fn schema_type(schema: &Value) -> Option<&str> {
    match &schema["type"] {
        Value::String(kind) => Some(kind),
        Value::Array(types) if types.len() == 2 && types.iter().any(|t| t == "null") => {
            types.iter().find(|t| *t != "null")?.as_str()
        }
        _ => None,
    }
}

// This deliberately accepts a small schema subset. A server can constrain
// reviewed arguments further; a new property or enum can never grant access.
fn matches_schema(schema: &Value, value: &Value, depth: usize) -> bool {
    if depth > 6
        || ["$ref", "oneOf", "anyOf", "allOf", "if", "not", "pattern"]
            .iter()
            .any(|&key| schema.get(key).is_some())
        || schema.get("const").is_some_and(|c| c != value)
        || schema
            .get("enum")
            .is_some_and(|e| !e.as_array().is_some_and(|a| a.contains(value)))
    {
        return false;
    }
    let within = |min: &str, max: &str, n: u64| {
        schema
            .get(min)
            .is_none_or(|v| v.as_u64().is_some_and(|lo| lo <= n))
            && schema
                .get(max)
                .is_none_or(|v| v.as_u64().is_some_and(|hi| hi >= n))
    };
    match (schema_type(schema), value) {
        (Some("object"), Value::Object(map)) => {
            schema.get("required").is_none_or(|r| {
                r.as_array().is_some_and(|a| {
                    a.iter()
                        .all(|key| key.as_str().is_some_and(|k| map.contains_key(k)))
                })
            }) && map
                .iter()
                .all(|(key, v)| matches_schema(&schema["properties"][key], v, depth + 1))
        }
        (Some("array"), Value::Array(items)) => {
            within("minItems", "maxItems", items.len() as u64)
                && items
                    .iter()
                    .all(|v| matches_schema(&schema["items"], v, depth + 1))
        }
        (Some("string"), Value::String(s)) => {
            within("minLength", "maxLength", s.chars().count() as u64)
        }
        (Some("number" | "integer"), Value::Number(n)) => {
            n.as_u64().is_some_and(|v| within("minimum", "maximum", v))
        }
        (Some("boolean"), Value::Bool(_)) => true,
        _ => false,
    }
}

async fn send(client: &Client, post: Post) -> Checked<Reply> {
    let version = post.request.headers().get(VERSION).cloned();
    let session = post.request.headers().get(SESSION).cloned();
    let response = client.execute(post.request).await.map_err(|e| {
        if e.is_timeout() {
            "MCP request timed out"
        } else {
            "MCP service unavailable"
        }
    })?;
    let headers = response.headers().clone();
    if let Some(version) = version {
        if headers.get_all(VERSION).iter().any(|v| v != version)
            || headers
                .get_all(SESSION)
                .iter()
                .any(|v| Some(v) != session.as_ref())
        {
            return Err("MCP protocol or session changed unexpectedly");
        }
    }
    receive(
        response.status(),
        &headers,
        response.bytes_stream(),
        post.id,
    )
    .await
}

async fn receive<B: AsRef<[u8]>, E>(
    status: StatusCode,
    headers: &HeaderMap,
    stream: impl Stream<Item = Result<B, E>>,
    id: Option<u64>,
) -> Checked<Reply> {
    match status.as_u16() {
        202 | 204 if id.is_none() => {
            return Ok(Reply {
                result: Value::Null,
                session: None,
            })
        }
        200 if id.is_some() => (),
        300..=399 => return Err("MCP redirect refused"),
        401 => return Err("MCP reauthentication required"),
        403 => return Err("MCP permission denied"),
        404 => return Err("MCP service or session unavailable"),
        429 => return Err("MCP service throttled"),
        _ => return Err("MCP service request failed"),
    }
    let id = id.ok_or(INVALID)?;
    if headers
        .get(reqwest::header::CONTENT_LENGTH)
        .is_some_and(|v| {
            v.to_str()
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .is_none_or(|len| len > MAX_BODY)
        })
    {
        return Err(TOO_LARGE);
    }
    let mut session = headers.get(SESSION).cloned();
    if let Some(value) = &mut session {
        if headers.get_all(SESSION).iter().count() != 1
            || !(1..=256).contains(&value.len())
            || !value.as_bytes().iter().all(u8::is_ascii_graphic)
        {
            return Err(INVALID);
        }
        value.set_sensitive(true);
    }
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or(INVALID)?;
    let mut parts = content_type.split(';');
    let mime = parts.next().unwrap_or_default().trim();
    let sse = mime.eq_ignore_ascii_case("text/event-stream");
    if headers.get_all(CONTENT_TYPE).iter().count() != 1
        || (!sse && !mime.eq_ignore_ascii_case("application/json"))
        || headers
            .get_all(CONTENT_ENCODING)
            .iter()
            .any(|v| v != "identity")
        || parts.any(|p| !p.trim().eq_ignore_ascii_case("charset=utf-8"))
    {
        return Err("Unsupported MCP response encoding");
    }
    let mut total = 0;
    let mut buffer = Vec::new();
    let mut events = Events::default();
    futures_util::pin_mut!(stream);
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|_| "MCP response interrupted")?;
        let bytes = bytes.as_ref();
        if bytes.len() > MAX_BODY - total {
            return Err(TOO_LARGE);
        }
        total += bytes.len();
        if sse {
            if let Some(result) = events.push(bytes, id)? {
                return Ok(Reply { result, session });
            }
        } else {
            buffer.extend_from_slice(bytes);
        }
    }
    if sse {
        return Err(INVALID);
    }
    let result = envelope(&buffer, id)?.ok_or(INVALID)?;
    Ok(Reply { result, session })
}

#[derive(Default)]
struct Events {
    line: Vec<u8>,
    data: Vec<u8>,
    after_cr: bool,
}

impl Events {
    fn push(&mut self, bytes: &[u8], id: u64) -> Checked<Option<Value>> {
        // Decode complete lines only; a chunk boundary can even split a
        // multi-byte code point or the CR and LF in an event separator.
        for &b in bytes {
            let skip = self.after_cr && b == b'\n';
            self.after_cr = b == b'\r';
            if skip {
                continue;
            }
            if !matches!(b, b'\n' | b'\r') {
                self.line.push(b);
                continue;
            }
            let line = std::str::from_utf8(&self.line).map_err(|_| INVALID)?;
            if line.is_empty() && !self.data.is_empty() {
                if let Some(result) = envelope(&self.data, id)? {
                    return Ok(Some(result));
                }
                self.data.clear();
            } else if let Some(data) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data
                    .extend_from_slice(data.strip_prefix(' ').unwrap_or(data).as_bytes());
            }
            self.line.clear();
        }
        Ok(None)
    }
}

fn envelope(bytes: &[u8], id: u64) -> Checked<Option<Value>> {
    let mut msg: Value = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    if msg["jsonrpc"] != "2.0" {
        return Err(INVALID);
    }
    if msg["method"] == "notifications/tools/list_changed" {
        return Err("MCP catalog changed during operation");
    }
    // Progress events and unsolicited requests cannot satisfy a pending call.
    if msg.get("method").is_some() || msg["id"].as_u64() != Some(id) {
        return Ok(None);
    }
    if let Some(error) = msg.get("error") {
        return Err(if error["code"] == -32601 && msg.get("result").is_none() {
            UNSUPPORTED
        } else {
            "MCP server rejected request"
        });
    }
    if !msg["result"].is_object() {
        return Err(INVALID);
    }
    Ok(Some(msg["result"].take()))
}

fn tool_result(mut value: Value) -> Checked<Value> {
    let failed =
        |v: &Value| v.get("error").is_some() || v.get("isError").is_some_and(|flag| flag != false);
    if failed(&value) || failed(&value["structuredContent"]) {
        return Err("MCP tool reported failure");
    }
    let mut result = json!({});
    if let Some(content) = value.get("content") {
        let items = content.as_array().ok_or(INVALID)?;
        if items.len() > 128 {
            return Err(TOO_LARGE);
        }
        let mut text = Vec::new();
        for item in items {
            if item["type"] != "text" || !item["text"].is_string() {
                return Err("Unsupported MCP content");
            }
            text.push(json!({"type":"text","text":item["text"]}));
        }
        if !text.is_empty() {
            result["content"] = Value::Array(text);
        }
    }
    if let Some(data) = value.get_mut("structuredContent") {
        if !data.is_object() {
            return Err(INVALID);
        }
        result["structuredContent"] = data.take();
    }
    if result.get("content").is_none() && result.get("structuredContent").is_none() {
        return Err(INVALID);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::future::{pending, ready};

    const ORG: &str = "https://mcp.dev.azure.com/example";
    const SEARCH: &str = "microsoft_docs_search";
    const ITEM: &str = "wit_work_item";
    const COMMENT: &str = "wit_work_item_comment_write";

    fn item() -> Value {
        json!({"project":"Example","action":"get","id":7,
            "fields":["System.TeamProject","System.WorkItemType","System.State","Microsoft.VSTS.Common.Priority"]})
    }

    fn comment() -> Value {
        json!({"project":"Example","action":"add","workItemId":7,"text":"Approved update."})
    }

    fn search_schema() -> Value {
        json!({"name":SEARCH,"inputSchema":{
            "type":"object","properties":{"query":{"type":"string"}},"required":["query"]
        }})
    }

    fn body(post: &Post) -> Value {
        let json: Value =
            serde_json::from_slice(post.request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(json.get("id").and_then(Value::as_u64), post.id);
        json
    }

    fn reply(result: Value) -> Checked<Reply> {
        Ok(Reply {
            result,
            session: None,
        })
    }

    async fn fragment(status: u16, mime: &'static str, bytes: &[u8]) -> Checked<Reply> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(mime));
        let chunks = stream::iter(bytes.chunks(1).map(Ok::<_, ()>));
        receive(
            StatusCode::from_u16(status).unwrap(),
            &headers,
            chunks,
            Some(9),
        )
        .await
    }

    #[test]
    fn service_identity_and_effect_cannot_be_selected_by_remote_metadata() {
        let query = json!({"query":"Windows"});
        assert!(service_headers(LEARN, Some("fake"), true, SEARCH, &query).is_err());
        assert!(service_headers(LEARN, None, false, SEARCH, &query).is_err());
        assert!(service_headers(LEARN, None, true, "unreviewed", &query).is_err());
        for endpoint in [
            "https://learn.microsoft.com/api/mcp?extra",
            "https://mcp.dev.azure.com.evil.test/org",
            "https://mcp.dev.azure.com@evil.test/org",
            "https://mcp.dev.azure.com/org/../other",
            "https://mcp.dev.azure.com/org%2fother",
            "https://mcp.dev.azure.com/org?key=token",
            "https://mcp.dev.azure.com:443/org",
            "https://mcp.dev.azure.com/org#fragment",
            "http://mcp.dev.azure.com/org",
        ] {
            assert!(service_headers(endpoint, Some("fake"), true, ITEM, &item()).is_err());
        }
        for auth in [None, Some(""), Some("Basic fake"), Some("fake\r\nheader")] {
            assert!(service_headers(ORG, auth, true, ITEM, &item()).is_err());
        }
        let headers = service_headers(ORG, Some("synthetic"), true, ITEM, &item()).unwrap();
        assert!(headers[AUTHORIZATION].is_sensitive());
        assert_eq!(headers["x-mcp-readonly"], "true");
        assert_eq!(headers["x-mcp-tools"], ITEM);
        let mut unreviewed = item();
        unreviewed["action"] = json!("delete");
        assert!(service_headers(ORG, Some("fake"), true, ITEM, &unreviewed).is_err());
        assert!(service_headers(ORG, Some("fake"), true, COMMENT, &comment()).is_err());
        assert!(service_headers(ORG, Some("fake"), false, ITEM, &item()).is_err());
    }

    #[tokio::test]
    async fn fragmented_utf8_multiline_events_ignore_progress_server_requests_and_other_ids() {
        let data = concat!(
            ": heartbeat\r\n\r\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"sampling/createMessage\",\"id\":9}\r\r",
            "data: {\"jsonrpc\":\"2.0\",\"id\":10,\"result\":{}}\n\n",
            "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":9,\r\n",
            "data: \"result\":{\"content\":[{\"type\":\"text\",\"text\":\"Résumé 文档\",\"extra\":1}],\"_meta\":{}}}\r\n\r\n"
        );
        let response = fragment(200, "text/event-stream; charset=UTF-8", data.as_bytes())
            .await
            .unwrap();
        assert_eq!(
            tool_result(response.result).unwrap(),
            json!({"content":[{"type":"text","text":"Résumé 文档"}]})
        );
        assert!(
            fragment(200, "text/event-stream", data.trim_end().as_bytes())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn json_reply_keeps_a_sensitive_session_header_out_of_the_result() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        headers.insert(SESSION, HeaderValue::from_static("synthetic-session"));
        let bytes = r#"{"jsonrpc":"2.0","id":9,"result":{"structuredContent":{"title":"Résumé"}}}"#
            .as_bytes();
        let chunks = stream::iter(bytes.chunks(1).map(Ok::<_, ()>));
        let response = receive(StatusCode::OK, &headers, chunks, Some(9))
            .await
            .unwrap();
        assert!(response.session.unwrap().is_sensitive());
        assert_eq!(
            tool_result(response.result).unwrap(),
            json!({"structuredContent":{"title":"Résumé"}})
        );
        let unsupported =
            br#"{"jsonrpc":"2.0","id":9,"error":{"code":-32601,"message":"ignored"}}"#;
        assert_eq!(
            fragment(200, "application/json", unsupported).await.err(),
            Some(UNSUPPORTED)
        );
    }

    #[tokio::test]
    async fn invalid_envelopes_encodings_and_service_failures_do_not_leak_payloads() {
        for data in [
            json!({"jsonrpc":"2.0","id":"9","result":{}}),
            json!({"jsonrpc":"2.0","id":8,"result":{}}),
            json!({"jsonrpc":"2.0","id":9,"error":{"message":"private-marker"},"result":{}}),
            json!({"jsonrpc":"2.0","id":9,"error":{"code":-32603,"message":"private-marker"}}),
            json!({"id":9,"result":{}}),
        ] {
            let err = fragment(200, "application/json", data.to_string().as_bytes())
                .await
                .err()
                .unwrap();
            assert!(!err.contains("private-marker"));
        }
        for (status, reason) in [
            (302, "redirect"),
            (401, "reauthentication"),
            (403, "permission"),
            (429, "throttled"),
        ] {
            let err = fragment(status, "application/json", b"private-marker")
                .await
                .err()
                .unwrap();
            assert!(err.contains(reason) && !err.contains("private-marker"));
        }
        for flag in [json!(true), json!("false"), Value::Null] {
            let value = json!({"isError":flag,"content":[{"type":"text","text":"private-marker"}]});
            assert!(!tool_result(value).unwrap_err().contains("private-marker"));
        }
        assert!(tool_result(json!({"structuredContent":{"isError":true,"results":[]}})).is_err());
        assert!(tool_result(json!({"content":[{"type":"image","data":"binary"}]})).is_err());
        assert!(fragment(200, "application/json; charset=latin1", b"{}")
            .await
            .is_err());
        assert!(fragment(200, "text/event-stream", b"data: \xff\n\n")
            .await
            .is_err());
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let oversized = stream::iter([Ok::<_, ()>(vec![b' '; MAX_BODY]), Ok(vec![b' '])]);
        assert_eq!(
            receive(StatusCode::OK, &headers, oversized, Some(9))
                .await
                .err(),
            Some(TOO_LARGE)
        );
    }

    #[tokio::test]
    async fn concurrent_learn_sessions_negotiate_and_page_independently() {
        async fn search(session: &'static str, version: &'static str) {
            let stop = AtomicBool::new(false);
            let args = json!({"query":"CreateFileW"});
            let mut transport = Connection::new(LEARN, None, true, SEARCH, args, &stop).unwrap();
            let mut requests = Vec::new();
            let result = transport.invoke(|post| {
                let params = body(&post);
                let headers = post.request.headers();
                assert_eq!(post.request.url().as_str(), LEARN);
                assert!(!headers.contains_key(AUTHORIZATION));
                assert!(!headers.contains_key("x-mcp-tools"));
                if !requests.is_empty() {
                    assert_eq!(headers[SESSION], session);
                    assert_eq!(headers[VERSION], version);
                }
                requests.push(params["method"].as_str().unwrap().to_owned());
                let result = match requests.len() {
                    1 => {
                        assert!(!headers.contains_key(SESSION));
                        Ok(Reply {
                            result: json!({"protocolVersion":version,"capabilities":{"tools":{}}}),
                            session: Some(HeaderValue::from_static(session)),
                        })
                    }
                    2 => {
                        assert_eq!(post.id, None);
                        reply(Value::Null)
                    }
                    3 => reply(json!({"tools":[{"name":"unreviewed"}],"nextCursor":"page-two"})),
                    4 => {
                        assert_eq!(params["params"]["cursor"], "page-two");
                        reply(json!({"tools":[search_schema()]}))
                    }
                    5 => {
                        assert_eq!(params["params"], json!({"name":SEARCH,"arguments":{"query":"CreateFileW"}}));
                        reply(json!({"structuredContent":{"results":[{"title":session}]},"isError":false}))
                    }
                    _ => panic!("Unexpected dispatch"),
                };
                async move {
                    tokio::task::yield_now().await;
                    result
                }
            }).await.unwrap();
            assert_eq!(
                requests,
                [
                    "initialize",
                    "notifications/initialized",
                    "tools/list",
                    "tools/list",
                    "tools/call"
                ]
            );
            assert_eq!(result["structuredContent"]["results"][0]["title"], session);
        }
        tokio::join!(
            search("first", "2025-11-25"),
            search("second", "2025-06-18"),
            search("third", "2025-03-26")
        );
    }

    #[tokio::test]
    async fn stateless_discovery_never_renegotiates_after_ambiguous_write() {
        let stop = AtomicBool::new(false);
        let mut transport =
            Connection::new(ORG, Some("synthetic"), false, COMMENT, comment(), &stop).unwrap();
        let mut methods = Vec::new();
        let result = transport.invoke(|post| {
            let message = body(&post);
            let method = message["method"].as_str().unwrap();
            let headers = post.request.headers();
            assert_eq!(headers[AUTHORIZATION], "Bearer synthetic");
            assert_eq!(headers["x-mcp-tools"], COMMENT);
            assert!(!headers.contains_key("x-mcp-readonly"));
            assert!(!headers.contains_key(SESSION));
            methods.push(method.to_owned());
            if method != "initialize" {
                assert_eq!(headers[VERSION], STATELESS);
                assert_eq!(headers["mcp-method"], method);
            }
            ready(match method {
                "initialize" => Err(UNSUPPORTED),
                "tools/list" => reply(json!({"tools":[{"name":COMMENT,"inputSchema":{
                    "type":"object","required":["action","project","workItemId","text"],
                    "properties":{"action":{"type":"string","enum":["add"]},"project":{"type":"string"},
                                  "workItemId":{"type":"integer"},"text":{"type":"string"}}
                }}]})),
                "tools/call" => {
                    assert_eq!(headers["mcp-name"], COMMENT);
                    assert_eq!(message["params"]["arguments"], comment());
                    Err("MCP response interrupted")
                }
                _ => panic!("Unexpected dispatch"),
            })
        }).await;
        assert!(transport.submitted && result.is_err());
        assert_eq!(methods, ["initialize", "tools/list", "tools/call"]);
    }

    #[test]
    fn schema_checks_include_action_values_and_nested_revision_tests() {
        let args = json!({"project":"Example","action":"update","id":7,
            "updates":[{"op":"test","path":"/rev","value":7},{"op":"replace","path":"/fields/Microsoft.VSTS.Common.Priority","value":2}]});
        let mut schema = json!({"type":"object","required":["action"],"properties":{
            "project":{"type":"string"},"action":{"type":"string","enum":["update"]},
            "id":{"type":"integer"},
            "updates":{"type":"array","items":{"type":"object","properties":{
                "op":{"type":"string","enum":["test","replace"]},"path":{"type":"string"},"value":{"type":"number"}
            }}}
        }});
        assert!(compatible("wit_work_item_write", &schema, &args));
        schema["properties"]["updates"]["items"]["properties"]["op"]["enum"] = json!(["replace"]);
        assert!(!compatible("wit_work_item_write", &schema, &args));
        schema["properties"]["updates"]["items"]["properties"]["op"] = json!({"type":"string"});
        assert!(!compatible("wit_work_item_write", &schema, &args));
        let my_args = json!({"project":"Example","action":"my","top":5,"includeCompleted":false,"type":"assignedtome"});
        let my_schema = json!({"type":"object","required":["action"],"properties":{
            "project":{"type":"string"},"action":{"type":"string","enum":["my"]},
            "top":{"type":"integer"},"type":{"type":"string"},"includeCompleted":{"type":"boolean"}
        }});
        assert!(compatible(ITEM, &my_schema, &my_args));
        let mut schema = json!({"type":"object","required":["action"],"properties":{
            "project":{"type":"string"},"action":{"type":"string","enum":["get"]},
            "id":{"type":"integer"},"fields":{"type":"array","items":{"type":"string"}}
        }});
        assert!(compatible(ITEM, &schema, &item()));
        schema["properties"]["action"]["enum"] = json!(["list"]);
        assert!(!compatible(ITEM, &schema, &item()));
    }

    #[tokio::test]
    async fn drift_replayed_cursors_and_stopping_during_discovery_prevent_dispatch() {
        for scenario in [
            "unknown version",
            "type changed",
            "new required",
            "duplicate",
            "cursor",
            "stop",
        ] {
            let stop = AtomicBool::new(false);
            let args = json!({"query":"Windows"});
            let mut transport = Connection::new(LEARN, None, true, SEARCH, args, &stop).unwrap();
            let result = transport
                .invoke(|post| {
                    let mut schema = search_schema();
                    ready(match body(&post)["method"].as_str().unwrap() {
                        "initialize" if scenario == "unknown version" => reply(
                            json!({"protocolVersion":"2099-01-01","capabilities":{"tools":{}}}),
                        ),
                        "initialize" => Err(UNSUPPORTED),
                        "tools/list" => match scenario {
                            "type changed" => {
                                schema["inputSchema"]["properties"]["query"]["type"] =
                                    json!("number");
                                reply(json!({"tools":[schema]}))
                            }
                            "new required" => {
                                schema["inputSchema"]["required"] = json!(["query", "account"]);
                                reply(json!({"tools":[schema]}))
                            }
                            "duplicate" => reply(json!({"tools":[schema,schema]})),
                            "cursor" => reply(json!({"tools":[],"nextCursor":"same"})),
                            "stop" => {
                                stop.store(true, Ordering::Release);
                                reply(json!({"tools":[schema]}))
                            }
                            _ => panic!("Unexpected page"),
                        },
                        _ => panic!("Must not dispatch"),
                    })
                })
                .await;
            assert!(result.is_err() && !transport.submitted, "{scenario}");
        }
    }

    #[tokio::test]
    async fn a_silent_service_is_interruptible_and_has_a_deadline() {
        let stop = AtomicBool::new(false);
        let timeout = guarded(pending::<Checked<()>>(), &stop, Duration::from_millis(2)).await;
        assert_eq!(timeout, Err("MCP request timed out"));
        let (cancelled, ()) =
            tokio::join!(guarded(pending::<Checked<()>>(), &stop, DEADLINE), async {
                tokio::task::yield_now().await;
                stop.store(true, Ordering::Release);
            });
        assert_eq!(cancelled, Err("cancelled"));
    }
}
