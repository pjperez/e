//! e --rpc: headless JSONL protocol over stdio. Drive the engine from any
//! IDE/script/agent. Commands on stdin (one JSON per line), events on stdout.

use e_lib::engine::agent::{Agent, Config};
use e_lib::engine::dispatch::Run;
use e_lib::engine::integrations::{Access, Host};
use e_lib::engine::route::{Auth, Kind, Route, Wire};
use e_lib::engine::tools::ToolRegistry;
use e_lib::engine::{Emitter, RunSummary, ToolCall};
use serde_json::json;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

struct RpcEmitter {
    version: u8,
    command: serde_json::Value,
    run: String,
    sequence: AtomicU64,
}

impl RpcEmitter {
    fn emit(&self, kind: &str, payload: serde_json::Value) {
        let mut event = json!({ "type": "event", "event": kind, "payload": payload });
        if self.version == 2 {
            event["id"] = self.command.clone();
            event["run_id"] = json!(self.run);
            event["sequence"] = json!(self.sequence.fetch_add(1, Ordering::Relaxed));
        }
        reply(event);
    }
}

impl Emitter for RpcEmitter {
    fn token(&self, s: &str) {
        self.emit("token", json!({ "text": s }));
    }
    fn reasoning(&self, s: &str) {
        self.emit("reasoning", json!({ "text": s }));
    }
    fn activity(&self, phase: &str, tool: Option<&str>, step: usize) {
        self.emit("activity", json!({ "phase": phase, "tool": tool, "step": step }));
    }
    fn retry(&self, n: &e_lib::engine::provider::RetryNotice) {
        self.emit(
            "retry",
            json!({ "attempt": n.attempt, "max": n.max_attempts, "delayMs": n.delay.as_millis() as u64, "status": n.status, "reason": n.reason }),
        );
    }
    fn tool_call(&self, tc: &ToolCall) {
        self.emit(
            "tool_call",
            json!({ "id": tc.id, "name": tc.name, "arguments": tc.arguments.to_string() }),
        );
    }
    fn tool_result(&self, id: &str, name: &str, ok: bool, output: &str) {
        self.emit(
            "tool_result",
            json!({ "id": id, "name": name, "ok": ok, "output": output }),
        );
    }
    fn summary(&self, s: &RunSummary) {
        self.emit(
            "summary",
            json!({ "steps": s.steps, "tools": s.tool_calls, "stopped": s.stopped, "tokensIn": s.tokens_in, "tokensOut": s.tokens_out, "contextTokens": s.context_tokens, "cost": s.cost, "error": s.error }),
        );
    }
    fn message_end(&self) {
        self.emit("message_end", json!({}));
    }
    fn done(&self, stopped: bool) {
        self.emit("done", json!({ "stopped": stopped }));
    }
    fn error(&self, msg: &str) {
        self.emit("error", json!({ "message": msg }));
    }
}

fn response(id: &serde_json::Value, ok: bool, error: Option<&str>) {
    reply(json!({ "type": "response", "id": id, "ok": ok, "error": error }));
}

