//! The only source shared with the desktop. No SDK types or provider errors
//! cross this boundary. A pipe pair belongs to exactly one turn.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

pub const SDK: &str = "2.0.16";
pub const RUNTIME: &str = "1.0.129";
pub const PROTOCOL: u32 = 2;
pub const COMPANION: &str = "e-copilot.exe";
pub const MAX_CALLS: usize = 128;
pub const MAX_TEXT: usize = 1024 * 1024;
const MAX_FRAME: usize = 2 * MAX_TEXT;
const MAX_TRAFFIC: usize = 16 * MAX_TEXT;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Start(Start),
    Result { id: String, ok: bool, text: String },
    Stop,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub protocol: u32,
    pub session: String,
    pub resume: bool,
    pub model: String,
    pub prompt: String,
    pub tools: Vec<Value>,
    pub auth: Auth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_login: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Auth {
    Account,
    Byok {
        base: String,
        key: String,
        wire: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Hello {
        protocol: u32,
        sdk: String,
        runtime: String,
        arch: String,
    },
    Ready {
        session: String,
        resume: bool,
    },
    Delta {
        text: String,
    },
    Tool {
        id: String,
        name: String,
        arguments: Value,
    },
    Finished {
        text: String,
        input: u64,
        output: u64,
    },
    Failed {
        reason: Failure,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Install,
    Version,
    Account,
    Identity,
    Provider,
    State,
    Policy,
    Protocol,
    Limit,
    Interrupted,
    Timeout,
    Cancelled,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Install => "Install the optional e-copilot component and its verified Copilot 1.0.129 runtime. No automatic download.",
            Self::Version => "Copilot version, architecture or protocol mismatch. Reinstall e-copilot for this Windows architecture.",
            Self::Account => "Copilot sign-in required. Run e-copilot.exe sign-in with your approved GitHub OAuth client ID.",
            Self::Identity => "The signed-in Copilot account does not match this chat's approved GitHub login. No prompt was sent.",
            Self::Provider => "The selected Copilot model or endpoint is unavailable. Check the connection, model and access.",
            Self::State => "Copilot cannot open this local continuation for that account and route. Check for interrupted work before starting a new chat.",
            Self::Policy => "Copilot could not enforce the requested tool or model restrictions.",
            Self::Protocol => "Copilot returned an invalid response. The turn was not retried.",
            Self::Limit => "Copilot exceeded a turn, tool or output limit. The turn was not retried.",
            Self::Interrupted => "Copilot was interrupted. Check any pending operations before resuming.",
            Self::Timeout => "Copilot timed out. Check any pending operations before resuming.",
            Self::Cancelled => "Copilot stopped.",
        })
    }
}

impl std::error::Error for Failure {}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn validate_session(session: &str) -> Result<(), Failure> {
    let id = session.to_ascii_uppercase();
    if !identifier(&id)
        || id.len() > 128
        || matches!(id.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (id.len() == 4
            && (id.starts_with("COM") || id.starts_with("LPT"))
            && id.as_bytes()[3].is_ascii_digit())
    {
        return Err(Failure::State);
    }
    Ok(())
}

impl Start {
    pub fn validate(&self) -> Result<HashSet<String>, Failure> {
        if self.protocol != PROTOCOL {
            return Err(Failure::Version);
        }
        validate_session(&self.session)?;
        if self.expected_login.as_deref().is_some_and(|login| {
            !matches!(self.auth, Auth::Account) || !identifier(login) || login.len() > 128
        }) {
            return Err(Failure::Identity);
        }
        if self.model.is_empty()
            || self.model.len() > 160
            || !self
                .model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
            || self.prompt.trim().is_empty()
        {
            return Err(Failure::Provider);
        }
        if self.prompt.len() > MAX_TEXT || self.tools.len() > 256 {
            return Err(Failure::Limit);
        }
        let mut names = HashSet::new();
        for schema in &self.tools {
            let f = &schema["function"];
            let name = f["name"].as_str().ok_or(Failure::Policy)?;
            if schema["type"] != "function"
                || !identifier(name)
                || name.len() > 64
                || f["parameters"]["type"] != "object"
                || !names.insert(name.to_owned())
            {
                return Err(Failure::Policy);
            }
        }
        Ok(names)
    }
}

pub fn trusted(path: &Path, directory: bool) -> Result<(), Failure> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| Failure::Install)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            // FILE_ATTRIBUTE_REPARSE_POINT (including junctions)
            return Err(Failure::Install);
        }
    }
    if meta.is_symlink() || (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(Failure::Install);
    }
    Ok(())
}

pub fn root(create: bool) -> Result<PathBuf, Failure> {
    if !cfg!(all(
        windows,
        any(target_arch = "x86_64", target_arch = "aarch64")
    )) {
        return Err(Failure::Version);
    }
    let mut path = dirs::data_local_dir()
        .filter(|p| p.is_absolute())
        .ok_or(Failure::Install)?;
    for name in ["e", "copilot"] {
        path.push(name);
        if missing(&path)? {
            if !create {
                continue;
            }
            std::fs::create_dir(&path).map_err(|_| Failure::Install)?;
        }
        trusted(&path, true)?;
    }
    Ok(path)
}

