//! Project only typed fields. Build names, task display names, URLs, paths,
//! identities, issue bodies and log lines never enter the returned value.

use super::*;

pub(super) fn matches(value: &Value, expected: &str) -> bool {
    value.as_str().is_some_and(|s| s.eq_ignore_ascii_case(expected))
}

pub(super) fn scoped(value: &Value, b: &Binding) -> bool {
    let named = |v: &Value, name: &str| matches(v.get("name").unwrap_or(v), name);
    value.get("organization").is_none_or(|v| named(v, &b.organization))
        && value.get("project").is_none_or(|v| named(v, &b.project))
        && value.get("repositoryId").is_none_or(|v| matches(v, &b.repository))
        && value.get("repository").is_none_or(|v| {
            matches(&v["id"], &b.repository)
                && v.get("project").is_none_or(|p| named(p, &b.project))
        })
}

// The service can return Azure enum names or the corresponding numeric SDK values.
pub(super) fn tag(value: &Value, known: &[(u64, &'static str)]) -> Option<&'static str> {
    known.iter().find_map(|&(id, label)| {
        (value == id || matches(value, label)).then_some(label)
    })
}

fn utc(value: &Value) -> Option<&str> {
    let s = value.as_str()?;
    let date = s.strip_suffix('Z')?;
    let (time, fraction) = date.split_once('.').map_or((date, None), |(t, f)| (t, Some(f)));
    if time.len() != 19 || !time.bytes().zip(b"0000-00-00T00:00:00").all(|(c, &pattern)| {
        if pattern == b'0' { c.is_ascii_digit() } else { c == pattern }
    }) || fraction.is_some_and(|f| !(1..=7).contains(&f.len()) || !f.bytes().all(|c| c.is_ascii_digit())) {
        return None;
    }
    Some(s)
}

pub(super) fn build(row: &Value, id: u64, b: &Binding) -> Reply {
    if row["id"] != id || row.get("buildId").is_some_and(|v| v != id)
        || !scoped(row, b) || !scoped(&row["definition"], b)
        || !matches(&row["project"]["name"], &b.project)
        || !matches(&row["repository"]["id"], &b.repository)
        || !matches(&row["repository"]["type"], "TfsGit") || row["deleted"] == true
    {
        return Err(DENIED.into());
    }
    let revision = sha(&row["sourceVersion"]).ok_or(SCHEMA)?;
    let pipeline = number(&row["definition"]["id"]).ok_or(SCHEMA)?;
    let status = tag(&row["status"], &[
        (1,"inProgress"),(2,"completed"),(4,"cancelling"),(8,"postponed"),(32,"notStarted"),
    ]).ok_or(SCHEMA)?;
    let result = tag(&row["result"], &[
        (2,"succeeded"),(4,"partiallySucceeded"),(8,"failed"),(32,"canceled"),
    ]);
    if (status == "completed") != result.is_some() {
        return Err(SCHEMA.into());
    }
    let attempt = number(&row["attempt"]);
    Ok(json!({
        "id":id, "source":{"service":"azure-devops","build_id":id},
        "pipeline":pipeline, "revision":revision, "status":status, "result":result,
        "attempt":attempt, "partial":attempt.is_none(),
        "started":utc(&row["startTime"]), "finished":utc(&row["finishTime"])
    }))
}

fn codes(text: &str, out: &mut Vec<String>) {
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').take(512) {
        if out.len() >= 8 {
            break;
        }
        let valid = ["CS","C","E","LNK","MSB","NETSDK","NU","TS"].iter().any(|prefix| {
            word.strip_prefix(prefix).is_some_and(|n| n.len() == 4 && n.bytes().all(|c| c.is_ascii_digit()))
        });
        if valid && !out.iter().any(|x| x == word) {
            out.push(word.to_owned());
        }
    }
}

fn issue(issue: &Value, diagnostics: &mut Vec<String>) {
    if let Some(code) = issue["code"].as_str() {
        codes(code, diagnostics);
    }
    if let Some(message) = issue["message"].as_str() {
        codes(message, diagnostics);
    }
}

fn task(row: &Value) -> &'static str {
    let name = row["task"]["name"].as_str().or_else(|| row["name"].as_str());
    match name {
        Some("DotNetCoreCLI" | "MSBuild" | "VSBuild" | "Compile" | "Build") => "build",
        Some("VSTest" | "Test") => "test",
        Some("NuGetCommand" | "Restore") => "restore",
        Some("Checkout") => "checkout",
        Some("CmdLine" | "PowerShell" | "Bash") => "script",
        Some("Npm") => "npm",
        _ => "unknown",
    }
}

// Attempts belong to timeline records, not buildNumberRevision. Never assign a
// retry to attempt one when a report or an older timeline omits this metadata.
fn attempt(row: &Value, records: &[Value]) -> Option<u64> {
    let own = number(&row["attempt"]);
    let job = row["parentId"].as_str().and_then(|id| {
        records.iter().find(|p| p["id"] == id && matches(&p["type"], "Job"))
    });
    let parent = job.and_then(|p| number(&p["attempt"]));
    match (own, parent) {
        (Some(a), Some(b)) if a != b => None,
        _ => own.or(parent),
    }
}

pub(super) fn failures(out: &mut Value, report: &Value, args: &Value) -> Option<u64> {
    let records = report["timeline"]["records"].as_array()
        .or_else(|| report["records"].as_array())
        .or_else(|| report["issues"].as_array())
        .map(Vec::as_slice).unwrap_or_default();
    let mut steps = Vec::new();
    let mut log = None;
    for row in records.iter().take(512) {
        let failed_task = matches(&row["type"], "Task")
            && tag(&row["result"], &[(2,"failed")]).is_some();
        if !failed_task && tag(&row["type"], &[(1,"error")]).is_none() {
            continue;
        }
        let attempt = attempt(row, records);
        let step = number(&row["order"]);
        if number(&args["attempt"]).is_some_and(|n| attempt != Some(n))
            || number(&args["step"]).is_some_and(|n| step != Some(n))
        {
            continue;
        }
        let mut diagnostics = Vec::new();
        issue(row, &mut diagnostics);
        if let Some(issues) = row["issues"].as_array() {
            for error in issues.iter().take(16).filter(|e| tag(&e["type"], &[(1,"error")]).is_some()) {
                issue(error, &mut diagnostics);
            }
        }
        if diagnostics.is_empty() && log.is_none() {
            log = number(&row["log"]["id"]);
        }
        steps.push(json!({"attempt":attempt,"step":step,"category":task(row),"diagnostics":diagnostics}));
        if steps.len() == 8 {
            break;
        }
    }
    if steps.is_empty() {
        out["reason"] = json!("no_matching_step_evidence");
    }
    out["failures"] = Value::Array(steps);
    out["partial"] = json!(true);
    out["omitted"] = json!(["raw_log","environment"]);
    log
}

pub(super) fn log_codes(value: &Value) -> Vec<String> {
    let mut result = vec![];
    let mut scan = |line: &str| {
        if line.len() <= 4096 && line.to_ascii_lowercase().contains("error") {
            codes(line, &mut result);
        }
    };
    if let Some(rows) = value.as_array().or_else(|| value["value"].as_array()) {
        for line in rows.iter().take(64).filter_map(Value::as_str) {
            scan(line);
        }
    } else if let Some(text) = value.as_str() {
        for line in text.lines().take(64) {
            scan(line);
        }
    }
    result
}
