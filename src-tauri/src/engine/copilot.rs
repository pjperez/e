//! One optional, supervised Copilot process per turn. The SDK and credentials
//! for Copilot accounts live in that component, never in the desktop binary.

use super::{quiet_command, Completion, Emitter, ToolCall};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

#[path = "../../copilot/src/wire.rs"]
mod wire;
use wire::{Auth, Command, Event, Failure, Inbox, Start, MAX_CALLS, MAX_TEXT};

pub struct Request<'a> {
    pub session: &'a str,
    pub resume: bool,
    pub prompt: &'a str,
    pub model: &'a str,
    pub tools: &'a [Value],
    /// Optional GitHub.com login pinned by the host's recipient grant.
    pub expected_login: Option<&'a str>,
    /// Explicit OpenAI-compatible base URL, bearer key and wire API
    /// (`completions` or `responses`). None means Copilot account, not auto.
    pub byok: Option<(&'a str, &'a str, &'a str)>,
}

/// An interrupted first turn can have local SDK state but no assistant text.
pub fn has_session(session: &str) -> bool {
    if wire::validate_session(session).is_err() {
        return false;
    }
    let Ok(root) = wire::root(false) else {
        return false;
    };
    let state = root.join("state");
    let base = state.join(session);
    wire::trusted(&state, true).is_ok()
        && wire::trusted(&base, true).is_ok()
        && wire::trusted(&base.join("started"), false).is_ok()
}

/// Call with the app-owned ID after cancelling and draining the chat.
pub fn delete_session(session: &str) -> Result<(), String> {
    wire::validate_session(session).map_err(|e| e.to_string())?;
    let root = wire::root(false).map_err(|e| e.to_string())?;
    wire::remove_state(&root.join("state"), session, false).map_err(|_| {
        "Could not remove Copilot continuation. Stop the run and check local state.".into()
    })
}

impl From<Request<'_>> for Start {
    fn from(request: Request<'_>) -> Self {
        Self {
            protocol: wire::PROTOCOL,
            session: request.session.into(),
            resume: request.resume,
            prompt: request.prompt.into(),
            model: request.model.into(),
            tools: request.tools.to_vec(),
            expected_login: request.expected_login.map(str::to_owned),
            auth: match request.byok {
                None => Auth::Account,
                Some((base, key, wire)) => Auth::Byok {
                    base: base.into(),
                    key: key.into(),
                    wire: wire.into(),
                },
            },
        }
    }
}

fn companion_path() -> Result<(PathBuf, String), Failure> {
    let dir = wire::root(false)?.join(wire::SDK);
    wire::trusted(&dir, true)?;
    let exe = dir.join(wire::COMPANION);
    wire::trusted(&exe, false)?;
    let program = exe
        .into_os_string()
        .into_string()
        .map_err(|_| Failure::Install)?;
    Ok((dir, program))
}

/// Local presence only. Runtime compatibility and authentication are checked on use.
pub fn installed() -> bool {
    companion_path().is_ok()
}

fn user_error(error: Failure) -> String {
    if error != Failure::Install {
        return error.to_string();
    }
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    format!(
        r"Install the optional Windows Copilot component. Follow src-tauri\copilot\README.md to build the companion, then run .\{} install github-copilot-{}-win32-{arch}.tgz with the official GitHub release package.",
        wire::COMPANION,
        wire::RUNTIME
    )
}

struct Worker(Child);
type WorkerPipes = (Worker, Inbox<Event>, mpsc::Sender<Vec<u8>>);

