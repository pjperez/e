//! Only the grouped actions documented for the hosted server. No fallback to
//! local/legacy tools, generic patches, organization-wide queries or REST.
//! Comments are append-only: check the item revision or PR head immediately
//! before posting, not an atomic CAS. Priority changes require `test /rev`.

use super::*;
use evidence::{matches, scoped, tag};

const PRIORITY: &str = "Microsoft.VSTS.Common.Priority";
const FIELDS: [&str; 4] = ["System.TeamProject", "System.WorkItemType", "System.State", PRIORITY];

fn priority_patch(rev: &Value, priority: &Value) -> Value {
    json!([
        {"op":"test","path":"/rev","value":rev},
        {"op":"replace","path":"/fields/Microsoft.VSTS.Common.Priority","value":priority}
    ])
}

// Also enforced by the HTTP transport before it attaches the bearer token.
pub(super) fn reviewed(readonly: bool, name: &str, a: &Value) -> bool {
    let Some(fields) = a.as_object() else { return false };
    if !a["project"].as_str().is_some_and(project) {
        return false;
    }
    let id = |key: &str| number(&a[key]).is_some();
    let repo = a["repositoryId"].as_str().is_some_and(repository);
    let pr = repo && id("pullRequestId");
    match (readonly, name, a["action"].as_str().unwrap_or_default(), fields.len()) {
        (true, "wit_work_item", "get", 4) => id("id") && a["fields"] == json!(FIELDS),
        (true, "wit_work_item", "my", 5) => a["type"] == "assignedtome"
            && a["includeCompleted"] == false && number(&a["top"]).is_some_and(|n| n <= 10),
        (true, "wit_work_item", "get_batch", 4) => a["fields"] == json!(FIELDS)
            && a["ids"].as_array().is_some_and(|ids| {
                (1..=10).contains(&ids.len()) && ids.iter().all(|v| number(v).is_some())
            }),
        (true, "repo_pull_request", "get", 4) | (true, "repo_pull_request_thread", "list", 4) => pr,
        (true, "repo_pull_request", "get_changes", 8) => pr && id("iterationId")
            && a["top"] == 25 && a["includeDiffs"] == false && a["includeLineContent"] == false,
        (true, "pipelines_build", "list", 6) => repo && a["repositoryType"] == "TfsGit"
            && a["top"] == 1 && a["buildIds"].as_array().is_some_and(|v| v.len() == 1 && number(&v[0]).is_some()),
        (true, "pipelines_build", "get_status", 3) | (true, "pipelines_build_log", "list", 3) => id("buildId"),
        (true, "pipelines_build_log", "get_content", 6) => id("buildId") && id("logId")
            && a["startLine"].as_u64().zip(number(&a["endLine"]))
                .is_some_and(|(start, end)| start < end && end - start <= 64),
        (false, "wit_work_item_comment_write", "add", 4) => id("workItemId") && plain_text(&a["text"]),
        (false, "repo_pull_request_thread_write", "create", 5) => pr && plain_text(&a["content"]),
        (false, "wit_work_item_write", "update", 4) => {
            let updates = &a["updates"];
            let rev = &updates[0]["value"];
            let priority = &updates[1]["value"];
            id("id") && number(rev).is_some() && number(priority).is_some_and(|n| n <= 4)
                && updates == &priority_patch(rev, priority)
        }
        _ => false,
    }
}

fn payload(mut result: Value, log: bool) -> Reply {
    if result.get("isError").is_some_and(|v| v != false) || result.get("error").is_some() {
        return Err(SCHEMA.into());
    }
    let value = if let Some(data) = result.get_mut("structuredContent") {
        if !data.is_object() {
            return Err(SCHEMA.into());
        }
        data.take()
    } else {
        let [part] = result["content"].as_array().ok_or(SCHEMA)?.as_slice() else {
            return Err(SCHEMA.into());
        };
        if part["type"] != "text" {
            return Err(SCHEMA.into());
        }
        let text = part["text"].as_str().ok_or(SCHEMA)?;
        match serde_json::from_str(text) {
            Ok(data) => data,
            Err(_) if log => Value::String(text.to_owned()),
            Err(_) => return Err(SCHEMA.into()),
        }
    };
    if value.get("error").is_some() || value.get("isError").is_some_and(|v| v != false) {
        return Err(SCHEMA.into());
    }
    Ok(value)
}

fn rows<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], String> {
    value.as_array().or_else(|| value[key].as_array()).or_else(|| value["value"].as_array())
        .map(Vec::as_slice).ok_or_else(|| SCHEMA.into())
}

