pub mod engine;
mod connections;
mod review;

use engine::agent::{Agent, Config, KeyAction};
use engine::dispatch::Run;
use engine::integrations::{Access, Host};
use engine::route::{Kind, Route, Wire};
use engine::approval;
use engine::plugins;
use engine::skills::SkillStore;
use engine::tools::ToolRegistry;
use engine::{Emitter, Part, RunSummary, ToolCall, COMPACTION_MARKER, KEEP_RECENT, MIN_COMPACT_GAIN};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{Emitter as _, Manager as _};

/// Application state.
///
/// Runs are tracked per session id: each has its own cancellation flag, created
/// fresh when the run starts. A single shared flag used to mean that stopping
/// one chat permanently poisoned every later run, and that one chat's Stop hit
/// whichever chat happened to be running.
struct AppState {
    config: Mutex<Config>,
    config_revision: AtomicU64,
    host: Arc<Host>,
    external_code: AtomicBool,
    /// Shared by every run, so MCP + plugin tools registered once apply to all.
    tools: Arc<ToolRegistry>,
    store: Mutex<engine::sessions::SessionStore>,
    runs: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Compaction happens before a chat's run is registered, but it is a
    /// provider call like any other — retries, backoff waits and all — and it
    /// shows on the same activity strip. It needs its own cancel flag or Stop
    /// has nothing to set while a compaction is backing off.
    compactions: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// One lock per task guarding the creation of its worktree. A task's
    /// checkout is started speculatively as soon as it is opened, so its first
    /// run can arrive while that is still in flight; without a gate the two
    /// would race into a second `git worktree add` on the same path.
    worktree_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Set once the frontend has registered its close handler. Until then the
    /// close button must behave normally: preventing close while nothing can
    /// draw the confirmation would leave the app impossible to quit.
    ui_ready: AtomicBool,
    /// Repeated close events must not consent to interrupting a running chat.
    close_pending: AtomicBool,
}

struct Prepared {
    config: Config,
    access: Access,
    project: engine::agent::ProjectContext,
    history: Vec<engine::Msg>,
    writer: engine::sessions::HistoryWriter,
}

impl AppState {
    fn config(&self) -> Config {
        self.config.lock().map(|c| c.clone()).unwrap_or_else(|e| e.into_inner().clone())
    }

    fn prepare(&self, sid: &str, expected: Option<&connections::Destination>) -> Result<Prepared, String> {
        let mut store = self.store.lock().map_err(|_| "Cannot access sessions.")?;
        let meta = store.session(sid).ok_or("Chat not found.")?;
        let (history, writer) = store.history_writer(sid)?;
        let (_, root) = connections::scope(&store, &meta);
        // Keep the workspace and settings stable until the host is watching
        // this exact route. No lock is held while the agent runs.
        let settings = self.config.lock().map_err(|_| "Cannot open settings.")?;
        let mut config = settings.clone();
        config.protected = self.host.protected;
        let route = match expected {
            Some(target) if meta.route.is_none() && meta.model.is_empty() && history.is_empty() => {
                Route::resolve(&config, &target.model, &target.provider)?
            }
            _ => connections::route(&config, &meta, history.is_empty())?,
        };
        if let Some(target) = expected {
            target.check(&route)?;
        }
        route.apply(&mut config)?;
        config.workspace = store.resolved_workspace(sid);
        let access = Access::new(self.host.clone(), route, &meta.project, &root, &config.disabled_plugins)?;
        drop(settings);
        if meta.route.as_ref() != Some(&access.route) {
            store.set_route(sid, access.route.clone())?;
        }
        Ok(Prepared { config, access, project:store.project_context(sid), history, writer })
    }