impl Worker {
    fn launch() -> Result<WorkerPipes, Failure> {
        let (dir, program) = companion_path()?;
        let mut command = quiet_command(&program);
        command.arg("serve").current_dir(dir).env_clear();
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Failure::Install)?;
        let mut worker = Self(child);
        let input = wire::input(worker.0.stdout.take().ok_or(Failure::Interrupted)?)?;
        let mut pipe = worker.0.stdin.take().ok_or(Failure::Interrupted)?;
        let (output, mut queue) = mpsc::channel::<Vec<u8>>(2);
        std::thread::Builder::new()
            .name("copilot-stdout".into())
            .spawn(move || {
                while let Some(bytes) = queue.blocking_recv() {
                    if wire::write(&mut pipe, &bytes).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| Failure::Interrupted)?;
        Ok((worker, input, output))
    }

    async fn exit(&mut self, grace: Duration) -> Result<(), Failure> {
        timeout(grace, async {
            loop {
                match self.0.try_wait().map_err(|_| Failure::Interrupted)? {
                    Some(status) if status.success() => return Ok(()),
                    Some(_) => return Err(Failure::Interrupted),
                    None => sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .map_err(|_| Failure::Timeout)?
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The companion puts itself and all descendants in a private
        // kill-on-close Windows Job before acknowledging this connection.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            // No blocking wait on a Tokio executor. Windows reclaims the
            // terminated process when the last handle closes.
            let _ = self.0.kill();
        }
    }
}

async fn next(input: &mut Inbox<Event>) -> Result<Event, Failure> {
    match input.recv().await.ok_or(Failure::Interrupted)?? {
        Event::Failed { reason } => Err(reason),
        event => Ok(event),
    }
}

fn send(output: &mpsc::Sender<Vec<u8>>, message: Command) -> Result<(), Failure> {
    output
        .try_send(wire::encode(&message)?)
        .map_err(|_| Failure::Interrupted)
}

struct AbortQueued(tokio::task::AbortHandle);

impl Drop for AbortQueued {
    fn drop(&mut self) {
        // A call already executing observes the shared dispatcher's run token.
        self.0.abort();
    }
}

async fn exchange(
    start: Start,
    emit: &dyn Emitter,
    cancelled: &AtomicBool,
    tool: impl Fn(ToolCall) -> (bool, String) + Send + Sync + 'static,
    mut input: Inbox<Event>,
    output: &mpsc::Sender<Vec<u8>>,
) -> Result<Completion, Failure> {
    let allowed = start.validate()?;
    let id = start.session.clone();
    let resume = start.resume;
    timeout(Duration::from_secs(45), async {
        match next(&mut input).await? {
            Event::Hello {
                protocol,
                sdk,
                runtime,
                arch,
            } if protocol == wire::PROTOCOL
                && sdk == wire::SDK
                && runtime == wire::RUNTIME
                && arch == std::env::consts::ARCH => {}
            _ => return Err(Failure::Version),
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(Failure::Cancelled);
        }
        send(output, Command::Start(start))?;
        match next(&mut input).await? {
            Event::Ready {
                session,
                resume: resumed,
            } if session == id && resumed == resume => Ok(()),
            _ => Err(Failure::State),
        }
    })
    .await
    .map_err(|_| Failure::Timeout)??;

    let tool = Arc::new(tool);
    let mut calls = HashSet::new();
    let mut bytes = 0;
    loop {
        let event = next(&mut input).await?;
        if cancelled.load(Ordering::Acquire) {
            return Err(Failure::Cancelled);
        }
        match event {
            Event::Delta { text } => {
                bytes += text.len();
                if bytes > MAX_TEXT {
                    return Err(Failure::Limit);
                }
                emit.token(&text);
            }
            Event::Tool {
                id,
                name,
                arguments,
            } => {
                if calls.len() >= MAX_CALLS {
                    return Err(Failure::Limit);
                }
                if id.is_empty()
                    || id.len() > 256
                    || id.chars().any(char::is_control)
                    || !calls.insert(id.clone())
                    || !allowed.contains(&name)
                    || !arguments.is_object()
                {
                    return Err(Failure::Policy);
                }
                let call = ToolCall {
                    id: id.clone(),
                    name,
                    arguments,
                };
                let invoke = tool.clone();
                let pending = tokio::task::spawn_blocking(move || invoke(call));
                let _guard = AbortQueued(pending.abort_handle());
                let (ok, text) = pending.await.map_err(|_| Failure::Interrupted)?;
                if cancelled.load(Ordering::Acquire) {
                    return Err(Failure::Cancelled);
                }
                if text.len() > MAX_TEXT {
                    return Err(Failure::Limit);
                }
                send(output, Command::Result { id, ok, text })?;
            }
            Event::Finished {
                text,
                input: tokens_in,
                output: tokens_out,
            } => {
                if text.is_empty() || text.len() > MAX_TEXT {
                    return Err(Failure::Protocol);
                }
                // Require EOF and (in run) a clean child exit. A second terminal
                // or a late tool request must not turn a crash into success.
                if timeout(Duration::from_secs(2), input.recv())
                    .await
                    .map_err(|_| Failure::Timeout)?
                    .is_some()
                {
                    return Err(Failure::Protocol);
                }
                if bytes == 0 {
                    emit.token(&text);
                }
                return Ok(Completion {
                    text,
                    usage: (tokens_in, tokens_out),
                    cost: None,
                    reasoning: String::new(),
                    tool_calls: vec![],
                    response_items: vec![],
                });
            }
            _ => return Err(Failure::Protocol),
        }
    }
}

async fn until_stopped<T>(
    cancelled: &AtomicBool,
    work: impl std::future::Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    tokio::select! {
        biased;
        _ = async {
            while !cancelled.load(Ordering::Acquire) {
                sleep(Duration::from_millis(20)).await;
            }
        } => Err(Failure::Cancelled),
        result = timeout(Duration::from_secs(20 * 60), work) => result.map_err(|_| Failure::Timeout)?,
    }
}

/// The dispatcher owns tool cards, authorization and local action records.
/// This adapter never feeds completed SDK calls back into the native loop.
pub async fn run(
    request: Request<'_>,
    emit: &dyn Emitter,
    cancelled: &AtomicBool,
    tool: impl Fn(ToolCall) -> (bool, String) + Send + Sync + 'static,
) -> Result<Completion, String> {
    if cancelled.load(Ordering::Acquire) {
        return Err(Failure::Cancelled.to_string());
    }
    let (mut worker, input, output) = Worker::launch().map_err(user_error)?;
    let result = until_stopped(
        cancelled,
        exchange(request.into(), emit, cancelled, tool, input, &output),
    )
    .await;
    if result.is_err() {
        let _ = send(&output, Command::Stop);
    }
    drop(output);
    let exit = worker
        .exit(Duration::from_millis(if result.is_err() {
            150
        } else {
            2000
        }))
        .await;
    let completion = result.map_err(user_error)?;
    exit.map_err(|e| e.to_string())?;
    Ok(completion)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sink(Mutex<String>);
    impl Emitter for Sink {
        fn token(&self, s: &str) {
            self.0.lock().unwrap().push_str(s);
        }
    }

    fn start() -> Start {
        Start {
            protocol: wire::PROTOCOL,
            session: "opaque-42".into(),
            resume: true,
            model: "test-model".into(),
            prompt: "new message only".into(),
            auth: Auth::Account,
            expected_login: None,
            tools: vec![json!({"type":"function","function":{
                "name":"read_file","parameters":{"type":"object"}
            }})],
        }
    }

    fn hello() -> Event {
        Event::Hello {
            protocol: wire::PROTOCOL,
            sdk: wire::SDK.into(),
            runtime: wire::RUNTIME.into(),
            arch: std::env::consts::ARCH.into(),
        }
    }

    fn ready() -> Event {
        Event::Ready {
            session: start().session,
            resume: true,
        }
    }

    fn call() -> Event {
        Event::Tool {
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: json!({"path":"x"}),
        }
    }

    fn end() -> Event {
        Event::Finished {
            text: "Done.".into(),
            input: 9,
            output: 3,
        }
    }

    fn events(sequence: Vec<Event>) -> Inbox<Event> {
        let bytes = sequence
            .iter()
            .flat_map(|e| wire::encode(e).unwrap())
            .collect::<Vec<_>>();
        wire::input(std::io::Cursor::new(bytes)).unwrap()
    }

    #[tokio::test]
    async fn resume_dispatches_once_off_executor_and_relays_denial_without_replay() {
        let sink = Sink::default();
        let (tx, mut rx) = mpsc::channel(3);
        let executor = std::thread::current().id();
        let input = events(vec![
            hello(),
            ready(),
            call(),
            Event::Delta {
                text: "Done.".into(),
            },
            end(),
        ]);
        let result = exchange(
            start(),
            &sink,
            &AtomicBool::new(false),
            move |tc| {
                assert_ne!(executor, std::thread::current().id());
                assert_eq!(tc.arguments["path"], "x");
                (false, "Withheld by policy".into())
            },
            input,
            &tx,
        )
        .await
        .unwrap();
        let first: Command = serde_json::from_slice(&rx.recv().await.unwrap()).unwrap();
        assert!(
            matches!(first, Command::Start(s) if s.resume && s.session == "opaque-42" && s.prompt == "new message only")
        );
        let second: Command = serde_json::from_slice(&rx.recv().await.unwrap()).unwrap();
        assert!(
            matches!(second, Command::Result { ok: false, id, text } if id == "call-1" && text == "Withheld by policy")
        );
        assert_eq!(result.text, "Done.");
        assert_eq!(result.usage, (9, 3));
        assert!(result.tool_calls.is_empty() && result.response_items.is_empty());
        assert_eq!(*sink.0.lock().unwrap(), "Done.");
    }

    #[tokio::test]
    async fn review_keeps_login_pin_and_grants_no_callbacks() {
        let request = Request {
            session: "opaque-42",
            resume: true,
            prompt: "review",
            model: "test-model",
            tools: &[],
            byok: None,
            expected_login: Some("Fixture-User"),
        };
        let (tx, mut rx) = mpsc::channel(1);
        let result = exchange(
            request.into(),
            &Sink::default(),
            &AtomicBool::new(false),
            |_| unreachable!(),
            events(vec![hello(), ready(), call()]),
            &tx,
        )
        .await;
        assert_eq!(result.unwrap_err(), Failure::Policy);
        let packet: Command = serde_json::from_slice(&rx.recv().await.unwrap()).unwrap();
        assert!(
            matches!(packet, Command::Start(s) if s.tools.is_empty() && s.expected_login.as_deref() == Some("Fixture-User"))
        );
    }

    #[tokio::test]
    async fn rejects_wrong_worker_before_disclosing_request() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut wrong = hello();
        if let Event::Hello { runtime, .. } = &mut wrong {
            *runtime = "other".into();
        }
        let result = exchange(
            start(),
            &Sink::default(),
            &AtomicBool::new(false),
            |_| unreachable!(),
            events(vec![wrong]),
            &tx,
        )
        .await;
        assert_eq!(result.unwrap_err(), Failure::Version);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn wrong_continuation_unlisted_tool_crash_and_late_frame_are_not_success() {
        let cases = [
            (
                vec![
                    hello(),
                    Event::Ready {
                        session: "wrong".into(),
                        resume: true,
                    },
                ],
                Failure::State,
            ),
            (
                vec![
                    hello(),
                    ready(),
                    Event::Tool {
                        id: "x".into(),
                        name: "shell".into(),
                        arguments: json!({}),
                    },
                ],
                Failure::Policy,
            ),
            (vec![hello(), ready()], Failure::Interrupted),
            (vec![hello(), ready(), end(), end()], Failure::Protocol),
            (
                vec![
                    hello(),
                    ready(),
                    Event::Failed {
                        reason: Failure::Provider,
                    },
                ],
                Failure::Provider,
            ),
        ];
        for (sequence, expected) in cases {
            let (tx, _rx) = mpsc::channel(2);
            let result = exchange(
                start(),
                &Sink::default(),
                &AtomicBool::new(false),
                |_| unreachable!(),
                events(sequence),
                &tx,
            )
            .await;
            assert_eq!(result.unwrap_err(), expected);
        }
    }

    #[tokio::test]
    async fn duplicate_callback_is_not_dispatched_again() {
        let (tx, mut rx) = mpsc::channel(3);
        let result = exchange(
            start(),
            &Sink::default(),
            &AtomicBool::new(false),
            |_| (true, "ok".into()),
            events(vec![hello(), ready(), call(), call()]),
            &tx,
        )
        .await;
        assert_eq!(result.unwrap_err(), Failure::Policy);
        assert!(rx.try_recv().is_ok() && rx.try_recv().is_ok() && rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn stop_interrupts_an_idle_pipe_without_a_runtime() {
        let cancelled = AtomicBool::new(false);
        let (tx, mut rx) = mpsc::channel(1);
        let (fake, input) = mpsc::channel(1);
        fake.send(Ok(hello())).await.unwrap();
        let sink = Sink::default();
        let turn = exchange(start(), &sink, &cancelled, |_| unreachable!(), input, &tx);
        let (result, ()) = tokio::join!(until_stopped(&cancelled, turn), async {
            rx.recv().await.unwrap();
            cancelled.store(true, Ordering::Release);
        });
        assert_eq!(result.unwrap_err(), Failure::Cancelled);
    }
}
