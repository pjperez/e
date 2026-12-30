//! Delegated public-Azure access. Only the trusted settings action may call
//! `sign_in`; only native, origin-pinned service adapters may call `token`.
//! The per-grant Windows credential contains account IDs and explicitly connected
//! audiences, never a bearer or refresh token. WAM owns the actual token cache.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock, Weak,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::OnceCell;

const REAUTH: &str = "reauth_required";
const CANCELLED: &str = "cancelled";
const BUSY: &str = "A Windows sign-in or request for this connection is already in progress.";
const CHANGED: &str =
    "The Windows account or registration changed. Disconnect and grant access again.";
const UNAVAILABLE: &str = "Windows sign-in unavailable. Install e's matching Entra helper and .NET 10 runtime; Windows Web Account Manager is required.";
const STORAGE: &str = "Cannot access the local Windows account binding.";
const INVALID: &str = "Windows sign-in returned an invalid response.";
const MSA_TENANT: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
const POLL: Duration = Duration::from_millis(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Audience {
    Management,
    Inference,
    DevOpsRead,
    DevOpsWrite,
    Pipelines,
    Monitor,
    Vault,
}

#[derive(Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Account {
    home_id: String,
    home_tenant: String,
    local_id: String,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    binding: String,
    client_id: String,
    tenant: String,
    account: Account,
    audiences: Vec<Audience>,
}

#[derive(Clone, Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "PascalCase")]
struct Request {
    client_id: String,
    tenant: String,
    audience: Audience,
    interactive: bool,
    account: Option<Account>,
}

// Deliberately neither Debug nor Serialize.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Reply {
    client_id: String,
    tenant: String,
    audience: Audience,
    account: Account,
    expires: u64,
    token: Option<String>,
}

fn guid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok_and(|id| !id.is_nil() && id.to_string().eq_ignore_ascii_case(s))
}

impl Account {
    fn valid(&self) -> bool {
        guid(&self.home_id)
            && guid(&self.home_tenant)
            && !self.home_tenant.eq_ignore_ascii_case(MSA_TENANT)
            && guid(&self.local_id)
    }
}

fn check_binding(binding: &str) -> Result<(), String> {
    if binding.trim().is_empty() || binding.len() > 128 || binding.chars().any(char::is_control) {
        return Err("Invalid connection binding.".into());
    }
    Ok(())
}

fn registration(
    binding: &str,
    client_id: &str,
    tenant: &str,
    grant: Option<&Grant>,
) -> Result<(String, String), String> {
    if !guid(client_id) || !guid(tenant) || tenant.eq_ignore_ascii_case(MSA_TENANT) {
        return Err("Use a public application ID and a specific organizational tenant ID.".into());
    }
    let client_id = client_id.to_ascii_lowercase();
    let tenant = tenant.to_ascii_lowercase();
    if let Some(g) = grant {
        if g.binding != binding
            || g.client_id != client_id
            || g.tenant != tenant
            || !g.account.valid()
        {
            return Err(CHANGED.into());
        }
    }
    Ok((client_id, tenant))
}

pub(crate) fn enabled_audience(
    binding: &super::Binding,
    name: &str,
    disabled: &[String],
) -> Result<Audience, String> {
    let audience = binding.audience(name)?;
    let enabled = |id| binding.allows(id) && super::enabled(disabled, id);
    let available = match audience {
        Audience::Management => enabled("graph") || enabled("foundry"),
        Audience::Inference => enabled("foundry"),
        Audience::DevOpsRead | Audience::DevOpsWrite => enabled("devops"),
        Audience::Pipelines => enabled("windows") && enabled("devops"),
        Audience::Monitor => enabled("monitor"),
        Audience::Vault => enabled("vault") && enabled("foundry"),
    };
    if !super::enabled(disabled, "identity") || !available {
        return Err("This integration or its identity provider is disabled.".into());
    }
    Ok(audience)
}

impl Grant {
    fn configured(
        &self,
        id: &str,
        binding: &super::Binding,
        disabled: &[String],
    ) -> Result<Vec<&'static str>, String> {
        registration(id, &binding.client_id, &binding.tenant, Some(self))?;
        Ok([
            "management",
            "inference",
            "devops_read",
            "devops_write",
            "pipelines",
            "monitor",
            "vault",
        ]
        .into_iter()
        .filter(|name| {
            enabled_audience(binding, name, disabled)
                .is_ok_and(|audience| self.audiences.contains(&audience))
        })
        .collect())
    }
}