    /// The lock covering one task's worktree creation. A poisoned gate is
    /// reused deliberately: it only ever guards a git call, and refusing to
    /// build the worktree because an unrelated thread panicked would leave the
    /// task unusable.
    fn worktree_gate(&self, sid: &str) -> Arc<Mutex<()>> {
        let mut gates = self.worktree_gates.lock().unwrap_or_else(|e| e.into_inner());
        gates.entry(sid.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    fn forget_worktree_gate(&self, sid: &str) {
        if let Ok(mut gates) = self.worktree_gates.lock() {
            gates.remove(sid);
        }
    }

    fn is_running(&self, sid: &str) -> bool {
        self.runs.lock().map(|r| r.contains_key(sid)).unwrap_or(false)
    }

    /// Register a run, returning its cancel flag, or `None` if that session is
    /// already running.
    fn begin_run(&self, sid: &str) -> Option<Arc<AtomicBool>> {
        let mut runs = self.runs.lock().ok()?;
        if runs.contains_key(sid) {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        runs.insert(sid.to_string(), flag.clone());
        Some(flag)
    }

    fn end_run(&self, sid: &str) {
        if let Ok(mut runs) = self.runs.lock() {
            runs.remove(sid);
        }
    }

    fn cancel(&self, sid: &str) -> bool {
        let flag = self.runs.lock().ok().and_then(|r| r.get(sid).cloned());
        let compact = self.compactions.lock().ok().and_then(|c| c.get(sid).cloned());
        let mut hit = false;
        if let Some(f) = flag {
            f.store(true, Ordering::SeqCst);
            hit = true;
        }
        // A chat can be compacting *and* have a run registered (a queued send
        // compacting behind a live run), so stop both rather than either.
        if let Some(f) = compact {
            f.store(true, Ordering::SeqCst);
            hit = true;
        }
        hit
    }

    /// Register a compaction, returning its cancel flag. Unlike a run there is
    /// only ever one per chat, and a second call simply replaces the first.
    fn begin_compaction(&self, sid: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut c) = self.compactions.lock() {
            c.insert(sid.to_string(), flag.clone());
        }
        flag
    }

    fn end_compaction(&self, sid: &str) {
        if let Ok(mut c) = self.compactions.lock() {
            c.remove(sid);
        }
    }

    fn cancel_all(&self) {
        if let Ok(runs) = self.runs.lock() {
            for f in runs.values() {
                f.store(true, Ordering::SeqCst);
            }
        }
        if let Ok(compactions) = self.compactions.lock() {
            for f in compactions.values() {
                f.store(true, Ordering::SeqCst);
            }
        }
    }
}

struct AppEmitter {
    handle: tauri::AppHandle,
    session: String,
    run: Option<(String, Arc<std::sync::atomic::AtomicU64>)>,
}

impl AppEmitter {
    fn for_run(handle: tauri::AppHandle, run: &Run) -> Self {
        Self { handle, session:run.ctx.session.clone(), run:Some((run.id.clone(), run.sequence.clone())) }
    }

    fn send(&self, event: &str, mut data: serde_json::Value) {
        if let Some((id, sequence)) = &self.run {
            data["runId"] = serde_json::json!(id);
            data["sequence"] = serde_json::json!(sequence.fetch_add(1, Ordering::Relaxed));
        }
        let _ = self.handle.emit_to("main", event, data);
    }
}

impl Emitter for AppEmitter {
    fn token(&self, s: &str) {
        self.send("e:token", serde_json::json!({ "sid": self.session, "text": s }));
    }
    fn reasoning(&self, s: &str) {
        self.send("e:reasoning", serde_json::json!({ "sid": self.session, "text": s }));
    }
    fn activity(&self, phase: &str, tool: Option<&str>, step: usize) {
        self.send("e:activity", serde_json::json!({ "sid": self.session, "phase": phase, "tool": tool, "step": step }));
    }
    fn retry(&self, n: &engine::provider::RetryNotice) {
        self.send(
            "e:retry",
            serde_json::json!({
                "sid": self.session,
                "attempt": n.attempt,
                "max": n.max_attempts,
                "delayMs": n.delay.as_millis() as u64,
                "status": n.status,
                "reason": n.reason,
            }),
        );
    }
    fn tool_call(&self, tc: &ToolCall) {
        self.send("e:tool_call", serde_json::json!({ "sid": self.session, "id": tc.id, "name": tc.name, "arguments": tc.arguments.to_string() }));
    }
    fn tool_result(&self, id: &str, name: &str, ok: bool, output: &str) {
        self.send("e:tool_result", serde_json::json!({ "sid": self.session, "id": id, "name": name, "success": ok, "output": output }));
    }
    fn summary(&self, s: &RunSummary) {
        self.send(
            "e:summary",
            serde_json::json!({
                "sid": self.session,
                "steps": s.steps,
                "tools": s.tool_calls,
                "stopped": s.stopped,
                "tokensIn": s.tokens_in,
                "tokensOut": s.tokens_out,
                "contextTokens": s.context_tokens,
                "cost": s.cost,
                "error": s.error,
            }),
        );
    }
    fn message_end(&self) {
        self.send("e:message_end", serde_json::json!({ "sid": self.session }));
    }
    fn done(&self, stopped: bool) {
        self.send("e:done", serde_json::json!({ "sid": self.session, "stopped": stopped }));
    }
    fn error(&self, msg: &str) {
        self.send("e:error", serde_json::json!({ "sid": self.session, "message": msg }));
    }
}

#[derive(Serialize)]
struct Status {
    model: String,
    tools: usize,
    base_url: String,
    ready: bool,
}

#[tauri::command]
fn get_config(state: tauri::State<AppState>) -> Result<serde_json::Value, String> {
    let current = state.config.lock().map_err(|_| "Cannot open settings.")?;
    let mut config = serde_json::to_value(&*current).map_err(|e| e.to_string())?;
    config["revision"] = state.config_revision.load(Ordering::Relaxed).into();
    config["protected_host"] = serde_json::json!(state.host.protected);
    config["key_entry_allowed"] = serde_json::json!(!state.external_code.load(Ordering::SeqCst));
    Ok(config)
}

#[tauri::command(async)]
fn save_config(state: tauri::State<AppState>, config: Config, revision: u64) -> Result<(), String> {
    let mut config = config;
    let mut cur = state.config.lock().map_err(|_| "Cannot open settings.")?;
    // Provider revisions alone cannot detect a stale draft that omits a newer connection.
    if revision != state.config_revision.load(Ordering::Relaxed) {
        return Err("Settings changed while you were editing. Reopen Settings before saving.".into());
    }
    if config.model.is_empty() {
        config.model = cur.model.clone();
        config.provider_id = cur.provider_id.clone();
    }
    config.disabled_plugins = cur.disabled_plugins.clone();
    config.disk = cur.disk.clone();
    config.api_key.clear();
    config.base_url.clear();
    config.models.clear();
    let mut seen = std::collections::HashSet::new();
    for p in &mut config.providers {
        if p.key_action == KeyAction::Replace && state.external_code.load(Ordering::SeqCst) {
            return Err("Restart in protected mode before entering a new credential.".into());
        }
        if !seen.insert(p.id.clone()) {
            return Err("Duplicate provider ID.".into());
        }
        let previous = cur.provider(&p.id);
        if previous.is_some_and(|old| old.mode.revision != p.mode.revision) {
            return Err("A connection changed. Reopen Settings before saving.".into());
        }
        p.prepare_edit(previous)?;
    }
    let mut staged = Vec::new();
    let result = (|| {
        for p in &mut config.providers {
            if p.key_action == KeyAction::Replace {
                let id = p.credential_id();
                engine::credentials::save(&id, &p.api_key)?;
                staged.push(id);
            }
            p.key_action = KeyAction::Keep;
        }
        config.normalize();
        config.save()
    })();
    if let Err(e) = result {
        for id in staged {
            if let Err(cleanup) = engine::credentials::delete(&id) {
                return Err(format!("{e} New credential cleanup failed: {cleanup}"));
            }
        }
        return Err(e);
    }
    let previous = std::mem::replace(&mut *cur, config);
    state.config_revision.fetch_add(1, Ordering::Relaxed);
    state.host.revalidate_routes(&cur);
    let mut obsolete = Vec::new();
    for p in &previous.providers {
        let next = cur.provider(&p.id);
        if next.is_none_or(|n| n.credential_id() != p.credential_id()) {
            obsolete.push(p.credential_id());
        }
    }
    drop(cur);
    for id in obsolete {
        engine::credentials::delete(&id).map_err(|e| format!("Settings saved, but a previous key could not be removed: {e}"))?;
    }
    Ok(())
}

/// Every model on offer, across every enabled provider, tagged with the
/// provider it comes from. One flat catalogue means the picker is the single
/// place a model (and therefore a connection) is chosen.
#[tauri::command]
fn list_models(state: tauri::State<AppState>) -> Vec<engine::agent::ModelChoice> {
    state.config().model_catalog()
}

#[tauri::command(async)]
fn read_attachment(state: tauri::State<'_, AppState>, sid: String, path: String) -> Result<serde_json::Value, String> {
    let (ws, restricted) = {
        let st = state.store.lock().map_err(|_| "Cannot read chat.")?;
        let meta = st.session(&sid).ok_or("Chat not found.")?;
        if meta.route.as_ref().is_some_and(|r| r.review.is_some()) {
            return Err("Attachments are unavailable in a read-only review.".into());
        }
        (st.resolved_workspace(&sid), state.host.protected || meta.route.is_some_and(|r| r.grant.is_some() || r.mode.kind == Kind::Local))
    };
    if restricted {
        let root = std::path::Path::new(&ws);
        let path = engine::browse::restricted_path(root, &path)?;
        let f = engine::browse::read_text(root, &path)?;
        if f.binary { return Err("Binary attachment withheld.".into()); }
        return Ok(serde_json::json!({ "path": f.path, "content": f.text }));
    }
    let p = std::path::Path::new(&path);
    let full = if p.is_absolute() { p.to_path_buf() } else { std::path::PathBuf::from(&ws).join(p) };
    let data = std::fs::read(&full).map_err(|e| format!("{path}: {e}"))?;
    let mut content = String::from_utf8_lossy(&data).to_string();
    if content.len() > 200_000 {
        let mut end = 200_000;
        while end > 0 && !content.is_char_boundary(end) {
            end -= 1;
        }
        content.truncate(end);
        content.push_str("\n… (truncated)");
    }
    Ok(serde_json::json!({ "path": path, "content": content }))
}

#[tauri::command]
fn list_projects(state: tauri::State<AppState>) -> serde_json::Value {
    match state.store.lock() {
        Ok(st) => serde_json::json!({ "projects": st.project_list_json(), "current": st.current_project }),
        Err(_) => serde_json::json!({ "projects": [], "current": "" }),
    }
}

#[tauri::command]
fn new_project(state: tauri::State<AppState>, name: Option<String>, workspace: Option<String>) -> Result<serde_json::Value, String> {
    let mut st = state.store.lock().map_err(|_| "lock")?;
    let meta = st.project_create(&name.unwrap_or_default(), &workspace.unwrap_or_default())?;
    serde_json::to_value(&meta).map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_project(state: tauri::State<AppState>, id: String, name: String) -> Result<bool, String> {
    let mut st = state.store.lock().map_err(|_| "lock")?;
    st.project_rename(&id, &name)
}

#[tauri::command]
fn set_project_workspace(state: tauri::State<AppState>, id: String, workspace: String) -> Result<bool, String> {
    let mut st = state.store.lock().map_err(|_| "lock")?;
    let previous = st.project_workspace(&id);
    let changed = st.project_set_workspace(&id, &workspace)?;
    if changed && std::path::Path::new(&previous) != std::path::Path::new(&st.project_workspace(&id)) {
        state.host.revoke_project(&id);
    }
    Ok(changed)
}

/// Lets the UI warn about an unusable project folder before a tool fails on it.
///
/// A relative path counts as unusable even when it happens to resolve from
/// here: the tools refuse it (see `ToolContext::dir`), so the sidebar has to
/// flag it too rather than showing a folder that looks fine.
#[tauri::command(async)]
fn path_is_dir(path: String) -> bool {
    let p = path.trim();
    !p.is_empty() && std::path::Path::new(p).is_absolute() && std::path::Path::new(p).is_dir()
}

#[tauri::command]
fn default_projects_dir() -> String {
    engine::sessions::default_projects_dir()
}

#[tauri::command(async)]
fn create_project_folder(parent: String, name: String) -> Result<String, String> {
    engine::sessions::create_project_folder(&parent, &name)
}

#[tauri::command]
fn switch_project(state: tauri::State<AppState>, id: String) -> Result<bool, String> {
    let mut st = state.store.lock().map_err(|_| "lock")?;
    st.project_switch(&id)
}

#[tauri::command]
fn set_session_model(state: tauri::State<AppState>, id: String, target: connections::Destination) -> Result<(), String> {
    let cfg = state.config();
    let next = Route::resolve(&cfg, &target.model, &target.provider)?;
    target.check(&next)?;
    let mut store = state.store.lock().map_err(|_| "lock")?;
    if state.is_running(&id) || state.compactions.lock().map_err(|_| "Cannot access active requests.")?.contains_key(&id) {
        return Err("Stop the run before changing models.".into());
    }
    let chat = store.session(&id).ok_or("Chat not found.")?;
    if chat.route.as_ref().is_some_and(|r| r.review.is_some()) {
        return Err("A review is tied to the approved recipient. Start a new chat.".into());
    }
    if !store.get_history(&id)?.is_empty() {
        let previous = connections::route(&cfg, &chat, false)?;
        if previous.review.is_some() || previous.grant.is_some() || previous.mode.kind.copilot()
            || previous.mode.kind == Kind::Azure || previous.mode.wire == Wire::Responses {
            if previous.same_destination(&next) && previous.model == next.model { return Ok(()); }
            return Err("This chat is bound to its original model. Start a new chat to change destinations.".into());
        }
        if !previous.same_destination(&next) {
            return Err("Changing recipients would forward this chat. Start a new chat instead.".into());
        }
    }
    store.set_route(&id, next)
}

/// Plugins visible from this chat's project, with the ones the user switched
/// off already marked — the frontend never has to re-derive that.
#[tauri::command(async)]
fn list_plugins(state: tauri::State<'_, AppState>, workspace: Option<String>) -> Vec<engine::plugins::PluginInfo> {
    if state.host.protected { return Vec::new(); }
    let off = state.config().disabled_plugins;
    plugins::discover(workspace.as_deref())
        .into_iter()
        .map(|mut p| {
            p.enabled = !off.contains(&p.name);
            p
        })
        .collect()
}

#[tauri::command(async)]
fn get_plugin(state: tauri::State<'_, AppState>, name: String, workspace: Option<String>) -> Result<serde_json::Value, String> {
    if state.host.protected { return Err("External plugins are unavailable in protected mode.".into()); }
    // Dropping callbacks cannot undo arbitrary JS already executed in this WebView.
    state.external_code.store(true, Ordering::SeqCst);
    plugins::get_plugin(&name, workspace.as_deref())
        .map(|(info, src)| serde_json::json!({ "manifest": info, "source": src }))
}

/// Turn a plugin on or off. Persisted, because a plugin the user rejected must
/// stay rejected across restarts.
#[tauri::command]
fn set_plugin_enabled(state: tauri::State<AppState>, name: String, enabled: bool) -> Result<(), String> {
    if name.starts_with("included:") && !engine::integrations::included(&name) {
        return Err("Unknown included plugin.".into());
    }
    let mut live = state.config.lock().map_err(|_| "Cannot open settings.")?;
    let was_enabled = !live.disabled_plugins.contains(&name);
    if enabled == was_enabled {
        return Ok(());
    }
    let mut cfg = live.clone();
    cfg.disabled_plugins.retain(|n| n != &name);
    if !enabled {
        cfg.disabled_plugins.push(name.clone());
        cfg.disabled_plugins.sort();
    }
    cfg.save()?;
    *live = cfg;
    if !enabled && engine::integrations::included(&name) {
        state.host.disable_plugin(&name, &live.disabled_plugins);
    }
    Ok(())
}

/// Replace the plugin tool table. Returns what had to be refused (a name that
/// shadows a built-in, a duplicate) so the host can tell the user instead of
/// leaving a tool silently missing.
#[tauri::command]
fn set_plugin_tools(state: tauri::State<AppState>, tools: Vec<engine::plugins::PluginToolDef>) -> Vec<String> {
    if state.host.protected {
        return if tools.is_empty() { vec![] } else { vec!["No external tools in protected mode.".into()] };
    }
    state.tools.set_plugin_tools(tools)
}

#[tauri::command]
fn plugin_tool_result(sid: String, ok: bool, output: String) {
    plugins::resolve(&sid, ok, output);
}

/// The host says whether any plugin watches tool calls. While none does, the
/// engine skips the veto round-trip entirely.
#[tauri::command]
fn set_plugin_veto(active: bool) {
    plugins::set_veto_active(active);
}

#[tauri::command]
fn plugin_veto_result(id: String, reason: Option<String>) {
    plugins::veto_resolve(&id, reason);
}

/// One tool call made from inside a codemode script. Authorised only for a
/// run actually in flight, and gated exactly like a call the model made
/// itself: plugin veto, then approval for risky tools, then execution. A
/// refusal is a result (`ok: false`), not an error, so the script's promise
/// rejects with the reason instead of the round-trip collapsing.
#[tauri::command]
async fn codemode_tool_call(
    app: tauri::AppHandle,
    sid: String,
    session: String,
    call_id: String,
    name: String,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let run = engine::codemode::owner(&sid).filter(|r| r.ctx.session == session)
        .ok_or("No such Codemode run for this chat.")?;
    let tc = ToolCall { id:format!("{sid}-{call_id}"), name, arguments };
    let events = AppEmitter::for_run(app, &run);
    let shown = run.access.display(&tc);
    events.tool_call(&shown);
    let (ok, output) = tauri::async_runtime::spawn_blocking(move || {
        tauri::async_runtime::block_on(run.invoke(tc, Some(sid)))
    }).await.map_err(|_| "Codemode worker stopped.")?;
    events.tool_result(&shown.id, &shown.name, ok, &output);
    Ok(serde_json::json!({ "ok": ok, "output": output }))
}

/// Whether this machine can spawn MXC process containers — what Settings
/// shows next to the sandbox toggle, so "off because unsupported" is visible
/// rather than mysterious.
#[tauri::command(async)]
fn sandbox_available() -> bool {
    engine::mxc::available()
}

#[tauri::command(async)]
fn copilot_installed() -> bool {
    engine::copilot::installed()
}

/// The frontend's answer to `e:codemode_run`: the run's shaped output.
#[tauri::command]
fn codemode_result(sid: String, ok: bool, output: String) {
    engine::codemode::resolve(&sid, ok, output);
}

/// The frontend announces its codemode host at boot, so the tool can refuse
/// fast in windows (and processes) that cannot run scripts at all.
#[tauri::command]
fn set_codemode_active(active: bool) {
    engine::codemode::set_hosted(active);
}

#[tauri::command]
fn list_mcp_servers() -> Vec<engine::mcp::McpStatus> {
    engine::mcp::status()
}

/// Re-scan every extension surface. MCP servers are restarted here; plugins
/// and skills are re-read by the frontend, which owns their runtime.
#[tauri::command(async)]
fn reload_extensions(state: tauri::State<'_, AppState>, workspace: Option<String>) {
    if !state.host.protected { engine::mcp::load(state.tools.clone(), workspace); }
}

#[tauri::command]
fn approval_resolve(id: String, approved: bool) {
    approval::resolve(&id, approved);
}

#[tauri::command]
fn project_remove(state: tauri::State<AppState>, id: String) -> Result<bool, String> {
    let mut st = state.store.lock().map_err(|_| "lock")?;
    let removed = st.project_remove(&id)?;
    if removed { state.host.revoke_project(&id); }
    Ok(removed)
}

#[tauri::command(async)]
fn workspace_snapshot(state: tauri::State<'_, AppState>, id: String) -> Result<bool, String> {
    let ws = state.store.lock().map_err(|_| "lock")?.resolved_workspace(&id);
    if ws.is_empty() {
        return Ok(false);
    }
    // Use git if available, otherwise skip
    let out = engine::quiet_command("git")
        .args(["stash", "create"])
        .current_dir(&ws)
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !sha.is_empty() {
                let _ = engine::quiet_command("git")
                    .args(["stash", "store", "-m", &format!("e-snapshot-{id}"), &sha])
                    .current_dir(&ws)
                    .output();
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[tauri::command(async)]
fn workspace_revert(state: tauri::State<'_, AppState>, id: String) -> Result<bool, String> {
    let target = || {
        let store = state.store.lock().map_err(|_| "Cannot access the active chat.")?;
        let chat = store.session(&id).ok_or("Chat not found.")?;
        if state.host.protected || store.current != id || state.is_running(&id)
            || chat.route.as_ref().is_none_or(|r| r.grant.is_some() || r.review.is_some() || r.mode.kind == Kind::Local)
        {
            return Err("Select a stopped, writable chat first.");
        }
        let ws = store.resolved_workspace(&id);
        if !std::path::Path::new(&ws).is_absolute() {
            return Err("Choose a project folder first.");
        }
        Ok(ws)
    };
    let ws = target()?;
    approval::confirm(
        &format!("Discard ALL unstaged changes to tracked files in this folder?\n\n{ws}\n\nThis includes edits you or other chats made before or after this run. This cannot be undone. Staged changes, untracked files and remote actions are not affected."),
        &AtomicBool::new(false),
    )?;
    if target()? != ws {
        return Err("The chat folder changed. No files were discarded.".into());
    }
    let out = engine::quiet_command("git")
        .args(["restore", "--worktree", "--", "."])
        .current_dir(&ws)
        .output()
        .map_err(|e| format!("Could not run Git: {e}"))?;
    if !out.status.success() {
        return Err("Git could not restore the working files. Check the working tree.".into());
    }
    Ok(true)
}

/// Byte-safe substring around a match: slicing a UTF-8 string at arbitrary
/// byte offsets panics, which used to crash search on any non-ASCII message.
fn snippet_around(text: &str, pos: usize, len: usize) -> String {
    let mut start = pos.saturating_sub(40);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (pos + len + 80).min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    if end < start {
        return String::new();
    }
    text[start..end].to_string()
}

#[tauri::command(async)]
fn search_sessions(state: tauri::State<'_, AppState>, query: String) -> Result<serde_json::Value, String> {
    let st = state.store.lock().map_err(|_| "lock")?;
    let q = query.trim().to_lowercase();
    let mut results: Vec<serde_json::Value> = Vec::new();
    if q.is_empty() {
        return Ok(serde_json::json!({ "results": results }));
    }
    for meta in &st.sessions {
        if !state.host.protected && meta.route.as_ref().is_some_and(|r| r.grant.is_some()) {
            continue;
        }
        if meta.name.to_lowercase().contains(&q) {
            results.push(serde_json::json!({ "session_id": meta.id, "session_name": meta.name, "snippet": meta.name, "project": meta.project }));
            continue;
        }
        for m in &st.get_history(&meta.id)? {
            if m.role == "system" {
                continue;
            }
            let text = m.plain_text_parts();
            let text = text.strip_prefix(engine::COMPACTION_MARKER).map(str::to_string).unwrap_or(text);
            let lower = text.to_lowercase();
            if let Some(pos) = lower.find(&q) {
                results.push(serde_json::json!({
                    "session_id": meta.id,
                    "session_name": meta.name,
                    "snippet": snippet_around(&text, pos, q.len()),
                    "role": m.role,
                    "project": meta.project
                }));
                break; // one match per session is enough
            }
        }
    }
    Ok(serde_json::json!({ "results": results }))
}

#[tauri::command(async)]
fn list_skills(workspace: Option<String>) -> Vec<engine::skills::SkillMeta> {
    SkillStore::for_workspace(&workspace.unwrap_or_default()).list()
}

#[tauri::command(async)]
fn get_skill(name: String, workspace: Option<String>) -> Result<String, String> {
    SkillStore::for_workspace(&workspace.unwrap_or_default())
        .get(&name)
        .ok_or_else(|| format!("skill '{name}' not found"))
}

#[tauri::command]
fn list_sessions(state: tauri::State<AppState>) -> serde_json::Value {
    let running: Vec<String> = state.runs.lock().map(|r| r.keys().cloned().collect()).unwrap_or_default();
    match state.store.lock() {
        Ok(st) => serde_json::json!({ "sessions": st.session_list_json(), "current": st.current, "running": running }),
        Err(_) => serde_json::json!({ "sessions": [], "current": "", "running": running }),
    }
}

/// Session ids with a run in flight. The UI asks for this on startup and after
/// switching chats so it can show the right state instead of guessing.
#[tauri::command]
fn running_sessions(state: tauri::State<AppState>) -> Vec<String> {
    state.runs.lock().map(|r| r.keys().cloned().collect()).unwrap_or_default()
}

/// Session commands write the index and history files, and closing one starts
/// the cleanup of a task's worktree. That is all disk work, so it is kept off
/// the main thread: a command without `async` runs on the UI thread, where any
/// wait — a slow disk, a network share, git — freezes the whole window.
#[tauri::command(async)]
fn new_session(app: tauri::AppHandle, state: tauri::State<'_, AppState>, name: Option<String>, workspace: Option<String>, model: Option<String>, provider: Option<String>, project: Option<String>) -> Result<serde_json::Value, String> {
    // Resolve the provider up front so a chat started on a model from a
    // non-default provider keeps that connection on its first run.
    let model = model.unwrap_or_default();
    let cfg = state.config();
    let provider = provider.unwrap_or_default();
    let route = if model.is_empty() { None } else { Some(Route::resolve(&cfg, &model, &provider)?) };
    let mut st = state.store.lock().map_err(|_| "lock")?;
    // Chats are created inside the current project, so aim it at the folder the
    // user clicked "+" on rather than wherever they happened to be last.
    if let Some(p) = project.filter(|p| !p.trim().is_empty()) {
        if !st.project_switch(p.trim())? { return Err("Project not found.".into()); }
    }
    // The worktree is only *promised* here. Checking out a copy of the project
    // takes seconds on a large repository, and doing it before returning is
    // what made opening a task look like the app had hung. The build starts in
    // the background instead, so it is usually finished by the time the first
    // message is sent, and the first run waits for it if it is not.
    let mut meta = st.create(
        &name.unwrap_or_default(),
        &workspace.unwrap_or_default(),
        &model,
        &provider,
        cfg.task_worktrees,
    )?;
    if let Some(route) = route {
        st.set_route(&meta.id, route.clone())?;
        meta.route = Some(route);
    }
    drop(st);
    if meta.worktree_pending {
        start_task_worktree(&app, &meta.id);
    }
    serde_json::to_value(&meta).map_err(|e| e.to_string())
}

struct TaskWorktree {
    workspace: String,
    base: String,
    branch: String,
}

fn worktrees_root() -> std::path::PathBuf {
    dirs::home_dir().unwrap_or_default().join(".e").join("worktrees")
}

/// Create a worktree only when the selected project folder belongs to a Git
/// repository. Non-Git projects continue to use their own folder directly.
fn create_task_worktree(base: &str, session_id: &str) -> Result<Option<TaskWorktree>, String> {
    create_task_worktree_in(base, session_id, &worktrees_root())
}

fn create_task_worktree_in(
    base: &str,
    session_id: &str,
    root: &std::path::Path,
) -> Result<Option<TaskWorktree>, String> {
    let base_path = std::path::Path::new(base);
    if !base_path.is_dir() || engine::sessions::is_scratch(base) {
        return Ok(None);
    }
    let repo = engine::quiet_command("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(base_path)
        .output()
        .map_err(|e| format!("could not start git while creating the task worktree: {e}"))?;
    if !repo.status.success() {
        return Ok(None);
    }
    let repo = String::from_utf8_lossy(&repo.stdout).trim().to_string();
    if repo.is_empty() {
        return Ok(None);
    }

    std::fs::create_dir_all(root)
        .map_err(|e| format!("could not create the worktree folder '{}': {e}", root.display()))?;
    let path = root.join(session_id);
    if path.exists() {
        return Err(format!("task worktree already exists: {}", path.display()));
    }
    let branch = format!("e/{session_id}");
    let out = engine::quiet_command("git")
        .args(["worktree", "add", "-b", &branch])
        .arg(&path)
        .arg("HEAD")
        .current_dir(&repo)
        .output()
        .map_err(|e| format!("could not start git while creating the task worktree: {e}"))?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let _ = std::fs::remove_dir_all(&path);
        return Err(format!(
            "could not create a Git worktree for this task{}",
            if detail.is_empty() { String::new() } else { format!(": {detail}") }
        ));
    }
    Ok(Some(TaskWorktree {
        workspace: path.to_string_lossy().to_string(),
        base: repo,
        branch,
    }))
}

fn task_has_pending_worktree(state: &AppState, id: &str) -> Result<bool, String> {
    let Some(meta) = state.store.lock().map_err(|_| "lock")?.session(id) else {
        return Ok(false);
    };
    Ok(meta.worktree_pending && !meta.managed_worktree)
}

fn prepare_task_worktree(app: &tauri::AppHandle, id: &str) -> Result<(), String> {
    let state = app.state::<AppState>();
    let gate = state.worktree_gate(id);
    let _building = gate.lock().unwrap_or_else(|e| e.into_inner());
    prepare_task_worktree_locked(app, &state, id)
}

/// Provision while the caller holds this task's worktree gate.
fn prepare_task_worktree_locked(
    app: &tauri::AppHandle,
    state: &AppState,
    id: &str,
) -> Result<(), String> {
    // Every decision is made under the gate. That includes turning worktrees
    // off: a caller must never fall through to the base checkout while an older
    // provisioning attempt is still changing this task's workspace.
    if !task_has_pending_worktree(state, id)? {
        return Ok(());
    }
    if !state.config().task_worktrees {
        state.store.lock().map_err(|_| "lock")?.set_worktree_pending(id, false)?;
        let _ = app.emit("e:sessions_changed", serde_json::json!({ "sid": id }));
        return Ok(());
    }
    let _ = app.emit(
        "e:worktree_status",
        serde_json::json!({
            "sid": id,
            "phase": "preparing",
            "message": "Preparing task worktree..."
        }),
    );
    let meta = state.store.lock().map_err(|_| "lock")?.session(id);
    let result = match meta {
        Some(meta) => provision_session_worktree(state, meta).map(|_| ()),
        None => Ok(()),
    };
    match result {
        Ok(()) => {
            let _ = app.emit(
                "e:worktree_status",
                serde_json::json!({
                    "sid": id,
                    "phase": "ready",
                    "message": "Task worktree ready."
                }),
            );
            let _ = app.emit("e:sessions_changed", serde_json::json!({ "sid": id }));
            Ok(())
        }
        Err(error) => {
            let _ = app.emit(
                "e:worktree_status",
                serde_json::json!({
                    "sid": id,
                    "phase": "error",
                    "message": format!("Worktree setup failed: {error}")
                }),
            );
            Err(error)
        }
    }
}

/// Start a task's checkout in the background as soon as it is opened.
///
/// Nothing waits on this: the point is that the worktree is usually ready by
/// the time the user has finished typing their first message, while the click
/// that opened the task returns immediately either way. Progress and failures
/// are emitted into that task's activity strip.
fn start_task_worktree(app: &tauri::AppHandle, id: &str) {
    let app = app.clone();
    let id = id.to_string();
    let _ = std::thread::Builder::new().name(format!("e-worktree-{id}")).spawn(move || {
        match prepare_task_worktree(&app, &id) {
            Ok(()) => {}
            Err(e) => eprintln!("e: could not prepare a worktree for task {id}: {e}"),
        }
    });
}

fn provision_session_worktree(
    state: &AppState,
    meta: engine::sessions::SessionMeta,
) -> Result<engine::sessions::SessionMeta, String> {
    match create_task_worktree(&meta.workspace, &meta.id) {
        Ok(Some(worktree)) => {
            let mut managed = meta.clone();
            managed.workspace = worktree.workspace.clone();
            managed.managed_worktree = true;
            managed.worktree_base = worktree.base.clone();
            managed.worktree_branch = worktree.branch.clone();
            let saved = state.store.lock().map_err(|_| "lock".to_string()).and_then(|mut store| {
                store.set_managed_worktree(
                    &meta.id,
                    &worktree.workspace,
                    &worktree.base,
                    &worktree.branch,
                )?
                .ok_or_else(|| "task disappeared while its worktree was being created".to_string())
            });
            if saved.is_err() {
                let _ = remove_task_worktree(&managed);
            }
            saved
        }
        // Not a Git project, so this task simply works in the project folder.
        // Settled for good: there is nothing to retry on the next run.
        Ok(None) => {
            let mut settled = meta.clone();
            settled.worktree_pending = false;
            state.store.lock().map_err(|_| "lock")?.set_worktree_pending(&meta.id, false)?;
            Ok(settled)
        }
        // The task keeps its promise of a worktree and stays pending: the run
        // that triggered this is refused rather than quietly redirected into
        // the user's own checkout.
        Err(e) => Err(e),
    }
}

fn remove_task_worktree(meta: &engine::sessions::SessionMeta) -> Result<(), String> {
    remove_task_worktree_in(meta, &worktrees_root())
}

fn remove_task_worktree_in(
    meta: &engine::sessions::SessionMeta,
    root: &std::path::Path,
) -> Result<(), String> {
    if !meta.managed_worktree {
        return Ok(());
    }
    let path = std::path::PathBuf::from(&meta.workspace);
    let expected = root.join(&meta.id);
    if path != expected {
        return Err(format!(
            "refusing to delete a worktree whose path does not match its task id (expected '{}', got '{}')",
            expected.display(),
            path.display()
        ));
    }
    let base = std::path::Path::new(&meta.worktree_base);
    if path.exists() {
        if !base.is_dir() {
            std::fs::remove_dir_all(&path)
                .map_err(|e| format!("could not delete task worktree '{}': {e}", path.display()))?;
        } else {
            let out = engine::quiet_command("git")
                .args(["worktree", "remove", "--force"])
                .arg(&path)
                .current_dir(base)
                .output()
                .map_err(|e| format!("could not start git while deleting the task worktree: {e}"))?;
            if !out.status.success() {
                let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(format!(
                    "could not delete task worktree '{}'{}",
                    path.display(),
                    if detail.is_empty() { String::new() } else { format!(": {detail}") }
                ));
            }
        }
    } else if base.is_dir() {
        let _ = engine::quiet_command("git")
            .args(["worktree", "prune"])
            .current_dir(base)
            .output();
    }
    if base.is_dir() && !meta.worktree_branch.is_empty() {
        let _ = engine::quiet_command("git")
            .args(["branch", "-D", &meta.worktree_branch])
            .current_dir(base)
            .output();
    }
    Ok(())
}

/// Drop the snapshot stashes `workspace_snapshot` left in the user's own
/// repository for a chat.
///
/// Nothing else ever reclaims them, so without this every snapshot a chat took
/// stays in `git stash list` forever — in the user's real project, long after
/// the chat is gone. Dropping renumbers the remaining entries, so remove them
/// highest-index first.
fn drop_snapshot_stashes(ws: &str, id: &str) {
    let ws = ws.trim();
    if ws.is_empty() || !std::path::Path::new(ws).is_dir() {
        return;
    }
    let tag = format!("e-snapshot-{id}");
    let Ok(out) = engine::quiet_command("git")
        .args(["stash", "list", "--format=%gd %gs"])
        .current_dir(ws)
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let mut refs: Vec<&str> = listing
        .lines()
        // Match the whole tag at the end, so chat `s1` cannot claim `s12`'s.
        .filter(|l| l.trim_end().ends_with(&tag))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    refs.reverse();
    for r in refs {
        let _ = engine::quiet_command("git")
            .args(["stash", "drop", r])
            .current_dir(ws)
            .output();
    }
}

#[tauri::command(async)]
fn delete_session(state: tauri::State<'_, AppState>, id: String, worktree: Option<String>) -> Result<(), String> {
    // Wait for speculative provisioning before removing the task. Otherwise
    // its worker can publish a terminal status after the frontend has deleted
    // the chat, or attach a worktree that cleanup never learned about.
    let gate = state.worktree_gate(&id);
    let provisioning = gate.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = state.store.lock().map_err(|_| "Cannot open the chat list.")?;
    let meta = store.session(&id).ok_or("Chat not found.")?;
    if state.is_running(&id) || state.compactions.lock().map_err(|_| "Cannot access active requests.")?.contains_key(&id) {
        return Err("Stop this chat before deleting it.".into());
    }
    meta.check_delete_target(worktree.as_deref())?;
    if meta.route.as_ref().is_some_and(|route| route.mode.kind.copilot()) && engine::copilot::has_session(&id) {
        engine::copilot::delete_session(&id)?;
    }
    store.remove(&id)?;
    drop(store);
    engine::jobs::stop_session(&id);
    state.forget_worktree_gate(&id);
    drop(provisioning);
    // Everything left is disk work — killing terminals waits on the children,
    // and `git worktree remove` on a large task is seconds of I/O — so it
    // happens on its own thread. A crash mid-clean leaves the worktree behind;
    // the sweep on the next start collects it.
    std::thread::Builder::new()
        .name(format!("e-close-{id}"))
        .spawn(move || {
            engine::pty::kill_session(&id);
            drop_snapshot_stashes(&meta.workspace, &id);
            if let Err(e) = remove_task_worktree(&meta) {
                eprintln!("e: could not clean up task {id}: {e}");
            }
        })
        .map_err(|e| format!("could not start cleanup: {e}"))?;
    Ok(())
}

/// Delete worktrees left behind by tasks that no longer exist.
///
/// Closing a task cleans up in the background, so a crash or a kill between
/// removing the chat and removing its checkout would otherwise leak a folder
/// and a branch that nothing owns any more.
fn sweep_orphan_worktrees(state: &AppState) {
    let live: Vec<String> = match state.store.lock() {
        Ok(store) => store.sessions.iter().map(|s| s.id.clone()).collect(),
        Err(_) => return,
    };
    sweep_orphan_worktrees_in(&worktrees_root(), &live);
}

fn sweep_orphan_worktrees_in(root: &std::path::Path, live: &[String]) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if live.iter().any(|s| *s == id) {
            continue;
        }
        let meta = engine::sessions::SessionMeta {
            id: id.clone(),
            name: String::new(),
            created: 0,
            workspace: path.to_string_lossy().to_string(),
            project: String::new(),
            model: String::new(),
            provider: String::new(),
            route: None,
            last_run: None,
            state: String::new(),
            managed_worktree: true,
            worktree_base: worktree_base_of(&path).unwrap_or_default(),
            worktree_branch: format!("e/{id}"),
            worktree_pending: false,
        };
        if let Err(e) = remove_task_worktree_in(&meta, root) {
            eprintln!("e: could not clean up orphaned worktree '{}': {e}", path.display());
        }
    }
}

/// The repository a worktree belongs to, read from the `gitdir:` pointer git
/// leaves in the worktree's own `.git` file.
fn worktree_base_of(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path.join(".git")).ok()?;
    let gitdir = text.lines().find_map(|l| l.trim().strip_prefix("gitdir:"))?.trim();
    // <repo>/.git/worktrees/<name> -> <repo>
    let admin = std::path::Path::new(gitdir);
    let repo = admin.parent()?.parent()?.parent()?;
    repo.is_dir().then(|| repo.to_string_lossy().to_string())
}

#[tauri::command(async)]
fn fork_session(app: tauri::AppHandle, state: tauri::State<'_, AppState>, id: String, name: Option<String>) -> Result<serde_json::Value, String> {
    let pending = state.config().task_worktrees;
    let mut st = state.store.lock().map_err(|_| "lock")?;
    if st.session(&id).and_then(|m| m.route).is_some_and(|r| r.mode.kind.copilot() || r.review.is_some()) {
        return Err("This runtime does not support forking its continuation. Start a new chat.".into());
    }
    let meta = st.fork(&id, &name.unwrap_or_default(), pending)?.ok_or("session not found")?;
    drop(st);
    if meta.worktree_pending {
        start_task_worktree(&app, &meta.id);
    }
    serde_json::to_value(&meta).map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_session(state: tauri::State<AppState>, id: String, name: String) -> Result<bool, String> {
    let mut st = state.store.lock().map_err(|_| "lock")?;
    st.rename_session(&id, &name)
}

#[tauri::command]
async fn compact_session(app: tauri::AppHandle, state: tauri::State<'_, AppState>, id: String, target: connections::Destination) -> Result<serde_json::Value, String> {
    use engine::Msg;
    // Rewriting history under a live run would race with the agent's own saves.
    if state.is_running(&id) {
        return Err("chat is running".into());
    }
    let Prepared { config:client_cfg, access, history:hist, mut writer, .. } = state.prepare(&id, Some(&target))?;
    let non_system = hist.iter().filter(|m| m.role != "system").count();
    // Nothing worth compacting: keeping the tail already covers the whole
    // conversation, so summarising would burn a request and lose fidelity.
    if non_system <= KEEP_RECENT + MIN_COMPACT_GAIN || access.route.mode.kind.copilot() || access.route.review.is_some() {
        return Ok(serde_json::json!({ "messages": hist.len(), "compacted": false }));
    }

    let split = engine::keep_split(&hist, client_cfg.active_context_window());
    if split == 0 {
        return Ok(serde_json::json!({ "messages": hist.len(), "compacted": false }));
    }
    let keep = hist[split..].to_vec();
    let old = &hist[..split];
    let old_text: String = old
        .iter()
        .map(|m| {
            if m.role == "system" {
                String::new()
            } else {
                format!("[{}]\n{}\n\n", m.role, m.plain_text_parts())
            }
        })
        .collect();

    // Read before the config is taken apart to build the connection.
    let effort = client_cfg.active_reasoning_effort();
    let mut provider = engine::provider::ChatProvider::with_session(
        client_cfg.base_url,
        client_cfg.api_key,
        client_cfg.model,
        client_cfg.temperature,
        // Summarising with the chat's own model means its own reasoning level
        // too, so compaction can't fail against a model that requires one.
        effort,
        id.clone(),
    );
    provider.responses = access.route.mode.wire == Wire::Responses;
    let prompt = vec![Msg::text(
        "user",
        format!(
            "Summarize the following conversation so far into a tight summary. Include: tasks completed, decisions made, key facts, files touched, and open questions. Output ONLY the summary text, no preamble.\n\n=== CONVERSATION ===\n{}",
            old_text
        ),
    )];
    // Compaction is a provider call like any other, so it gets the same retry
    // treatment — and the same on-screen explanation while it waits. That wait
    // is exactly when Stop gets pressed, so it is cancellable too.
    let cancelled = state.begin_compaction(&id);
    access.watch(&cancelled);
    let emit = AppEmitter { handle: app, session: id.clone(), run:None };
    let summary = async {
        if let Some(key) = access.credential(&cancelled).await? {
            provider.api_key = key;
        }
        access.check(&cancelled)?;
        provider.chat(&prompt, &[], |_| {}, |_| {}, |n| emit.retry(n), &cancelled).await.map(|c| c.text)
    }.await;
    state.end_compaction(&id);
    if cancelled.load(Ordering::SeqCst) {
        // Stopped mid-summary: leave the history untouched and say so, so the
        // caller drops the send instead of treating it as a failed compaction.
        return Ok(serde_json::json!({ "messages": hist.len(), "compacted": false, "stopped": true }));
    }
    access.check(&cancelled)?;
    let summary = summary?;
    if summary.trim().is_empty() {
        // Don't destroy history when summarization failed.
        return Err("could not summarize".into());
    }
    // A run may have started while we were waiting on the provider; writing now
    // would clobber the messages it has since appended.
    if state.is_running(&id) {
        return Err("chat is running".into());
    }
    let mut new_hist: Vec<engine::Msg> = hist.iter().filter(|m| m.role == "system").cloned().collect();
    new_hist.push(Msg::text("user", format!("{COMPACTION_MARKER}{summary}")));
    let n = new_hist.len();
    let kept = keep.len();
    new_hist.extend(keep);
    let st = state.store.lock().map_err(|_| "Cannot save summary.")?;
    if st.session(&id).and_then(|m| m.route).as_ref() != Some(&access.route) {
        return Err("Model changed during compaction.".into());
    }
    writer.checkpoint(&new_hist)?;
    Ok(serde_json::json!({ "messages": n + kept, "compacted": true, "dropped": split.saturating_sub(n) }))
}

/// Usable context window (tokens) for a chat's model. Optional `sid` so the
/// budget follows the chat's own model/provider rather than the global one.
#[tauri::command]
fn context_budget(state: tauri::State<AppState>, sid: Option<String>) -> u64 {
    let cfg = state.config();
    let sid = sid.unwrap_or_default();
    if sid.is_empty() {
        return cfg.active_context_window();
    }
    let (model, prov) = state
        .store
        .lock()
        .map(|st| (st.model(&sid), st.provider(&sid)))
        .unwrap_or_default();
    if model.is_empty() {
        cfg.active_context_window()
    } else {
        cfg.context_window_for(&model, &prov)
    }
}

/// Opening an existing task is also a chance to get its checkout out of the
/// way: one created while worktrees were switched off, or left pending by a
/// build that failed, is retried here rather than waiting for the next run.
#[tauri::command(async)]
fn switch_session(app: tauri::AppHandle, state: tauri::State<'_, AppState>, id: String) -> Result<bool, String> {
    let switched = {
        let mut st = state.store.lock().map_err(|_| "lock")?;
        st.switch(&id)?
    };
    if switched && task_has_pending_worktree(&state, &id).unwrap_or(false) {
        start_task_worktree(&app, &id);
    }
    Ok(switched)
}

#[tauri::command(async)]
fn get_session(state: tauri::State<AppState>, id: String) -> Result<serde_json::Value, String> {
    let st = state.store.lock().map_err(|_| "lock")?;
    let model = st.model(&id);
    let provider = st.provider(&id);
    let meta = st.session(&id).ok_or("Chat not found.")?;
    let locked = !state.host.protected && meta.route.as_ref().is_some_and(|r| r.grant.is_some());
    let h = if locked {
        vec![engine::Msg::error("Restart in protected mode to open this chat.")]
    } else {
        st.get_history(&id)?
    };
    drop(st);
    let review_current = meta.route.as_ref().and_then(|r| r.review.as_ref()).map(|review| {
        review::current(&state, review, &h)
    });
    let list: Vec<serde_json::Value> = h
        .iter()
        .filter(|m| m.role != "system")
        .map(|m| {
            let compacted = m.compaction_summary();
            let role = if compacted.is_some() {
                "compaction"
            } else if m.role == "assistant" {
                "assistant"
            } else if m.role == "tool" {
                "tool"
            } else {
                "user"
            };
            let reasoning = m
                .parts
                .iter()
                .filter_map(|p| if let Part::Reasoning(r) = p { Some(r.clone()) } else { None })
                .collect::<Vec<_>>()
                .join("\n");
            let content = compacted.unwrap_or_else(|| m.plain_text_parts());
            let error = m
                .parts
                .iter()
                .filter_map(|p| if let Part::Error(e) = p { Some(e.clone()) } else { None })
                .collect::<Vec<_>>()
                .join("\n");
            serde_json::json!({ "role": role, "content": content, "reasoning": reasoning, "error": error })
        })
        .filter(|v| {
            !v["content"].as_str().unwrap_or("").is_empty()
                || !v["reasoning"].as_str().unwrap_or("").is_empty()
                || !v["error"].as_str().unwrap_or("").is_empty()
        })
        .collect();
    Ok(serde_json::json!({
        "messages": list,
        "model": model,
        "provider": provider,
        "route": meta.route,
        "review_current": review_current,
        "running": state.is_running(&id),
        // Lets the UI reason about context pressure before the first run of
        // this app session reports real usage. Counts tool traffic, which the
        // message list above deliberately omits.
        "context_estimate": h.iter().map(engine::est_tokens).sum::<usize>(),
    }))
}

/// Fetch a provider's model listing and fold it into what that provider
/// already knows. The merge lives here, not in the UI, so the rule that a
/// refresh never overwrites a hand-set window or a chosen level is enforced in
/// one tested place. The updated provider is returned rather than saved:
/// Settings edits a copy, and Cancel has to really cancel.
#[tauri::command]
async fn refresh_models(
    state: tauri::State<'_, AppState>,
    provider: engine::agent::ProviderItem,
) -> Result<engine::agent::ProviderItem, String> {
    let mut provider = provider;
    let cfg = state.config();
    if provider.key_action == KeyAction::Replace && state.external_code.load(Ordering::SeqCst) {
        return Err("Restart in protected mode before entering a new credential.".into());
    }
    if matches!(provider.mode.kind, Kind::Azure | Kind::Copilot) {
        return Err("Add a deployment or Copilot model ID by hand. This connection does not use /models.".into());
    }
    provider.prepare_edit(cfg.provider(&provider.id))?;
    if provider.mode.kind == Kind::Local && cfg.disabled_plugins.iter().any(|s| s == "included:local") {
        return Err("Foundry Local is disabled.".into());
    }
    let listed = describe(&provider, &mut None).await?;
    provider.absorb(listed);
    provider.mode.revision = cfg.provider(&provider.id).map_or(0, |p| p.mode.revision);
    Ok(provider)
}

/// A provider's listing, with whatever it left unsaid filled in from the
/// models.dev catalogue. `catalog` is loaded on first need and reused across
/// providers; `Some(None)` means it was tried and is unavailable.
async fn describe(
    provider: &engine::agent::ProviderItem,
    catalog: &mut Option<Option<serde_json::Value>>,
) -> Result<Vec<engine::provider::ModelInfo>, String> {
    let mut listed = fetch_listing(provider).await?;
    if listed.iter().any(engine::provider::needs_catalog) {
        if catalog.is_none() {
            *catalog = Some(models_catalog().await);
        }
        if let Some(Some(c)) = catalog {
            for info in &mut listed {
                engine::provider::fill_from_catalog(info, c, &provider.base_url);
            }
        }
    }
    Ok(listed)
}

/// The models.dev catalogue, trimmed and cached under `~/.e` for a day so a
/// several-megabyte download doesn't ride on every launch. A failed download
/// falls back to a stale copy: old levels beat made-up ones.
async fn models_catalog() -> Option<serde_json::Value> {
    const FRESH_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let path = dirs::home_dir()?.join(".e").join("models-dev.json");
    let cached = || std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.is_some_and(|a| a < FRESH_FOR) {
        if let Some(v) = cached() {
            return Some(v);
        }
    }
    let fetched = async {
        let client = reqwest::Client::builder()
            .user_agent(engine::identity::agent())
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .ok()?;
        let resp = client.get(engine::provider::CATALOG_URL).send().await.ok()?.error_for_status().ok()?;
        let v: serde_json::Value = resp.json().await.ok()?;
        Some(engine::provider::trim_catalog(&v))
    }
    .await;
    match fetched {
        Some(v) if v.as_object().is_some_and(|o| !o.is_empty()) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, v.to_string());
            Some(v)
        }
        _ => cached(),
    }
}

/// One provider's `/models`, parsed. Never empty on success: absorbing nothing
/// would blank a working shelf on a malformed reply.
async fn fetch_listing(provider: &engine::agent::ProviderItem) -> Result<Vec<engine::provider::ModelInfo>, String> {
    // Identified like any other call: same user agent, an install-stable id in
    // the session header, since a listing belongs to no conversation.
    let client = engine::integrations::client()?;
    let url = format!("{}/models", provider.base_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    req = req.header(engine::identity::SESSION_HEADER, engine::identity::anonymous_session());
    if !provider.api_key.is_empty() {
        req = req.bearer_auth(&provider.api_key);
    }
    let v = engine::integrations::request_json(req, &AtomicBool::new(false)).await?;
    let listed = engine::provider::parse_models(&v);
    if listed.is_empty() {
        return Err("the provider listed no models".into());
    }
    Ok(listed)
}

/// Re-read every enabled provider's listing in the background so the picker
/// offers the reasoning levels each model actually announces, rather than
/// whatever was captured the last time someone pressed Refresh in Settings.
/// Only capabilities are updated — the shelf itself is left to the user — and
/// a provider that fails to answer simply keeps what it had.
async fn refresh_capabilities(handle: tauri::AppHandle) {
    let providers: Vec<_> = handle.state::<AppState>().config().providers.into_iter()
        // Azure and Copilot don't list over /models; Foundry Local isn't woken at startup.
        .filter(|p| p.is_usable() && !matches!(p.mode.kind, Kind::Azure | Kind::Copilot | Kind::Local))
        .collect();
    let mut changed = false;
    let mut catalog = None;
    for p in providers {
        let Ok(listed) = describe(&p, &mut catalog).await else { continue };
        let state = handle.state::<AppState>();
        let Ok(mut cfg) = state.config.lock() else { return };
        // Looked up again under the lock: Settings may have been saved meanwhile.
        if let Some(live) = cfg.providers.iter_mut().find(|x| x.id == p.id) {
            if live.absorb_capabilities(listed) {
                // Best effort: the picker is updated in memory either way, and
                // the next launch simply re-reads the listing.
                let _ = cfg.save();
                changed = true;
            }
        }
    }
    if changed {
        let _ = handle.emit("e:models_changed", ());
    }
}

#[tauri::command]
fn get_status(state: tauri::State<AppState>) -> Status {
    let cfg = state.config();
    let busy = state.runs.lock().map(|r| !r.is_empty()).unwrap_or(false);
    Status {
        model: cfg.model,
        tools: state.tools.names().len(),
        base_url: cfg.base_url,
        ready: !busy,
    }
}

/// End a run that never got as far as the agent, leaving the chat in the same
/// state a failed run would: not running, marked errored, with the reason on
/// screen instead of a silently idle chat.
fn abort_run(handle: &tauri::AppHandle, sid: &str, message: &str) {
    let state = handle.state::<AppState>();
    let saved = state.store.lock().map_err(|_| "Cannot open session index.".to_string())
        .and_then(|mut st| st.set_state(sid, "error"));
    let emit = AppEmitter { handle: handle.clone(), session: sid.to_string(), run:None };
    match saved {
        Ok(()) => emit.error(message),
        Err(e) => emit.error(&format!("{message} Could not save run state: {e}")),
    }
    state.end_run(sid);
    emit.done(false);
}

#[tauri::command]
async fn send_text(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    text: String,
    images: Option<Vec<String>>,
    sid: String,
    target: connections::Destination,
) -> Result<String, String> {
    launch_turn(app, &state, text, images, sid, Some(target))
}

fn launch_turn(
    app: tauri::AppHandle, state: &AppState, text: String, images: Option<Vec<String>>,
    session: String, target: Option<connections::Destination>,
) -> Result<String, String> {
    let text = text.trim_start_matches('\u{feff}').trim().to_string();
    if text.is_empty() {
        return Err("empty message".into());
    }

    let cancelled = {
        let store = state.store.lock().map_err(|_| "Cannot access sessions.")?;
        let meta = store.session(&session).ok_or("Chat not found.")?;
        // Only a natively approved review uses its own fixed route without a composer selection.
        if target.is_none() != meta.route.as_ref().is_some_and(|r| r.review.is_some()) {
            return Err("A review is read only. Request a new review for a changed diff.".into());
        }
        if let (Some(expected), Some(saved)) = (&target, &meta.route) {
            expected.check(saved)?;
        }
        state.begin_run(&session).ok_or("this chat is already running")?
    };

    let images = images.unwrap_or_default();
    let handle = app.clone();
    let run_sess = session.clone();

    // Each run gets its own thread and single-threaded runtime. The agent loop
    // calls blocking code (shell tools, approval prompts), which would otherwise
    // occupy shared runtime workers and stall every other chat.
    std::thread::Builder::new()
        .name(format!("e-run-{session}"))
        .spawn(move || {
            // Everything the run needs is gathered in this block so the borrow
            // of `handle` ends before the async body takes ownership of it.
            let prepared = prepare_task_worktree(&handle, &run_sess).and_then(|_| {
                let state = handle.state::<AppState>();
                let Prepared { config, access, project, history, writer } = state.prepare(&run_sess, target.as_ref())?;
                let run = Run::new(&config, run_sess.clone(), state.tools.clone(), access, cancelled);
                state.store.lock().map_err(|_| "Cannot access sessions.")?.start_run(&run_sess, &run.id)?;
                Ok((config, state.tools.clone(), history, project, run, writer))
            });
            let (config, tools, history, project, run, mut writer) =
                match prepared {
                    Ok(p) => p,
                    Err(e) => {
                        abort_run(&handle, &run_sess, &e);
                        return;
                    }
                };
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    abort_run(&handle, &run_sess, &format!("could not start run: {e}"));
                    return;
                }
            };
            rt.block_on(async move {
                let mut agent = Agent::with_tools(config, tools);
                agent.session = run_sess.clone();
                agent.provider.session = run_sess.clone();
                agent.project = project;
                agent.set_history(history);
                agent.save = Some(Box::new(move |msgs| writer.checkpoint(msgs)));

                let emit = Arc::new(AppEmitter::for_run(handle.clone(), &run));
                let mut stats = agent.run(&text, &images, emit.clone(), run).await;

                let state = handle.state::<AppState>();
                let sess_state = if stats.error.is_some() { "error" } else { "idle" };
                if let Err(error) = state.store.lock().map_err(|_| "Cannot open session index.".to_string())
                    .and_then(|mut st| st.set_state(&run_sess, sess_state)) {
                    stats.error = Some(format!("Cannot save run outcome: {error}"));
                }
                state.end_run(&run_sess);
                stats.finish(emit.as_ref());
            });
        })
        .map_err(|e| {
            state.end_run(&session);
            format!("could not start run: {e}")
        })?;

