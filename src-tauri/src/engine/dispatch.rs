//! All agent entry points, including SDK callbacks and nested script calls,
//! operate on the same frozen workspace and live cancellation flag.
use super::{
    agent::{tool_preview, Config},
    approval, browse, codemode,
    integrations::{self, Access},
    plugins,
    tools::{self, ToolContext, ToolRegistry},
    ToolCall,
};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

pub struct Run {
    pub id: String,
    pub sequence: Arc<AtomicU64>,
    pub ctx: ToolContext,
    pub cancelled: Arc<AtomicBool>,
    pub access: Access,
    tools: Arc<ToolRegistry>,
    yolo: bool,
    seen: Mutex<HashSet<(String, String)>>,
    approval_queue: tokio::sync::Mutex<()>,
}

impl Run {
    pub fn new(
        cfg: &Config,
        session: String,
        tools: Arc<ToolRegistry>,
        access: Access,
        cancelled: Arc<AtomicBool>,
    ) -> Arc<Self> {
        access.watch(&cancelled);
        Arc::new(Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            sequence: Arc::new(AtomicU64::new(0)),
            ctx: ToolContext {
                session,
                workspace: cfg.workspace.clone().into(),
                sandbox: cfg.sandbox && !access.restricted() && super::mxc::available(),
                cancelled: cancelled.clone(),
            },
            cancelled,
            access,
            tools,
            yolo: cfg.yolo,
            seen: Mutex::new(HashSet::new()),
            approval_queue: tokio::sync::Mutex::new(()),
        })
    }

    fn allows(&self, name: &str) -> bool {
        if self.access.route.review.is_some() {
            return false;
        }
        if name == "codemode" {
            return codemode::hosted();
        }
        if tools::RISKY.contains(&name) && !self.yolo && !self.ctx.sandbox && !approval::hosted() {
            return false;
        }
        !self.access.restricted() || matches!(name, "read_file" | "list_dir")
    }

    pub fn schema(&self) -> Vec<Value> {
        let mut schema = self.tools.filtered_schema(&self.ctx, |name| self.allows(name));
        schema.extend(self.access.schema());
        schema
    }

    pub fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Stopped by user.".into());
        }
        Ok(())
    }

    pub async fn invoke(self: &Arc<Self>, tc: ToolCall, parent: Option<String>) -> (bool, String) {
        match self.execute(tc, parent).await {
            Ok(value) => (true, value),
            Err(message) => (false, message),
        }
    }

    async fn execute(self: &Arc<Self>, tc: ToolCall, parent: Option<String>) -> Result<String, String> {
        self.check()?;
        let _script = parent.as_deref().map(|sid| codemode::claim(sid, self)).transpose()?;
        if tc.id.is_empty()
            || !self
                .seen
                .lock()
                .map_err(|_| "Cannot check the tool ID.")?
                .insert((parent.clone().unwrap_or_default(), tc.id.clone()))
        {
            return Err("Duplicate or missing tool call ID. The operation was not repeated.".into());
        }
        let name = tc.name.as_str();
        if self.access.route.review.is_some() {
            return Err("A second opinion cannot use tools.".into());
        }
        if parent.is_some() && name == "codemode" {
            return Err("Nested Codemode is unavailable.".into());
        }
        if matches!(name, "e_find_tools" | "e_call_tool") {
            let _turn = if self.access.needs_consent(&tc.arguments) {
                Some(self.approval_queue.lock().await)
            } else {
                None
            };
            if !self.access.restricted() {
                if let Some(reason) = plugins::veto(&self.ctx.session, name, &tc.arguments) {
                    return Err(format!("Blocked by a plugin: {reason}"));
                }
            }
            self.check()?;
            return self.access.call(name, &tc.arguments, &self.cancelled).await;
        }
        if !self.allows(name) || integrations::reserved(name) {
            return Err("Tool unavailable in this run.".into());
        }
        if !self.access.restricted() {
            if let Some(reason) = plugins::veto(&self.ctx.session, name, &tc.arguments) {
                return Err(format!("Blocked by a plugin: {reason}"));
            }
        }
        if name == "codemode" {
            self.check()?;
            return codemode::execute(self, tc.arguments);
        }
        if self.access.restricted() {
            let root = self.ctx.dir()?;
            let path =
                browse::restricted_path(&root, tc.arguments.get("path").and_then(Value::as_str).unwrap_or("."))?;
            return match name {
                "read_file" => {
                    let f = browse::read_text(&root, &path)?;
                    if f.binary {
                        return Err("Binary file withheld.".into());
                    }
                    Ok(f.text)
                }
                "list_dir" => Ok(browse::list(&root, &path)?
                    .entries
                    .into_iter()
                    .map(|e| e.name)
                    .collect::<Vec<_>>()
                    .join("\n")),
                _ => Err("Only project reads are available here.".into()),
            };
        }
        if tools::RISKY.contains(&name) && !self.yolo && !self.ctx.sandbox {
            let _turn = self.approval_queue.lock().await;
            self.check()?;
            if !approval::request(&self.ctx.session, name, &tool_preview(&tc), &self.cancelled) {
                return Err(if self.cancelled.load(Ordering::SeqCst) {
                    "Stopped by user"
                } else {
                    "Denied by user"
                }
                .into());
            }
        }
        self.check()?;
        let (ok, output) = tools::run_tool(&self.tools, &self.ctx, name, tc.arguments);
        if ok {
            Ok(output)
        } else {
            Err(output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        integrations::Host,
        persistence::TestDir,
        route::{Review, Route},
    };
    use serde_json::json;

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            name: name.to_owned(),
            arguments: args,
            id: uuid::Uuid::new_v4().to_string(),
        }
    }

    #[tokio::test]
    async fn changing_another_project_does_not_interrupt_local_writes() {
        let dir = TestDir::new();
        let host = Arc::new(Host::empty(false, dir.0.clone()));
        let tools = Arc::new(ToolRegistry::new());
        let mut cfg = Config::empty();
        cfg.workspace = dir.0.to_string_lossy().into_owned();
        cfg.yolo = true;
        let start = |project: &str, root: &std::path::Path| {
            let access = Access::new(host.clone(), Route::default(), project, root, &[]).unwrap();
            Run::new(
                &cfg,
                format!("chat-{project}"),
                tools.clone(),
                access,
                Arc::new(AtomicBool::new(false)),
            )
        };
        let a = start("alpha", &dir.0);
        let b = start("beta", &dir.0);
        let tasks = start("tasks", std::path::Path::new(""));
        host.revoke_project("alpha");
        host.disable_plugin("included:learn", &["included:learn".into()]);
        for (run, path) in [(&b, "project.txt"), (&tasks, "tasks.txt")] {
            let write = call("write_file", json!({"path":path, "content":"finished"}));
            let (ok, result) = run.invoke(write, None).await;
            assert!(ok, "{result}");
            assert_eq!(std::fs::read_to_string(dir.0.join(path)).unwrap(), "finished");
            assert!(!run.cancelled.load(Ordering::SeqCst));
            run.check().unwrap();
        }
        tasks.cancelled.store(true, Ordering::SeqCst);
        for run in [&a, &tasks] {
            let write = call("write_file", json!({"path":"stopped.txt", "content":"unexpected"}));
            assert!(!run.invoke(write, None).await.0);
        }
        assert!(!dir.0.join("stopped.txt").exists());
        b.check().unwrap();
    }

    #[tokio::test]
    async fn no_desktop_cannot_satisfy_a_required_local_approval() {
        let dir = TestDir::new();
        let mut cfg = Config::empty();
        cfg.workspace = dir.0.to_string_lossy().into_owned();
        let host = Arc::new(Host::empty(false, dir.0.clone()));
        let access = Access::new(host, Route::default(), "", &dir.0, &[]).unwrap();
        let run = Run::new(
            &cfg, "chat".into(), Arc::new(ToolRegistry::new()), access, Arc::new(AtomicBool::new(false)),
        );
        for name in tools::RISKY {
            assert!(!run.schema().iter().any(|tool| tool["function"]["name"] == name));
        }
        let write = call("write_file", json!({"path":"unapproved.txt","content":"unexpected"}));
        assert!(!run.invoke(write, None).await.0);
        assert!(!dir.0.join("unapproved.txt").exists());
    }

    #[tokio::test]
    async fn protected_tools_do_not_inherit_local_yolo_or_a_different_chat() {
        let dir = TestDir::new();
        std::fs::write(dir.0.join(".env"), "private-marker").unwrap();
        std::fs::write(dir.0.join("code.rs"), "fixture").unwrap();
        let mut cfg = Config::empty();
        cfg.workspace = dir.0.to_string_lossy().into_owned();
        cfg.yolo = true;
        let host = Arc::new(Host::empty(true, dir.0.clone()));
        let access = Access::new(host.clone(), Route::default(), "", &dir.0, &[]).unwrap();
        let run = Run::new(
            &cfg,
            "chat".into(),
            Arc::new(ToolRegistry::new()),
            access,
            Arc::new(AtomicBool::new(false)),
        );
        let request = call("read_file", json!({"path":"code.rs"}));
        assert_eq!(run.invoke(request.clone(), None).await, (true, "fixture".into()));
        assert!(!run.invoke(request, None).await.0);
        for request in [
            call("read_file", json!({"path":".env"})),
            call("read_file", json!({"path":"..\\outside"})),
            call("write_file", json!({"path":"code.rs","content":"unexpected"})),
            call("powershell", json!({"command":"Write-Output unexpected"})),
            call("ado_comment_pr", json!({})),
        ] {
            let (ok, result) = run.invoke(request, None).await;
            assert!(!ok && !result.contains("private-marker"));
        }
        assert_eq!(std::fs::read_to_string(dir.0.join("code.rs")).unwrap(), "fixture");
        let query = call("e_find_tools", json!({"query":"learn_search"}));
        assert!(!run.invoke(query.clone(), Some("unrelated".into())).await.0);
        let (ok, matches) = run.invoke(query, None).await;
        assert!(ok);
        let handle = serde_json::from_str::<Value>(&matches).unwrap()[0]["handle"].clone();
        let args = json!({"handle":handle,"arguments":{"query":"MSAL"}});
        let (ok, error) = run.invoke(call("e_call_tool", args), None).await;
        assert!(!ok && error.contains("approval_required"));
    }

    #[tokio::test]
    async fn review_has_no_tools_even_if_the_model_requests_one_directly() {
        let cfg = Config::empty();
        let route = Route {
            review: Some(Review::default()),
            ..Route::default()
        };
        let host = Arc::new(Host::empty(false, Default::default()));
        let access = Access::new(host, route, "", std::path::Path::new(""), &[]).unwrap();
        let run = Run::new(
            &cfg,
            "review".into(),
            Arc::new(ToolRegistry::new()),
            access,
            Arc::new(AtomicBool::new(false)),
        );
        assert!(run.schema().is_empty());
        assert!(!run.invoke(call("e_find_tools", json!({"query":"learn"})), None).await.0);
        assert!(!run.invoke(call("list_dir", json!({})), None).await.0);
    }
}