fn unavailable(error: &str) -> bool {
    matches!(error, "not_found" | "limit_reached" | "temporarily_unavailable")
}

fn label(v: &Value, labels: &[&'static str]) -> Option<&'static str> {
    labels.iter().copied().find(|s| matches(v, s))
}

fn item(row: &Value, id: u64, b: &Binding) -> Reply {
    let fields = &row["fields"];
    if row["id"] != id || !scoped(row, b) || !matches(&fields["System.TeamProject"], &b.project)
        || fields.get("System.Id").is_some_and(|n| n != id)
    {
        return Err(DENIED.into());
    }
    let revision = number(&row["rev"]).ok_or(SCHEMA)?;
    let kind = label(&fields["System.WorkItemType"], &[
        "Bug","Task","Issue","Feature","Epic","User Story","Product Backlog Item","Test Case",
    ]);
    let state = label(&fields["System.State"], &[
        "New","Approved","Committed","Active","Resolved","Closed","Removed","To Do","In Progress","Done",
    ]);
    let priority = number(&fields[PRIORITY]).filter(|&n| n <= 4);
    Ok(json!({"id":id,"revision":revision,"type":kind,"state":state,"priority":priority,
        "source":{"service":"azure-devops","work_item_id":id},"partial":kind.is_none() || state.is_none()}))
}

fn pr(row: &Value, id: u64, b: &Binding) -> Reply {
    if !scoped(row, b) || row["pullRequestId"] != id || !matches(&row["repository"]["id"], &b.repository)
        || !matches(&row["repository"]["project"]["name"], &b.project)
    {
        return Err(DENIED.into());
    }
    let state = tag(&row["status"], &[(1,"active"),(2,"abandoned"),(3,"completed")]).ok_or(SCHEMA)?;
    let revision = sha(&row["lastMergeSourceCommit"]["commitId"]);
    let target = sha(&row["lastMergeTargetCommit"]["commitId"]);
    let merge = tag(&row["mergeStatus"], &[
        (1,"queued"),(2,"conflicts"),(3,"succeeded"),(4,"rejectedByPolicy"),(5,"failure"),
    ]);
    let checks = row["statuses"].as_array().map(|list| {
        list.iter().take(20).map(|status| tag(&status["state"], &[
            (1,"pending"),(2,"succeeded"),(3,"failed"),(4,"error"),(5,"notApplicable"),
        ])).collect::<Vec<_>>()
    });
    Ok(json!({"id":id,"source":{"service":"azure-devops","pr_id":id},"state":state,
        "revision":revision,"target_revision":target,"merge_status":merge,"checks":checks,
        "partial":revision.is_none() || target.is_none() || checks.is_none()
            || row["statuses"].as_array().is_some_and(|v| v.len()>20)}))
}

fn comment_receipt(value: &Value, target: u64, is_pr: bool, b: &Binding) -> Reply {
    let (id_field, target_field) = if is_pr {
        ("threadId", "pullRequestId")
    } else {
        ("commentId", "workItemId")
    };
    let effect_id = number(value.get(id_field).unwrap_or(&value["id"])).ok_or(UNKNOWN)?;
    if !scoped(value, b) || value.get("id").is_some_and(|v| v != effect_id)
        || value.get(target_field).is_some_and(|v| v != target)
        || (!is_pr && value["workItemId"] != target)
    {
        return Err(UNKNOWN.into());
    }
    Ok(json!({"id":effect_id,"target":target,"status":"posted"}))
}

impl<T: Wire> Service<'_, T> {
    async fn mcp(&self, readonly: bool, tool: &'static str, mut arguments: Value) -> Reply {
        arguments["project"] = json!(self.b.project);
        if !reviewed(readonly, tool, &arguments) {
            return Err(DENIED.into());
        }
        let endpoint = format!("https://mcp.dev.azure.com/{}", self.b.organization);
        let log = tool == "pipelines_build_log" && arguments["action"] == "get_content";
        let result = self.request(Request::Mcp { endpoint, readonly, tool, arguments }).await?;
        let data = payload(result, log).map_err(|e| if readonly { e } else { UNKNOWN.into() })?;
        if !scoped(&data, self.b) {
            return Err(if readonly { DENIED } else { UNKNOWN }.into());
        }
        Ok(data)
    }

    pub(super) async fn hosted(&self, name: &str, a: &Value) -> Reply {
        match name {
            "ado_work_item" | "ado_comment_work_item" | "ado_update_work_item" => {
                let id = number(&a["work_item_id"]).ok_or(INVALID)?;
                let raw = self.mcp(true, "wit_work_item", json!({"action":"get","id":id,"fields":FIELDS})).await?;
                let current = item(&raw, id, self.b)?;
                if name == "ado_work_item" {
                    return Ok(current);
                }
                if current["revision"] != a["revision"] {
                    return Err(STALE.into());
                }
                if name == "ado_comment_work_item" {
                    let ack = self.mcp(false, "wit_work_item_comment_write", json!({
                        "action":"add","workItemId":id,"text":a["text"]
                    })).await?;
                    return comment_receipt(&ack, id, false, self.b);
                }
                if current["priority"] != a["from_priority"] {
                    return Err(STALE.into());
                }
                let ack = self.mcp(false, "wit_work_item_write", json!({
                    "action":"update","id":id,"updates":priority_patch(&a["revision"], &a["priority"])
                })).await?;
                let updated = item(&ack, id, self.b).map_err(|_| UNKNOWN)?;
                if updated["priority"] != a["priority"] || updated["revision"] != number(&a["revision"]).ok_or(UNKNOWN)? + 1 {
                    return Err(UNKNOWN.into());
                }
                Ok(updated)
            }
            "ado_my_work" => self.assigned(number(&a["limit"]).ok_or(INVALID)? as usize).await,
            "ado_pr_summary" | "ado_pr_changes" | "ado_comment_pr" => self.pull_request(name, a).await,
            "ado_build_status" | "ado_build_failure" => self.build_read(name, a).await,
            _ => Err("unsupported".into()),
        }
    }

    async fn assigned(&self, limit: usize) -> Reply {
        let data = self.mcp(true, "wit_work_item", json!({
            "action":"my","type":"assignedtome","includeCompleted":false,"top":limit
        })).await?;
        let refs = rows(&data, "results")?;
        let mut ids = vec![];
        for row in refs.iter().take(limit) {
            let id = number(&row["id"]).ok_or(SCHEMA)?;
            if !scoped(row, self.b) || ids.contains(&id) {
                return Err(DENIED.into());
            }
            ids.push(id);
        }
        let mut items = vec![];
        if !ids.is_empty() {
            let batch = self.mcp(true, "wit_work_item", json!({
                "action":"get_batch","ids":ids,"fields":FIELDS
            })).await?;
            for row in rows(&batch, "workItems")? {
                let id = number(&row["id"]).ok_or(SCHEMA)?;
                let index = ids.iter().position(|&n| n == id).ok_or(DENIED)?;
                ids.swap_remove(index);
                items.push(item(row, id, self.b)?);
            }
            if !ids.is_empty() {
                return Err("incomplete_work_item_batch".into());
            }
        }
        let partial = refs.len() > limit || data["hasMore"].as_bool().unwrap_or(refs.len() == limit);
        Ok(json!({"items":items,"partial":partial}))
    }

    async fn pull_request(&self, name: &str, a: &Value) -> Reply {
        let id = number(&a["pr_id"]).ok_or(INVALID)?;
        let repo = &self.b.repository;
        let raw = self.mcp(true, "repo_pull_request", json!({
            "action":"get","repositoryId":repo,"pullRequestId":id
        })).await?;
        let mut summary = pr(&raw, id, self.b)?;
        if name == "ado_comment_pr" {
            if summary["revision"] != a["revision"] || summary["state"] != "active" {
                return Err(STALE.into());
            }
            let ack = self.mcp(false, "repo_pull_request_thread_write", json!({
                "action":"create","repositoryId":repo,"pullRequestId":id,"content":a["text"]
            })).await?;
            return comment_receipt(&ack, id, true, self.b);
        }
        if name == "ado_pr_changes" {
            let data = self.mcp(true, "repo_pull_request", json!({
                "action":"get_changes","repositoryId":repo,"pullRequestId":id,"iterationId":a["iteration"],
                "top":25,"includeDiffs":false,"includeLineContent":false
            })).await?;
            if data.get("pullRequestId").is_some_and(|n| n != id)
                || data.get("iterationId").is_some_and(|n| n != &a["iteration"])
            {
                return Err(DENIED.into());
            }
            let changes = if data["changes"].is_array() { rows(&data, "changes")? } else { rows(&data, "changeEntries")? };
            let mut counts = json!({});
            for change in changes.iter().take(25) {
                let kind = tag(&change["changeType"], &[(1,"add"),(2,"edit"),(8,"rename"),(16,"delete")]).unwrap_or("other");
                counts[kind] = json!(counts[kind].as_u64().unwrap_or(0) + 1);
            }
            return Ok(json!({"id":id,"iteration":a["iteration"],"counts":counts,
                "partial":changes.len() >= 25 || number(&data["nextSkip"]).is_some()}));
        }
        let data = self.mcp(true, "repo_pull_request_thread", json!({
            "action":"list","repositoryId":repo,"pullRequestId":id
        })).await?;
        if data.get("pullRequestId").is_some_and(|n| n != id) {
            return Err(DENIED.into());
        }
        let threads = rows(&data, "threads")?;
        let mut unresolved = Some(0);
        for thread in threads {
            if !scoped(thread, self.b) || thread.get("pullRequestId").is_some_and(|n| n != id) {
                return Err(DENIED.into());
            }
            if thread["isDeleted"] == true {
                continue;
            }
            match tag(&thread["status"], &[
                (1,"active"),(2,"fixed"),(3,"wontFix"),(4,"closed"),(5,"byDesign"),(6,"pending"),
            ]) {
                Some("active" | "pending") => unresolved = unresolved.map(|n| n + 1),
                Some(_) => (),
                None => unresolved = None,
            }
        }
        if unresolved.is_none() || data["hasMore"] == true || !data["continuationToken"].is_null() {
            summary["partial"] = json!(true);
            unresolved = None;
        }
        summary["unresolved_threads"] = json!(unresolved);
        Ok(summary)
    }

    async fn build_read(&self, name: &str, a: &Value) -> Reply {
        let id = build_id(a, self.b).ok_or(INVALID)?;
        // A status report alone may not identify its repo or source revision.
        let data = self.mcp(true, "pipelines_build", json!({
            "action":"list","buildIds":[id],"repositoryId":self.b.repository,"repositoryType":"TfsGit","top":1
        })).await?;
        let [row] = rows(&data, "builds")? else { return Err("build_not_found_or_ambiguous".into()) };
        let mut summary = evidence::build(row, id, self.b)?;
        if name == "ado_build_status" {
            return Ok(summary);
        }
        let report = self.mcp(true, "pipelines_build", json!({"action":"get_status","buildId":id})).await?;
        if (report["buildId"] != id && report["id"] != id)
            || report.get("id").is_some_and(|n| n != id) || report.get("buildId").is_some_and(|n| n != id)
            || report.get("sourceVersion").is_some_and(|v| v != &summary["revision"])
        {
            return Err(DENIED.into());
        }
        let log_id = evidence::failures(&mut summary, &report, a);
        if let Some(log) = log_id {
            self.read_log(&mut summary, id, log, 0, 64).await?;
        } else if summary["failures"] == json!([]) && summary["result"] == "failed"
            && a.get("attempt").is_none() && a.get("step").is_none()
        {
            // Some report versions only return opaque HTML. Sample one
            // bounded log tail as unassigned evidence, never as a known step.
            let logs = match self.mcp(true, "pipelines_build_log", json!({"action":"list","buildId":id})).await {
                Ok(value) => value,
                Err(e) if unavailable(&e) => {
                    summary["reason"] = json!("logs_unavailable");
                    return Ok(summary);
                }
                Err(e) => return Err(e),
            };
            let entries = rows(&logs, "logs")?;
            if logs.get("buildId").is_some_and(|n| n != id)
                || entries.iter().any(|row| !scoped(row, self.b) || row.get("buildId").is_some_and(|n| n != id))
            {
                return Err(DENIED.into());
            }
            let candidate = entries.iter().filter_map(|v| {
                Some((number(&v["lineCount"])?, number(&v["id"])?))
            }).max();
            if let Some((end, log)) = candidate {
                self.read_log(&mut summary, id, log, end.saturating_sub(64), end).await?;
            } else {
                summary["reason"] = json!("logs_unavailable");
            }
        }
        Ok(summary)
    }

    async fn read_log(&self, out: &mut Value, id: u64, log: u64, start: u64, end: u64) -> Result<(), String> {
        let result = self.mcp(true, "pipelines_build_log", json!({
            "action":"get_content","buildId":id,"logId":log,"startLine":start,"endLine":end
        })).await;
        match result {
            Ok(value) => {
                if value.get("buildId").is_some_and(|n| n != id) || value.get("logId").is_some_and(|n| n != log) {
                    return Err(DENIED.into());
                }
                out["log_diagnostics"] = json!(evidence::log_codes(&value));
            }
            Err(e) if unavailable(&e) => out["reason"] = json!("logs_unavailable"),
            Err(e) => return Err(e),
        }
        Ok(())
    }
}
