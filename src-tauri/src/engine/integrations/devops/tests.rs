use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REPO: &str = "e682662a-78de-4bf7-a26d-dc9c07f6a8e1";
const MARKER: &str = "SYNTHETIC_PRIVATE_MARKER";
const YAML: &str = "trigger: none
pool:
  vmImage: windows-2022
jobs:
- job: Verify
  timeoutInMinutes: 30
  steps:
  - checkout: self
    clean: true
    persistCredentials: false
  - script: cargo test --locked
";

fn binding() -> Binding {
    Binding {
        organization: "sample".into(),
        project: "Test Project".into(),
        repository: REPO.into(),
        pipeline: 5,
        pipeline_version: 8,
        windows_image: "windows-2022".into(),
        ..Default::default()
    }
}

struct Stub {
    replies: Mutex<VecDeque<Reply>>,
    sent: Mutex<Vec<Request>>,
    stop_after: usize,
}

impl Wire for &Stub {
    async fn send(&self, request: Request, token: &str, cancelled: &AtomicBool) -> Reply {
        assert_eq!(token, "test-only");
        assert!(!cancelled.load(Ordering::Acquire));
        let mut sent = self.sent.lock().unwrap();
        sent.push(request);
        if sent.len() == self.stop_after {
            cancelled.store(true, Ordering::Release);
        }
        self.replies.lock().unwrap().pop_front().expect("unexpected request or retry")
    }
}

impl Stub {
    fn new(replies: Vec<Reply>) -> Self {
        Self { replies: Mutex::new(replies.into()), sent: Mutex::new(vec![]), stop_after: 0 }
    }

    async fn run(&self, name: &str, args: Value) -> Reply {
        let b = binding();
        let cancelled = AtomicBool::new(false);
        let value = Service { b: &b, token: "test-only", cancelled: &cancelled, wire: self }.run(name, &args).await;
        assert!(!format!("{value:?}").contains(MARKER));
        assert!(self.replies.lock().unwrap().is_empty());
        value
    }
}

fn mcp(value: Value) -> Reply {
    Ok(json!({"content":[{"type":"text","text":value.to_string()}]}))
}

fn work(rev: u64, priority: u64) -> Value {
    json!({"id":9,"rev":rev,"fields":{"System.TeamProject":"Test Project","System.WorkItemType":"Bug",
        "System.State":"Active","System.Title":MARKER,"Microsoft.VSTS.Common.Priority":priority}})
}

fn pull() -> Value {
    json!({"pullRequestId":7,"status":"active","repository":{"id":REPO,"project":{"name":"Test Project"}},
        "lastMergeSourceCommit":{"commitId":SHA},"lastMergeTargetCommit":{"commitId":OTHER},"title":MARKER})
}

fn build() -> Value {
    json!({"id":417,"project":{"name":"Test Project"},"definition":{"id":5,"revision":8},
        "repository":{"id":REPO,"type":"TfsGit"},"sourceVersion":SHA,"status":"completed","result":"failed",
        "agentSpecification":{"identifier":"windows-2022"},"queue":{"pool":{"isHosted":true}},
        "reason":"manual","buildNumberRevision":12,"requestedBy":MARKER})
}

fn definition() -> Value {
    json!({"id":5,"revision":8,"type":"build","queueStatus":"enabled","queue":{"pool":{"isHosted":true}},
        "project":{"name":"Test Project"},"repository":{"id":REPO,"type":"TfsGit"},
        "process":{"type":2,"yamlFilename":"ci/verify.yml"}})
}

fn git_item() -> Value {
    json!({"path":"/ci/verify.yml","gitObjectType":"blob","commitId":SHA,"content":YAML})
}

#[tokio::test]
async fn options_are_local_but_every_remote_operation_requires_a_token() {
    let wire = Stub::new(vec![]);
    let b = binding();
    let cancelled = AtomicBool::new(false);
    let service = Service { b: &b, token: "", cancelled: &cancelled, wire: &wire };
    let options = service.run("windows_verify_options", &json!({})).await.unwrap();
    assert_eq!(options["pipeline_ref"], 5);
    assert_eq!(service.run("ado_work_item", &json!({"work_item_id":9})).await.unwrap_err(), "connection_required");
    assert_eq!(service.run("windows_job_status", &json!({"job_ref":417,"revision":SHA})).await.unwrap_err(), "connection_required");
    assert!(wire.sent.lock().unwrap().is_empty());
}

