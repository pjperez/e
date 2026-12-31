//! One trusted project binding per call. The host owns consent, the effect
//! journal, receipt ownership and credential selection. Nothing from a remote
//! tool (including a URL or a task name) can select a destination or operation.

use super::{Binding, Operation};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};

mod evidence;
mod hosted;
mod windows;

#[cfg(test)]
mod tests;

type Reply = Result<Value, String>;
const INVALID: &str = "invalid_arguments";
const SCHEMA: &str = "schema_changed";
const DENIED: &str = "scope_denied";
const STALE: &str = "stale_revision";
const UNKNOWN: &str = "outcome_unknown: Check Azure DevOps before attempting another change.";
const MAX_ID: u64 = i32::MAX as u64;

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
}

pub(super) fn operations() -> Vec<Operation> {
    let id = json!({"type":"integer","minimum":1,"maximum":MAX_ID});
    let sha = json!({"type":"string","pattern":"^[0-9a-f]{40}$"});
    let text = json!({"type":"string","minLength":1,"maxLength":1024});
    let priority = json!({"type":"integer","minimum":1,"maximum":4});
    let job = object(json!({"job_ref":id,"revision":sha}), &["job_ref","revision"]);
    let mut build = object(json!({
        "build_id":id, "build_url":{"type":"string","maxLength":512}
    }), &[]);
    build["oneOf"] = json!([{"required":["build_id"]},{"required":["build_url"]}]);
    let mut failure = build.clone();
    failure["properties"]["attempt"] = id.clone();
    failure["properties"]["step"] = id.clone();
    vec![
        Operation::read("devops", "ado_work_item",
            "Read an item's type, state, priority and revision in the bound project.",
            object(json!({"work_item_id":id}), &["work_item_id"])),
        Operation::read("devops", "ado_my_work",
            "Read up to ten open items assigned to the signed-in user; no titles or identities.",
            object(json!({"limit":{"type":"integer","minimum":1,"maximum":10}}), &["limit"])),
        Operation::read("devops", "ado_pr_summary",
            "Read PR state, source and target revisions and unresolved thread count in the bound repo.",
            object(json!({"pr_id":id}), &["pr_id"])),
        Operation::read("devops", "ado_pr_changes",
            "Count changes for one PR iteration, without file names, diffs or source text.",
            object(json!({"pr_id":id,"iteration":id}), &["pr_id","iteration"])),
        Operation::read("devops", "ado_build_status",
            "Read state and source SHA by build_id or a bound dev.azure.com build_url.", build),
        Operation::read("devops", "ado_build_failure",
            "Read failed steps and diagnostic codes by build_id or build_url. Optional attempt and numeric step order. No log text.",
            failure),
        Operation::write("devops", "ado_comment_work_item",
            "Post one reviewed plain-text comment after checking the item revision. May notify subscribers.",
            object(json!({"work_item_id":id,"revision":id,"text":text}), &["work_item_id","revision","text"])),
        Operation::write("devops", "ado_comment_pr",
            "Post one reviewed general PR thread after checking the active source SHA. May notify subscribers.",
            object(json!({"pr_id":id,"revision":sha,"text":text}), &["pr_id","revision","text"])),
        Operation::write("devops", "ado_update_work_item",
            "Change only item priority (1–4) with a server-side revision test. May notify subscribers.",
            object(json!({"work_item_id":id,"revision":id,"from_priority":priority,"priority":priority}),
                &["work_item_id","revision","from_priority","priority"])),
        Operation::read("windows", "windows_verify_options",
            "Show the approved Windows verification profile locally, without contacting Azure.",
            object(json!({}), &[])),
        Operation::sensitive("windows", "windows_verify_commit",
            "Queue one hosted Windows verification of a published SHA, up to 30 minutes. Local changes excluded; Azure retains logs, cost unknown.",
            object(json!({"pipeline_ref":id,"revision":sha}), &["pipeline_ref","revision"])),
        Operation::read("windows", "windows_job_status",
            "Check a verification run against its expected SHA and reported Windows image.", job.clone()),
        Operation::read("windows", "windows_job_failure",
            "Read structured failed steps for a verification run and expected SHA. No log text.", job.clone()),
        Operation::sensitive("windows", "windows_request_cancel",
            "Request remote cancellation of an approved verification run. A request does not confirm cancellation.", job),
    ]
}

