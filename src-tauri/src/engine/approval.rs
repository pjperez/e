use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::Emitter;

static HOST: OnceLock<ApprovalHost> = OnceLock::new();
static PENDING: LazyLock<Mutex<HashMap<String, mpsc::Sender<bool>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static SEQ: AtomicU64 = AtomicU64::new(0);
static DIALOG: Mutex<()> = Mutex::new(());

/// How long we wait for a human before giving up and denying.
const TIMEOUT: Duration = Duration::from_secs(300);
/// Poll interval, so a Stop is noticed while we're waiting on the user.
const TICK: Duration = Duration::from_millis(150);

// Install native window handling only at desktop startup. The shared dispatch
// path is also linked by e-rpc, which has no WebView or window owner.
struct ApprovalHost {
    handle: tauri::AppHandle,
    prompt: fn(&tauri::AppHandle, &str, mpsc::SyncSender<bool>) -> Result<(), String>,
}

pub fn init(handle: tauri::AppHandle) {
    let _ = HOST.set(ApprovalHost { handle, prompt });
}

pub fn hosted() -> bool {
    HOST.get().is_some()
}

#[cfg(not(windows))]
fn prompt(_: &tauri::AppHandle, _: &str, _: mpsc::SyncSender<bool>) -> Result<(), String> {
    Err("Approval requires the Windows desktop app.".into())
}

#[cfg(windows)]
fn prompt(app: &tauri::AppHandle, preview: &str, tx: mpsc::SyncSender<bool>) -> Result<(), String> {
    use tauri::Manager;
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(parent: isize, text: *const u16, title: *const u16, flags: u32) -> i32;
    }
    const OK_CANCEL: u32 = 0x01;
    const WARNING: u32 = 0x30;
    const DEFAULT_CANCEL: u32 = 0x100;
    const ID_OK: i32 = 1;
    let window = app.get_webview_window("main").ok_or("The approval window is unavailable.")?;
    if preview.contains('\0') {
        return Err("Cannot display the full action for approval.".into());
    }
    let text: Vec<_> = preview.encode_utf16().chain(Some(0)).collect();
    let title: Vec<_> = "e - Confirm this action".encode_utf16().chain(Some(0)).collect();
    // The dialog plugin can't choose the safe default. Windows must focus
    // Cancel even if Enter is still held from submitting the previous prompt.
    app.run_on_main_thread(move || {
        let Ok(owner) = window.hwnd() else { return };
        let result = unsafe {
            MessageBoxW(owner.0 as isize, text.as_ptr(), title.as_ptr(), OK_CANCEL | WARNING | DEFAULT_CANCEL)
        };
        let _ = tx.send(result == ID_OK);
    }).map_err(|e| format!("Cannot show the approval window: {e}"))
}

/// Cloud consent is a native decision, never an event the plugin WebView can resolve.
pub fn confirm(preview: &str, cancelled: &AtomicBool) -> Result<(), String> {
    let host = HOST.get().ok_or("approval_required: use the desktop app for this action.")?;
    let _guard = DIALOG.try_lock().map_err(|_| "An approval is already open. Finish it first.")?;
    if cancelled.load(Ordering::SeqCst) {
        return Err("Stopped before approval.".into());
    }
    let (tx, rx) = mpsc::sync_channel(1);
    (host.prompt)(&host.handle, preview, tx)?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if cancelled.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return Err("Approval cancelled or expired.".into());
        }
        match rx.recv_timeout(TICK) {
            Ok(true) if !cancelled.load(Ordering::SeqCst) && Instant::now() < deadline => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("The approval window is unavailable.".into()),
            _ => return Err("Action not approved.".into()),
        }
    }
}

fn next_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("apr_{}_{}", ms, SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Ask the user to approve a risky tool call. Blocks until they respond, the
/// run is cancelled, or we time out. `session` lets the frontend show the
/// prompt on the chat that actually asked for it.
pub fn request(session: &str, tool: &str, preview: &str, cancelled: &AtomicBool) -> bool {
    let host = match HOST.get() {
        Some(h) => h,
        None => return false,
    };
    if cancelled.load(Ordering::SeqCst) {
        return false;
    }

    let id = next_id();
    let (tx, rx) = mpsc::channel();
    let Ok(mut pending) = PENDING.lock() else { return false };
    pending.insert(id.clone(), tx);
    drop(pending);
    if host.handle.emit_to("main",
        "e:approval_request",
        json!({ "id": id, "sid": session, "tool": tool, "preview": preview }),
    ).is_err() {
        if let Ok(mut pending) = PENDING.lock() {
            pending.remove(&id);
        }
        return false;
    }

    let deadline = Instant::now() + TIMEOUT;
    let answer = loop {
        match rx.recv_timeout(TICK) {
            Ok(approved) => break approved && !cancelled.load(Ordering::SeqCst) && Instant::now() < deadline,
            Err(mpsc::RecvTimeoutError::Disconnected) => break false,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if cancelled.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    break false;
                }
            }
        }
    };

    if let Ok(mut p) = PENDING.lock() {
        p.remove(&id);
    }
    if !answer {
        // Withdraw the prompt so a stopped/expired request doesn't linger in the UI.
        let _ = host.handle.emit_to("main", "e:approval_close", json!({ "id": id, "sid": session }));
    }
    answer
}

pub fn resolve(id: &str, approved: bool) {
    let tx = PENDING.lock().ok().and_then(|mut p| p.remove(id));
    if let Some(tx) = tx {
        let _ = tx.send(approved);
    }
}
