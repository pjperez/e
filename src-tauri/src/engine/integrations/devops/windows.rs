//! Separate Azure DevOps REST 7.1 audience. Requires Build read/execute and Git
//! read on the approved repo, not an MCP token. The owner must review the
//! definition, repository code, billing, service permissions and retention.
//! A definition revision does NOT pin the contents of a YAML file in Git.
//! For cancellation, the host must authorize the exact job_ref (a queue
//! receipt for the same grant) as well as the immutable expected revision.

use super::*;
use evidence::{matches, scoped};
use std::time::Duration;

pub(super) fn options(b: &Binding) -> Value {
    json!({"pipeline_ref":b.pipeline,"pipeline_version":b.pipeline_version,
        "windows_image":b.windows_image,"max_minutes":30,"cost":"unknown",
        "local_changes_included":false,"service_retains_logs":true,
        "requires":"approved single Windows Verify job and published full commit SHA"})
}

fn definition<'a>(value: &'a Value, b: &Binding) -> Result<&'a str, String> {
    if value["id"] != b.pipeline || !scoped(value, b)
        || !matches(&value["project"]["name"], &b.project)
        || !matches(&value["repository"]["id"], &b.repository)
        || !matches(&value["repository"]["type"], "TfsGit")
    {
        return Err(DENIED.into());
    }
    if value["revision"] != b.pipeline_version {
        return Err(STALE.into());
    }
    if value["type"] != "build" || value["queueStatus"] != "enabled"
        || value["queue"]["pool"]["isHosted"] != true || value["process"]["type"] != 2
        || value["repository"]["checkoutSubmodules"] == true || !value["dropLocation"].is_null()
        || value.get("quality").is_some_and(|v| v != "definition")
        || value.get("variableGroups").is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
    {
        return Err("unsupported_verification_definition".into());
    }
    let file = value["process"]["yamlFilename"].as_str().ok_or(SCHEMA)?;
    let file = file.strip_prefix('/').unwrap_or(file);
    if file.len() > 192 || !(file.ends_with(".yml") || file.ends_with(".yaml"))
        || !file.split('/').all(|part| !matches!(part, "" | "." | "..")
            && part.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)))
    {
        return Err(DENIED.into());
    }
    Ok(file)
}