    Ok(session)
}

#[tauri::command]
fn cancel_run(state: tauri::State<AppState>, sid: Option<String>) -> bool {
    match sid.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(s) => state.cancel(&s),
        None => {
            state.cancel_all();
            true
        }
    }
}

#[tauri::command]
fn clear_session(state: tauri::State<AppState>, sid: Option<String>) -> Result<(), String> {
    let session = match sid.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => state.store.lock().map_err(|_| "lock")?.current.clone(),
    };
    if session.is_empty() {
        return Ok(());
    }
    if state.is_running(&session) {
        return Err("chat is running".into());
    }
    let st = state.store.lock().map_err(|_| "lock")?;
    if st.session(&session).and_then(|s| s.route).is_some_and(|r| r.mode.kind.copilot() || r.review.is_some()) {
        return Err("Start a new chat rather than reusing an existing runtime continuation.".into());
    }
    st.set_history(&session, Vec::new())?;
    Ok(())
}

/// Close the app for real. The window's own close is intercepted (see
/// `on_window_event`) so the UI can confirm first; this is the path it calls
/// once the user says yes. Going through `exit` rather than closing the window
/// avoids re-entering the intercept.
#[tauri::command]
fn confirm_close(app: tauri::AppHandle, state: tauri::State<AppState>) {
    // Signal in-flight runs to stop so they get the chance to write their
    // tool results; a run killed mid-tool leaves history a provider rejects.
    state.cancel_all();
    app.exit(0);
}