/// Local consent only, not a check for a usable token. Never start WAM here.
pub(crate) fn signed_in(
    id: &str,
    binding: &super::Binding,
    disabled: &[String],
) -> Result<Vec<&'static str>, String> {
    if !super::enabled(disabled, "identity") {
        return Ok(Vec::new());
    }
    check_binding(id)?;
    match windows::load(id)? {
        Some(grant) => grant.configured(id, binding, disabled),
        None => Ok(Vec::new()),
    }
}

impl Request {
    fn new(
        binding: &str,
        client_id: &str,
        tenant: &str,
        audience: Audience,
        interactive: bool,
        grant: Option<&Grant>,
    ) -> Result<Self, String> {
        let (client_id, tenant) = registration(binding, client_id, tenant, grant)?;
        if !interactive && !grant.is_some_and(|g| g.audiences.contains(&audience)) {
            return Err(REAUTH.into());
        }
        Ok(Self {
            client_id,
            tenant,
            audience,
            interactive,
            account: grant.map(|g| g.account.clone()),
        })
    }

    fn verify(&self, reply: &Reply) -> Result<(), String> {
        if reply.client_id != self.client_id
            || reply.tenant != self.tenant
            || reply.audience != self.audience
            || !reply.account.valid()
            || self.account.as_ref().is_some_and(|a| a != &reply.account)
        {
            return Err(CHANGED.into());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| INVALID)?;
        if reply.expires <= now.as_secs() + 30 {
            return Err(REAUTH.into());
        }
        match (self.interactive, &reply.token) {
            (true, None) => Ok(()),
            (false, Some(value))
                if !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                Ok(())
            }
            _ => Err(INVALID.into()),
        }
    }
}

type Refresh = OnceCell<Result<Reply, String>>;

// Weak entries coalesce only overlapping calls. Do not retain a second token
// cache or let a different binding receive a refresh, even for the same tenant.
#[derive(Default)]
struct Active {
    interactive: bool,
    revoked: AtomicBool,
    commit: Mutex<()>,
    pending: Mutex<HashMap<Request, Weak<Refresh>>>,
}

enum Operation {
    SignIn,
    Silent,
    Disconnect,
}

impl Active {
    fn enter(binding: &str, op: Operation) -> Result<Arc<Self>, String> {
        static ACTIVE: OnceLock<Mutex<HashMap<String, Weak<Active>>>> = OnceLock::new();
        check_binding(binding)?;
        let mut active = ACTIVE
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| STORAGE)?;
        active.retain(|_, v| v.strong_count() != 0);
        let slot = active.entry(binding.to_owned()).or_default();
        let state = if let Some(current) = slot.upgrade() {
            if matches!(op, Operation::SignIn)
                || (current.interactive && matches!(op, Operation::Silent))
            {
                return Err(BUSY.into());
            }
            current
        } else {
            let state = Arc::new(Self {
                interactive: matches!(op, Operation::SignIn),
                ..Self::default()
            });
            *slot = Arc::downgrade(&state);
            state
        };
        if matches!(op, Operation::Disconnect) {
            state.revoked.store(true, Ordering::Release);
        }
        Ok(state)
    }

    fn check(&self, cancelled: &AtomicBool) -> Result<(), String> {
        if cancelled.load(Ordering::Acquire) || self.revoked.load(Ordering::Acquire) {
            return Err(CANCELLED.into());
        }
        Ok(())
    }

    fn refresh(&self, request: &Request) -> Result<Arc<Refresh>, String> {
        let mut pending = self.pending.lock().map_err(|_| STORAGE)?;
        let slot = pending.entry(request.clone()).or_default();
        if let Some(call) = slot.upgrade() {
            return Ok(call);
        }
        let call = Arc::new(Refresh::new());
        *slot = Arc::downgrade(&call);
        Ok(call)
    }
}