fn reply(value: serde_json::Value) {
    let line = value.to_string();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let cfg = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => Config::from_env()?,
        [flag] if flag == "--local-only" => Config::local_only()?,
        _ => return Err("Usage: e-rpc [--local-only]".into()),
    };
    // Desktop grants never imply permission to emit private results on stdout.
    let host = Arc::new(Host::empty(cfg.protected, std::path::PathBuf::new()));
    // MCP servers work headless — they are subprocesses, not UI. Start them
    // before the first command is answered so their tools are in the schema.
    // (Plugins are not available here: their modules run in the webview.)
    let tools = Arc::new(ToolRegistry::new());
    if !cfg.protected {
        for h in e_lib::engine::mcp::load(tools.clone(), Some(cfg.workspace.clone())) {
            h.join().map_err(|_| "MCP startup failed.")?;
        }
    }
    let mut agent = Agent::with_tools(cfg.clone(), tools.clone());
    let mut pinned: Option<Route> = None;
    let mut version = 1;
    let mut session = uuid::Uuid::new_v4().simple().to_string();
    let cancelled = Arc::new(AtomicBool::new(false));

    // stdin is read on its own thread so `stop` is observed *during* a run.
    // Handling it inline meant the loop was blocked on the run and stop could
    // only ever arrive after the run it was meant to interrupt had finished.
    let (tx, mut rx) = mpsc::channel(32);
    let stop_flag = cancelled.clone();
    let stops = Arc::new(AtomicU64::new(0));
    let generation = stops.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                response(&json!(null), false, Some("Invalid JSON command."));
                continue;
            };
            if v.get("type").and_then(|t| t.as_str()) == Some("stop") {
                generation.fetch_add(1, Ordering::SeqCst);
                stop_flag.store(true, Ordering::SeqCst);
                response(&v.get("id").cloned().unwrap_or(json!(null)), true, None);
                continue;
            }
            match tx.try_send((v, generation.load(Ordering::SeqCst))) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full((v, _))) => {
                    response(&v["id"], false, Some("Command queue is full."))
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    });

    while let Some((v, epoch)) = rx.recv().await {
        let id = v.get("id").cloned().unwrap_or(json!(null));
        match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "capabilities" => {
                if v["version"].as_u64() == Some(2) {
                    version = 2;
                }
                reply(json!({
                    "type":"response", "id":id,"ok":true,"version":version,
                    "capabilities":{"versions":[1,2],"explicit_route":true,"terminal_outcome":true,
                        "codemode":false,"interactive_approvals":false,"private_services":false},
                    "models":cfg.model_catalog()
                }));
            }
            "send" => {
                let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                let images: Vec<String> = v
                    .get("images")
                    .and_then(|a| a.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                let prepared = (|| -> Result<_, String> {
                    if text.trim().is_empty() {
                        return Err("Empty message.".into());
                    }
                    let route = if v.get("model").is_some() || v.get("provider").is_some() {
                        if version != 2 {
                            return Err("Negotiate protocol 2 before selecting a route.".into());
                        }
                        let model = v["model"].as_str().ok_or("Specify the model.")?;
                        let provider = v["provider"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .ok_or("Specify the provider.")?;
                        Route::resolve(&cfg, model, provider)?
                    } else if let Some(route) = &pinned {
                        route.clone()
                    } else {
                        Route::resolve(&cfg, &cfg.model, &cfg.provider_id)?
                    };
                    if pinned.as_ref().is_some_and(|p| p != &route) {
                        return Err("Reset before changing the recipient of a conversation.".into());
                    }
                    if route.mode.auth != Auth::Key {
                        return Err("This connection requires an authorized desktop context.".into());
                    }
                    let mut config = cfg.clone();
                    route.apply(&mut config)?;
                    // Preserve v1's explicit legacy local execution contract. The
                    // absence of a desktop prompt never grants permission in v2.
                    if version == 1 && route.mode.kind == Kind::Direct && route.mode.wire == Wire::Chat {
                        config.yolo = true;
                    }
                    let access = Access::new(
                        host.clone(),
                        route.clone(),
                        "",
                        std::path::Path::new(""),
                        &cfg.disabled_plugins,
                    )?;
                    pinned = Some(route);
                    agent.reload(config);
                    agent.session = session.clone();
                    Ok(Run::new(
                        &agent.config,
                        session.clone(),
                        tools.clone(),
                        access,
                        cancelled.clone(),
                    ))
                })();
                let run = match prepared {
                    Ok(run) => run,
                    Err(error) => {
                        response(&id, false, Some(&error));
                        continue;
                    }
                };
                cancelled.store(false, Ordering::SeqCst);
                if stops.load(Ordering::SeqCst) != epoch {
                    cancelled.store(true, Ordering::SeqCst);
                }
                let run_id = run.id.clone();
                let em = Arc::new(RpcEmitter {
                    version,
                    command: id.clone(),
                    run: run_id.clone(),
                    sequence: AtomicU64::new(0),
                });
                let result = agent.run(&text, &images, em.clone(), run).await;
                result.finish(em.as_ref());
                if version == 2 {
                    let outcome = match (&result.error, result.stopped) {
                        (Some(e), _) if e.starts_with("outcome_unknown") => "uncertain",
                        (Some(_), _) => "failed",
                        (_, true) => "cancelled",
                        _ => "completed",
                    };
                    reply(
                        json!({"type":"response", "id":id, "ok":outcome=="completed", "run_id":run_id,
                        "outcome":outcome,"error":result.error}),
                    );
                } else {
                    response(&id, true, None);
                }
            }
            "reset" => {
                e_lib::engine::jobs::stop_session(&session);
                if pinned.as_ref().is_some_and(|r| r.mode.kind.copilot())
                    && e_lib::engine::copilot::has_session(&session)
                {
                    e_lib::engine::copilot::delete_session(&session)?;
                }
                session = uuid::Uuid::new_v4().simple().to_string();
                pinned = None;
                agent.reset();
                response(&id, true, None);
            }
            _ => response(&id, false, Some("unknown command")),
        }
    }
    e_lib::engine::mcp::shutdown(&tools);
    e_lib::engine::jobs::shutdown_all();
    if pinned.as_ref().is_some_and(|r| r.mode.kind.copilot()) && e_lib::engine::copilot::has_session(&session) {
        e_lib::engine::copilot::delete_session(&session)?;
    }
    Ok(())
}
