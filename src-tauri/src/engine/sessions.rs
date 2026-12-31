use crate::engine::agent::ProjectContext;
use crate::engine::persistence::{backup_path, exclusive_lock, read_optional, save_validated};
use crate::engine::route::Route;
use crate::engine::Msg;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The always-present project that holds one-off work belonging to no
/// repository. It is a real folder (see `scratch_workspace`) rather than "no
/// folder", because an unset workspace used to fall through to the global
/// setting — which is how a chat here ended up believing it was working on
/// whatever project was configured last.
pub const DEFAULT_PROJECT: &str = "Tasks";

/// Names earlier versions gave that same bucket. Migrated on load.
const LEGACY_DEFAULT_NAMES: [&str; 2] = ["Default", "Chats"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectMeta {
    pub id: String,
    pub name: String,
    pub workspace: String,
    pub created: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub name: String,
    pub created: u64,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub model: String,
    /// Provider that serves `model`. Models can be picked from any enabled
    /// provider, so the chat has to remember which connection it chose or the
    /// next run would send its model to whatever provider happened to be
    /// active globally.
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub route: Option<Route>,
    #[serde(default)]
    pub last_run: Option<String>,
    #[serde(default)]
    pub state: String,
    /// True only for worktrees created and owned by e. User-selected folders are
    /// never deleted when a task is removed.
    #[serde(default)]
    pub managed_worktree: bool,
    #[serde(default)]
    pub worktree_base: String,
    #[serde(default)]
    pub worktree_branch: String,
    /// A managed worktree was promised for this task but has not been created
    /// yet. Creating one is a full checkout, so it is deferred until the task
    /// is actually used: opening a task has to stay instant even on a repo
    /// where the checkout takes seconds.
    #[serde(default)]
    pub worktree_pending: bool,
}

impl SessionMeta {
    pub fn check_delete_target(&self, confirmed_worktree: Option<&str>) -> Result<(), String> {
        // The background checkout can finish while the confirmation is open.
        let worktree = self.managed_worktree.then_some(self.workspace.as_str());
        if worktree != confirmed_worktree {
            return Err("This chat’s working folder changed. Review the new folder before deleting it.".into());
        }
        Ok(())
    }
}

/// `sessions` is required even on a legacy index. Defaulting a malformed or
/// missing list to empty would make every managed worktree look abandoned.
#[derive(Default, Deserialize, Serialize)]
struct Index {
    #[serde(default)]
    current: String,
    #[serde(default)]
    current_project: String,
    sessions: Vec<SessionMeta>,
    #[serde(default)]
    projects: Vec<ProjectMeta>,
}

/// File-backed store: ~/.e/sessions/<id>.json (history) + index.json.
/// Projects are the top-level unit; each owns a workspace, sessions live under
/// the current project.
pub struct SessionStore {
    dir: PathBuf,
    scratch: String,
    // A second desktop must not settle this desktop's busy sessions, sweep its
    // worktrees, or start writing from a stale in-memory copy of the index.
    _writer: fs::File,
    index_revision: Option<Vec<u8>>,
    pub sessions: Vec<SessionMeta>,
    pub projects: Vec<ProjectMeta>,
    pub current: String,
    pub current_project: String,
}

/// The previous serialized record is the revision. A running chat can
/// checkpoint without locking every other chat or cloning the transcript.
pub(crate) struct HistoryWriter {
    file: PathBuf,
    previous: Vec<u8>,
}

impl HistoryWriter {
    pub(crate) fn checkpoint(&mut self, messages: &[Msg]) -> Result<(), String> {
        let next = encode_history(messages)?;
        save_validated(&self.file, Some(&self.previous), &next)?;
        self.previous = next;
        Ok(())
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn basename_of(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Project".to_string())
}

/// Workspaces are always stored absolute. A relative path silently resolves
/// against whatever directory the app happened to be launched from, so tools
/// would run somewhere different (or nowhere) on the next start.
fn absolute_workspace(ws: &str) -> String {
    let t = ws.trim();
    let cwd = std::env::current_dir().unwrap_or_default();
    let p = std::path::Path::new(t);
    let abs = if t.is_empty() {
        cwd
    } else if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    abs.to_string_lossy().to_string()
}

/// Folder backing the default "Tasks" project: a real directory that exists but
/// is deliberately not a codebase. Chats with no project of their own run here,
/// so they get a valid cwd without borrowing some unrelated project's folder.
pub fn scratch_workspace() -> String {
    dirs::home_dir()
        .map(|home| home.join(".e").join("tasks").to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Where "New project" offers to create a fresh folder when the user has no
/// existing one to pick.
pub fn default_projects_dir() -> String {
    dirs::home_dir().unwrap_or_default().join("Projects").to_string_lossy().to_string()
}

/// Create `<parent>\<name>` for a brand-new project and return its path.
///
/// The name has to be a single, valid Windows folder name: separators would
/// silently nest folders and reserved names fail in confusing ways later. An
/// existing empty folder is reused; a non-empty one is refused so a new project
/// never quietly adopts someone else's files.
pub fn create_project_folder(parent: &str, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a project name.".into());
    }
    if name.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()) {
        return Err("A project name can't contain < > : \" / \\ | ? *".into());
    }
    if name.ends_with('.') || name == "." || name == ".." {
        return Err("A project name can't end with a dot.".into());
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err(format!("\"{name}\" is reserved by Windows; pick another name."));
    }
    let parent = parent.trim();
    if parent.is_empty() || !std::path::Path::new(parent).is_absolute() {
        return Err("Choose where to create the project folder.".into());
    }
    let dir = std::path::Path::new(parent).join(name);
    if dir.exists() {
        if !dir.is_dir() {
            return Err(format!("{} already exists and is not a folder.", dir.display()));
        }
        let empty = std::fs::read_dir(&dir).map(|mut r| r.next().is_none()).unwrap_or(false);
        if !empty {
            return Err(format!(
                "{} already exists and isn't empty. Use \"Open existing folder\" to use it as a project.",
                dir.display()
            ));
        }
    } else {
        std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;
    }
    Ok(dir.to_string_lossy().to_string())
}

pub fn is_scratch(ws: &str) -> bool {
    !ws.trim().is_empty() && Path::new(ws.trim()) == Path::new(&scratch_workspace())
}

fn decode<T: serde::de::DeserializeOwned>(path: &Path, bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| {
        // A serde error can contain data from a message, so report its position
        // rather than echoing the offending value in diagnostics.
        format!(
            "Invalid data in {} at line {}, column {}. The file was left intact; check {} for a previous version.",
            path.display(),
            e.line(),
            e.column(),
            backup_path(path).display()
        )
    })
}

fn encode_history(msgs: &[Msg]) -> Result<Vec<u8>, String> {
    serde_json::to_vec(msgs).map_err(|e| format!("Cannot serialize chat history: {e}"))
}

fn validate_index(index: &Index) -> Result<(), String> {
    let mut projects = HashSet::new();
    for p in &index.projects {
        if p.id.trim().is_empty() || !projects.insert(&p.id) {
            return Err("Invalid or duplicate project id in session index".into());
        }
    }
    if !index.current_project.is_empty() && !projects.contains(&index.current_project) {
        return Err("The active project is missing from the session index".into());
    }
    let mut ids = HashSet::new();
    for s in &index.sessions {
        // Session ids are also Windows filenames. They must neither alias
        // another record (including the index) nor select a different folder.
        let id = s.id.to_ascii_lowercase();
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || matches!(id.as_str(), "index" | "con" | "prn" | "aux" | "nul")
            || matches!(
                id.as_bytes(),
                [b'c', b'o', b'm', b'0'..=b'9'] | [b'l', b'p', b't', b'0'..=b'9']
            )
            || !ids.insert(id)
        {
            return Err("Invalid or duplicate chat id in session index".into());
        }
        if !s.project.trim().is_empty() && !projects.contains(&s.project) {
            return Err("Missing project for a chat in the session index".into());
        }
    }
    if !index.current.is_empty() && !index.sessions.iter().any(|s| s.id == index.current) {
        return Err("The active chat is missing from the session index".into());
    }
    Ok(())
}

/// Missing metadata is only safe to initialize for an empty installation.
/// Never turn a lost index with surviving histories or worktrees into a new
/// index that would authorize a destructive sweep.
fn check_first_run(dir: &Path, worktrees: &Path) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("Cannot inspect {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Cannot inspect {}: {e}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".json") || name.ends_with(".json.bak") {
            return Err(format!(
                "Session index is missing, but {} exists. Recover the index before opening chats.",
                entry.path().display()
            ));
        }
    }
    match fs::read_dir(worktrees) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err("Session index is missing, but managed worktrees remain. Recover the index first.".into());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Cannot inspect {}: {e}", worktrees.display())),
    }
    Ok(())
}

