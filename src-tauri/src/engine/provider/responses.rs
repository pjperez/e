//! Stateless OpenAI Responses. The caller owns route authorization; opaque
//! output items are only for replay on that exact route, never for rendering.

use super::{empty_completion, next_chunk, reported_cost, ChatProvider};
use crate::engine::{Completion, Msg, Part, ToolCall};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

const BAD_EVENT: &str = "malformed Responses stream";
const INCOMPLETE: &str = "provider returned an incomplete response";
const BAD_CALL: &str = "provider returned an invalid function call";
const FAILED: &str = "provider reported a Responses failure";
const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;

// Only fixed, local diagnostics can reach the transcript.
type CodecResult<T> = Result<T, &'static str>;

pub(super) fn request(provider: &ChatProvider, msgs: &[Msg], tools: &[Value]) -> CodecResult<Value> {
    let mut input = Vec::new();
    for msg in msgs {
        match msg.role.as_str() {
            "system" | "developer" => {
                let text = msg.plain_text_parts();
                if !text.is_empty() {
                    input.push(json!({"role": msg.role, "content": text}));
                }
            }
            "user" => {
                let mut content = Vec::new();
                for part in &msg.parts {
                    match part {
                        Part::Text(t) if !t.is_empty() => {
                            content.push(json!({"type": "input_text", "text": t}));
                        }
                        Part::ImageData(url) if url.starts_with("data:image/") => {
                            content.push(json!({"type": "input_image", "image_url": url, "detail": "auto"}));
                        }
                        Part::ImageData(_) => return Err("Responses requires inline image data"),
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    let mut user = json!({"role": "user"});
                    user["content"] = Value::Array(content);
                    input.push(user);
                }
            }
            "assistant" => {
                // A Responses turn also carries the ordinary, rendered text
                // and calls. Replay exactly one representation, in wire order.
                let start = input.len();
                for part in &msg.parts {
                    if let Part::ResponseItem(item) = part {
                        output_kind(item)?;
                        input.push(item.clone());
                    }
                }
                if input.len() != start {
                    continue;
                }
                for part in &msg.parts {
                    match part {
                        Part::Text(t) if !t.is_empty() => {
                            input.push(json!({"role": "assistant", "content": t}));
                        }
                        Part::ToolCall(tc) => input.push(json!({
                            "type": "function_call", "call_id": tc.id,
                            "name": tc.name, "arguments": tc.arguments.to_string(),
                        })),
                        _ => {}
                    }
                }
            }
            "tool" => {
                for part in &msg.parts {
                    if let Part::ToolResult { id, content, .. } = part {
                        input.push(json!({
                            "type": "function_call_output", "call_id": id, "output": content,
                        }));
                    }
                }
            }
            _ => {}
        }
    }

    // Don't force Chat's temperature onto reasoning models that reject it.
    let mut body = json!({
        "model": provider.model, "stream": true, "store": false,
        "include": ["reasoning.encrypted_content"],
    });
    body["input"] = Value::Array(input);
    if let Some(effort) = &provider.reasoning_effort {
        body["reasoning"] = json!({"effort": effort});
    }
    if !tools.is_empty() {
        let mut functions = Vec::with_capacity(tools.len());
        for tool in tools {
            let f = &tool["function"];
            if tool["type"] != "function" || f["name"].as_str().is_none_or(|s| s.trim().is_empty()) {
                return Err("Responses supports only local function tools");
            }
            // Unlike Chat, Responses can default schemas to strict, turning
            // optional parameters into required ones.
            let mut def = json!({
                "type": "function", "name": f["name"],
                "strict": f["strict"].as_bool().unwrap_or(false),
            });
            for key in ["description", "parameters"] {
                if let Some(value) = f.get(key) {
                    def[key] = value.clone();
                }
            }
            functions.push(def);
        }
        body["tools"] = Value::Array(functions);
    }
    Ok(body)
}

enum OutputKind {
    Message,
    Reasoning,
    Function,
}

fn output_kind(item: &Value) -> CodecResult<OutputKind> {
    if !item["status"].is_null() && item["status"] != "completed" {
        return Err(INCOMPLETE);
    }
    match item["type"].as_str() {
        Some("message") if item["role"] == "assistant" => Ok(OutputKind::Message),
        Some("reasoning") => Ok(OutputKind::Reasoning),
        Some("function_call") => Ok(OutputKind::Function),
        _ => Err("unsupported Responses output item"),
    }
}

/// Call fragments can be interleaved. The output index orders items, the
/// item id identifies a stream, and only the call id ties a result to a call.
#[derive(Default)]
struct Slot {
    item: Value,
    arguments_done: bool,
    done: bool,
}

impl Slot {
    fn snapshot(&mut self, item: Value, done: bool) -> CodecResult<()> {
        if done {
            output_kind(&item)?;
        } else if !self.item.is_null() || !item.is_object() {
            return Err(BAD_EVENT);
        }
        for key in ["type", "id", "call_id", "name"] {
            if !self.item[key].is_null() && self.item[key] != item[key] {
                return Err(BAD_EVENT);
            }
        }
        if let Some(args) = self.item["arguments"].as_str() {
            if (self.done || self.arguments_done || !args.is_empty()) && item["arguments"] != args {
                return Err(BAD_CALL);
            }
        }
        self.item = item;
        self.done = done;
        Ok(())
    }

    fn arguments(&mut self, event: &Value, done: bool) -> CodecResult<()> {
        if self.done || self.arguments_done {
            return Err(BAD_CALL);
        }
        if self.item.is_null() {
            self.item = json!({"type": "function_call"});
        }
        if self.item["type"] != "function_call" {
            return Err(BAD_CALL);
        }
        for (key, field) in [("id", "item_id"), ("name", "name"), ("call_id", "call_id")] {
            if let Some(value) = event.get(field) {
                if self.item[key].is_null() {
                    self.item[key] = value.clone();
                } else if self.item[key] != *value {
                    return Err(BAD_CALL);
                }
            }
        }
        if self.item["arguments"].is_null() {
            self.item["arguments"] = Value::String(String::new());
        }
        let Value::String(args) = &mut self.item["arguments"] else {
            return Err(BAD_CALL);
        };
        if done {
            let full = event["arguments"].as_str().ok_or(BAD_CALL)?;
            if !args.is_empty() && args != full {
                return Err(BAD_CALL);
            }
            self.arguments_done = true;
            *args = full.to_owned();
        } else {
            args.push_str(event["delta"].as_str().ok_or(BAD_CALL)?);
        }
        Ok(())
    }
}

fn call(item: &Value, request: &Value) -> CodecResult<ToolCall> {
    let id = item["call_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or(BAD_CALL)?;
    let name = item["name"].as_str().ok_or(BAD_CALL)?;
    let tool = request["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|t| t["name"] == name))
        .ok_or("provider requested a function that was not offered")?;
    let arguments: Value = serde_json::from_str(item["arguments"].as_str().ok_or(BAD_CALL)?).map_err(|_| BAD_CALL)?;
    let args = arguments.as_object().ok_or(BAD_CALL)?;
    // Check the registry's required fields and primitive types here. Each
    // host tool remains responsible for validating its own semantics.
    let schema = &tool["parameters"];
    if let Some(required) = schema["required"].as_array() {
        for key in required {
            if !args.contains_key(key.as_str().ok_or(BAD_CALL)?) {
                return Err(BAD_CALL);
            }
        }
    }
    for (key, value) in args {
        let field = &schema["properties"][key];
        let valid = match field["type"].as_str() {
            Some("boolean") => value.is_boolean(),
            Some("integer") => value.is_i64() || value.is_u64(),
            Some("number") => value.is_number(),
            Some("string") => value.is_string(),
            Some("object") => value.is_object(),
            Some("array") => value.is_array(),
            Some("null") => value.is_null(),
            _ => !field.is_null() || schema["additionalProperties"] != false,
        };
        if !valid || field["enum"].as_array().is_some_and(|values| !values.contains(value)) {
            return Err(BAD_CALL);
        }
    }
    Ok(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    })
}

fn complete(mut response: Value, mut slots: BTreeMap<u64, Slot>, request: &Value) -> CodecResult<Completion> {
    if !response.is_object() || response.get("status").is_some_and(|s| s != "completed") {
        return Err(INCOMPLETE);
    }
    // The terminal snapshot is canonical. Gateways that omit it must have
    // completed each individual output item, not just its argument deltas.
    if let Some(output) = response.get_mut("output") {
        let Value::Array(items) = output.take() else {
            return Err(BAD_EVENT);
        };
        if slots.keys().next_back().is_some_and(|i| *i >= items.len() as u64) {
            return Err(INCOMPLETE);
        }
        for (index, item) in items.into_iter().enumerate() {
            slots.entry(index as u64).or_default().snapshot(item, true)?;
        }
    }
    let mut reply = empty_completion();
    for (position, (index, slot)) in slots.into_iter().enumerate() {
        if index != position as u64 || !slot.done {
            return Err(INCOMPLETE);
        }
        let item = slot.item;
        match output_kind(&item)? {
            OutputKind::Message => {
                for part in item["content"].as_array().ok_or(BAD_EVENT)? {
                    let text = match part["type"].as_str() {
                        Some("output_text") => &part["text"],
                        Some("refusal") => &part["refusal"],
                        _ => return Err(BAD_EVENT),
                    };
                    reply.text.push_str(text.as_str().ok_or(BAD_EVENT)?);
                }
            }
            OutputKind::Reasoning => {
                if let Some(summary) = item["summary"].as_array() {
                    for part in summary {
                        if part["type"] == "summary_text" {
                            reply.reasoning.push_str(part["text"].as_str().ok_or(BAD_EVENT)?);
                        }
                    }
                }
            }
            OutputKind::Function => reply.tool_calls.push(call(&item, request)?),
        }
        reply.response_items.push(item);
    }
    if reply.text.is_empty() && reply.tool_calls.is_empty() {
        return Err(INCOMPLETE);
    }
    // A provider echoing a previous call must not dispatch it a second time.
    if !reply.tool_calls.is_empty() {
        let mut ids: HashSet<&str> = request["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["call_id"].as_str())
            .collect();
        if reply.tool_calls.iter().any(|tc| !ids.insert(&tc.id)) {
            return Err(BAD_CALL);
        }
    }
    let usage = &response["usage"];
    reply.usage = (
        usage["input_tokens"].as_u64().unwrap_or(0),
        usage["output_tokens"].as_u64().unwrap_or(0),
    );
    reply.cost = reported_cost(usage);
    Ok(reply)
}

fn event(frame: &[u8]) -> CodecResult<Option<Value>> {
    let mut data = String::new();
    let mut name = None;
    for line in std::str::from_utf8(frame).map_err(|_| BAD_EVENT)?.lines() {
        if let Some(field) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(field.trim_start());
        } else if let Some(field) = line.strip_prefix("event:") {
            name = Some(field.trim());
        }
    }
    if data.is_empty() && name.is_none() {
        return Ok(None); // SSE comments/keepalives
    }
    if data.trim() == "[DONE]" {
        return Err(INCOMPLETE); // Not a substitute for response.completed.
    }
    let mut value: Value = serde_json::from_str(&data).map_err(|_| BAD_EVENT)?;
    if !value.is_object() {
        return Err(BAD_EVENT);
    }
    if let Some(name) = name.filter(|s| !s.is_empty() && *s != "message") {
        if value["type"].is_null() {
            value["type"] = Value::String(name.into());
        } else if value["type"] != name {
            return Err(BAD_EVENT);
        }
    }
    Ok(Some(value))
}

pub(super) async fn read<S, B>(
    stream: &mut S,
    request: &Value,
    on_delta: impl Fn(&str),
    on_reasoning: impl Fn(&str),
    cancelled: &AtomicBool,
) -> Result<Completion, String>
where
    S: futures_util::Stream<Item = reqwest::Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    let mut shown = empty_completion();
    let mut slots = BTreeMap::<u64, Slot>::new();
    let mut frame = Vec::new();
    let mut received = 0;
    let mut last_sequence = None;
    while let Some(chunk) = next_chunk(stream, cancelled).await? {
        let bytes = chunk.as_ref();
        received += bytes.len();
        if received > MAX_STREAM_BYTES {
            return Err("Responses stream too large".into());
        }
        // Buffer bytes until a full SSE event, including split UTF-8 and CRLF.
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if cancelled.load(Ordering::SeqCst) {
                return Ok(shown);
            }
            if frame.len() + line.len() > MAX_EVENT_BYTES {
                return Err("Responses event too large".into());
            }
            frame.extend_from_slice(line);
            if !frame.ends_with(b"\n\n") && !frame.ends_with(b"\n\r\n") {
                continue;
            }
            let parsed = event(&frame)?;
            frame.clear();
            let Some(mut ev) = parsed else { continue };
            if let Some(sequence) = ev.get("sequence_number") {
                let current = sequence.as_u64().ok_or(BAD_EVENT)?;
                if last_sequence.is_some_and(|last| current <= last) {
                    return Err(BAD_EVENT.into());
                }
                last_sequence = Some(current);
            }
            let kind = ev["type"].as_str().ok_or(BAD_EVENT)?;
            let response = &ev["response"];
            if kind == "response.incomplete"
                || response["status"] == "incomplete"
                || !response["incomplete_details"].is_null()
            {
                return Err(INCOMPLETE.into());
            }
            if matches!(
                kind,
                "error" | "response.error" | "response.failed" | "response.cancelled"
            ) || matches!(response["status"].as_str(), Some("failed" | "cancelled"))
                || !ev["error"].is_null()
                || !response["error"].is_null()
            {
                return Err(FAILED.into());
            }
            match kind {
                "response.output_text.delta" | "response.refusal.delta" => {
                    let text = ev["delta"].as_str().ok_or(BAD_EVENT)?;
                    shown.text.push_str(text);
                    on_delta(text);
                }
                "response.reasoning_summary_text.delta" => {
                    let text = ev["delta"].as_str().ok_or(BAD_EVENT)?;
                    shown.reasoning.push_str(text);
                    on_reasoning(text);
                }
                "response.output_item.added" | "response.output_item.done" => {
                    let done = kind == "response.output_item.done";
                    let index = ev["output_index"].as_u64().ok_or(BAD_EVENT)?;
                    slots.entry(index).or_default().snapshot(ev["item"].take(), done)?;
                }
                "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                    let done = kind == "response.function_call_arguments.done";
                    let index = ev["output_index"].as_u64().ok_or(BAD_EVENT)?;
                    slots.entry(index).or_default().arguments(&ev, done)?;
                }
                "response.completed" => {
                    let reply = complete(ev["response"].take(), slots, request)?;
                    if cancelled.load(Ordering::SeqCst) {
                        return Ok(shown);
                    }
                    // Final-only text is valid, but never replay earlier deltas.
                    let text = reply.text.strip_prefix(&shown.text).ok_or(BAD_EVENT)?;
                    let summary = reply.reasoning.strip_prefix(&shown.reasoning).ok_or(BAD_EVENT)?;
                    if !summary.is_empty() {
                        shown.reasoning.push_str(summary);
                        on_reasoning(summary);
                    }
                    if !text.is_empty() && !cancelled.load(Ordering::SeqCst) {
                        shown.text.push_str(text);
                        on_delta(text);
                    }
                    return Ok(if cancelled.load(Ordering::SeqCst) { shown } else { reply });
                }
                _ => {} // Lifecycle metadata and redundant content snapshots.
            }
        }
    }
    if cancelled.load(Ordering::SeqCst) {
        Ok(shown) // Never give the agent unfinished calls or replay state.
    } else {
        Err(INCOMPLETE.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{stream, StreamExt};
    use std::cell::RefCell;
    use std::time::Duration;

    fn provider() -> ChatProvider {
        let mut provider = ChatProvider::with_session(
            "https://example.invalid/v1/".into(),
            String::new(),
            "model".into(),
            0.7,
            Some("high".into()),
            "test".into(),
        );
        provider.responses = true;
        provider
    }

    fn tool() -> Value {
        json!({"type": "function", "function": {
            "name": "read", "description": "Read a file",
            "parameters": {"type": "object", "required": ["path"], "properties": {
                "path": {"type": "string"}, "limit": {"type": "integer"}
            }}
        }})
    }

    fn function(id: &str, path: &str) -> Value {
        json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id,
            "name": "read", "arguments": json!({"path": path}).to_string(), "status": "completed"})
    }

    fn completed(output: &[Value]) -> Value {
        json!({"type": "response.completed", "response": {
            "status": "completed", "output": output,
            "usage": {"input_tokens": 92, "output_tokens": 15, "input_cost": 0.25, "output_cost": 0.5}
        }})
    }

    fn sse(events: &[Value]) -> String {
        events
            .iter()
            .map(|v| format!("event: {}\r\ndata: {v}\r\n\r\n", v["type"].as_str().unwrap()))
            .collect()
    }

    async fn decode(wire: &[u8]) -> Result<Completion, String> {
        let body = request(&provider(), &[], &[tool()]).unwrap();
        let mut chunks = stream::iter([Ok(wire)]);
        read(&mut chunks, &body, |_| {}, |_| {}, &AtomicBool::new(false)).await
    }

    #[test]
    fn stateless_input_preserves_multimodal_and_legacy_turn_order() {
        let history = [
            Msg::text("system", "rules"),
            Msg {
                role: "user".into(),
                parts: vec![
                    Part::Text("before".into()),
                    Part::ImageData("data:image/png;base64,AA==".into()),
                    Part::Text("after".into()),
                ],
            },
            Msg::assistant(vec![
                Part::Reasoning("local".into()),
                Part::Text("checking".into()),
                Part::ToolCall(ToolCall {
                    id: "c".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a"}),
                }),
            ]),
            Msg::tool_result("c", "read", "result".into()),
            Msg::error("local"),
        ];
        let body = request(&provider(), &history, &[tool()]).unwrap();
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(body["tools"][0]["parameters"], tool()["function"]["parameters"]);
        assert_eq!(
            body["input"],
            json!([
                {"role":"system", "content":"rules"},
                {"role":"user", "content":[
                    {"type":"input_text", "text":"before"},
                    {"type":"input_image", "image_url":"data:image/png;base64,AA==", "detail":"auto"},
                    {"type":"input_text", "text":"after"}
                ]},
                {"role":"assistant", "content":"checking"},
                {"type":"function_call", "name":"read", "call_id":"c", "arguments":"{\"path\":\"a\"}"},
                {"type":"function_call_output", "call_id":"c", "output":"result"}
            ])
        );
        assert!(request(&provider(), &[], &[json!({"type":"web_search"})]).is_err());
        let injected = Msg::assistant(vec![Part::ResponseItem(json!({"type":"function_call_output"}))]);
        assert!(request(&provider(), &[injected], &[]).is_err());
    }

    #[tokio::test]
    async fn fragmented_events_replay_opaque_items_once_in_wire_order() {
        let items = vec![
            json!({"type":"reasoning", "id":"rs", "encrypted_content":"opaque",
                "summary":[{"type":"summary_text", "text":"checking"}]}),
            json!({"type":"message", "id":"msg", "role":"assistant", "phase":"commentary",
                "content":[{"type":"output_text", "text":"Héllo", "annotations":[]}]}),
            function("first", "a"),
            function("second", "b"),
        ];
        let mut events = vec![
            json!({"type":"response.reasoning_text.delta", "delta":"not public"}),
            json!({"type":"response.reasoning_summary_text.delta", "delta":"checking"}),
            json!({"type":"response.output_text.delta", "delta":"Hé"}),
            json!({"type":"response.output_text.delta", "delta":"llo"}),
            json!({"type":"response.output_text.done", "text":"Héllo"}),
        ];
        for i in [2, 3] {
            let mut added = items[i].clone();
            added["arguments"] = json!("");
            added["status"] = json!("in_progress");
            events.push(json!({"type":"response.output_item.added", "output_index":i, "item":added}));
            events.push(
                json!({"type":"response.function_call_arguments.delta", "output_index":i,
                "item_id":items[i]["id"], "delta":"{\"path\":"}),
            );
        }
        for i in [3, 2] {
            let args = items[i]["arguments"].as_str().unwrap();
            events.push(
                json!({"type":"response.function_call_arguments.delta", "output_index":i,
                "item_id":items[i]["id"], "delta":args.strip_prefix("{\"path\":").unwrap()}),
            );
            events.push(json!({"type":"response.function_call_arguments.done", "output_index":i,
                "item_id":items[i]["id"], "arguments":args}));
            events.push(json!({"type":"response.output_item.done", "output_index":i, "item":items[i]}));
        }
        events.push(completed(&items));
        let wire = format!(": keepalive\r\n\r\n{}", sse(&events));
        let mut chunks = stream::iter(wire.as_bytes().chunks(1).map(Ok));
        let body = request(&provider(), &[], &[tool()]).unwrap();
        let text = RefCell::new(Vec::new());
        let reasoning = RefCell::new(String::new());
        let reply = read(
            &mut chunks,
            &body,
            |s| text.borrow_mut().push(s.to_owned()),
            |s| reasoning.borrow_mut().push_str(s),
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert_eq!(text.into_inner(), ["Hé", "llo"]);
        assert_eq!(reasoning.into_inner(), "checking");
        assert_eq!(reply.text, "Héllo");
        assert_eq!(reply.usage, (92, 15));
        assert_eq!(reply.cost, Some(0.75));
        assert_eq!(reply.response_items, items);
        assert_eq!(reply.tool_calls[0].id, "first");
        assert_eq!(reply.tool_calls[0].arguments["path"], "a");
        assert_eq!(reply.tool_calls[1].id, "second");
        let mut parts = vec![Part::Text(reply.text), Part::Reasoning(reply.reasoning)];
        parts.extend(reply.tool_calls.into_iter().map(Part::ToolCall));
        parts.extend(reply.response_items.into_iter().map(Part::ResponseItem));
        let history = [
            Msg::assistant(parts),
            Msg::tool_result("first", "read", "one".into()),
            Msg::tool_result("second", "read", "two".into()),
        ];
        let followup = request(&provider(), &history, &[tool()]).unwrap();
        let input = followup["input"].as_array().unwrap();
        assert_eq!(&input[..4], items.as_slice());
        assert_eq!(input.len(), 6);
        assert_eq!(
            input[4],
            json!({"type":"function_call_output","call_id":"first","output":"one"})
        );
        assert_eq!(input[5]["call_id"], "second");
        let mut repeated = stream::iter([Ok(wire.as_bytes())]);
        let echo = read(&mut repeated, &followup, |_| {}, |_| {}, &AtomicBool::new(false)).await;
        assert!(echo.is_err(), "a prior call id must not be dispatched again");
        let chat = provider().to_openai(&history, &[tool()]);
        assert!(!chat.to_string().contains("opaque"));
        assert_eq!(chat["messages"][0]["content"], "Héllo");
        assert_eq!(chat["messages"][0]["tool_calls"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn only_fully_valid_completed_calls_can_leave_the_decoder() {
        for (key, value) in [
            ("arguments", "{"),
            ("arguments", "[]"),
            ("arguments", "null"),
            ("arguments", "{}"),
            ("arguments", "{\"path\":1}"),
            ("call_id", ""),
            ("name", "unoffered"),
            ("status", "in_progress"),
        ] {
            let mut item = function("second", "b");
            item[key] = json!(value);
            let wire = sse(&[completed(&[function("first", "a"), item])]);
            assert!(decode(wire.as_bytes()).await.is_err(), "{key} = {value}");
        }
        let duplicate = sse(&[completed(&[function("same", "a"), function("same", "b")])]);
        assert!(decode(duplicate.as_bytes()).await.is_err());
        let changed = sse(&[
            json!({"type":"response.function_call_arguments.delta", "output_index":0, "delta":"{\"path\":\"a\"}"}),
            completed(&[function("other", "b")]),
        ]);
        assert!(decode(changed.as_bytes()).await.is_err());
        let partial =
            sse(&[json!({"type":"response.output_item.done", "output_index":0, "item":function("one", "a")})]);
        assert!(decode(partial.as_bytes()).await.is_err());
        let terminal = "event: response.completed\ndata: {\"response\":\ndata: {\"status\":\"completed\"}}\n\n";
        let done = decode(format!("{partial}{terminal}").as_bytes()).await.unwrap();
        assert_eq!(done.tool_calls[0].id, "one");
        assert_eq!(done.cost, None);
    }

    #[tokio::test]
    async fn failed_incomplete_and_malformed_events_are_not_replayed_or_disclosed() {
        for ev in [
            json!({"type":"error", "message":"PRIVATE"}),
            json!({"type":"response.failed", "response":{"error":{"message":"PRIVATE"}}}),
            json!({"type":"response.incomplete", "response":{"incomplete_details":{"reason":"PRIVATE"}}}),
            json!({"type":"response.completed", "response":{"status":"incomplete", "output":[function("c", "a")]}}),
            json!({"type":"response.completed", "response":{"error":"PRIVATE", "output":[function("c", "a")]}}),
            completed(&[json!({"type":"web_search_call"})]),
        ] {
            let err = decode(sse(&[ev]).as_bytes()).await.unwrap_err();
            assert!(!err.contains("PRIVATE"));
        }
        for data in ["[DONE]", "{", "{}", "{\"type\":\"response.output_text.delta\"}"] {
            assert!(decode(format!("data: {data}\n\n").as_bytes()).await.is_err());
        }
        let delta = json!({"type":"response.output_text.delta", "sequence_number":1, "delta":"once"});
        let repeated = sse(&[delta.clone(), delta]);
        let mut stream = stream::iter([Ok(repeated.as_bytes())]);
        let shown = RefCell::new(String::new());
        let result = read(
            &mut stream,
            &json!({}),
            |s| shown.borrow_mut().push_str(s),
            |_| {},
            &AtomicBool::new(false),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(shown.into_inner(), "once");
    }

    #[tokio::test]
    async fn stop_drops_a_hung_stream_and_keeps_only_visible_partial_output() {
        let wire = sse(&[
            json!({"type":"response.output_text.delta", "delta":"partial"}),
            json!({"type":"response.output_item.done", "output_index":1, "item":function("one", "a")}),
        ]);
        let mut chunks = stream::iter([Ok(wire.as_bytes())]).chain(stream::pending());
        let body = request(&provider(), &[], &[tool()]).unwrap();
        let cancel = AtomicBool::new(false);
        let stop = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.store(true, Ordering::SeqCst);
        };
        let pending = read(&mut chunks, &body, |_| {}, |_| {}, &cancel);
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(pending, stop) })
            .await
            .unwrap();
        let reply = reply.unwrap();
        assert_eq!(reply.text, "partial");
        assert!(reply.tool_calls.is_empty() && reply.response_items.is_empty());
    }
}