/// The user chose to stay, so the next close attempt gets a fresh prompt
/// instead of being waved straight through.
#[tauri::command]
fn close_dismissed(state: tauri::State<AppState>) {
    state.close_pending.store(false, Ordering::SeqCst);
}

/// The frontend has booted and registered its close handler. Only from this
/// point is it safe to intercept the close button.
#[tauri::command]
fn ui_ready(state: tauri::State<AppState>) {
    state.ui_ready.store(true, Ordering::SeqCst);
}

// ---------- right pane: terminals and files ----------

/// Which chat a pane call is acting for, resolved on this side.
///
/// The renderer passes a chat id; everything else — the folder, which terminals
/// it may touch — is derived from it here. A caller that could name its own
/// workspace would make `fs` a browser for the whole disk and `pty` a shell
/// anywhere, so that decision never leaves the backend.
fn pane_sid(state: &tauri::State<'_, AppState>, sid: Option<String>) -> Result<String, String> {
    if state.host.protected { return Err("Extension panes are unavailable in protected mode.".into()); }
    let store = state.store.lock().map_err(|_| "lock")?;
    Ok(match sid.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => store.current.clone(),
    })
}

/// Where a pane view is allowed to look and work: the chat's own project
/// folder, refusing the empty, relative and missing cases with the same advice
/// the tools give.
fn with_pane_root<T>(
    app: &tauri::AppHandle,
    state: &tauri::State<'_, AppState>,
    sid: &str,
    operation: impl FnOnce(&std::path::Path) -> Result<T, String>,
) -> Result<T, String> {
    // A pane is a way into the task's folder, so the task has to have its own
    // one by now: browsing or running a shell in the project checkout instead
    // would touch the very files the worktree exists to keep separate. These
    // commands all run off the UI thread, so building it here costs nothing
    // visible.
    let gate = state.worktree_gate(sid);
    let _provisioning = gate.lock().unwrap_or_else(|e| e.into_inner());
    prepare_task_worktree_locked(app, state, sid)?;
    let ws = {
        let store = state.store.lock().map_err(|_| "lock")?;
        if store.session(sid).is_none() {
            return Err("chat not found".into());
        }
        store.resolved_workspace(sid)
    };
    let ws = ws.trim();
    if ws.is_empty() {
        return Err("this chat has no project folder. Pick one for its project (sidebar → ✎).".into());
    }
    let p = std::path::PathBuf::from(ws);
    if !p.is_absolute() {
        return Err(format!(
            "project folder is a relative path ({ws}), so it would resolve differently depending on where the app was started. Pick a real folder for this project (sidebar → ✎)."
        ));
    }
    if !p.is_dir() {
        return Err(format!("project folder does not exist: {ws}"));
    }
    operation(&p)
}

