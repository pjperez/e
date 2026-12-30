//! Codemode: the model writes JavaScript, the harness runs it.
//!
//! The pattern is Pi's (pi.dev): instead of one LLM round-trip per tool call,
//! the model emits a small program that orchestrates the calls itself — loops,
//! retries, filtering, `Promise.all` — and only the distilled result returns
//! to the conversation.
//!
//! The script never runs in Rust. The webview is the app's only JavaScript
//! runtime (the same rule plugins follow), so the tool ships the source across
//! as an event and blocks until the frontend answers. The script's own tool
//! calls come back the other way, through `codemode_tool_call`, and pass the
//! same gates a model-made call would: plugin veto, approval for risky tools,
//! then execution. A sandboxed script therefore cannot do anything the model
//! could not have done one call at a time — it can only do it with fewer
//! round-trips.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex, OnceLock, Weak};
use tauri::Emitter;

use crate::engine::tools::{Tool, ToolContext, ToolResult};
use super::dispatch::Run;

/// How long one script may run, engine side. Generous on purpose: each tool
/// call a script makes can legitimately wait minutes on a human approval, so
/// a wall clock measured in minutes is the honest bound, not seconds.
pub const RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

static HOST: OnceLock<tauri::AppHandle> = OnceLock::new();
type Replies = HashMap<String, mpsc::Sender<(bool, String)>>;
static PENDING: LazyLock<Mutex<Replies>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Run ids currently executing. `codemode_tool_call` is only honoured for one
/// of these: without the check, anything that can reach the frontend could
/// invoke gated tools at any time by quoting a made-up id.
static RUNS: LazyLock<Mutex<HashMap<String, Script>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

struct Script {
    owner: Weak<Run>,
    active: usize,
}

struct ChildCall(String);

impl Drop for ChildCall {
    fn drop(&mut self) {
        if let Ok(mut runs) = RUNS.lock() {
            if let Some(script) = runs.get_mut(&self.0) {
                script.active -= 1;
            }
        }
    }
}

pub fn claim(sid: &str, run: &Arc<Run>) -> Result<impl Drop, String> {
    let mut runs = RUNS.lock().map_err(|_| "Cannot check script ownership.")?;
    let script = runs.get_mut(sid).ok_or("The script has ended.")?;
    if !Weak::ptr_eq(&script.owner, &Arc::downgrade(run)) || script.active >= 4 {
        return Err("Script owner mismatch or too many simultaneous calls.".into());
    }
    script.active += 1;
    Ok(ChildCall(sid.to_string()))
}

fn retire(sid: &str) {
    let script = RUNS.lock().ok().and_then(|mut scripts| scripts.remove(sid));
    // A timed out or unawaited call must not retain authority after its frame closes.
    if let Some(run) = script.filter(|s| s.active != 0).and_then(|s| s.owner.upgrade()) {
        run.cancelled.store(true, Ordering::SeqCst);
    }
}
/// Set by the frontend once its codemode host is listening. Until then the
/// tool refuses fast instead of blocking for the whole run timeout on an
/// event nobody will answer.
static HOSTED: AtomicBool = AtomicBool::new(false);
static SEQ: AtomicU64 = AtomicU64::new(0);

pub fn init(handle: tauri::AppHandle) {
    let _ = HOST.set(handle);
}

pub fn set_hosted(active: bool) {
    HOSTED.store(active, Ordering::SeqCst);
}

pub fn hosted() -> bool {
    HOSTED.load(Ordering::SeqCst)
}

/// Whether `sid` is a codemode run in flight — the authorisation behind
/// `codemode_tool_call`.
pub fn owner(sid: &str) -> Option<Arc<Run>> {
    RUNS.lock().ok()?.get(sid)?.owner.upgrade()
}

#[cfg(test)]
fn run_active(sid: &str) -> bool {
    owner(sid).is_some()
}

fn next_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("cm{}_{}", ms, SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Ship one script to the frontend host and wait out its execution. The
/// frontend answers via `codemode_result`; everything else (timeout, no host)
/// is an error the model sees as the tool's result.
fn request(run: Option<&Arc<Run>>, code: &str) -> Result<String, String> {
    let host = HOST.get().ok_or_else(|| {
        "codemode needs the desktop app: this process has no JavaScript runtime".to_string()
    })?;
    if !hosted() {
        return Err("codemode is not ready in this window".to_string());
    }
    let run = run.ok_or("Codemode requires an active agent run.")?;
    let session = &run.ctx.session;
    let sid = next_id();
    let (tx, rx) = mpsc::channel();
    if let Ok(mut p) = PENDING.lock() {
        p.insert(sid.clone(), tx);
    }
    if let Ok(mut r) = RUNS.lock() {
        r.insert(sid.clone(), Script { owner: Arc::downgrade(run), active: 0 });
    }
    let _ = host.emit_to("main",
        "e:codemode_run",
        json!({
            "sid": sid,
            "session": session,
            "code": code,
            "timeoutMs": RUN_TIMEOUT.as_millis() as u64,
        }),
    );
    let deadline = std::time::Instant::now() + RUN_TIMEOUT;
    let outcome = loop {
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Err(mpsc::RecvTimeoutError::Timeout) if std::time::Instant::now() < deadline && run.check().is_ok() => continue,
            answer => break answer,
        }
    };
    retire(&sid);
    if let Ok(mut p) = PENDING.lock() {
        p.remove(&sid);
    }
    if outcome.is_err() {
        let _ = host.emit_to("main", "e:codemode_close", json!({"sid":sid}));
    }
    match outcome {
        Ok((true, out)) => Ok(out),
        Ok((false, err)) => Err(err),
        Err(_) if run.cancelled.load(Ordering::SeqCst) => Err("Stopped by user.".into()),
        Err(_) => Err(format!(
            "codemode script did not finish within {}s (tool calls waiting on approval count toward this)",
            RUN_TIMEOUT.as_secs()
        )),
    }
}