fn positive(n: u64) -> bool {
    (1..=MAX_ID).contains(&n)
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&n| positive(n))
}

fn sha(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            && s.bytes().any(|c| c != b'0')
    })
}

fn project(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.trim() == s && !s.starts_with('.') && !s.ends_with('.')
        && !s.contains("..") && s.bytes().all(|c| c.is_ascii_alphanumeric() || b" ._-".contains(&c))
}

fn repository(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok_and(|id| !id.is_nil() && id.to_string().eq_ignore_ascii_case(s))
}

fn plain_text(v: &Value) -> bool {
    let Some(s) = v.as_str() else { return false };
    if !(1..=1024).contains(&s.len()) || s.trim() != s
        || !s.chars().all(|c| c.is_alphanumeric() || " .,:;!?()'\"-_/\n".contains(c))
        || s.split_whitespace().any(|word| word.len() > 64)
    {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    !["://","bearer ","password","api key","api_key","token:","secret:","private key"]
        .iter().any(|pattern| lower.contains(pattern))
}

fn project_url(b: &Binding) -> String {
    format!("https://dev.azure.com/{}/{}", b.organization, b.project.replace(' ', "%20"))
}

// Parse the original string. A URL parser may normalize traversal or escaped
// segments. Only the integer is used downstream, never the supplied URL.
fn build_id(args: &Value, b: &Binding) -> Option<u64> {
    match (args.get("build_id"), args.get("build_url")) {
        (Some(id), None) => number(id),
        (None, Some(Value::String(url))) if url.len() <= 512 => {
            let prefix = format!("{}/_build/results?buildId=", project_url(b));
            let rest = url.strip_prefix(&prefix)?;
            let digits = rest.strip_suffix("&view=logs")
                .or_else(|| rest.strip_suffix("&view=results")).unwrap_or(rest);
            let id = digits.parse::<u64>().ok()?;
            (positive(id) && id.to_string() == digits).then_some(id)
        }
        _ => None,
    }
}

pub(super) fn check(name: &str, args: &Value, b: &Binding) -> Result<(), String> {
    let org = &b.organization;
    if !(1..=50).contains(&org.len()) || org.starts_with('-') || org.ends_with('-')
        || !org.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        || !project(&b.project) || !repository(&b.repository)
    {
        return Err(DENIED.into());
    }
    if name.starts_with("windows_") && (!positive(b.pipeline) || !positive(b.pipeline_version)
        || !matches!(b.windows_image.as_str(), "windows-2022" | "windows-2025" | "windows-2025-vs2026"))
    {
        return Err("unsupported_windows_binding".into());
    }
    let fields = args.as_object().ok_or(INVALID)?;
    let id = |key: &str| number(&args[key]).is_some();
    let count = fields.len();
    let valid = match name {
        "ado_work_item" => count == 1 && id("work_item_id"),
        "ado_my_work" => count == 1 && number(&args["limit"]).is_some_and(|n| n <= 10),
        "ado_pr_summary" => count == 1 && id("pr_id"),
        "ado_pr_changes" => count == 2 && id("pr_id") && id("iteration"),
        "ado_build_status" => count == 1 && build_id(args, b).is_some(),
        "ado_build_failure" => build_id(args, b).is_some() && fields.keys().all(|key| {
            matches!(key.as_str(), "build_id" | "build_url")
                || (matches!(key.as_str(), "attempt" | "step") && id(key))
        }),
        "ado_comment_work_item" => count == 3 && id("work_item_id") && id("revision") && plain_text(&args["text"]),
        "ado_comment_pr" => count == 3 && id("pr_id") && sha(&args["revision"]).is_some() && plain_text(&args["text"]),
        "ado_update_work_item" => count == 4 && id("work_item_id") && id("revision")
            && number(&args["from_priority"]).is_some_and(|n| n <= 4)
            && number(&args["priority"]).is_some_and(|n| n <= 4)
            && args["priority"] != args["from_priority"],
        "windows_verify_options" => count == 0,
        "windows_verify_commit" => count == 2 && args["pipeline_ref"] == b.pipeline && sha(&args["revision"]).is_some(),
        "windows_job_status" | "windows_job_failure" | "windows_request_cancel" =>
            count == 2 && id("job_ref") && sha(&args["revision"]).is_some(),
        _ => return Err("unsupported".into()),
    };
    valid.then_some(()).ok_or_else(|| INVALID.into())
}

pub(super) fn reviewed(readonly: bool, name: &str, args: &Value) -> bool {
    hosted::reviewed(readonly, name, args)
}

pub(super) async fn execute(
    name: &str, args: &Value, b: &Binding, token: &str, cancelled: &AtomicBool,
) -> Reply {
    Service { b, token, cancelled, wire: Http }.run(name, args).await
}

enum Request {
    Mcp { endpoint: String, readonly: bool, tool: &'static str, arguments: Value },
    Rest { method: Method, url: String, body: Option<Value> },
}

trait Wire {
    async fn send(&self, request: Request, token: &str, cancelled: &AtomicBool) -> Reply;
}

struct Http;

impl Wire for Http {
    async fn send(&self, request: Request, token: &str, cancelled: &AtomicBool) -> Reply {
        match request {
            Request::Mcp { endpoint, readonly, tool, arguments } =>
                super::http_mcp::call(&endpoint, Some(token), readonly, tool, arguments, cancelled).await,
            Request::Rest { method, url, body } =>
                windows::send(method, &url, body, token, cancelled).await,
        }
    }
}

struct Service<'a, T> {
    b: &'a Binding,
    token: &'a str,
    cancelled: &'a AtomicBool,
    wire: T,
}

impl<T: Wire> Service<'_, T> {
    async fn run(&self, name: &str, args: &Value) -> Reply {
        check(name, args, self.b)?;
        if self.cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        if name == "windows_verify_options" {
            return Ok(windows::options(self.b));
        }
        if !(1..=16384).contains(&self.token.len())
            || !self.token.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._~+/=".contains(&c))
        {
            return Err("connection_required".into());
        }
        if args["text"].as_str().is_some_and(|s| s.contains(self.token)) {
            return Err(DENIED.into());
        }
        if name.starts_with("windows_") {
            self.windows(name, args).await
        } else {
            self.hosted(name, args).await
        }
    }

    async fn request(&self, req: Request) -> Reply {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let mutation = match &req {
            Request::Mcp { readonly, .. } => !readonly,
            Request::Rest { method, .. } => method != Method::GET,
        };
        let result = self.wire.send(req, self.token, self.cancelled).await;
        if !mutation && self.cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        result.map_err(|e| match e.as_str() {
            "MCP permission denied" | "scope_denied" => DENIED,
            "MCP reauthentication required" | "reauth_required" => "reauth_required",
            "Incompatible MCP tool or argument schema" | "Unsupported MCP method" => SCHEMA,
            "MCP service throttled" | "rate_limited" => "rate_limited",
            "stale_revision" => STALE,
            _ if mutation => UNKNOWN,
            "cancelled" => "cancelled",
            "not_found" => "not_found",
            "schema_changed" => SCHEMA,
            "MCP response exceeded its limit" | "limit_reached" => "limit_reached",
            _ => "temporarily_unavailable",
        }.into())
    }
}