// Every pane command runs off the UI thread. `pty_write` can block for as long
// as the child ignores its stdin, and a directory listing can block on a cold
// disk or a network share; on the main thread either one freezes the window.

#[tauri::command(async)]
fn fs_list(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    sid: Option<String>,
    path: Option<String>,
) -> Result<engine::browse::Listing, String> {
    let sid = pane_sid(&state, sid)?;
    with_pane_root(&app, &state, &sid, |root| {
        engine::browse::list(root, &path.unwrap_or_default())
    })
}

#[tauri::command(async)]
fn fs_read(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    sid: Option<String>,
    path: String,
) -> Result<engine::browse::FileText, String> {
    let sid = pane_sid(&state, sid)?;
    with_pane_root(&app, &state, &sid, |root| engine::browse::read_text(root, &path))
}

#[tauri::command(async)]
fn pty_spawn(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    sid: Option<String>,
    id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    let sid = pane_sid(&state, sid)?;
    with_pane_root(&app, &state, &sid, |root| {
        engine::pty::spawn(&sid, &id, root, cols, rows)
    })
}

#[tauri::command(async)]
fn pty_write(state: tauri::State<'_, AppState>, sid: Option<String>, id: String, data: String) -> Result<(), String> {
    let sid = pane_sid(&state, sid)?;
    engine::pty::write(&sid, &id, &data)
}