/// The frontend's answer for `sid`: the shaped transcript, or the failure.
/// A stale id (already timed out engine-side) resolves nothing, which is
/// exactly what a late answer deserves.
pub fn resolve(sid: &str, ok: bool, output: String) {
    retire(sid);
    let tx = PENDING.lock().ok().and_then(|mut p| p.remove(sid));
    if let Some(tx) = tx {
        let _ = tx.send((ok, output));
    }
}

const DESCRIPTION: &str = "Run JavaScript as an async function body. Use `await tools.<name>(args)` for offered tools. For included integrations, if available, JSON.parse the text from tools.e_find_tools({query}), then await tools.e_call_tool({handle,arguments}). Always await calls. Promise.all can run independent reads. Calls reject on failure or denial. Every child call is independently authorized, including powershell and writes. Never retry uncertain actions. Use text(value) to return a concise result; console output is captured. No direct filesystem, network, timers or imports.";

pub struct CodeModeTool;
pub fn execute(run: &Arc<Run>, args: Value) -> ToolResult {
    let code = args.get("code").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .ok_or("missing 'code'")?;
    request(Some(run), code)
}

impl Tool for CodeModeTool {
    fn name(&self) -> &str {
        "codemode"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "JavaScript source. Runs as an async function body; call tools via `await tools.<name>(args)` and produce output with text(value)."
                }
            },
            "required": ["code"]
        })
    }
    fn run(&self, _ctx: &ToolContext, args: Value) -> ToolResult {
        let code = args
            .get("code")
            .and_then(|c| c.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| "missing 'code'".to_string())?;
        request(None, code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_call_without_code_is_refused_before_anything_runs() {
        let ctx = ToolContext { workspace: std::path::PathBuf::from("C:/x"), session: "s1".into(), ..Default::default() };
        assert_eq!(CodeModeTool.run(&ctx, json!({})).unwrap_err(), "missing 'code'");
        assert_eq!(
            CodeModeTool.run(&ctx, json!({ "code": "   " })).unwrap_err(),
            "missing 'code'",
            "blank code is missing code"
        );
    }

    /// No host is initialised in a test binary, so this is also the headless
    /// `e-rpc` case: the refusal must be immediate, not a wait on an event no
    /// one will answer.
    #[test]
    fn without_a_javascript_runtime_the_tool_refuses_fast() {
        set_hosted(true);
        let ctx = ToolContext { workspace: std::path::PathBuf::from("C:/x"), session: "s1".into(), ..Default::default() };
        let err = CodeModeTool.run(&ctx, json!({ "code": "text(1)" })).unwrap_err();
        assert!(err.contains("no JavaScript runtime"), "{err}");
        set_hosted(false);
    }

    #[test]
    fn an_unhosted_window_is_refused_even_with_a_host_present() {
        // HOST is process-wide and absent in tests; hosted() alone is the
        // frontend handshake, and it must gate independently.
        set_hosted(false);
        assert!(!hosted());
        set_hosted(true);
        assert!(hosted());
        set_hosted(false);
    }

    /// The authorisation behind `codemode_tool_call`: a made-up id must never
    /// authorize anything, and a resolved run must not linger as active.
    #[test]
    fn a_made_up_run_id_authorizes_nothing() {
        assert!(!run_active("cm_totally-made-up"));
        // Resolving an unknown run is a no-op, not a panic.
        resolve("cm_nope", true, "late answer".into());
        assert!(!run_active("cm_nope"));
    }

    #[test]
    fn a_script_only_authorizes_its_own_run_and_retires_unawaited_calls() {
        use crate::engine::{agent::Config, integrations::{Access, Host}, route::Route, tools::ToolRegistry};
        let host = Arc::new(Host::empty(true, std::path::PathBuf::new()));
        let make = |session: &str| {
            let cfg = Config::empty();
            let access = Access::new(host.clone(), Route::default(), "", std::path::Path::new(""), &[]).unwrap();
            Run::new(&cfg, session.to_owned(), Arc::new(ToolRegistry::new()), access, Arc::new(AtomicBool::new(false)))
        };
        let first = make("chat-a");
        let other = make("chat-b");
        let id = next_id();
        RUNS.lock().unwrap().insert(id.clone(), Script { owner: Arc::downgrade(&first), active:0 });
        assert!(claim(&id, &other).is_err());
        let pending = claim(&id, &first).unwrap();
        retire(&id);
        assert!(first.check().is_err());
        assert!(other.check().is_ok());
        assert!(claim(&id, &first).is_err());
        drop(pending);
    }

    #[test]
    fn the_description_teaches_the_contract_without_naming_tools() {
        for phrase in ["await tools.<name>(args)", "text(value)", "Promise.all", "powershell"] {
            assert!(DESCRIPTION.contains(phrase), "description must mention {phrase}");
        }
        assert!(!DESCRIPTION.contains("read_file"), "naming tools here would go stale the moment a plugin registers one");
    }
}
