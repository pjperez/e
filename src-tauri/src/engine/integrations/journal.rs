//! An interrupted submission is not evidence that the service rejected it.
use crate::engine::persistence::{atomic_write, exclusive_lock};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Action {
    pub id: String,
    pub operation: String,
    pub status: String,
    pub external_id: String,
    pub started: u64,
    #[serde(default)]
    grant: String,
    #[serde(default)]
    revision: String,
}

impl Action {
    fn pending(&self) -> bool {
        matches!(self.status.as_str(), "dispatching" | "uncertain")
    }

    pub fn authorizes_cancel(&self, grant: &str, job: u64, revision: &str) -> bool {
        self.status == "confirmed"
            && self.operation == "windows_verify_commit"
            && self.grant == grant
            && self.external_id == job.to_string()
            && self.revision == revision
    }
}

pub struct Submission {
    _lock: File,
    file: PathBuf,
    action: Action,
}

fn save(file: &Path, action: &Action) -> Result<(), String> {
    atomic_write(file, &serde_json::to_vec(action).map_err(|e| e.to_string())?)
}

fn lock(dir: &Path) -> Result<File, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Cannot open the local action journal: {e}"))?;
    exclusive_lock(&dir.join("writer.lock")).map_err(|e| format!("Cannot start a second change: {e}"))
}

pub fn list(dir: &Path) -> Result<Vec<Action>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("Cannot read the local action journal: {e}")),
    };
    let mut actions = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let bytes = fs::read(&path).map_err(|e| format!("Cannot read an action receipt: {e}"))?;
        let action: Action = serde_json::from_slice(&bytes).map_err(|_| "Invalid local action receipt.")?;
        if uuid::Uuid::parse_str(&action.id).is_err()
            || path.file_stem().and_then(|s| s.to_str()) != Some(&action.id)
        {
            return Err("Action receipt does not match its local ID.".into());
        }
        actions.push(action);
    }
    actions.sort_unstable_by_key(|a| std::cmp::Reverse(a.started));
    Ok(actions)
}

impl Submission {
    pub fn begin(dir: &Path, operation: &str, grant: &str, revision: &str) -> Result<Self, String> {
        let guard = lock(dir)?;
        if list(dir)?.iter().any(Action::pending) {
            return Err("outcome_unknown: Check the earlier change in Azure before submitting another.".into());
        }
        let action = Action {
            id: uuid::Uuid::new_v4().to_string(),
            operation: operation.into(),
            grant: grant.into(),
            revision: revision.into(),
            status: "dispatching".into(),
            external_id: String::new(),
            started: std::time::UNIX_EPOCH.elapsed().map_err(|e| e.to_string())?.as_secs(),
        };
        let file = dir.join(format!("{}.json", action.id));
        save(&file, &action)?;
        Ok(Self {
            _lock: guard,
            file,
            action,
        })
    }

    pub fn finish(mut self, result: Result<(), &str>, external_id: &str) -> Result<String, String> {
        self.action.status = match result {
            Ok(()) => "confirmed",
            Err(e) if e.starts_with("outcome_unknown") => "uncertain",
            Err(_) => "failed",
        }
        .into();
        if result.is_ok()
            && external_id.len() <= 64
            && external_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            self.action.external_id = external_id.into();
        }
        save(&self.file, &self.action)
            .map_err(|_| "outcome_unknown: Cannot save the receipt. Check Azure; do not repeat the operation.")?;
        Ok(self.action.id)
    }
}

pub fn mark_checked(dir: &Path, id: &str) -> Result<(), String> {
    let _guard = lock(dir)?;
    let mut action = list(dir)?
        .into_iter()
        .find(|a| a.id == id && a.pending())
        .ok_or("This action is no longer awaiting review.")?;
    action.status = "manually_checked".into();
    save(&dir.join(format!("{id}.json")), &action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_submission_survives_restart_and_is_not_replayed() {
        let dir = std::env::temp_dir().join(format!("e-receipts-{}", uuid::Uuid::new_v4()));
        let first = Submission::begin(&dir, "ado_comment_pr", "a", "").unwrap();
        assert!(Submission::begin(&dir, "ado_comment_pr", "a", "").is_err());
        drop(first);
        assert!(Submission::begin(&dir, "ado_comment_pr", "a", "").is_err());
        let previous = list(&dir).unwrap().pop().unwrap();
        mark_checked(&dir, &previous.id).unwrap();
        assert!(mark_checked(&dir, &previous.id).is_err());
        let job = Submission::begin(&dir, "windows_verify_commit", "a", "revision").unwrap();
        let id = job.finish(Ok(()), "417").unwrap();
        let queue = list(&dir).unwrap().into_iter().find(|a| a.id == id).unwrap();
        assert!(queue.authorizes_cancel("a", 417, "revision"));
        assert!(!queue.authorizes_cancel("b", 417, "revision"));
        assert!(!queue.authorizes_cancel("a", 417, "other-revision"));
        assert!(!queue.authorizes_cancel("a", 99, "revision"));
        fs::remove_dir_all(dir).unwrap();
    }
}