// A deliberately small, literal profile rather than trying to recognize safe
// YAML by keyword. No templates, expressions, extra steps, uploads, deployment,
// secrets, mutable image aliases or caller-supplied commands. Never send this
// text to Azure: it must be present in the repository at the selected SHA.
fn supported_yaml(text: &str, image: &str) -> bool {
    let prefix = format!("trigger: none
pool:
  vmImage: {image}
jobs:
- job: Verify
  timeoutInMinutes: 30
  steps:
  - checkout: self
    clean: true
    persistCredentials: false
");
    let normalized = text.replace("\r\n", "\n");
    let normalized = normalized.strip_suffix('\n').unwrap_or(&normalized);
    matches!(normalized.strip_prefix(&prefix),
        Some("  - script: cargo test --locked"
            | "  - script: cargo test --locked --manifest-path src-tauri\\Cargo.toml"
            | "  - script: npm ci\n  - script: npm test"
            | "  - script: dotnet test"
            | "  - script: python -m unittest"))
}

fn job(row: &Value, b: &Binding, id: u64, revision: &str) -> Reply {
    let mut out = evidence::build(row, id, b)?;
    if out["pipeline"] != b.pipeline || row["reason"] != "manual" {
        return Err(DENIED.into());
    }
    if row["definition"]["revision"] != b.pipeline_version || out["revision"] != revision {
        return Err(STALE.into());
    }
    // Never substitute the configured image, a worker name or the client OS
    // for evidence returned by Azure for this build.
    let image = &row["agentSpecification"]["identifier"];
    let hosted = &row["queue"]["pool"]["isHosted"];
    let image_status = if image == &b.windows_image && hosted == true {
        "matched"
    } else if (!image.is_null() && image != &b.windows_image) || hosted == false {
        "mismatch"
    } else {
        "unknown"
    };
    let success = out["status"] == "completed" && out["result"] == "succeeded";
    let verified = success && image_status == "matched";
    if success && !verified {
        out["result"] = json!("unverified");
    }
    out["image_status"] = json!(image_status);
    out["verified"] = json!(verified);
    out["pipeline_version"] = json!(b.pipeline_version);
    if image_status == "matched" {
        out["reported_image"] = json!(b.windows_image);
    }
    Ok(out)
}

impl<T: Wire> Service<'_, T> {
    async fn rest(&self, method: Method, path: &str, body: Option<Value>) -> Reply {
        let separator = if path.contains('?') { '&' } else { '?' };
        let url = format!("{}/_apis/{path}{separator}api-version=7.1", project_url(self.b));
        self.request(Request::Rest { method, url, body }).await
    }

    async fn queue(&self, revision: &str) -> Reply {
        let b = self.b;
        let definition_path = format!("build/definitions/{}", b.pipeline);
        let current = self.rest(Method::GET, &definition_path, None).await?;
        let path = definition(&current, b)?;
        // One commit-addressed Git item read establishes both publication and
        // the exact definition contents. Never fall back to a branch or HEAD.
        let item_path = format!(
            "git/repositories/{}/items?path=/{path}&versionDescriptor.versionType=commit&versionDescriptor.version={revision}&includeContent=true&$format=json",
            b.repository
        );
        let file = self.rest(Method::GET, &item_path, None).await?;
        if file["commitId"] != revision || file["path"] != format!("/{path}")
            || file["gitObjectType"] != "blob" || file["isSymLink"] == true || !scoped(&file, b)
        {
            return Err("unverified_remote_commit".into());
        }
        if !file["content"].as_str().is_some_and(|s| supported_yaml(s, &b.windows_image)) {
            return Err("unsupported_verification_yaml".into());
        }
        let path = format!("pipelines/{}/runs?pipelineVersion={}", b.pipeline, b.pipeline_version);
        let body = json!({"resources":{"repositories":{"self":{"version":revision}}}});
        let run = self.rest(Method::POST, &path, Some(body)).await?;
        let id = number(&run["id"]).ok_or(UNKNOWN)?;
        let source = &run["resources"]["repositories"]["self"];
        if !scoped(&run, b) || run["pipeline"]["id"] != b.pipeline
            || run["pipeline"]["revision"] != b.pipeline_version
            || source["version"] != revision
            || source["repository"].get("id").is_some_and(|v| !matches(v, &b.repository))
            || source["repository"].get("type").is_some_and(|v| !matches(v, "azureReposGit"))
        {
            return Err(UNKNOWN.into());
        }
        Ok(json!({"id":id,"status":"submitted","revision":revision,"pipeline":b.pipeline,
            "pipeline_version":b.pipeline_version,"verified":false,"local_changes_included":false}))
    }

    pub(super) async fn windows(&self, name: &str, args: &Value) -> Reply {
        let revision = sha(&args["revision"]).ok_or(INVALID)?;
        if name == "windows_verify_commit" {
            return self.queue(revision).await;
        }
        let id = number(&args["job_ref"]).ok_or(INVALID)?;
        let path = format!("build/builds/{id}");
        let build = self.rest(Method::GET, &path, None).await?;
        let mut out = job(&build, self.b, id, revision)?;
        match name {
            "windows_job_status" => Ok(out),
            "windows_job_failure" => {
                if !matches!(out["result"].as_str(), Some("failed" | "partiallySucceeded")) {
                    return Err("no_failed_build".into());
                }
                let timeline = self.rest(Method::GET, &format!("{path}/timeline"), None).await?;
                if !timeline["records"].is_array() || !scoped(&timeline, self.b)
                    || timeline.get("buildId").is_some_and(|v| v != id)
                {
                    return Err(SCHEMA.into());
                }
                evidence::failures(&mut out, &timeline, args);
                Ok(out)
            }
            "windows_request_cancel" => {
                if !matches!(out["status"].as_str(), Some("notStarted" | "inProgress"))
                    || out["image_status"] == "mismatch"
                {
                    return Err("job_not_cancellable".into());
                }
                let row = self.rest(Method::PATCH, &path, Some(json!({"status":"cancelling"}))).await?;
                let ack = job(&row, self.b, id, revision).map_err(|_| UNKNOWN)?;
                let confirmed = ack["status"] == "completed" && ack["result"] == "canceled";
                if !confirmed && ack["status"] != "cancelling" {
                    return Err(UNKNOWN.into());
                }
                Ok(json!({"id":id,"cancellation_requested":true,"cancellation_confirmed":confirmed}))
            }
            _ => Err("unsupported".into()),
        }
    }
}

pub(super) async fn send(method: Method, url: &str, body: Option<Value>, token: &str, cancelled: &AtomicBool) -> Reply {
    const LIMIT: usize = 512 * 1024;
    let client = reqwest::Client::builder().https_only(true).no_proxy()
        .redirect(reqwest::redirect::Policy::none()).retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5)).timeout(Duration::from_secs(15))
        .build().map_err(|_| "client_unavailable")?;
    let mut request = client.request(method, url).bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(payload) = body {
        request = request.json(&payload);
    }
    let exchange = async {
        let mut response = request.send().await.map_err(|_| "service_unavailable")?;
        match response.status().as_u16() {
            200 => (),
            401 => return Err("reauth_required".into()),
            403 => return Err(DENIED.into()),
            404 => return Err("not_found".into()),
            409 | 412 => return Err(STALE.into()),
            429 => return Err("rate_limited".into()),
            _ => return Err("service_unavailable".into()),
        }
        let content_type = response.headers().get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()).and_then(|v| v.split(';').next());
        if !content_type.is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json")) {
            return Err(SCHEMA.into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "incomplete_response")? {
            if bytes.len() + chunk.len() > LIMIT {
                return Err("limit_reached".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| SCHEMA)?;
        if !value.is_object() || value.get("error").is_some() {
            return Err(SCHEMA.into());
        }
        Ok(value)
    };
    tokio::select! {
        biased;
        _ = async {
            while !cancelled.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        } => Err("cancelled".into()),
        result = exchange => result,
    }
}