#[test]
fn closes_actions_targets_and_original_link_syntax() {
    let b = binding();
    for url in [
        "https://other@dev.azure.com/sample/Test%20Project/_build/results?buildId=417",
        "https://dev.azure.com/sample/Other/_build/results?buildId=417",
        "https://dev.azure.com/sample/Other/../Test%20Project/_build/results?buildId=417",
        "https://dev.azure.com/sample/Test%20Project/_build/results?buildId=417&buildId=1",
        "https://dev.azure.com/sample/Test%20Project/_build/results?buildId=417&token=hidden",
    ] {
        assert!(check("ado_build_status", &json!({"build_url":url}), &b).is_err());
    }
    assert!(check("ado_work_item", &json!({"work_item_id":9,"project":"Other"}), &b).is_err());
    assert!(check("ado_comment_pr", &json!({"pr_id":7,"revision":SHA,"text":"@recipient"}), &b).is_err());
    assert!(check("windows_verify_commit", &json!({"pipeline_ref":5,"revision":"main"}), &b).is_err());
    assert!(check("windows_verify_commit", &json!({"pipeline_ref":5,"revision":SHA,"yamlOverride":YAML}), &b).is_err());
    assert!(check("windows_verify_commit", &json!({"pipeline_ref":6,"revision":SHA}), &b).is_err());
    let mut invalid = b;
    invalid.organization = "sample/other".into();
    assert!(check("ado_work_item", &json!({"work_item_id":9}), &invalid).is_err());
    assert!(!reviewed(false, "pipelines_write", &json!({"action":"run_pipeline","project":"Test Project"})));
}

#[tokio::test]
async fn work_items_enforce_project_and_project_only_approved_fields() {
    let wire = Stub::new(vec![mcp(json!({"results":[{"id":9}],"hasMore":true,"name":MARKER})),mcp(json!([work(3,2)]))]);
    let result = wire.run("ado_my_work", json!({"limit":5})).await.unwrap();
    assert_eq!(result["items"][0]["revision"], 3);
    assert_eq!(result["partial"], true);
    let mut wrong = work(3,2);
    wrong["fields"]["System.TeamProject"] = json!("Other");
    let wire = Stub::new(vec![mcp(wrong)]);
    let args = json!({"work_item_id":9,"revision":3,"text":"Testing finished."});
    assert_eq!(wire.run("ado_comment_work_item", args.clone()).await.unwrap_err(), DENIED);
    let wire = Stub::new(vec![mcp(work(3,2)), mcp(json!({"commentId":65,"workItemId":9,"text":MARKER}))]);
    assert_eq!(wire.run("ado_comment_work_item", args).await.unwrap()["id"], 65);
    let sent = wire.sent.lock().unwrap();
    assert!(matches!(&sent[0], Request::Mcp { readonly:true, endpoint, tool:"wit_work_item", .. }
        if endpoint == "https://mcp.dev.azure.com/sample"));
    assert!(matches!(&sent[1], Request::Mcp { readonly:false, tool:"wit_work_item_comment_write", arguments, .. }
        if arguments == &json!({"action":"add","project":"Test Project","workItemId":9,"text":"Testing finished."})));
}

#[tokio::test]
async fn item_priority_is_the_only_patch_and_requires_an_atomic_test() {
    let args = json!({"work_item_id":9,"revision":3,"from_priority":2,"priority":1});
    let stale = Stub::new(vec![mcp(work(4,2))]);
    assert_eq!(stale.run("ado_update_work_item", args.clone()).await.unwrap_err(), STALE);
    let wire = Stub::new(vec![mcp(work(3,2)), mcp(work(4,1))]);
    assert_eq!(wire.run("ado_update_work_item", args).await.unwrap()["revision"], 4);
    let sent = wire.sent.lock().unwrap();
    let Request::Mcp { readonly:false, tool:"wit_work_item_write", arguments, .. } = &sent[1] else { panic!() };
    assert_eq!(arguments["updates"][0], json!({"op":"test","path":"/rev","value":3}));
    let mut widened = arguments.clone();
    widened["updates"][1]["path"] = json!("/fields/System.State");
    assert!(!reviewed(false, "wit_work_item_write", &widened));
    assert!(!reviewed(true, "wit_work_item_write", arguments));
}