pub async fn sign_in(
    binding: &str,
    client_id: &str,
    tenant: &str,
    audience: Audience,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    static PROMPT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _prompt = PROMPT.try_lock().map_err(|_| BUSY)?;
    let active = Active::enter(binding, Operation::SignIn)?;
    active.check(cancelled)?;
    let previous = windows::load(binding)?;
    let request = Request::new(
        binding,
        client_id,
        tenant,
        audience,
        true,
        previous.as_ref(),
    )?;
    let reply = windows::acquire(&request, &active, cancelled).await?;
    request.verify(&reply)?;
    let _commit = active.commit.lock().map_err(|_| STORAGE)?;
    active.check(cancelled)?;
    if windows::load(binding)? != previous {
        return Err(CHANGED.into());
    }
    let mut audiences = previous
        .as_ref()
        .map(|g| g.audiences.clone())
        .unwrap_or_default();
    if !audiences.contains(&audience) {
        audiences.push(audience);
    }
    let grant = Grant {
        binding: binding.into(),
        client_id: request.client_id,
        tenant: request.tenant,
        account: reply.account,
        audiences,
    };
    active.check(cancelled)?;
    windows::save(binding, Some(&grant))?;
    if let Err(error) = active.check(cancelled) {
        windows::save(binding, previous.as_ref())?;
        return Err(error);
    }
    Ok(())
}

pub async fn token(
    binding: &str,
    client_id: &str,
    tenant: &str,
    audience: Audience,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    let active = Active::enter(binding, Operation::Silent)?;
    active.check(cancelled)?;
    let grant = windows::load(binding)?;
    let request = Request::new(binding, client_id, tenant, audience, false, grant.as_ref())?;
    let call = active.refresh(&request)?;
    let leader = AtomicBool::new(false);
    let response = call.get_or_init(|| {
        leader.store(true, Ordering::Relaxed);
        windows::acquire(&request, &active, cancelled)
    });
    tokio::pin!(response);
    let reply = loop {
        tokio::select! {
            result = &mut response => break result.as_ref().map_err(Clone::clone)?,
            // The leader handles Stop inside acquire, giving WAM a chance to
            // dismiss its UI. A waiting caller can stop independently.
            _ = tokio::time::sleep(POLL), if !leader.load(Ordering::Relaxed) => {
                if !leader.load(Ordering::Relaxed) {
                    active.check(cancelled)?;
                }
            }
        }
    };
    request.verify(reply)?;
    // A separate host (e.g. e-rpc) can also have lost its binding mid-call.
    if windows::load(binding)? != grant {
        return Err(REAUTH.into());
    }
    active.check(cancelled)?;
    reply.token.clone().ok_or_else(|| INVALID.into())
}

