//! Exercise the real SDK's JSON-RPC and handler dispatch on a memory pipe.
//! No Copilot runtime, network, profile or credential store is involved.

use super::*;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&target).unwrap();
        let dir = target.join(format!(
            "fixture-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Peer(BufReader<DuplexStream>);

impl Peer {
    async fn read(&mut self) -> Value {
        let mut length = String::new();
        self.0.read_line(&mut length).await.unwrap();
        let n: usize = length
            .trim()
            .strip_prefix("Content-Length: ")
            .unwrap()
            .parse()
            .unwrap();
        let mut bytes = vec![0; n];
        assert_eq!(
            self.0.read_u16().await.unwrap(),
            u16::from_be_bytes(*b"\r\n")
        );
        self.0.read_exact(&mut bytes).await.unwrap();
        let request: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(!request.to_string().contains("synthetic-credential"));
        request
    }

    async fn write(&mut self, value: Value) {
        let body = value.to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        self.0.get_mut().write_all(frame.as_bytes()).await.unwrap();
    }

    async fn response(&mut self, request: &Value, result: Value) {
        self.write(json!({"jsonrpc":"2.0", "id":request["id"], "result":result}))
            .await;
    }

    async fn event(&mut self, id: &str, kind: &str, data: Value) {
        self.write(json!({"jsonrpc":"2.0","method":"session.event","params":{
            "sessionId":"s1","event":{"id":id,"type":kind,"data":data,"timestamp":"2026-01-01T00:00:00Z"}
        }})).await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Read,
    Deny,
    Account,
    Review,
    WrongLogin,
    WrongVersion,
    WrongProvider,
    Pending,
    ProviderError,
    Stop,
    UnexpectedTool,
    AbortedIdle,
}

impl Case {
    fn account(self) -> bool {
        matches!(self, Self::Account | Self::Review | Self::WrongLogin)
    }
}

async fn runtime_peer(peer: &mut Peer, resume: bool, case: Case) {
    let mut aborted = false;
    let mut sent = false;
    loop {
        let request = peer.read().await;
        let params = &request["params"];
        let result = match request["method"].as_str().unwrap() {
            "connect" => json!({"ok":true,"protocolVersion":4,"version":wire::RUNTIME}),
            "status.get" if case == Case::WrongVersion => {
                peer.response(&request, json!({"protocolVersion":4,"version":"1.0.0"}))
                    .await;
                return;
            }
            "status.get" => json!({"protocolVersion":4,"version":wire::RUNTIME}),
            "session.getMetadata" => {
                assert!(resume);
                json!({"session":{"sessionId":"s1","isRemote":false,"clientName":NAME,"lastClientName":NAME,
                    "startTime":"2026-01-01T00:00:00Z","modifiedTime":"2026-01-01T00:00:00Z"}})
            }
            "session.create" | "session.resume" => {
                assert_eq!(
                    request["method"],
                    if resume {
                        "session.resume"
                    } else {
                        "session.create"
                    }
                );
                assert_eq!(params["sessionId"], "s1");
                if case.account() {
                    assert_eq!(params["model"], "shared-model");
                    assert_eq!(params["github"]["capi"]["enabled"], true);
                    assert!(params["github"]["tokenProviderRegistrationId"].is_string());
                    assert!(params["github"]["token"].is_null());
                    assert!(params["inference"]["providers"].is_null());
                } else {
                    assert_eq!(params["model"], "e-endpoint/shared-model");
                    assert_eq!(params["github"]["capi"]["enabled"], false);
                    assert_eq!(params["inference"]["defaultProvider"], PROVIDER);
                }
                assert_eq!(params["github"]["telemetryEnabled"], false);
                if case == Case::Review {
                    assert_eq!(params["tools"]["availableTools"], json!([]));
                    assert_eq!(params["tools"]["definitions"], json!([]));
                } else {
                    assert_eq!(
                        params["tools"]["availableTools"],
                        json!(["custom:read_file"])
                    );
                }
                assert_eq!(params["enableConfigDiscovery"], false);
                assert_eq!(params["state"]["enableCrossSessionStore"], false);
                assert_eq!(params["remoteSession"], "off");
                if resume {
                    assert_eq!(params["continuePendingWork"], false);
                    assert_eq!(params["allowTranscriptRecovery"], false);
                }
                json!({"sessionId":"s1","workspacePath":params["workingDirectory"]})
            }
            "session.options.update" => {
                assert_eq!(params["instructions"]["skipCustomInstructions"], true);
                assert_eq!(params["plugins"]["installed"], json!([]));
                json!({"success":true})
            }
            "session.gitHubAuth.getStatus" if case == Case::WrongLogin => {
                peer.response(
                    &request,
                    json!({"isAuthenticated":true,"login":"other","host":"github.com"}),
                )
                .await;
                return;
            }
            "session.gitHubAuth.getStatus" if case.account() => {
                json!({"isAuthenticated":true,"hasGitHubToken":true,"login":"FIXTURE","host":"https://github.com"})
            }
            "session.gitHubAuth.getStatus" => {
                json!({"isAuthenticated":false, "hasGitHubToken":false})
            }
            "session.model.getCurrent" if case.account() => {
                json!({"modelId":"shared-model"})
            }
            "session.model.getCurrent" if case == Case::WrongProvider => {
                peer.response(
                    &request,
                    json!({"modelId":"shared-model","providerId":"other"}),
                )
                .await;
                return;
            }
            "session.model.getCurrent" => json!({"modelId":"shared-model", "providerId":PROVIDER}),
            "session.queue.pendingItems" if case == Case::Pending => {
                peer.response(
                    &request,
                    json!({"items":[], "steeringMessages":["must not replay"]}),
                )
                .await;
                return;
            }
            "session.queue.pendingItems" => json!({"items":[], "steeringMessages":[]}),
            "session.permissions.pendingRequests" | "session.tools.listPendingRequests" => {
                json!({"items":[]})
            }
            "session.tools.initializeAndValidate" => json!({}),
            "session.tools.getCurrentMetadata" if case == Case::UnexpectedTool => {
                peer.response(
                    &request,
                    json!({"tools":[{"name":"powershell","description":"unexpected"}]}),
                )
                .await;
                return;
            }
            "session.tools.getCurrentMetadata" if case == Case::Review => json!({"tools":[]}),
            "session.tools.getCurrentMetadata" => {
                json!({"tools":[{"name":"read_file","description":"registered"}]})
            }
            "session.send" => {
                assert!(!sent);
                sent = true;
                assert_eq!(params["prompt"], "Only this turn");
                peer.response(&request, json!({"messageId":"current"}))
                    .await;
                if case == Case::ProviderError {
                    peer.event(
                        "error",
                        "session.error",
                        json!({"message":"synthetic-credential"}),
                    )
                    .await;
                    continue;
                }
                peer.event(
                    "old",
                    "assistant.message",
                    json!({"messageId":"stale","content":"do not replay"}),
                )
                .await;
                peer.event("old-idle", "session.idle", json!({})).await;
                peer.event(
                    "user",
                    "user.message",
                    json!({"messageId":"current","content":"Only this turn"}),
                )
                .await;
                if case == Case::Review {
                    peer.event(
                        "result",
                        "assistant.message",
                        json!({"messageId":"a","content":"review"}),
                    )
                    .await;
                    peer.event("idle", "session.idle", json!({})).await;
                } else if case == Case::Stop {
                    peer.event(
                        "progress",
                        "assistant.message_delta",
                        json!({"messageId":"a","deltaContent":"working"}),
                    )
                    .await;
                } else if case == Case::AbortedIdle {
                    peer.event("abort", "session.idle", json!({"aborted":true}))
                        .await;
                } else {
                    peer.event("permission", "permission.requested", json!({
                        "requestId":"unsafe","sessionId":"s1","permissionRequest":{"kind":"shell"}
                    })).await;
                }
                continue;
            }
            "session.permissions.handlePendingPermissionRequest" => {
                assert_eq!(params["result"]["kind"], "reject");
                peer.response(&request, json!({"success":true})).await;
                peer.event("request", "external_tool.requested", json!({
                    "requestId":"r", "sessionId":"s1", "toolCallId":if resume {"next"} else {"first"},
                    "toolName":"read_file", "arguments":{"path":"example"}
                })).await;
                continue;
            }
            "session.tools.handlePendingToolCall" => {
                assert_eq!(
                    params["result"]["resultType"],
                    if matches!(case, Case::Read | Case::Account) {
                        "success"
                    } else {
                        "failure"
                    }
                );
                assert_eq!(params["result"]["textResultForLlm"], "policy projection");
                peer.response(&request, json!({"success":true})).await;
                for _ in 0..2 {
                    peer.event(
                        "usage",
                        "assistant.usage",
                        json!({"model":"shared-model","inputTokens":10,"outputTokens":2}),
                    )
                    .await;
                    peer.event(
                        "delta",
                        "assistant.message_delta",
                        json!({"messageId":"a","deltaContent":"O"}),
                    )
                    .await;
                }
                peer.event(
                    "final",
                    "assistant.message",
                    json!({"messageId":"a","content":"OK","originatingMessageId":"current"}),
                )
                .await;
                peer.event(
                    "idle",
                    "session.idle",
                    json!({"mode":"interactive","aborted":false}),
                )
                .await;
                continue;
            }
            "session.abort" => {
                aborted = true;
                json!({})
            }
            "session.detach" => {
                assert!(sent);
                assert_eq!(
                    aborted,
                    matches!(case, Case::Stop | Case::AbortedIdle | Case::ProviderError)
                );
                peer.response(&request, json!({"success":true})).await;
                return;
            }
            other => panic!("unexpected RPC: {other}"),
        };
        peer.response(&request, result).await;
    }
}

async fn exercise(root: &Path, case: Case, resume: bool) {
    let start = Start {
        protocol: wire::PROTOCOL,
        session: "s1".into(),
        resume,
        model: "shared-model".into(),
        prompt: "Only this turn".into(),
        expected_login: case.account().then(|| "FiXTURe".to_owned()),
        auth: if case.account() {
            Auth::Account
        } else {
            Auth::Byok {
                base: "https://synthetic.invalid/v1".into(),
                key: "synthetic-credential".into(),
                wire: "completions".into(),
            }
        },
        tools: if case == Case::Review {
            vec![]
        } else {
            vec![
                json!({"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}),
            ]
        },
    };
    let allowed = start.validate().unwrap();
    let route = if case.account() {
        Route::Account(Arc::new(
            serde_json::from_value(json!({
                "login":"fixture","id":1,"token":"gho_synthetic-credential"
            }))
            .unwrap(),
        ))
    } else {
        Route::resolve(&start, &allowed).unwrap()
    };
    let state = State::acquire(root, "s1", &start.model, &route.binding(), resume).unwrap();
    let (pipe, server) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(pipe);
    let client = Client::from_streams(ClientMode::Empty, read, write, state.home.clone()).unwrap();
    let mut peer = Peer(BufReader::new(server));
    let (host, mut commands) = mpsc::channel(4);
    let mut text = String::new();
    let mut calls = 0;
    let driver = async {
        client.verify_protocol_version().await.unwrap();
        verify_status(&client).await?;
        run_session(
            &client,
            start,
            &route,
            &state,
            &allowed,
            &mut commands,
            |message| {
                match message {
                    Event::Ready {
                        session,
                        resume: actual,
                    } => {
                        assert_eq!(session, "s1");
                        assert_eq!(*actual, resume);
                    }
                    Event::Delta { text: delta } => {
                        text.push_str(delta);
                        if case == Case::Stop {
                            assert!(host.try_send(Ok(Command::Stop)).is_ok());
                        }
                    }
                    Event::Tool {
                        id,
                        name,
                        arguments,
                    } => {
                        calls += 1;
                        assert_eq!(name, "read_file");
                        assert_eq!(arguments["path"], "example");
                        assert!(
                            host.try_send(Ok(Command::Result {
                                id: id.clone(),
                                ok: matches!(case, Case::Read | Case::Account),
                                text: "policy projection".into(),
                            }))
                            .is_ok()
                        );
                    }
                    _ => panic!("only a single terminal is allowed"),
                }
                Ok(())
            },
        )
        .await
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(Box::pin(driver), runtime_peer(&mut peer, resume, case))
    })
    .await
    .expect("SDK fixture timed out");
    match case {
        Case::Read | Case::Deny | Case::Account => {
            assert_eq!(text, "OK");
            assert_eq!(calls, 1);
            assert!(
                matches!(result, Ok(Event::Finished { text, input: 10, output: 2 }) if text == "OK")
            );
        }
        Case::Stop => assert!(matches!(result, Err(Failure::Cancelled))),
        Case::Review => {
            assert_eq!(calls, 0);
            assert_eq!(text, "review");
            assert!(matches!(result, Ok(Event::Finished { .. })));
        }
        Case::WrongLogin => assert!(matches!(result, Err(Failure::Identity))),
        Case::WrongVersion => assert!(matches!(result, Err(Failure::Version))),
        Case::AbortedIdle => assert!(matches!(result, Err(Failure::Interrupted))),
        Case::UnexpectedTool => assert!(matches!(result, Err(Failure::Policy))),
        Case::Pending => assert!(matches!(result, Err(Failure::State))),
        Case::ProviderError | Case::WrongProvider => {
            assert!(matches!(result, Err(Failure::Provider)))
        }
    }
    client.force_stop();
}

#[tokio::test]
async fn sdk_read_then_resume_with_denied_tool_and_no_ambient_permissions() {
    let root = Fixture::new();
    exercise(&root.0, Case::Read, false).await;
    exercise(&root.0, Case::Pending, true).await;
    exercise(&root.0, Case::Deny, true).await;
}

#[tokio::test]
async fn sdk_uses_account_callback_without_an_openai_key() {
    for case in [Case::Account, Case::Review, Case::WrongLogin] {
        let root = Fixture::new();
        exercise(&root.0, case, false).await;
    }
}

#[tokio::test]
async fn sdk_refuses_surprise_tools_and_reports_stop_or_aborted_idle() {
    for case in [
        Case::WrongVersion,
        Case::WrongProvider,
        Case::ProviderError,
        Case::UnexpectedTool,
        Case::Stop,
        Case::AbortedIdle,
    ] {
        let root = Fixture::new();
        exercise(&root.0, case, false).await;
    }
}

#[tokio::test]
async fn incomplete_offline_package_never_becomes_active() {
    let root = Fixture::new();
    let partial = root.0.join("partial.tgz");
    fs::write(&partial, b"incomplete").unwrap();
    assert_eq!(
        crate::package::install_at(&root.0, &partial).await,
        Err(Failure::Version)
    );
    assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    assert!(partial.is_file() && !root.0.join(wire::SDK).exists());
}

#[test]
fn exclusive_route_binding_prevents_replay_and_deletes_only_authorized_state() {
    let root = Fixture::new();
    let acquire = |route: &str, resume| State::acquire(&root.0, "s1", "same", route, resume);
    assert!(acquire("A", true).is_err());
    let state = acquire("A", false).unwrap();
    state.begin(false).unwrap();
    state.reserve("operation").unwrap();
    assert!(wire::remove_state(&root.0, "s1", false).is_err());
    assert!(acquire("A", true).is_err());
    drop(state);
    assert!(acquire("A", false).is_err());
    assert!(acquire("B", true).is_err());
    assert!(acquire("A", true).unwrap().reserve("operation").is_err());
    let other = root.0.join("s2");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("binding"), b"unowned").unwrap();
    for id in ["s2", "..", r"..\s1", "s1:ads", "NUL", "CON"] {
        assert!(wire::remove_state(&root.0, id, false).is_err());
    }
    wire::remove_state(&root.0, "s1", false).unwrap();
    wire::remove_state(&root.0, "s1", false).unwrap();
    assert!(!root.0.join("s1").exists() && other.join("binding").exists());
}

#[test]
fn failed_setup_can_retry_without_reusing_a_started_turn() {
    let root = Fixture::new();
    drop(State::acquire(&root.0, "s1", "m", "A", false).unwrap());
    assert!(State::acquire(&root.0, "s1", "m", "A", true).is_err());
    let retry = State::acquire(&root.0, "s1", "m", "B", false).unwrap();
    retry.begin(false).unwrap();
    drop(retry);
    assert!(State::acquire(&root.0, "s1", "m", "B", false).is_err());
}

#[cfg(windows)]
#[test]
fn windows_job_kills_descendants_when_companion_dies() {
    use std::io::{BufRead, Write};
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    const ROLE: &str = "E_COPILOT_SUPERVISION_FIXTURE";
    let spawn = |role| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::tests::windows_job_kills_descendants_when_companion_dies",
                "--nocapture",
            ])
            .creation_flags(0x0800_0000)
            .env_clear()
            .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
            .env(ROLE, role)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    match std::env::var(ROLE).as_deref() {
        Ok("leaf") => std::thread::sleep(Duration::from_secs(8)),
        Ok("worker") => {
            crate::package::contain().unwrap();
            let mut leaf = spawn("leaf");
            println!("fixture-pid:{}", leaf.id());
            std::io::stdout().flush().unwrap();
            leaf.wait().unwrap();
        }
        _ => {
            let mut worker = spawn("worker");
            let pid = std::io::BufReader::new(worker.stdout.take().unwrap())
                .lines()
                .map_while(Result::ok)
                .find_map(|line| {
                    line.split_once("fixture-pid:")?
                        .1
                        .trim()
                        .parse::<u32>()
                        .ok()
                })
                .expect("job-assigned worker started a leaf");
            // SAFETY: Only request synchronization on our fixture process,
            // retaining a stable kernel reference until after termination.
            unsafe {
                let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
                assert!(!handle.is_null());
                assert_eq!(WaitForSingleObject(handle, 0), WAIT_TIMEOUT);
                worker.kill().unwrap();
                worker.wait().unwrap();
                let status = WaitForSingleObject(handle, 1500);
                CloseHandle(handle);
                assert_eq!(status, WAIT_OBJECT_0);
            }
        }
    }
}