impl SessionStore {
    pub fn try_new() -> Result<Self, String> {
        let home = dirs::home_dir().ok_or("Cannot locate the home directory for local sessions")?;
        Self::open(&home.join(".e"))
    }

    fn open(root: &Path) -> Result<Self, String> {
        let dir = root.join("sessions");
        fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
        let writer = exclusive_lock(&dir.join(".writer.lock"))?;
        let index_file = dir.join("index.json");
        let index_revision = read_optional(&index_file)?;
        let index: Index = match &index_revision {
            Some(bytes) => decode(&index_file, bytes)?,
            None => {
                check_first_run(&dir, &root.join("worktrees"))?;
                Index::default()
            }
        };
        validate_index(&index)?;
        let scratch = root.join("tasks");
        fs::create_dir_all(&scratch).map_err(|e| format!("Cannot create {}: {e}", scratch.display()))?;
        let mut st = Self {
            dir,
            scratch: scratch.to_string_lossy().into_owned(),
            _writer: writer,
            index_revision,
            sessions: index.sessions,
            projects: index.projects,
            current: index.current,
            current_project: index.current_project,
        };
        let changed = st.migrate();
        if st.sessions.is_empty() {
            st.create("Chat 1", "", "", "", false)?;
        } else if changed {
            st.update_index(|_| ())?;
        }
        Ok(st)
    }

    fn is_scratch(&self, ws: &str) -> bool {
        Path::new(ws.trim()) == Path::new(&self.scratch)
    }

    /// Bring an index written by an older build up to the current invariants.
    ///
    /// Every project must own an absolute, existing-intent folder and every chat
    /// must know which folder it runs in. Anything left blank used to be filled
    /// in at run time from the *global* setting, which silently pointed chats at
    /// an unrelated project.
    fn migrate(&mut self) -> bool {
        let mut changed = false;
        if self.projects.is_empty() {
            self.projects.push(self.new_project(DEFAULT_PROJECT, ""));
            changed = true;
        }
        let default_id = self.projects[0].id.clone();

        for p in self.projects.iter_mut() {
            let folderless = p.workspace.trim().is_empty();
            if folderless {
                // The auto-created bucket: give it the scratch folder and the
                // name it goes by now, so it reads as "not a project" instead of
                // inheriting whatever the global workspace happened to be.
                p.workspace = self.scratch.clone();
                if p.id == default_id || LEGACY_DEFAULT_NAMES.contains(&p.name.trim()) {
                    p.name = DEFAULT_PROJECT.to_string();
                }
                changed = true;
            } else {
                // Only pin a relative path when it actually resolves to a real
                // folder from here. Otherwise migration would bake the app's
                // launch directory into a path that was already broken, turning
                // "wrong sometimes" into "wrong forever" — leave it, and let the
                // sidebar's missing-folder warning ask the user to repoint it.
                let abs = absolute_workspace(&p.workspace);
                if abs != p.workspace && std::path::Path::new(&abs).is_dir() {
                    p.workspace = abs;
                    changed = true;
                }
            }
        }

        for s in self.sessions.iter_mut() {
            // We own the store exclusively and the new run table is empty.
            // Persist this recovery so a crash never triggers a replay.
            if s.state == "busy" {
                s.state = "error".to_string();
                changed = true;
            }
            // Chats created before projects existed have no project, so they
            // would never show in the sidebar; adopt them into the default one.
            if s.project.trim().is_empty() && !default_id.is_empty() {
                s.project = default_id.clone();
                changed = true;
            }
            let ws = self
                .projects
                .iter()
                .find(|p| p.id == s.project)
                .map(|p| p.workspace.clone())
                .unwrap_or_default();
            if s.workspace.trim().is_empty() && !ws.is_empty() {
                s.workspace = ws;
                changed = true;
            }
        }

        if self.current_project.is_empty() {
            self.current_project = self
                .sessions
                .iter()
                .find(|s| s.id == self.current)
                .map(|s| s.project.clone())
                .unwrap_or(default_id);
            changed = true;
        }
        if self.current.is_empty() {
            self.current = self
                .sessions
                .iter()
                .find(|s| s.project == self.current_project)
                .or_else(|| self.sessions.first())
                .map(|s| s.id.clone())
                .unwrap_or_default();
            changed = true;
        }
        changed
    }