#[tauri::command(async)]
fn pty_resize(state: tauri::State<'_, AppState>, sid: Option<String>, id: String, cols: u16, rows: u16) -> Result<(), String> {
    let sid = pane_sid(&state, sid)?;
    engine::pty::resize(&sid, &id, cols, rows)
}

#[tauri::command(async)]
fn pty_kill(state: tauri::State<'_, AppState>, sid: Option<String>, id: String) -> Result<(), String> {
    let sid = pane_sid(&state, sid)?;
    engine::pty::kill(&sid, &id)
}

#[tauri::command(async)]
fn pty_alive(state: tauri::State<'_, AppState>, sid: Option<String>, id: String) -> bool {
    match pane_sid(&state, sid) {
        Ok(sid) => engine::pty::alive(&sid, &id),
        Err(_) => false,
    }
}

pub fn run() -> Result<(), String> {
    let config = Config::from_env()?;
    let host = Arc::new(Host::open(config.protected)?);
    let state = AppState {
        config: Mutex::new(config),
        config_revision: AtomicU64::new(0),
        host,
        external_code: AtomicBool::new(false),
        tools: Arc::new(ToolRegistry::new()),
        store: Mutex::new(engine::sessions::SessionStore::try_new()?),
        runs: Mutex::new(HashMap::new()),
        compactions: Mutex::new(HashMap::new()),
        worktree_gates: Mutex::new(HashMap::new()),
        ui_ready: AtomicBool::new(false),
        close_pending: AtomicBool::new(false),
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        // Closing is intercepted so the UI can confirm first — a run killed
        // mid-tool loses work and leaves history the provider rejects.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let state = app.state::<AppState>();
                // Until the renderer is ready it cannot draw a confirmation.
                if !state.ui_ready.load(Ordering::SeqCst) {
                    return;
                }
                if state.close_pending.swap(true, Ordering::SeqCst) {
                    api.prevent_close();
                    return;
                }
                let running: Vec<String> =
                    state.runs.lock().map(|r| r.keys().cloned().collect()).unwrap_or_default();
                if window.emit("e:close_requested", serde_json::json!({ "running": running })).is_ok() {
                    api.prevent_close();
                } else {
                    state.close_pending.store(false, Ordering::SeqCst);
                }
            }
        })
        .setup(|app| {
            plugins::init(app.handle().clone());
            approval::init(app.handle().clone());
            engine::codemode::init(app.handle().clone());
            engine::pty::init(app.handle().clone());
            // Closing a task cleans up in the background, so anything a crash
            // interrupted is still on disk. Collect it now, off the startup
            // path so a slow repository cannot delay the window.
            {
                let h = app.handle().clone();
                std::thread::spawn(move || sweep_orphan_worktrees(&h.state::<AppState>()));
            }
            // MCP servers start against the chat's project folder, so a
            // server told to serve "." serves the project rather than
            // wherever the app was launched from.
            if !app.state::<AppState>().host.protected {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    let state = h.state::<AppState>();
                    let ws = state.store.lock().ok().map(|s| s.resolved_workspace(&s.current.clone()));
                    engine::mcp::load(state.tools.clone(), ws.filter(|w| !w.is_empty()));
                });
            }
            // Reasoning levels follow what each provider announces today.
            tauri::async_runtime::spawn(refresh_capabilities(app.handle().clone()));
            Ok(())
        })
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_config,
            connections::access_info,
            connections::save_access,
            connections::connect_access,
            connections::disconnect_access,
            connections::resolve_action,
            review::review_files,
            review::review_preview,
            review::start_review,
            save_config,
            list_models,
            get_status,
            send_text,
            cancel_run,
            clear_session,
            read_attachment,
            refresh_models,
            list_skills,
            get_skill,
            list_sessions,
            running_sessions,
            new_session,
            delete_session,
            fork_session,
            switch_session,
            rename_session,
            compact_session,
            context_budget,
            get_session,
            set_session_model,
            list_plugins,
            get_plugin,
            set_plugin_enabled,
            set_plugin_tools,
            plugin_tool_result,
            codemode_tool_call,
            codemode_result,
            set_codemode_active,
            sandbox_available,
            copilot_installed,
            set_plugin_veto,
            plugin_veto_result,
            list_mcp_servers,
            reload_extensions,
            list_projects,
            new_project,
            switch_project,
            rename_project,
            set_project_workspace,
            path_is_dir,
            default_projects_dir,
            create_project_folder,
            approval_resolve,
            project_remove,
            workspace_snapshot,
            workspace_revert,
            search_sessions,
            confirm_close,
            close_dismissed,
            ui_ready,
            fs_list,
            fs_read,
            pty_spawn,
            pty_write,
            pty_resize,
            pty_kill,
            pty_alive
        ])
        .build(tauri::generate_context!())
        .expect("error while building e")
        // Every way out of the app ends here — the confirmed quit, a second
        // click on the close button while the prompt is up, and a close before
        // the UI ever booted. A pty outlives its parent on both platforms, so
        // killing them anywhere less final leaves an abandoned shell holding
        // the project folder open, which is what makes the next `git`
        // operation fail for no visible reason.
        .run(|_app, event| {
            if let tauri::RunEvent::Exit = event {
                engine::jobs::shutdown_all();
                engine::pty::shutdown();
            }
        });
    Ok(())
}
#[cfg(test)]
mod stash_tests {
    use super::drop_snapshot_stashes;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(dir).output().expect("git");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn snapshot(dir: &Path, body: &str, tag: &str) {
        std::fs::write(dir.join("f.txt"), body).unwrap();
        let sha = git(dir, &["stash", "create"]);
        assert!(!sha.is_empty(), "stash create produced nothing");
        git(dir, &["stash", "store", "-m", tag, &sha]);
    }

