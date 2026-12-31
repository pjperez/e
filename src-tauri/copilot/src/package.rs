//! Offline installation only. These are the SDK's cli-version-in-process.txt
//! pins for github-copilot-1.0.129-win32-*.tgz, **not** the CLI-only ZIPs.

use crate::wire::{self, COMPANION, Failure, SDK};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

#[cfg(target_arch = "aarch64")]
const RELEASE: (&str, u64, &str) = (
    "win32-arm64",
    164_520_048,
    "ce7771f57ed6b332ddc5d7bed939bf834aac9cbc610ba9a32c11ebef865aa287",
);
#[cfg(target_arch = "x86_64")]
const RELEASE: (&str, u64, &str) = (
    "win32-x64",
    161_355_818,
    "0e787c593bed9f1b25281f23ed5fa6f41a746a9270ab7ddcc0436cd5164775a0",
);

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("formatting into a string cannot fail");
    }
    text
}

fn digest(reader: &mut impl Read) -> Result<String, Failure> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = reader.read(&mut buffer).map_err(|_| Failure::Install)?;
        if n == 0 {
            return Ok(hex(&hash.finalize()));
        }
        hash.update(&buffer[..n]);
    }
}

fn extract(source: &Path, stage: &Path) -> Result<(), Failure> {
    let mut opts = File::options();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(1); // Keep the verified archive open without write/delete sharing.
    }
    let mut file = opts.open(source).map_err(|_| Failure::Install)?;
    let meta = file.metadata().map_err(|_| Failure::Install)?;
    if !meta.is_file() || meta.len() != RELEASE.1 || digest(&mut file)? != RELEASE.2 {
        return Err(Failure::Version);
    }
    file.rewind().map_err(|_| Failure::Install)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in tar.entries().map_err(|_| Failure::Install)? {
        let mut entry = entry.map_err(|_| Failure::Install)?;
        let kind = entry.header().entry_type();
        if !(kind.is_dir() || kind.is_file())
            || !entry.unpack_in(stage).map_err(|_| Failure::Install)?
        {
            return Err(Failure::Install);
        }
    }
    Ok(())
}

fn layout(dir: &Path) -> Result<(PathBuf, String), Failure> {
    let mut binaries = dir.to_owned();
    for part in ["package", "prebuilds", RELEASE.0] {
        binaries.push(part);
        wire::trusted(&binaries, true)?;
    }
    let wrapper = binaries.join("copilot-runtime.exe");
    let library = binaries.join("runtime.node");
    let mut receipt = String::from(RELEASE.2);
    for binary in [&wrapper, &library] {
        wire::trusted(binary, false)?;
        let mut input = File::open(binary).map_err(|_| Failure::Install)?;
        receipt.push('\n');
        receipt.push_str(&digest(&mut input)?);
    }
    Ok((wrapper, receipt))
}

pub fn program() -> Result<PathBuf, Failure> {
    let dir = wire::root(false)?.join(SDK);
    wire::trusted(&dir, true)?;
    let (wrapper, receipt) = layout(&dir)?;
    let check = dir.join("runtime.sha256");
    wire::trusted(&check, false)?;
    let mut installed = String::new();
    File::open(check)
        .map_err(|_| Failure::Install)?
        .take(256)
        .read_to_string(&mut installed)
        .map_err(|_| Failure::Install)?;
    if receipt != installed {
        return Err(Failure::Version);
    }
    Ok(wrapper)
}

pub async fn install(source: &Path) -> Result<(), Failure> {
    install_at(&wire::root(true)?, source).await
}