    /// Stage edits separately. A failed save must not change what readers see
    /// or leak a previous failed mutation into the next successful save.
    fn update_index(&mut self, edit: impl FnOnce(&mut Index)) -> Result<(), String> {
        let mut next = Index {
            current: self.current.clone(),
            current_project: self.current_project.clone(),
            sessions: self.sessions.clone(),
            projects: self.projects.clone(),
        };
        edit(&mut next);
        validate_index(&next)?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(|e| format!("Cannot serialize session index: {e}"))?;
        save_validated(&self.dir.join("index.json"), self.index_revision.as_deref(), &bytes)?;
        self.index_revision = Some(bytes);
        self.current = next.current;
        self.current_project = next.current_project;
        self.sessions = next.sessions;
        self.projects = next.projects;
        Ok(())
    }

    fn update_session(&mut self, id: &str, edit: impl FnOnce(&mut SessionMeta)) -> Result<(), String> {
        let i = self
            .sessions
            .iter()
            .position(|s| s.id == id)
            .ok_or("session not found")?;
        self.update_index(|next| edit(&mut next.sessions[i]))
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn read_history(&self, id: &str) -> Result<(Vec<Msg>, Vec<u8>), String> {
        if !self.sessions.iter().any(|s| s.id == id) {
            return Err("session not found".into());
        }
        let path = self.file(id);
        let bytes = read_optional(&path)?.ok_or_else(|| {
            format!(
                "Missing chat history {}. Check {} for a previous version.",
                path.display(),
                backup_path(&path).display()
            )
        })?;
        Ok((decode(&path, &bytes)?, bytes))
    }

    /// Read a chat's history, repairing it if a previous run left it in a state
    /// providers reject (see `repair_tool_calls`). The repair is written back
    /// so the chat is fixed once rather than re-patched on every read.
    pub fn get_history(&self, id: &str) -> Result<Vec<Msg>, String> {
        self.history_writer(id).map(|(history, _)| history)
    }

    pub(crate) fn history_writer(&self, id: &str) -> Result<(Vec<Msg>, HistoryWriter), String> {
        let (mut msgs, previous) = self.read_history(id)?;
        let mut writer = HistoryWriter { file:self.file(id), previous };
        // A live run checkpoints calls before their results. A sidebar/search
        // read must not insert placeholders or invalidate the run's revision.
        let busy = self.sessions.iter().any(|s| s.id == id && s.state == "busy");
        if !busy && crate::engine::repair_tool_calls(&mut msgs) > 0 {
            writer.checkpoint(&msgs)?;
        }
        Ok((msgs, writer))
    }

    pub fn set_history(&self, id: &str, msgs: Vec<Msg>) -> Result<(), String> {
        let (_, previous) = self.read_history(id)?;
        save_validated(&self.file(id), Some(&previous), &encode_history(&msgs)?)
    }

    /// A summarizer can be away for an entire run. Checking whether a chat is
    /// busy *now* does not catch a run that finished while it was away.
    pub fn set_history_if_unchanged(&self, id: &str, expected: &[Msg], next: Vec<Msg>) -> Result<(), String> {
        let (current, previous) = self.read_history(id)?;
        let expected = encode_history(expected)?;
        if expected != previous && expected != encode_history(&current)? {
            return Err("Chat history changed. Reopen the chat and try again.".into());
        }
        save_validated(&self.file(id), Some(&previous), &encode_history(&next)?)
    }

    /// The folder a chat really runs in: its own, else its project's, else the
    /// scratch area. Deliberately never falls back to the global config
    /// workspace — that fallback is what made a chat in one project run tools
    /// against a different project's checkout.
    pub fn resolved_workspace(&self, id: &str) -> String {
        let sess = self.sessions.iter().find(|s| s.id == id);
        let own = sess.map(|s| s.workspace.trim().to_string()).unwrap_or_default();
        if !own.is_empty() {
            return own;
        }
        let pid = sess
            .map(|s| s.project.clone())
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| self.current_project.clone());
        let pw = self.project_workspace(&pid);
        if pw.trim().is_empty() {
            self.scratch.clone()
        } else {
            pw
        }
    }