    #[test]
    fn drops_only_the_deleted_chats_snapshots() {
        let dir = std::env::temp_dir().join(format!("e-stash-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        git(&dir, &["init"]);
        git(&dir, &["config", "user.email", "t@e.test"]);
        git(&dir, &["config", "user.name", "t"]);
        std::fs::write(dir.join("f.txt"), "base").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-m", "base"]);

        // Two snapshots for s1, plus lookalikes that must survive: `s12` shares
        // s1's prefix, and a hand-made stash is none of our business.
        snapshot(&dir, "one", "e-snapshot-s1");
        snapshot(&dir, "two", "e-snapshot-s12");
        snapshot(&dir, "three", "e-snapshot-s1");
        snapshot(&dir, "four", "manual-thing");
        assert_eq!(git(&dir, &["stash", "list"]).lines().count(), 4);

        drop_snapshot_stashes(dir.to_str().unwrap(), "s1");

        let left = git(&dir, &["stash", "list", "--format=%gs"]);
        let _ = std::fs::remove_dir_all(&dir);
        let left: Vec<&str> = left.lines().map(|l| l.trim()).collect();
        assert_eq!(left, vec!["manual-thing", "e-snapshot-s12"], "left: {left:?}");
    }

    #[test]
    fn a_missing_folder_is_not_an_error() {
        drop_snapshot_stashes("C:/definitely/not/here", "s1");
        drop_snapshot_stashes("", "s1");
    }
}

#[cfg(test)]
mod worktree_tests {
    use super::{create_task_worktree_in, remove_task_worktree_in, sweep_orphan_worktrees_in, worktree_base_of};
    use crate::engine::sessions::SessionMeta;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(dir).output().expect("git");
        assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn managed_worktree_is_created_and_removed_with_its_branch() {
        let temp = std::env::temp_dir().join(format!(
            "e-worktree-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = temp.join("repo");
        let worktrees = temp.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        git(&repo, &["config", "user.email", "e-tests@example.invalid"]);
        git(&repo, &["config", "user.name", "e tests"]);
        std::fs::write(repo.join("README.md"), "test").unwrap();
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "--quiet", "-m", "initial"]);

        let task = create_task_worktree_in(repo.to_str().unwrap(), "s-test", &worktrees)
            .unwrap()
            .expect("Git project");
        assert!(Path::new(&task.workspace).is_dir());
        assert!(git(&repo, &["branch", "--list", "e/s-test"]).contains("e/s-test"));

        let meta = SessionMeta {
            id: "s-test".into(),
            name: "test".into(),
            created: 0,
            workspace: task.workspace.clone(),
            project: "p1".into(),
            model: String::new(),
            provider: String::new(),
            route: None,
            last_run: None,
            state: String::new(),
            managed_worktree: true,
            worktree_base: task.base,
            worktree_branch: task.branch,
            worktree_pending: false,
        };
        remove_task_worktree_in(&meta, &worktrees).unwrap();
        assert!(!Path::new(&task.workspace).exists());
        assert!(git(&repo, &["branch", "--list", "e/s-test"]).is_empty());
        let _ = std::fs::remove_dir_all(temp);
    }

    /// A close that was interrupted before its background cleanup finished
    /// leaves a worktree owned by nobody. The next start has to collect it,
    /// branch included, without touching the worktrees of live tasks.
    #[test]
    fn the_sweep_collects_worktrees_whose_task_is_gone() {
        let temp = std::env::temp_dir().join(format!(
            "e-worktree-sweep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = temp.join("repo");
        let worktrees = temp.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        git(&repo, &["config", "user.email", "e-tests@example.invalid"]);
        git(&repo, &["config", "user.name", "e tests"]);
        std::fs::write(repo.join("README.md"), "test").unwrap();
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "--quiet", "-m", "initial"]);

        let orphan = create_task_worktree_in(repo.to_str().unwrap(), "s-orphan", &worktrees)
            .unwrap()
            .expect("Git project");
        let live = create_task_worktree_in(repo.to_str().unwrap(), "s-live", &worktrees)
            .unwrap()
            .expect("Git project");

        // The repository is found from the worktree's own `.git` pointer: the
        // index entry that knew it is exactly what has been lost.
        assert_eq!(
            worktree_base_of(Path::new(&orphan.workspace)).as_deref(),
            Some(orphan.base.as_str())
        );

        sweep_orphan_worktrees_in(&worktrees, &["s-live".to_string()]);

        assert!(!Path::new(&orphan.workspace).exists(), "orphan is collected");
        assert!(git(&repo, &["branch", "--list", "e/s-orphan"]).is_empty(), "its branch goes too");
        assert!(Path::new(&live.workspace).is_dir(), "a live task is left alone");
        assert!(git(&repo, &["branch", "--list", "e/s-live"]).contains("e/s-live"));
        let _ = std::fs::remove_dir_all(temp);
    }
}