pub(crate) async fn install_at(root: &Path, source: &Path) -> Result<(), Failure> {
    let destination = root.join(SDK);
    if destination.exists() {
        eprintln!("The version directory already exists. Move it aside before reinstalling.");
        return Err(Failure::Install);
    }
    let stage = root.join(format!(".install-{}", std::process::id()));
    fs::create_dir(&stage).map_err(|_| Failure::Install)?;
    let result = async {
        extract(source, &stage)?;
        let (wrapper, receipt) = layout(&stage)?;
        let probe = stage.join("probe");
        fs::create_dir(&probe).map_err(|_| Failure::Install)?;
        let client = crate::runtime::open(&wrapper, &probe, None).await?;
        crate::runtime::close(&client).await?;
        fs::remove_dir_all(probe).map_err(|_| Failure::Install)?;
        fs::write(stage.join("runtime.sha256"), receipt).map_err(|_| Failure::Install)?;
        fs::copy(
            std::env::current_exe().map_err(|_| Failure::Install)?,
            stage.join(COMPANION),
        )
        .map_err(|_| Failure::Install)?;
        fs::rename(&stage, &destination).map_err(|_| Failure::Install)
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_dir_all(stage);
    }
    result
}

/// The SDK normally places its own child in a job. An outer job covers both
/// processes even if the SDK takes its best-effort Windows spawn fallback.
#[cfg(windows)]
pub fn contain() -> Result<(), Failure> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{JobObjects::*, Threading::GetCurrentProcess},
    };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: The handle is private, non-inheritable and initialized before
    // the first spawn. The kernel closes our sole handle on process death,
    // including TerminateProcess. Closing it early would also kill us.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(Failure::Policy);
        }
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            CloseHandle(job);
            return Err(Failure::Policy);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn contain() -> Result<(), Failure> {
    Err(Failure::Version)
}

pub struct State {
    pub home: PathBuf,
    calls: PathBuf,
    started: PathBuf,
    _lease: File,
}

fn state_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    wire::trusted(path, true).map_err(io::Error::other)
}

impl State {
    pub fn open(start: &wire::Start, route: &str) -> Result<Self, Failure> {
        let root = wire::root(false)?.join("state");
        Self::acquire(&root, &start.session, &start.model, route, start.resume)
            .map_err(|_| Failure::State)
    }

    pub(crate) fn acquire(
        root: &Path,
        id: &str,
        model: &str,
        route: &str,
        resume: bool,
    ) -> io::Result<Self> {
        wire::validate_session(id).map_err(io::Error::other)?;
        state_dir(root)?;
        let base = root.join(id);
        if !resume {
            // A failed preflight never submitted a message. Only those
            // allocations may be replaced on an explicit first-send retry.
            wire::remove_state(root, id, true).map_err(io::Error::other)?;
            fs::create_dir(&base)?;
        }
        wire::trusted(&base, true).map_err(io::Error::other)?;
        let path = base.join("binding");
        let started = base.join("started");
        if resume {
            wire::trusted(&path, false).map_err(io::Error::other)?;
            wire::trusted(&started, false).map_err(io::Error::other)?;
        }
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(!resume)
            .open(path)?;
        file.try_lock()?;
        let mut binding = wire::owner(id).into_bytes();
        binding.extend_from_slice(&Sha256::digest(serde_json::to_vec(&(id, model, route))?));
        if resume {
            let mut saved = Vec::new();
            (&mut file).take(256).read_to_end(&mut saved)?;
            if saved != binding {
                return Err(io::ErrorKind::InvalidData.into());
            }
        } else {
            file.write_all(&binding)?;
            file.sync_all()?;
        }
        let home = base.join("home");
        let calls = base.join("calls");
        state_dir(&home)?;
        state_dir(&calls)?;
        Ok(Self {
            home,
            calls,
            started,
            _lease: file,
        })
    }

    pub fn begin(&self, resume: bool) -> Result<(), Failure> {
        if !resume {
            File::create_new(&self.started)
                .and_then(|file| file.sync_all())
                .map_err(|_| Failure::State)?;
        }
        Ok(())
    }

    /// Even an interrupted callback is never automatically replayed on resume.
    pub fn reserve(&self, id: &str) -> Result<(), Failure> {
        File::create_new(self.calls.join(hex(&Sha256::digest(id.as_bytes()))))
            .and_then(|file| file.sync_all())
            .map_err(|_| Failure::State)
    }
}