fn missing(path: &Path) -> Result<bool, Failure> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) => Err(Failure::State),
    }
}

pub fn owner(id: &str) -> String {
    format!("e-copilot-state-v1:{id}\n")
}

/// Removing a continuation must not require a runtime, an account or a
/// project-supplied path. Retire the binding before releasing its run lock.
pub fn remove_state(root: &Path, id: &str, only_unstarted: bool) -> Result<(), Failure> {
    use std::fs::{self, File};
    validate_session(id)?;
    let base = root.join(id);
    if missing(root)? {
        return Ok(());
    }
    trusted(root, true)?;
    if missing(&base)? {
        return Ok(());
    }
    trusted(&base, true)?;
    let binding = base.join("binding");
    let retired = base.join("deleting");
    let path = if missing(&binding)? {
        &retired
    } else {
        &binding
    };
    trusted(path, false)?;
    let mut file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|_| Failure::State)?;
    file.try_lock().map_err(|_| Failure::State)?;
    let prefix = owner(id);
    let mut record = Vec::new();
    (&mut file)
        .take(256)
        .read_to_end(&mut record)
        .map_err(|_| Failure::State)?;
    if record.len() != prefix.len() + 32
        || !record.starts_with(prefix.as_bytes())
        || (only_unstarted && !missing(&base.join("started"))?)
    {
        return Err(Failure::State);
    }
    if path == &binding {
        fs::rename(path, &retired).map_err(|_| Failure::State)?;
    }
    drop(file);
    for name in ["home", "calls"] {
        let dir = base.join(name);
        if !missing(&dir)? {
            trusted(&dir, true)?;
            fs::remove_dir_all(dir).map_err(|_| Failure::State)?;
        }
    }
    let started = base.join("started");
    if !missing(&started)? {
        trusted(&started, false)?;
        fs::remove_file(started).map_err(|_| Failure::State)?;
    }
    fs::remove_file(retired)
        .and_then(|_| fs::remove_dir(base))
        .map_err(|_| Failure::State)
}

pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, Failure> {
    let mut line = serde_json::to_vec(message).map_err(|_| Failure::Protocol)?;
    if line.len() >= MAX_FRAME {
        return Err(Failure::Limit);
    }
    line.push(b'\n');
    Ok(line)
}

pub fn write(writer: &mut impl Write, bytes: &[u8]) -> Result<(), Failure> {
    writer
        .write_all(bytes)
        .and_then(|_| writer.flush())
        .map_err(|_| Failure::Interrupted)
}

pub type Inbox<T> = mpsc::Receiver<Result<T, Failure>>;

/// Bound bytes *before* parsing, including when a child never emits a newline.
pub fn input<T: DeserializeOwned + Send + 'static>(
    pipe: impl Read + Send + 'static,
) -> Result<Inbox<T>, Failure> {
    let (tx, rx) = mpsc::channel(4);
    std::thread::Builder::new()
        .name("copilot-stdin".into())
        .spawn(move || {
            let mut reader = BufReader::new(pipe);
            let mut budget = MAX_TRAFFIC;
            let mut line = Vec::new();
            loop {
                line.clear();
                let result = match reader
                    .by_ref()
                    .take(MAX_FRAME as u64)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) => break,
                    Ok(n) if n > budget || !line.ends_with(b"\n") => Err(Failure::Limit),
                    Ok(n) => {
                        budget -= n;
                        serde_json::from_slice(&line).map_err(|_| Failure::Protocol)
                    }
                    Err(_) => Err(Failure::Interrupted),
                };
                let invalid = result.is_err();
                if tx.blocking_send(result).is_err() || invalid {
                    break;
                }
            }
        })
        .map_err(|_| Failure::Interrupted)?;
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn never_accepts_oversized_truncated_or_injected_messages() {
        for raw in [
            vec![b'x'; MAX_FRAME + 1],
            br#"{"type":"stop"}"#.to_vec(),
            b"{\"type\":\"result\",\"id\":\"x\",\"ok\":true,\"text\":\"ok\",\"execute\":true}\n"
                .to_vec(),
        ] {
            let mut rx = input::<Command>(Cursor::new(raw)).unwrap();
            assert!(matches!(rx.recv().await, Some(Err(_))));
            assert!(rx.recv().await.is_none());
        }
    }

    #[test]
    fn a_missing_auth_choice_is_not_an_account_request() {
        let packet = serde_json::json!({
            "type":"start", "protocol":PROTOCOL, "session":"s1", "resume":false,
            "prompt":"hi", "model":"m", "tools":[],
        });
        assert!(serde_json::from_value::<Command>(packet).is_err());
    }
}