    /// What the agent is told about where it is working, so a chat opened under
    /// a project is never left to guess (or inherit) the wrong one.
    pub fn project_context(&self, id: &str) -> ProjectContext {
        let sess = self.sessions.iter().find(|s| s.id == id);
        let pid = sess
            .map(|s| s.project.clone())
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| self.current_project.clone());
        let proj = self.projects.iter().find(|p| p.id == pid);
        let name = proj.map(|p| p.name.clone()).unwrap_or_default();
        let proj_ws = proj.map(|p| p.workspace.clone()).unwrap_or_default();
        let workspace = self.resolved_workspace(id);
        let managed_base = sess
            .filter(|s| s.managed_worktree)
            .map(|s| s.worktree_base.trim())
            .unwrap_or("");
        // Chats survive the deletion of their project: they are refiled under
        // whichever one remains but keep their own folder. Reporting the name of
        // that fallback project would then be a plain lie, so flag the mismatch
        // and let the prompt describe the folder instead of the label.
        let compared_workspace = if managed_base.is_empty() {
            workspace.as_str()
        } else {
            managed_base
        };
        let detached = !proj_ws.trim().is_empty()
            && std::path::Path::new(compared_workspace) != std::path::Path::new(proj_ws.trim());
        ProjectContext {
            scratch: self.is_scratch(&workspace),
            detached,
            name,
        }
    }

    pub fn model(&self, id: &str) -> String {
        self.sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.model.clone())
            .unwrap_or_default()
    }

    pub fn set_model(&mut self, id: &str, model: &str, provider: &str) -> Result<(), String> {
        if let Some(route) = self.sessions.iter().find(|s| s.id == id).and_then(|s| s.route.as_ref()) {
            if route.model != model || route.provider != provider {
                return Err("Select a complete route to change this chat's model".into());
            }
        }
        self.update_session(id, |s| {
            s.model = model.to_string();
            s.provider = provider.to_string();
        })
    }

    pub fn set_route(&mut self, id: &str, route: Route) -> Result<(), String> {
        self.update_session(id, |s| {
            s.model = route.model.clone();
            s.provider = route.provider.clone();
            s.route = Some(route);
        })
    }

    /// Provider this chat picked its model from; empty means "resolve it".
    pub fn provider(&self, id: &str) -> String {
        self.sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.provider.clone())
            .unwrap_or_default()
    }

    pub fn set_state(&mut self, id: &str, state: &str) -> Result<(), String> {
        self.update_session(id, |s| s.state = state.to_string())
    }

    pub fn start_run(&mut self, id: &str, run: &str) -> Result<(), String> {
        self.update_session(id, |s| {
            s.last_run = Some(run.to_owned());
            s.state = "busy".into();
        })
    }

    // ---- projects ----
    /// Projects for the UI, tagged with whether they are the scratch area. The
    /// flag is derived rather than stored so it can never drift out of sync
    /// with the folder actually on the project.
    pub fn project_list_json(&self) -> Vec<serde_json::Value> {
        self.projects
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "name": p.name,
                    "workspace": p.workspace,
                    "created": p.created,
                    "scratch": self.is_scratch(&p.workspace),
                })
            })
            .collect()
    }

    pub fn project_workspace(&self, id: &str) -> String {
        self.projects
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.workspace.clone())
            .unwrap_or_default()
    }

    pub fn current_project_workspace(&self) -> String {
        self.project_workspace(&self.current_project)
    }

    fn new_project(&self, name: &str, workspace: &str) -> ProjectMeta {
        let created = now_ms();
        let mut seq = created;
        let mut id = format!("p{seq}");
        while self.projects.iter().any(|p| p.id == id) {
            seq += 1;
            id = format!("p{seq}");
        }
        // No folder means "not a project": use the scratch area rather than the
        // launch directory, which changes depending on how the app was started.
        let ws = if workspace.trim().is_empty() {
            self.scratch.clone()
        } else {
            absolute_workspace(workspace)
        };
        let nm = if !name.trim().is_empty() {
            name.trim().to_string()
        } else if self.is_scratch(&ws) {
            DEFAULT_PROJECT.to_string()
        } else {
            basename_of(&ws)
        };
        ProjectMeta {
            id,
            name: nm,
            workspace: ws,
            created,
        }
    }

    pub fn project_create(&mut self, name: &str, workspace: &str) -> Result<ProjectMeta, String> {
        let meta = self.new_project(name, workspace);
        self.update_index(|next| {
            next.current_project = meta.id.clone();
            next.projects.push(meta.clone());
        })?;
        Ok(meta)
    }

    /// Repoint a project (and its chats) at another folder. Chats copy the
    /// workspace when they are created, so they have to move too or they keep
    /// running against the old, possibly missing, directory.
    pub fn project_set_workspace(&mut self, id: &str, workspace: &str) -> Result<bool, String> {
        let Some(i) = self.projects.iter().position(|p| p.id == id) else {
            return Ok(false);
        };
        let ws = if workspace.trim().is_empty() {
            self.scratch.clone()
        } else {
            absolute_workspace(workspace)
        };
        self.update_index(|next| {
            for s in next
                .sessions
                .iter_mut()
                .filter(|s| s.project == id && !s.managed_worktree)
            {
                s.workspace = ws.clone();
            }
            next.projects[i].workspace = ws;
        })?;
        Ok(true)
    }

    pub fn project_rename(&mut self, id: &str, name: &str) -> Result<bool, String> {
        let nm = name.trim();
        if nm.is_empty() {
            return Ok(false);
        }
        let Some(i) = self.projects.iter().position(|p| p.id == id) else {
            return Ok(false);
        };
        self.update_index(|next| next.projects[i].name = nm.to_string())?;
        Ok(true)
    }

    /// Delete a project; its chats are moved to the first remaining project
    /// (so nothing is lost) and keep their own folder, which is why they end up
    /// reported as detached rather than as members of that fallback project.
    /// At least one project always remains. Nothing on disk is touched: the
    /// project's folder is the user's, not ours.
    ///
    /// The scratch project is exempt: it is the guaranteed home for work that
    /// belongs to no repository, and chats orphaned by any other deletion land
    /// there, so removing it would leave nowhere for them to go.
    pub fn project_remove(&mut self, id: &str) -> Result<bool, String> {
        let Some(project) = self.projects.iter().find(|p| p.id == id) else {
            return Ok(false);
        };
        if self.is_scratch(&project.workspace) {
            return Ok(false);
        }
        let Some(fallback) = self.projects.iter().find(|p| p.id != id) else {
            return Ok(false);
        };
        let fb = fallback.id.clone();
        self.update_index(|next| {
            next.projects.retain(|p| p.id != id);
            for s in &mut next.sessions {
                if s.project == id {
                    s.project = fb.clone();
                }
            }
            if next.current_project == id {
                next.current_project = fb;
            }
        })?;
        Ok(true)
    }

    pub fn project_switch(&mut self, id: &str) -> Result<bool, String> {
        if !self.projects.iter().any(|p| p.id == id) {
            return Ok(false);
        }
        self.update_index(|next| next.current_project = id.to_string())?;
        Ok(true)
    }

    // ---- sessions ----
    fn new_session_id(&self) -> Result<String, String> {
        // Preserve the legacy id format, but do not rely on millisecond
        // granularity for uniqueness or overwrite an unindexed history.
        let mut seq = now_ms();
        loop {
            let id = format!("s{seq}");
            let path = self.file(&id);
            let occupied = |path: &Path| {
                path.try_exists()
                    .map_err(|e| format!("Cannot inspect {}: {e}", path.display()))
            };
            if !self.sessions.iter().any(|s| s.id.eq_ignore_ascii_case(&id))
                && !occupied(&path)?
                && !occupied(&backup_path(&path))?
                && !occupied(&path.with_added_extension("lock"))?
            {
                return Ok(id);
            }
            seq += 1;
        }
    }

    fn insert_session(&mut self, meta: SessionMeta, history: &[Msg]) -> Result<SessionMeta, String> {
        let path = self.file(&meta.id);
        let bytes = encode_history(history)?;
        // First commit the new record. An interruption can leave an orphan,
        // never a newly published chat without a history.
        save_validated(&path, None, &bytes)?;
        if let Err(error) = self.update_index(|next| {
            next.sessions.push(meta.clone());
            next.current = meta.id.clone();
        }) {
            if read_optional(&path)?.as_deref() == Some(&bytes) {
                fs::remove_file(&path).map_err(|e| format!("{error}; cannot clean up {}: {e}", path.display()))?;
            }
            return Err(error);
        }
        Ok(meta)
    }

    /// Create a chat in the current project. It copies the project's folder up
    /// front so the chat is pinned to it: an unresolved workspace would be
    /// filled in later from global config, i.e. from the wrong project.
    ///
    /// `worktree_pending` records that this task should get its own managed
    /// worktree. The worktree itself is built later, on first use.
    pub fn create(
        &mut self,
        name: &str,
        workspace: &str,
        model: &str,
        provider: &str,
        worktree_pending: bool,
    ) -> Result<SessionMeta, String> {
        let id = self.new_session_id()?;
        let ws = if workspace.trim().is_empty() {
            let p = self.current_project_workspace();
            if p.trim().is_empty() {
                self.scratch.clone()
            } else {
                p
            }
        } else {
            absolute_workspace(workspace)
        };
        let n = self
            .sessions
            .iter()
            .filter(|s| s.project == self.current_project)
            .count()
            + 1;
        let meta = SessionMeta {
            id,
            name: if name.trim().is_empty() {
                if n == 1 {
                    "New task".to_string()
                } else {
                    format!("New task {n}")
                }
            } else {
                name.trim().to_string()
            },
            created: now_ms(),
            workspace: ws,
            project: self.current_project.clone(),
            model: model.trim().to_string(),
            provider: provider.trim().to_string(),
            route: None,
            last_run: None,
            state: String::new(),
            managed_worktree: false,
            worktree_base: String::new(),
            worktree_branch: String::new(),
            worktree_pending,
        };
        self.insert_session(meta, &[])
    }

    /// Chats for the UI, tagged with whether they are detached. Derived from the
    /// same `project_context` the prompt uses, so the sidebar and the agent can
    /// never disagree about which project a chat really belongs to.
    pub fn session_list_json(&self) -> Vec<serde_json::Value> {
        self.sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "name": s.name,
                    "created": s.created,
                    "workspace": s.workspace,
                    "project": s.project,
                    "model": s.model,
                    "provider": s.provider,
                    "route": s.route,
                    "state": s.state,
                    "managed_worktree": s.managed_worktree,
                    "worktree_pending": s.worktree_pending,
                    "detached": self.project_context(&s.id).detached,
                })
            })
            .collect()
    }

    #[allow(dead_code)]
    pub fn sessions_in(&self, project: &str) -> Vec<SessionMeta> {
        self.sessions.iter().filter(|s| s.project == project).cloned().collect()
    }

    pub fn rename_session(&mut self, id: &str, name: &str) -> Result<bool, String> {
        let nm = name.trim();
        if nm.is_empty() || !self.sessions.iter().any(|s| s.id == id) {
            return Ok(false);
        }
        self.update_session(id, |s| s.name = nm.to_string())?;
        Ok(true)
    }

    pub fn session(&self, id: &str) -> Option<SessionMeta> {
        self.sessions.iter().find(|s| s.id == id).cloned()
    }

    pub fn set_managed_worktree(
        &mut self,
        id: &str,
        workspace: &str,
        base: &str,
        branch: &str,
    ) -> Result<Option<SessionMeta>, String> {
        if !self.sessions.iter().any(|s| s.id == id) {
            return Ok(None);
        }
        self.update_session(id, |session| {
            session.workspace = workspace.to_string();
            session.managed_worktree = true;
            session.worktree_base = base.to_string();
            session.worktree_branch = branch.to_string();
            session.worktree_pending = false;
        })?;
        Ok(self.session(id))
    }

    /// Record whether this task is still owed a managed worktree. Cleared once
    /// one exists, and also when the answer is settled the other way (the
    /// project is not a Git repository, or worktrees have been turned off), so
    /// the check is not repeated on every run.
    pub fn set_worktree_pending(&mut self, id: &str, pending: bool) -> Result<bool, String> {
        let Some(session) = self.sessions.iter().find(|s| s.id == id) else {
            return Ok(false);
        };
        if session.worktree_pending != pending {
            self.update_session(id, |s| s.worktree_pending = pending)?;
        }
        Ok(true)
    }

    /// Non-summarising fallback: keep system + the most recent messages. Only a
    /// safety net for when the model-backed `compact_session` is unavailable.
    pub fn compact(&self, id: &str) -> Result<usize, String> {
        let h = self.get_history(id)?;
        let non_system = h.iter().filter(|m| m.role != "system").count();
        if non_system > crate::engine::KEEP_RECENT + crate::engine::MIN_COMPACT_GAIN {
            let split = crate::engine::keep_split(&h, crate::engine::agent::default_context_window());
            if split == 0 {
                return Ok(h.len());
            }
            let system: Vec<Msg> = h.iter().filter(|m| m.role == "system").cloned().collect();
            let kept = h[split..].to_vec();
            let mut out = system;
            out.extend(kept);
            let n = out.len();
            self.set_history_if_unchanged(id, &h, out)?;
            Ok(n)
        } else {
            Ok(h.len())
        }
    }

    pub fn switch(&mut self, id: &str) -> Result<bool, String> {
        let Some(chat) = self.sessions.iter().find(|s| s.id == id) else {
            return Ok(false);
        };
        let project = chat.project.clone();
        self.update_index(|next| {
            next.current = id.to_string();
            next.current_project = project;
        })?;
        Ok(true)
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        if !self.sessions.iter().any(|s| s.id == id) {
            return Err("session not found".into());
        }
        self.update_index(|next| {
            next.sessions.retain(|s| s.id != id);
            if next.current == id {
                next.current = next
                    .sessions
                    .iter()
                    .find(|s| s.project == next.current_project)
                    .or_else(|| next.sessions.first())
                    .map(|s| s.id.clone())
                    .unwrap_or_default();
            }
        })?;
        // Never delete history if the durable index still points at it.
        let path = self.file(id);
        let backup = backup_path(&path);
        for file in [
            path.with_added_extension("tmp"),
            backup.with_added_extension("tmp"),
            backup,
            path,
        ] {
            match fs::remove_file(&file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "Chat removed from index, but cannot delete {}: {e}",
                        file.display()
                    ))
                }
            }
        }
        Ok(())
    }

    pub fn fork(&mut self, id: &str, name: &str, worktree_pending: bool) -> Result<Option<SessionMeta>, String> {
        let Some(src) = self.session(id) else {
            return Ok(None);
        };
        let history = self.get_history(id)?;
        let meta = SessionMeta {
            id: self.new_session_id()?,
            name: if name.trim().is_empty() {
                format!("{} (fork)", src.name)
            } else {
                name.trim().to_string()
            },
            created: now_ms(),
            workspace: if src.managed_worktree {
                src.worktree_base.clone()
            } else {
                src.workspace
            },
            project: src.project,
            model: src.model,
            provider: src.provider,
            route: src.route,
            last_run: None,
            // A fork copies the transcript but has no live run of its own.
            state: if src.state == "busy" { "error".into() } else { src.state },
            managed_worktree: false,
            worktree_base: String::new(),
            worktree_branch: String::new(),
            worktree_pending,
        };
        self.insert_session(meta, &history).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::persistence::TestDir;

    /// Exercise the same loader and migration as startup, including a private
    /// scratch folder rather than touching the developer's real `~/.e`.
    fn store(projects: Vec<ProjectMeta>, sessions: Vec<SessionMeta>) -> (TestDir, SessionStore) {
        let root = TestDir::new();
        let dir = root.0.join("sessions");
        fs::create_dir(&dir).unwrap();
        for s in &sessions {
            fs::write(dir.join(format!("{}.json", s.id)), b"[]").unwrap();
        }
        let index = Index {
            projects,
            sessions,
            ..Index::default()
        };
        fs::write(dir.join("index.json"), serde_json::to_vec(&index).unwrap()).unwrap();
        let st = SessionStore::open(&root.0).unwrap();
        (root, st)
    }

    fn project(id: &str, name: &str, workspace: &str) -> ProjectMeta {
        ProjectMeta {
            id: id.into(),
            name: name.into(),
            workspace: workspace.into(),
            created: 0,
        }
    }

    fn session(id: &str, project: &str, workspace: &str) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            name: id.into(),
            created: 0,
            workspace: workspace.into(),
            project: project.into(),
            model: String::new(),
            provider: String::new(),
            route: None,
            last_run: None,
            state: String::new(),
            managed_worktree: false,
            worktree_base: String::new(),
            worktree_branch: String::new(),
            worktree_pending: false,
        }
    }

    #[test]
    fn a_partial_index_never_becomes_a_smaller_valid_store() {
        let root = TestDir::new();
        let dir = root.0.join("sessions");
        fs::create_dir(&dir).unwrap();
        let index = dir.join("index.json");
        fs::write(backup_path(&index), b"previous").unwrap();
        for invalid in [
            "{",
            "{}",
            r#"{"sessions":null}"#,
            r#"{"sessions":[],"current":"s1"}"#,
            r#"{"sessions":[],"current_project":"missing"}"#,
            r#"{"sessions":[{"id":"s1","name":"ok","created":1},{"id":"broken"}]}"#,
            r#"{"sessions":[],"projects":[{"id":"invalid"}]}"#,
            r#"{"sessions":[{"id":"INDEX","name":"alias","created":1}]}"#,
            r#"{"sessions":[{"id":"s1","name":"A","created":1},{"id":"S1","name":"B","created":2}]}"#,
        ] {
            fs::write(&index, invalid).unwrap();
            assert!(SessionStore::open(&root.0).is_err(), "{invalid}");
            assert_eq!(fs::read_to_string(&index).unwrap(), invalid);
            assert_eq!(fs::read(backup_path(&index)).unwrap(), b"previous");
        }
    }

    #[test]
    fn missing_index_with_data_is_not_a_first_run() {
        let root = TestDir::new();
        let dir = root.0.join("sessions");
        fs::create_dir(&dir).unwrap();
        let history = dir.join("s1.json");
        fs::write(&history, b"[]").unwrap();
        assert!(SessionStore::open(&root.0).is_err());
        assert_eq!(fs::read(&history).unwrap(), b"[]");
        fs::remove_file(&history).unwrap();
        let checkout = root.0.join("worktrees").join("s1");
        fs::create_dir_all(&checkout).unwrap();
        assert!(SessionStore::open(&root.0).is_err());
        assert!(checkout.is_dir());
        assert!(!dir.join("index.json").exists());
    }

    #[test]
    fn legacy_history_route_and_active_project_survive_migration_and_fork() {
        let root = TestDir::new();
        let dir = root.0.join("sessions");
        fs::create_dir(&dir).unwrap();
        let legacy = br#"{"current":"s1","sessions":[{"id":"s1","name":"old","created":1}]}"#;
        let history = br#"[{"role":"user","parts":[{"Text":"keep me"}]}]"#;
        fs::write(dir.join("index.json"), legacy).unwrap();
        fs::write(dir.join("s1.json"), history).unwrap();
        let mut st = SessionStore::open(&root.0).unwrap();
        assert_eq!(fs::read(dir.join("index.json.bak")).unwrap(), legacy);
        assert!(st.session("s1").unwrap().route.is_none());
        let project = st.project_create("active", "src").unwrap();
        let route = Route {
            version: 1,
            provider: "chosen-provider".into(),
            model: "shared-name".into(),
            ..Route::default()
        };
        st.set_route("s1", route.clone()).unwrap();
        assert_eq!(st.session_list_json()[0]["route"], serde_json::json!(route));
        assert!(st.set_model("s1", "shared-name", "other-provider").is_err());
        let fork = st.fork("s1", "", true).unwrap().unwrap();
        assert_ne!(fork.id, "s1");
        drop(st);

        let st = SessionStore::open(&root.0).unwrap();
        assert_eq!(st.current_project, project.id);
        assert_eq!(st.current, fork.id);
        for id in ["s1", &fork.id] {
            assert_eq!(st.session(id).unwrap().route.as_ref(), Some(&route));
            assert_eq!(st.model(id), route.model);
            assert_eq!(st.provider(id), route.provider);
            assert_eq!(st.get_history(id).unwrap()[0].plain_text_parts(), "keep me");
        }
        assert_eq!(fs::read(dir.join("s1.json")).unwrap(), history);
    }

    #[test]
    fn an_unreadable_chat_cannot_be_overwritten_or_prevent_opening_other_chats() {
        let (root, st) = store(
            vec![project("p1", "Tasks", "")],
            vec![session("s1", "p1", ""), session("s2", "p1", "")],
        );
        let damaged = st.file("s1");
        st.set_history("s2", vec![Msg::text("user", "other chat")]).unwrap();
        drop(st);
        fs::write(&damaged, b"[{").unwrap();
        let mut st = SessionStore::open(&root.0).unwrap();
        assert!(st.get_history("s1").is_err());
        assert!(st.set_history("s1", vec![]).is_err());
        assert!(st.fork("s1", "", false).is_err());
        assert_eq!(fs::read(&damaged).unwrap(), b"[{");
        assert_eq!(st.get_history("s2").unwrap()[0].plain_text_parts(), "other chat");
        fs::remove_file(&damaged).unwrap();
        assert!(st.set_history("s1", vec![]).is_err());
        assert!(!damaged.exists());
    }

    #[test]
    fn failed_index_save_does_not_publish_changes_or_delete_history() {
        let root = TestDir::new();
        let mut st = SessionStore::open(&root.0).unwrap();
        let id = st.current.clone();
        let name = st.sessions[0].name.clone();
        st.set_history(&id, vec![Msg::text("user", "still here")]).unwrap();
        let index = st.dir.join("index.json");
        let original = fs::read(&index).unwrap();
        let blocked = index.with_added_extension("tmp");
        fs::create_dir(&blocked).unwrap();
        assert!(st.rename_session(&id, "wrong").is_err());
        assert!(st.set_route(&id, Route::default()).is_err());
        assert!(st.remove(&id).is_err());
        assert!(st.fork(&id, "wrong", false).is_err());
        assert_eq!(st.sessions.len(), 1);
        assert_eq!(st.sessions[0].name, name);
        assert!(st.sessions[0].route.is_none());
        assert_eq!(st.get_history(&id).unwrap()[0].plain_text_parts(), "still here");
        assert_eq!(fs::read(&index).unwrap(), original);
        let json_files = fs::read_dir(&st.dir)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "json")
            })
            .count();
        assert_eq!(json_files, 2, "a failed fork must not leave a new transcript");
        fs::remove_dir(blocked).unwrap();

        fs::write(&index, b"external edit").unwrap();
        assert!(st.set_state(&id, "busy").is_err());
        assert_eq!(fs::read(&index).unwrap(), b"external edit");
        assert!(st.sessions[0].state.is_empty());
    }

    #[test]
    fn stale_compaction_and_late_saves_cannot_replace_or_resurrect_a_chat() {
        let root = TestDir::new();
        let mut st = SessionStore::open(&root.0).unwrap();
        let id = st.current.clone();
        let file = st.file(&id);
        st.set_history(&id, vec![Msg::text("user", "before")]).unwrap();
        let previous = st.get_history(&id).unwrap();
        st.set_history(&id, vec![Msg::text("user", "after")]).unwrap();
        assert!(st.set_history_if_unchanged(&id, &previous, vec![]).is_err());
        let current = st.get_history(&id).unwrap();
        assert_eq!(current[0].plain_text_parts(), "after");
        st.set_history_if_unchanged(&id, &current, vec![Msg::text("user", "summary")])
            .unwrap();
        assert_eq!(fs::read(backup_path(&file)).unwrap(), encode_history(&current).unwrap());
        st.remove(&id).unwrap();
        assert!(st.set_history(&id, current).is_err());
        assert!(!file.exists());
        assert!(!backup_path(&file).exists());
    }

    #[test]
    fn interrupted_tool_repair_is_durable_or_reports_a_save_failure() {
        use crate::engine::{Part, ToolCall, INTERRUPTED_TOOL_RESULT};
        let root = TestDir::new();
        let mut st = SessionStore::open(&root.0).unwrap();
        let id = st.current.clone();
        let file = st.file(&id);
        let partial = vec![Msg::assistant(vec![Part::ToolCall(ToolCall {
            id: "one".into(),
            name: "synthetic".into(),
            arguments: serde_json::json!({}),
        })])];
        st.set_state(&id, "busy").unwrap();
        st.set_history(&id, partial.clone()).unwrap();
        assert_eq!(st.get_history(&id).unwrap().len(), 1, "a live call is not interrupted");
        st.set_history_if_unchanged(&id, &partial, partial.clone()).unwrap();
        drop(st);
        let st = SessionStore::open(&root.0).unwrap();
        let lock = exclusive_lock(&file.with_added_extension("lock")).unwrap();
        assert!(st.get_history(&id).is_err());
        assert_eq!(fs::read(&file).unwrap(), encode_history(&partial).unwrap());
        drop(lock);
        let repaired = st.get_history(&id).unwrap();
        assert!(
            matches!(&repaired[1].parts[0], Part::ToolResult { content, .. } if content == INTERRUPTED_TOOL_RESULT)
        );
        assert_eq!(fs::read(&file).unwrap(), encode_history(&repaired).unwrap());
        assert_eq!(fs::read(backup_path(&file)).unwrap(), encode_history(&partial).unwrap());
    }

    #[test]
    fn folderless_default_becomes_tasks_with_a_scratch_folder() {
        let (root, st) = store(vec![project("p1", "Default", "")], vec![]);
        assert_eq!(st.projects[0].name, DEFAULT_PROJECT);
        assert_eq!(st.projects[0].workspace, root.0.join("tasks").to_string_lossy());
        assert!(root.0.join("tasks").is_dir());
    }

    #[test]
    fn create_project_folder_makes_a_new_folder_and_refuses_bad_or_occupied_ones() {
        let parent = std::env::temp_dir().join(format!("e-newproj-{}", now_ms()));
        let p = parent.to_string_lossy().to_string();

        let made = create_project_folder(&p, " fresh ").unwrap();
        assert!(std::path::Path::new(&made).is_dir());
        assert_eq!(basename_of(&made), "fresh");
        assert!(create_project_folder(&p, "fresh").is_ok(), "an empty folder is reused");

        std::fs::write(parent.join("fresh").join("a.txt"), "x").unwrap();
        assert!(create_project_folder(&p, "fresh").is_err(), "non-empty folder is refused");
        for bad in ["", "a/b", "a\\b", "x:y", "con", "COM1.txt", "dot."] {
            assert!(create_project_folder(&p, bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(create_project_folder("relative", "x").is_err());
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// Chats orphaned by deleting a project fall back to the scratch bucket, so
    /// it has to outlive every other project.
    #[test]
    fn the_scratch_project_cannot_be_removed_but_others_can() {
        let (_root, mut st) = store(
            vec![project("p1", "Default", ""), project("p2", "mascot", "C:/src/mascot")],
            vec![],
        );
        assert!(
            !st.project_remove("p1").unwrap(),
            "the scratch project must survive delete"
        );
        assert!(st.projects.iter().any(|p| p.id == "p1"));
        assert!(
            st.project_remove("p2").unwrap(),
            "ordinary projects are still removable"
        );
        assert_eq!(st.projects.len(), 1);
    }

    #[test]
    fn a_real_project_named_default_is_left_alone() {
        let (_root, st) = store(
            vec![project("p1", "Tasks", ""), project("p2", "Default", "C:/src/thing")],
            vec![],
        );
        assert_eq!(st.projects[1].name, "Default");
        assert_eq!(st.projects[1].workspace, "C:/src/thing");
    }

    /// The reported bug: a chat with no folder of its own used to fall through
    /// to the global config workspace, i.e. some unrelated project's checkout.
    #[test]
    fn a_chat_without_a_folder_resolves_to_its_own_project() {
        let (_root, st) = store(
            vec![project("p1", "Tasks", ""), project("p2", "mascot", "C:/src/mascot")],
            vec![session("s1", "p1", ""), session("s2", "p2", "")],
        );
        assert_eq!(st.resolved_workspace("s1"), st.scratch);
        assert_eq!(st.resolved_workspace("s2"), "C:/src/mascot");
    }

    #[test]
    fn project_context_distinguishes_scratch_from_a_real_project() {
        let (_root, st) = store(
            vec![project("p1", "Default", ""), project("p2", "mascot", "C:/src/mascot")],
            vec![session("s1", "p1", ""), session("s2", "p2", "")],
        );
        let tasks = st.project_context("s1");
        assert_eq!(tasks.name, DEFAULT_PROJECT);
        assert!(tasks.scratch);

        let mascot = st.project_context("s2");
        assert_eq!(mascot.name, "mascot");
        assert!(!mascot.scratch);
    }

    /// A chat predating projects has neither a project nor a folder; it must end
    /// up in the default bucket rather than disappearing from the sidebar.
    #[test]
    fn orphan_chats_are_adopted_by_the_default_project() {
        let (_root, st) = store(vec![project("p1", "Chats", "")], vec![session("s1", "", "")]);
        assert_eq!(st.sessions[0].project, "p1");
        assert_eq!(st.resolved_workspace("s1"), st.scratch);
    }

    /// Relative folders resolve against the launch directory, so the same index
    /// pointed somewhere different depending on how the app was started. Pin
    /// them — but only when they really resolve, so a path that is already
    /// broken isn't frozen against an arbitrary directory.
    #[test]
    fn resolvable_relative_project_folders_are_pinned_to_absolute_paths() {
        // `cargo test` runs with the package root as cwd, so `src` exists.
        let (_root, st) = store(vec![project("p1", "Tasks", ""), project("p2", "rel", "src")], vec![]);
        assert!(std::path::Path::new(&st.projects[1].workspace).is_absolute());
        assert!(std::path::Path::new(&st.projects[1].workspace).is_dir());
    }

    #[test]
    fn a_broken_relative_folder_is_left_for_the_user_to_repoint() {
        let (_root, st) = store(
            vec![project("p1", "Tasks", ""), project("p2", "0xAlpha", "0xAlpha")],
            vec![],
        );
        assert_eq!(st.projects[1].workspace, "0xAlpha");
    }

    /// A chat outlives its project, keeping its own folder. Reporting it as a
    /// member of whichever project it was refiled under would be a lie.
    #[test]
    fn a_chat_whose_project_was_deleted_is_reported_as_detached() {
        let (_root, mut st) = store(
            vec![project("p1", "Tasks", ""), project("p2", "mascot", "C:/src/mascot")],
            vec![session("s1", "p2", "")],
        );
        assert!(!st.project_context("s1").detached);

        assert!(st.project_remove("p2").unwrap());

        let ctx = st.project_context("s1");
        assert_eq!(st.resolved_workspace("s1"), "C:/src/mascot", "folder must be kept");
        assert!(ctx.detached, "refiled under {:?} but still in mascot", ctx.name);
        assert!(!ctx.scratch);
    }

    #[test]
    fn a_chat_sitting_in_its_own_projects_folder_is_not_detached() {
        let (_root, st) = store(
            vec![project("p1", "Tasks", ""), project("p2", "mascot", "C:/src/mascot")],
            vec![session("s1", "p2", ""), session("s2", "p1", "")],
        );
        assert!(!st.project_context("s1").detached);
        assert!(!st.project_context("s2").detached);
    }

    /// A chat left mid-run by a crash used to come back "busy" forever: nothing
    /// was running, so Stop had no flag to set and the chat could never be
    /// settled by hand either.
    #[test]
    fn a_chat_left_busy_by_a_crash_does_not_come_back_running() {
        let (root, mut st) = store(vec![project("p1", "Tasks", "")], vec![session("s1", "p1", "")]);
        st.set_state("s1", "busy").unwrap();
        assert!(
            SessionStore::open(&root.0).is_err(),
            "a competing writer must not settle a live run"
        );
        drop(st);
        let reloaded = SessionStore::open(&root.0).unwrap();

        let state = &reloaded
            .sessions
            .iter()
            .find(|s| s.id == "s1")
            .expect("chat survives")
            .state;
        assert_ne!(state, "busy", "a run cannot outlive the process that owned it");
        assert_eq!(state, "error", "the interrupted run should be visible as one");
        let persisted: Index = serde_json::from_slice(&fs::read(reloaded.dir.join("index.json")).unwrap()).unwrap();
        assert_eq!(persisted.sessions[0].state, "error");
    }

    /// Deleting a project must not disturb the open chat; chats survive it.
    #[test]
    fn deleting_a_project_keeps_the_selected_chat() {
        let (_root, mut st) = store(
            vec![project("p1", "Tasks", ""), project("p2", "mascot", "C:/src/mascot")],
            vec![session("s1", "p2", ""), session("s2", "p1", "")],
        );
        st.switch("s1").unwrap();
        st.project_remove("p2").unwrap();
        assert_eq!(st.current, "s1");
        assert_eq!(st.sessions.len(), 2, "chats are kept, not deleted");
    }

    #[test]
    fn deleting_a_chat_needs_consent_for_the_actual_managed_worktree() {
        let mut chat = session("s1", "p1", r"C:\work\project");
        assert!(chat.check_delete_target(None).is_ok());
        chat.managed_worktree = true;
        chat.workspace = r"C:\work\copies\s1".into();
        assert!(chat.check_delete_target(None).is_err());
        assert!(chat.check_delete_target(Some(r"C:\work\project")).is_err());
        assert!(chat.check_delete_target(Some(&chat.workspace)).is_ok());
    }

    #[test]
    fn a_new_chat_inherits_the_current_projects_folder() {
        let (_root, mut st) = store(
            vec![project("p1", "Tasks", ""), project("p2", "mascot", "C:/src/mascot")],
            vec![session("s1", "p2", "")],
        );
        st.project_switch("p1").unwrap();
        assert!(st.switch("s1").unwrap());
        let meta = st.create("", "", "", "", false).unwrap();
        assert_eq!(meta.project, "p2");
        assert_eq!(st.resolved_workspace(&meta.id), "C:/src/mascot");
    }

    /// A task promised a worktree starts out owed one and pointed at the
    /// project folder: nothing is checked out until it is first used.
    #[test]
    fn a_promised_worktree_is_recorded_rather_than_built() {
        let (_root, mut st) = store(vec![project("p2", "mascot", "C:/src/mascot")], vec![]);
        let meta = st.create("", "", "", "", true).unwrap();
        assert!(meta.worktree_pending);
        assert!(!meta.managed_worktree);
        assert_eq!(meta.workspace, "C:/src/mascot");

        st.set_managed_worktree(&meta.id, "C:/wt/s1", "C:/src/mascot", "e/s1")
            .unwrap();
        let after = st.session(&meta.id).unwrap();
        assert!(!after.worktree_pending, "the promise is kept once, not every run");
        assert!(after.managed_worktree);
        assert_eq!(st.resolved_workspace(&meta.id), "C:/wt/s1");
    }
}