#[tokio::test]
async fn pr_threads_are_counted_not_returned_and_lost_writes_are_not_retried() {
    let wire = Stub::new(vec![Ok(json!({"structuredContent":pull()})),
        mcp(json!([{"status":"active","comments":[MARKER]},{"status":"closed"}]))]);
    let result = wire.run("ado_pr_summary", json!({"pr_id":7})).await.unwrap();
    assert_eq!(result["unresolved_threads"], 1);
    assert_eq!(result["revision"], SHA);
    let mut wrong = pull();
    wrong["repository"]["id"] = json!("wrong-repo");
    let args = json!({"pr_id":7,"revision":SHA,"text":"Testing finished."});
    assert_eq!(Stub::new(vec![mcp(wrong)]).run("ado_comment_pr", args.clone()).await.unwrap_err(), DENIED);
    let wire = Stub::new(vec![mcp(pull()), Err(MARKER.into())]);
    assert_eq!(wire.run("ado_comment_pr", args).await.unwrap_err(), UNKNOWN);
    assert_eq!(wire.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn pr_changes_are_iteration_scoped_and_count_only() {
    let args = json!({"pr_id":7,"iteration":2});
    let mut data = json!({"iterationId":2,"changeEntries":[
        {"changeType":"edit","item":{"path":MARKER},"diff":MARKER},
        {"changeType":1,"item":{"path":MARKER}}
    ]});
    let wire = Stub::new(vec![mcp(pull()),mcp(data.clone())]);
    let result = wire.run("ado_pr_changes", args.clone()).await.unwrap();
    assert_eq!(result["counts"], json!({"edit":1,"add":1}));
    data["iterationId"] = json!(3);
    let wrong = Stub::new(vec![mcp(pull()),mcp(data)]);
    assert_eq!(wrong.run("ado_pr_changes", args).await.unwrap_err(), DENIED);
}

#[tokio::test]
async fn failed_build_resolves_bound_link_and_selects_attempt_without_releasing_logs() {
    let report = json!({"buildId":417,"records":[
        {"type":"Task","result":"failed","attempt":1,"order":2,"issues":[{"type":"error","message":"error CS0001"}]},
        {"type":"Task","result":"failed","attempt":2,"order":3,"name":MARKER,"log":{"id":21}}
    ]});
    let wire = Stub::new(vec![mcp(json!([build()])),mcp(report.clone()),
        mcp(json!([format!("error CS0246: {MARKER}"),MARKER]))]);
    let args = json!({"build_url":"https://dev.azure.com/sample/Test%20Project/_build/results?buildId=417&view=logs","attempt":2});
    let result = wire.run("ado_build_failure", args.clone()).await.unwrap();
    assert_eq!(result["revision"], SHA);
    assert_eq!(result["attempt"], Value::Null);
    assert_eq!(result["failures"][0]["attempt"], 2);
    assert_eq!(result["log_diagnostics"], json!(["CS0246"]));
    assert!(!result.to_string().contains("CS0001"));
    let missing = Stub::new(vec![mcp(json!([build()])),mcp(report),Err("not_found".into())]);
    assert_eq!(missing.run("ado_build_failure", args).await.unwrap()["reason"], "logs_unavailable");
}

#[tokio::test]
async fn a_conflicting_build_stops_before_log_discovery() {
    let mut row = build();
    row["project"]["name"] = json!("Other");
    let wire = Stub::new(vec![mcp(json!([row]))]);
    assert_eq!(wire.run("ado_build_failure", json!({"build_id":417})).await.unwrap_err(), DENIED);
    let wire = Stub::new(vec![mcp(json!([build()])),mcp(json!({"buildId":418,"issues":[MARKER]}))]);
    assert_eq!(wire.run("ado_build_failure", json!({"build_id":417})).await.unwrap_err(), DENIED);
}

#[tokio::test]
async fn opaque_reports_and_deleted_logs_leave_attempt_unknown() {
    let report = json!({"buildId":417,"type":"html","content":MARKER});
    let args = json!({"build_id":417});
    let gone = Stub::new(vec![mcp(json!([build()])),mcp(report.clone()),Err("not_found".into())]);
    let result = gone.run("ado_build_failure", args.clone()).await.unwrap();
    assert_eq!(result["reason"], "logs_unavailable");
    assert_eq!(result["attempt"], Value::Null);
    let tail = Stub::new(vec![mcp(json!([build()])),mcp(report),mcp(json!([{"id":7,"lineCount":700}])),
        mcp(json!([format!("error CS0103 {MARKER}")]))]);
    let result = tail.run("ado_build_failure", args).await.unwrap();
    assert_eq!(result["log_diagnostics"], json!(["CS0103"]));
    assert_eq!(result["failures"], json!([]));
    assert!(matches!(&tail.sent.lock().unwrap()[3], Request::Mcp {readonly:true,arguments,..}
        if arguments["startLine"] == 636 && arguments["endLine"] == 700));
}

#[tokio::test]
async fn queue_pins_definition_and_remote_source_and_sends_only_the_revision() {
    let ack = json!({"id":417,"pipeline":{"id":5,"revision":8},
        "resources":{"repositories":{"self":{"version":SHA,"repository":{"id":REPO,"type":"azureReposGit"}}}}});
    let wire = Stub::new(vec![Ok(definition()),Ok(git_item()),Ok(ack)]);
    let result = wire.run("windows_verify_commit", json!({"pipeline_ref":5,"revision":SHA})).await.unwrap();
    assert_eq!(result["id"], 417);
    assert_eq!(result["verified"], false);
    let sent = wire.sent.lock().unwrap();
    let base = "https://dev.azure.com/sample/Test%20Project/_apis";
    assert!(matches!(&sent[1], Request::Rest {method,url,body:None} if method == Method::GET
        && url.starts_with(&format!("{base}/git/repositories/{REPO}/items?")) && url.contains(SHA)));
    assert!(matches!(&sent[2], Request::Rest {method,url,body:Some(body)} if method == Method::POST
        && url == &format!("{base}/pipelines/5/runs?pipelineVersion=8&api-version=7.1")
        && body == &json!({"resources":{"repositories":{"self":{"version":SHA}}}})));
}

#[tokio::test]
async fn stale_unpublished_changed_or_stopped_jobs_are_never_queued() {
    let args = json!({"pipeline_ref":5,"revision":SHA});
    let mut stale = definition();
    stale["revision"] = json!(9);
    let mut changed = git_item();
    changed["content"] = json!(format!("{YAML}  - publish: artifact\n"));
    let mut wrong = git_item();
    wrong["commitId"] = json!(OTHER);
    for replies in [
        vec![Ok(stale)], vec![Ok(definition()),Err("not_found".into())],
        vec![Ok(definition()),Ok(wrong)], vec![Ok(definition()),Ok(changed)],
    ] {
        assert!(Stub::new(replies).run("windows_verify_commit", args.clone()).await.is_err());
    }
    let mut stopped = Stub::new(vec![Ok(definition()),Ok(git_item())]);
    stopped.stop_after = 2;
    assert_eq!(stopped.run("windows_verify_commit", args.clone()).await.unwrap_err(), "cancelled");
    let lost = Stub::new(vec![Ok(definition()),Ok(git_item()),Err(MARKER.into())]);
    assert_eq!(lost.run("windows_verify_commit", args).await.unwrap_err(), UNKNOWN);
}

#[tokio::test]
async fn windows_success_needs_matching_evidence_and_cancel_is_separate_and_conditional() {
    let args = json!({"job_ref":417,"revision":SHA});
    let mut row = build();
    row["result"] = json!("succeeded");
    for (image, verified) in [(json!("windows-2022"),true),(Value::Null,false),(json!("ubuntu-latest"),false)] {
        row["agentSpecification"]["identifier"] = image;
        let wire = Stub::new(vec![Ok(row.clone())]);
        assert_eq!(wire.run("windows_job_status", args.clone()).await.unwrap()["verified"], verified);
    }
    let mut running = build();
    running["result"] = Value::Null;
    running["status"] = json!("inProgress");
    let mut wrong = running.clone();
    wrong["sourceVersion"] = json!(OTHER);
    assert_eq!(Stub::new(vec![Ok(wrong)]).run("windows_request_cancel", args.clone()).await.unwrap_err(), STALE);
    let mut pending = running.clone();
    pending["status"] = json!("cancelling");
    let wire = Stub::new(vec![Ok(running), Ok(pending)]);
    let result = wire.run("windows_request_cancel", args).await.unwrap();
    assert_eq!(result["cancellation_confirmed"], false);
    assert!(matches!(&wire.sent.lock().unwrap()[1], Request::Rest {method,url,body:Some(body)}
        if method == Method::PATCH && url.ends_with("/build/builds/417?api-version=7.1")
        && body == &json!({"status":"cancelling"})));
}

#[tokio::test]
async fn windows_failure_uses_matching_job_attempt_and_service_codes_not_issue_text() {
    let timeline = json!({"records":[
        {"type":"Job","id":"synthetic-job","attempt":3},
        {"type":"Task","result":"failed","parentId":"synthetic-job","order":4,"task":{"name":"MSBuild"},
            "issues":[{"type":"error","message":format!("error MSB4057: {MARKER}")}]}
    ]});
    let wire = Stub::new(vec![Ok(build()),Ok(timeline)]);
    let result = wire.run("windows_job_failure", json!({"job_ref":417,"revision":SHA})).await.unwrap();
    assert_eq!(result["failures"], json!([{
        "category":"build","attempt":3,"step":4,"diagnostics":["MSB4057"]
    }]));
}