pub fn disconnect(binding: &str) -> Result<(), String> {
    let active = Active::enter(binding, Operation::Disconnect)?;
    let _commit = active.commit.lock().map_err(|_| STORAGE)?;
    windows::save(binding, None)
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::ffi::{c_void, OsString};
    use std::io::{Read, Write};
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle, process::CommandExt};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::ptr;

    // keyring 3 uses CRED_PERSIST_ENTERPRISE. Account references must stay
    // local to this device and must not roam with a Windows domain profile.
    const GENERIC: u32 = 1;
    const LOCAL_MACHINE: u32 = 2;
    const NOT_FOUND: i32 = 1168;

    #[repr(C)]
    struct Credential {
        flags: u32,
        kind: u32,
        target: *mut u16,
        comment: *mut u16,
        written: [u32; 2],
        length: u32,
        blob: *mut u8,
        persist: u32,
        attributes_count: u32,
        attributes: *mut c_void,
        alias: *mut u16,
        username: *mut u16,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn CredReadW(name: *const u16, kind: u32, flags: u32, out: *mut *mut Credential) -> i32;
        fn CredFree(credential: *mut Credential);
        fn CredWriteW(credential: *const Credential, flags: u32) -> i32;
        fn CredDeleteW(name: *const u16, kind: u32, flags: u32) -> i32;
    }

    fn target(binding: &str) -> Vec<u16> {
        // Generic credential targets are case insensitive; opaque IDs are not.
        let id: String = binding.bytes().map(|b| format!("{b:02x}")).collect();
        format!("dev.e.harness:entra:v1:{id}\0")
            .encode_utf16()
            .collect()
    }

    fn not_found() -> bool {
        std::io::Error::last_os_error().raw_os_error() == Some(NOT_FOUND)
    }

    pub(super) fn load(binding: &str) -> Result<Option<Grant>, String> {
        let name = target(binding);
        let mut credential = ptr::null_mut();
        // CredReadW owns both pointers until CredFree. Parse into owned IDs
        // only; malformed storage is not the same as a never-connected grant.
        unsafe {
            if CredReadW(name.as_ptr(), GENERIC, 0, &mut credential) == 0 {
                return if not_found() {
                    Ok(None)
                } else {
                    Err(STORAGE.into())
                };
            }
            let c = &*credential;
            let value = if c.persist != LOCAL_MACHINE
                || c.blob.is_null()
                || !(1..=2560).contains(&c.length)
            {
                Err(STORAGE.into())
            } else {
                let bytes = std::slice::from_raw_parts(c.blob, c.length as usize);
                serde_json::from_slice(bytes)
                    .map(Some)
                    .map_err(|_| STORAGE.into())
            };
            CredFree(credential);
            value
        }
    }

    pub(super) fn save(binding: &str, grant: Option<&Grant>) -> Result<(), String> {
        let mut name = target(binding);
        let Some(grant) = grant else {
            if unsafe { CredDeleteW(name.as_ptr(), GENERIC, 0) } == 0 && !not_found() {
                return Err(STORAGE.into());
            }
            return Ok(());
        };
        let mut bytes = serde_json::to_vec(grant).map_err(|_| STORAGE)?;
        if bytes.len() > 2560 {
            return Err(STORAGE.into());
        }
        // Zero/null is the documented default for unused CREDENTIALW fields.
        // Both backing arrays outlive the synchronous call.
        let credential = Credential {
            kind: GENERIC,
            target: name.as_mut_ptr(),
            persist: LOCAL_MACHINE,
            blob: bytes.as_mut_ptr(),
            length: bytes.len() as u32,
            ..unsafe { std::mem::zeroed() }
        };
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(STORAGE.into());
        }
        Ok(())
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            id: *const [u32; 4],
            flags: u32,
            token: isize,
            out: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(data: *mut c_void);
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemWindowsDirectoryW(out: *mut u16, size: u32) -> u32;
        fn GetCurrentProcess() -> *mut c_void;
        fn DuplicateHandle(
            from: *mut c_void,
            source: *mut c_void,
            to: *mut c_void,
            duplicate: *mut *mut c_void,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
    }

    fn command(interactive: bool) -> Result<Command, String> {
        // FOLDERID_ProgramFiles, KF_FLAG_DEFAULT_PATH. Do not resolve from
        // PATH, the project, an environment override or a development build.
        const PROGRAM_FILES: [u32; 4] = [0x905e63b6, 0x494ec1bf, 0xb7659cb2, 0x1ad2d332];
        let mut folder = ptr::null_mut();
        let mut system = [0u16; 260];
        let (root, system_root) = unsafe {
            let n = GetSystemWindowsDirectoryW(system.as_mut_ptr(), system.len() as u32) as usize;
            if n == 0
                || n >= system.len()
                || SHGetKnownFolderPath(&PROGRAM_FILES, 0x400, 0, &mut folder) != 0
            {
                return Err(UNAVAILABLE.into());
            }
            let mut len = 0;
            while *folder.add(len) != 0 {
                len += 1;
            }
            let path = OsString::from_wide(std::slice::from_raw_parts(folder, len));
            CoTaskMemFree(folder.cast());
            (PathBuf::from(path), OsString::from_wide(&system[..n]))
        };
        let root = root.canonicalize().map_err(|_| UNAVAILABLE)?.join("e");
        let host = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .map_err(|_| UNAVAILABLE)?;
        let host_is = |name| {
            host.as_os_str()
                .eq_ignore_ascii_case(root.join(name).as_os_str())
        };
        if !host_is("e.exe") && (interactive || !host_is("e-rpc.exe")) {
            return Err(UNAVAILABLE.into());
        }
        let arch = match std::env::consts::ARCH {
            "aarch64" => "win-arm64",
            "x86_64" => "win-x64",
            _ => return Err(UNAVAILABLE.into()),
        };
        let directory = root.join("entra").join("v1").join(arch);
        let exe = directory.join("e-entra.exe");
        if !exe
            .canonicalize()
            .is_ok_and(|p| p.as_os_str().eq_ignore_ascii_case(exe.as_os_str()))
        {
            return Err(UNAVAILABLE.into());
        }
        let mut command = Command::new(exe);
        command
            .current_dir(directory)
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .env_clear()
            .env("SystemRoot", &system_root)
            .env("windir", system_root)
            .env("DOTNET_EnableDiagnostics", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(command)
    }

    // The response never goes to stdout (even redirected). Only the broker
    // child gets a non-inheritable writer; it owns and closes the duplicate.
    fn reply_channel(child: &Child) -> Result<(std::io::PipeReader, u64), String> {
        let (read, write) = std::io::pipe().map_err(|_| UNAVAILABLE)?;
        let mut remote = ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                write.as_raw_handle(),
                child.as_raw_handle(),
                &mut remote,
                0,
                0,
                2, // DUPLICATE_SAME_ACCESS
            )
        };
        if ok == 0 {
            return Err(UNAVAILABLE.into());
        }
        Ok((read, remote as u64))
    }

    struct Worker(Child);

    impl Drop for Worker {
        fn drop(&mut self) {
            // Also applies if the host drops the future during an SDK call.
            self.0.stdin.take();
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn failure(code: Option<i32>) -> &'static str {
        match code {
            Some(11) => "Bring e to the foreground and start Windows sign-in again.",
            Some(12) => CANCELLED,
            Some(13) => REAUTH,
            Some(14) => CHANGED,
            Some(15) => {
                "Wrong delegated permissions. Check the client registration for this service."
            }
            Some(16) => "Windows sign-in failed.",
            _ => UNAVAILABLE,
        }
    }

    pub(super) async fn acquire(
        request: &Request,
        active: &Active,
        cancelled: &AtomicBool,
    ) -> Result<Reply, String> {
        const MAX_REPLY: u64 = 128 * 1024;
        let data = serde_json::to_vec(request).map_err(|_| INVALID)?;
        if data.len() > 1024 {
            return Err(INVALID.into());
        }
        let mut cmd = command(request.interactive)?;
        active.check(cancelled)?;
        let mut child = Worker(cmd.spawn().map_err(|_| UNAVAILABLE)?);
        let (reader, handle) = reply_channel(&child.0)?;
        active.check(cancelled)?;
        let stdin = child.0.stdin.as_mut().ok_or(UNAVAILABLE)?;
        stdin
            .write_all(&handle.to_le_bytes())
            .and_then(|_| stdin.write_all(&(data.len() as u32).to_le_bytes()))
            .and_then(|_| stdin.write_all(&data))
            .map_err(|_| UNAVAILABLE)?;
        let output = tokio::task::spawn_blocking(move || {
            let mut data = Vec::new();
            reader
                .take(MAX_REPLY + 1)
                .read_to_end(&mut data)
                .map_err(|_| INVALID)?;
            if data.len() as u64 > MAX_REPLY {
                return Err(INVALID);
            }
            serde_json::from_slice::<Reply>(&data).map_err(|_| INVALID)
        });
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(if request.interactive { 245 } else { 50 });
        loop {
            if let Some(status) = child.0.try_wait().map_err(|_| UNAVAILABLE)? {
                if !status.success() {
                    return Err(failure(status.code()).into());
                }
                return Ok(tokio::time::timeout(Duration::from_secs(1), output)
                    .await
                    .map_err(|_| INVALID)?
                    .map_err(|_| INVALID)??);
            }
            if tokio::time::Instant::now() >= deadline || active.check(cancelled).is_err() {
                child.0.stdin.take();
                tokio::time::sleep(POLL).await;
                active.check(cancelled)?;
                return Err("Windows sign-in timed out.".into());
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

#[cfg(not(windows))]
mod windows {
    use super::*;

    pub(super) fn load(_: &str) -> Result<Option<Grant>, String> {
        Err(UNAVAILABLE.into())
    }

    pub(super) fn save(_: &str, _: Option<&Grant>) -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }

    pub(super) async fn acquire(_: &Request, _: &Active, _: &AtomicBool) -> Result<Reply, String> {
        Err(UNAVAILABLE.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: &str = "11111111-1111-1111-1111-111111111111";
    const TENANT: &str = "22222222-2222-2222-2222-222222222222";
    const OTHER: &str = "33333333-3333-3333-3333-333333333333";

    fn grant() -> Grant {
        Grant {
            binding: "opaque".into(),
            client_id: CLIENT.into(),
            tenant: TENANT.into(),
            account: Account {
                home_id: "44444444-4444-4444-4444-444444444444".into(),
                home_tenant: OTHER.into(),
                local_id: "55555555-5555-5555-5555-555555555555".into(),
            },
            audiences: vec![Audience::DevOpsRead],
        }
    }

    fn silent() -> Request {
        Request::new(
            "opaque",
            CLIENT,
            TENANT,
            Audience::DevOpsRead,
            false,
            Some(&grant()),
        )
        .unwrap()
    }

    #[test]
    fn local_status_reports_only_matching_enabled_consents() {
        let mut stored = grant();
        stored.audiences.extend([
            Audience::Management,
            Audience::Inference,
            Audience::DevOpsRead,
            Audience::DevOpsWrite,
            Audience::Vault,
        ]);
        let binding = super::super::Binding {
            client_id: CLIENT.into(),
            tenant: TENANT.into(),
            allowed: vec!["graph".into(), "foundry".into(), "devops".into()],
            ..Default::default()
        };
        let status = |off: &str| {
            stored
                .configured("opaque", &binding, &[format!("included:{off}")])
                .unwrap()
        };
        assert_eq!(status("graph"), ["management", "inference", "devops_read"]);
        assert_eq!(status("foundry"), ["management", "devops_read"]);
        assert!(status("identity").is_empty());
        assert!(stored.configured("other", &binding, &[]).is_err());
        stored.account.local_id.clear();
        assert!(stored.configured("opaque", &binding, &[]).is_err());
    }

    #[test]
    fn no_ambient_identity_or_silent_scope_escalation() {
        let g = grant();
        let get = |id, client, tenant, audience, stored| {
            Request::new(id, client, tenant, audience, false, stored)
        };
        let read = Audience::DevOpsRead;
        assert!(get("opaque", CLIENT, TENANT, read, None).is_err());
        assert!(get("OPAQUE", CLIENT, TENANT, read, Some(&g)).is_err());
        assert!(get("opaque", OTHER, TENANT, read, Some(&g)).is_err());
        for tenant in [OTHER, "common", "organizations", MSA_TENANT] {
            assert!(get("opaque", CLIENT, tenant, read, Some(&g)).is_err());
        }
        for audience in [
            Audience::DevOpsWrite,
            Audience::Pipelines,
            Audience::Inference,
        ] {
            let result = get("opaque", CLIENT, TENANT, audience, Some(&g));
            assert!(matches!(result, Err(s) if s == REAUTH));
        }
    }

    #[test]
    fn a_new_consent_or_reauthentication_cannot_switch_the_guest_account() {
        let g = grant();
        let prompt =
            Request::new("opaque", CLIENT, TENANT, Audience::Vault, true, Some(&g)).unwrap();
        let mut reply = Reply {
            client_id: CLIENT.into(),
            tenant: TENANT.into(),
            audience: Audience::Vault,
            account: g.account,
            expires: u64::MAX,
            token: None,
        };
        prompt.verify(&reply).unwrap();
        reply.token = Some("synthetic-marker".into());
        assert!(prompt.verify(&reply).is_err());
        assert!(silent().verify(&reply).is_err());
        reply.audience = Audience::DevOpsRead;
        silent().verify(&reply).unwrap();
        reply.account.local_id = OTHER.into();
        assert!(silent().verify(&reply).is_err());
        reply.account = grant().account;
        reply.expires = 1;
        assert!(matches!(silent().verify(&reply), Err(s) if s == REAUTH));
    }

    #[test]
    fn concurrent_requests_share_only_the_same_live_grant_and_revocation_wins() {
        let a = Active::enter("one", Operation::Silent).unwrap();
        let b = Active::enter("one", Operation::Silent).unwrap();
        let other = Active::enter("two", Operation::Silent).unwrap();
        let reply = a.refresh(&silent()).unwrap();
        assert!(Arc::ptr_eq(&reply, &b.refresh(&silent()).unwrap()));
        assert!(!Arc::ptr_eq(&reply, &other.refresh(&silent()).unwrap()));
        let mut distinct = silent();
        distinct.audience = Audience::DevOpsWrite;
        assert!(!Arc::ptr_eq(&reply, &a.refresh(&distinct).unwrap()));
        assert!(Active::enter("one", Operation::SignIn).is_err());
        let stop = AtomicBool::new(false);
        Active::enter("one", Operation::Disconnect).unwrap();
        assert!(a.check(&stop).is_err() && b.check(&stop).is_err());
        other.check(&stop).unwrap();
        stop.store(true, Ordering::Release);
        assert!(other.check(&stop).is_err());
    }
}
