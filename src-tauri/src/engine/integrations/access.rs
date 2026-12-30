use super::{enabled, entra, journal, operation_enabled};
use crate::engine::{
    agent::Config,
    persistence::atomic_write,
    route::{Auth, Kind, Route},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Binding {
    pub client_id: String,
    pub tenant: String,
    pub allowed: Vec<String>,
    pub writes: bool,
    pub organization: String,
    pub project: String,
    pub repository: String,
    pub pipeline: u64,
    pub pipeline_version: u64,
    pub windows_image: String,
    pub subscription: String,
    pub resource_group: String,
    pub resource_id: String,
    pub logs_workspace: String,
    pub foundry_resource: String,
    pub vault: String,
    pub secret: String,
}

fn guid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok_and(|id| !id.is_nil() && id.to_string().eq_ignore_ascii_case(s))
}

fn slug(s: &str) -> bool {
    !s.is_empty() && s.len() <= 127 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Binding {
    pub fn allows(&self, plugin: &str) -> bool {
        self.allowed.iter().any(|x| x == plugin)
    }

    pub fn validate_recipient(route: &Route) -> Result<(), String> {
        if route.review.is_some()
            || route.mode.kind == Kind::Local
            || (route.mode.kind != Kind::Copilot && !route.endpoint.starts_with("https://"))
        {
            return Err("Choose an HTTPS endpoint or a Copilot account for private Azure access.".into());
        }
        if route.mode.kind == Kind::Copilot
            && (route.mode.account.is_empty() || matches!(route.model.as_str(), "auto" | "fusion"))
        {
            return Err("Pin a GitHub username and choose a specific Copilot model before granting access.".into());
        }
        Ok(())
    }

    pub fn validate(&self, route: &Route) -> Result<(), String> {
        if !guid(&self.client_id) || !guid(&self.tenant) {
            return Err("Enter a registered application ID and a specific tenant ID.".into());
        }
        if self.allowed.is_empty()
            || self.allowed.iter().any(|s| {
                !matches!(
                    s.as_str(),
                    "foundry" | "devops" | "monitor" | "graph" | "vault" | "windows"
                )
            })
        {
            return Err("Select the private services this project may use.".into());
        }
        Self::validate_recipient(route)?;
        if self.allows("devops") {
            if !slug(&self.organization)
                || self.project.trim().is_empty()
                || self.project.len() > 128
                || !self
                    .project
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" _-.".contains(&b))
                || !guid(&self.repository)
            {
                return Err("Specify an Azure DevOps organization, project and repository GUID.".into());
            }
        } else if self.writes || self.allows("windows") {
            return Err("Writes and Windows verification require an Azure DevOps binding.".into());
        }
        if self.allows("windows")
            && (self.pipeline == 0
                || self.pipeline_version == 0
                || !matches!(
                    self.windows_image.as_str(),
                    "windows-2022" | "windows-2025" | "windows-2025-vs2026"
                ))
        {
            return Err(
                "Choose a verification-only pipeline, its exact version and a pinned Windows image.".into(),
            );
        }
        if (self.allows("graph") || self.allows("monitor") || self.allows("foundry"))
            && (!guid(&self.subscription)
                || self.resource_group.is_empty()
                || !self
                    .resource_group
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-().".contains(&b))
                || self.resource_group.ends_with('.'))
        {
            return Err("Specify a subscription GUID and resource group.".into());
        }
        if self.allows("monitor") || self.allows("graph") {
            super::diagnostics::validate_scope(self, self.allows("monitor"))?;
        }
        if self.allows("foundry") && !slug(&self.foundry_resource) {
            return Err("Specify the Azure OpenAI or Foundry account name.".into());
        }
        if route.mode.auth != Auth::Key {
            let account = self.foundry_resource.to_ascii_lowercase();
            if !self.allows("foundry")
                || !["openai.azure.com", "services.ai.azure.com"]
                    .iter()
                    .any(|suffix| route.endpoint == format!("https://{account}.{suffix}/openai/v1"))
            {
                return Err("The selected Azure model must use the bound Foundry account.".into());
            }
        }
        if self.allows("vault") {
            if !self.allows("foundry")
                || route.mode.auth != Auth::Vault
                || !slug(&self.vault)
                || !slug(&self.secret)
            {
                return Err(
                    "Vault references require a named vault, secret and matching Azure vault-backed provider."
                        .into(),
                );
            }
        } else if route.mode.auth == Auth::Vault {
            return Err("Enable a vault reference for this provider.".into());
        }
        Ok(())
    }

    pub fn audience(&self, name: &str) -> Result<entra::Audience, String> {
        use entra::Audience::*;
        match name {
            "management" if self.allows("graph") || self.allows("foundry") => Ok(Management),
            "inference" if self.allows("foundry") => Ok(Inference),
            "devops_read" if self.allows("devops") => Ok(DevOpsRead),
            "devops_write" if self.writes && self.allows("devops") => Ok(DevOpsWrite),
            "pipelines" if self.allows("windows") => Ok(Pipelines),
            "monitor" if self.allows("monitor") => Ok(Monitor),
            "vault" if self.allows("vault") => Ok(Vault),
            _ => Err("This service is not authorized for the project.".into()),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub workspace: PathBuf,
    pub recipient: Route,
    pub binding: Binding,
}

impl Grant {
    pub fn matches(&self, route: &Route, workspace: &Path) -> bool {
        route.review.is_none()
            && self.workspace == workspace
            && self.recipient.same_destination(route)
            && self.recipient.model == route.model
            && route.grant.as_ref().is_none_or(|id| id == &self.id)
    }

    pub async fn token(&self, audience: &str, stop: &std::sync::atomic::AtomicBool) -> Result<String, String> {
        let b = &self.binding;
        entra::token(&self.id, &b.client_id, &b.tenant, b.audience(audience)?, stop).await
    }
}

const CHANGED: &str = "Access changed. Start a new turn to use the current permissions.";

#[derive(Default)]
struct Activity {
    revoked: bool,
    stop: Weak<AtomicBool>,
    disabled: Vec<String>,
    calls: Vec<&'static str>,
}

impl Activity {
    fn revoke(&mut self) {
        self.revoked = true;
        if let Some(stop) = self.stop.upgrade() {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

/// Registered while the project and route are still locked. A revocation
/// before Run::new (or compaction) attaches its Stop flag must not be lost.
pub(crate) struct Lease {
    project: String,
    route: Route,
    sign_in: Option<String>,
    activity: Mutex<Activity>,
}

impl Lease {
    pub(crate) fn watch(&self, stop: &Arc<AtomicBool>) {
        let mut activity = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        if activity.revoked {
            stop.store(true, Ordering::SeqCst);
        } else {
            activity.stop = Arc::downgrade(stop);
        }
    }

    fn revoke(&self) {
        self.activity.lock().unwrap_or_else(|e| e.into_inner()).revoke();
    }

    pub(super) fn check(&self) -> Result<(), String> {
        if self.activity.lock().map_err(|_| CHANGED)?.revoked {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(super) fn available(&self, plugin: &str) -> bool {
        self.activity
            .lock()
            .is_ok_and(|a| !a.revoked && operation_enabled(&a.disabled, plugin))
    }

    pub(super) fn begin(&self, plugin: &'static str) -> Result<impl Drop + '_, String> {
        let mut activity = self.activity.lock().map_err(|_| CHANGED)?;
        if activity.revoked || !operation_enabled(&activity.disabled, plugin) {
            return Err(CHANGED.into());
        }
        if activity.calls.len() >= 4 {
            return Err("Too many simultaneous service calls.".into());
        }
        activity.calls.push(plugin);
        Ok(Call { lease: self, plugin })
    }

    fn disable(&self, name: &str) {
        let mut activity = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        // Re-enabling a switch must not revive a handle issued before it was turned off.
        if !activity.disabled.iter().any(|id| id == name) {
            activity.disabled.push(name.to_owned());
        }
        if activity
            .calls
            .iter()
            .any(|plugin| !operation_enabled(&activity.disabled, plugin))
        {
            activity.revoke();
        }
    }
}

struct Call<'a> {
    lease: &'a Lease,
    plugin: &'static str,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut activity = self.lease.activity.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = activity.calls.iter().position(|&id| id == self.plugin) {
            activity.calls.swap_remove(i);
        }
    }
}

#[derive(Default)]
struct Registry {
    grants: BTreeMap<String, Grant>,
    active: Vec<Weak<Lease>>,
}

impl Registry {
    fn register(&mut self, project: &str, route: Route, sign_in: Option<String>) -> Arc<Lease> {
        let lease = Arc::new(Lease {
            project: project.to_owned(),
            route,
            sign_in,
            activity: Mutex::default(),
        });
        self.active.retain(|w| w.strong_count() > 0);
        self.active.push(Arc::downgrade(&lease));
        lease
    }

    fn live(&self) -> impl Iterator<Item = Arc<Lease>> + '_ {
        self.active.iter().filter_map(Weak::upgrade)
    }
}

pub struct Host {
    pub protected: bool,
    registry: Mutex<Registry>,
    root: PathBuf,
}

impl Host {
    pub fn open(protected: bool) -> Result<Self, String> {
        let root = dirs::home_dir().ok_or("Missing Windows profile.")?.join(".e");
        let mut host = Self::empty(protected, root);
        if protected {
            match std::fs::read(host.root.join("connections.json")) {
                Ok(bytes) => {
                    let grants: BTreeMap<String, Grant> = serde_json::from_slice(&bytes).map_err(|_| {
                        "Cannot read project grants. Restore connections.json before using private services."
                    })?;
                    for grant in grants.values() {
                        if uuid::Uuid::parse_str(&grant.id).is_err() {
                            return Err("Invalid local project grant.".into());
                        }
                        grant.binding.validate(&grant.recipient)?;
                    }
                    host.registry
                        .get_mut()
                        .map_err(|_| "Cannot open project access.")?
                        .grants = grants;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Cannot read project grants: {e}")),
            }
        }
        Ok(host)
    }

    pub fn empty(protected: bool, root: PathBuf) -> Self {
        Self {
            protected,
            registry: Mutex::default(),
            root,
        }
    }

    pub(super) fn bind(
        &self,
        project: &str,
        route: &mut Route,
        workspace: &Path,
        disabled: &[String],
    ) -> Result<(Option<Grant>, Arc<Lease>), String> {
        route.check_plugins(disabled)?;
        let mut registry = self.registry.lock().map_err(|_| "Cannot open project access.")?;
        let grant = registry
            .grants
            .get(project)
            .filter(|g| {
                self.protected
                    && !project.is_empty()
                    && !workspace.as_os_str().is_empty()
                    && enabled(disabled, "identity")
                    && g.matches(route, workspace)
            })
            .cloned();
        if let Some(g) = &grant {
            route.grant = Some(g.id.clone());
        } else if route.grant.is_some() || route.mode.auth != Auth::Key {
            return Err(
                "recipient_blocked: this conversation needs its original protected project connection.".into(),
            );
        }
        Ok((grant, registry.register(project, route.clone(), None)))
    }

    pub(crate) fn watch_sign_in(&self, project: &str, grant: &Grant, audience: &str) -> Result<Arc<Lease>, String> {
        let mut registry = self.registry.lock().map_err(|_| "Cannot open project access.")?;
        if registry.grants.get(project).is_none_or(|g| g.id != grant.id) {
            return Err("The project connection changed during sign-in.".into());
        }
        let mut route = grant.recipient.clone();
        route.grant = Some(grant.id.clone());
        Ok(registry.register(project, route, Some(audience.to_owned())))
    }

    pub(crate) fn revoke_project(&self, project: &str) {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        for lease in registry.live().filter(|l| l.project == project) {
            lease.revoke();
        }
    }

    pub(crate) fn revalidate_routes(&self, config: &Config) {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        for lease in registry.live() {
            if lease.route.check(config).is_err() {
                lease.revoke();
            }
        }
    }

    pub(crate) fn disable_plugin(&self, name: &str, disabled: &[String]) {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        for lease in registry.live() {
            if lease.route.plugins().contains(&name)
                || (name == "included:identity" && lease.route.grant.is_some())
                || lease.sign_in.as_ref().is_some_and(|service| {
                    registry
                        .grants
                        .get(&lease.project)
                        .is_none_or(|g| entra::enabled_audience(&g.binding, service, disabled).is_err())
                })
            {
                lease.revoke();
            } else {
                lease.disable(name);
            }
        }
    }

    pub fn grant(&self, project: &str) -> Result<Option<Grant>, String> {
        Ok(self
            .registry
            .lock()
            .map_err(|_| "Cannot open project access.")?
            .grants
            .get(project)
            .cloned())
    }

    pub fn update(&self, project: &str, next: Option<Grant>) -> Result<(), String> {
        if let Some(old) = self.replace_grant(project, next)? {
            entra::disconnect(&old.id).map_err(|e| format!("Access changed, but local sign-out failed: {e}"))?;
        }
        Ok(())
    }

    pub(super) fn replace_grant(&self, project: &str, next: Option<Grant>) -> Result<Option<Grant>, String> {
        if !self.protected || project.is_empty() {
            return Err("Restart in protected mode and select a project first.".into());
        }
        let mut registry = self.registry.lock().map_err(|_| "Cannot change project access.")?;
        let mut updated = registry.grants.clone();
        let old = updated.remove(project);
        if let Some(grant) = next {
            grant.binding.validate(&grant.recipient)?;
            updated.insert(project.to_owned(), grant);
        }
        atomic_write(
            &self.root.join("connections.json"),
            &serde_json::to_vec_pretty(&updated).map_err(|e| e.to_string())?,
        )?;
        registry.grants = updated;
        if let Some(old) = &old {
            for lease in registry
                .live()
                .filter(|l| l.project == project && l.route.grant.as_ref() == Some(&old.id))
            {
                lease.revoke();
            }
        }
        Ok(old)
    }

    pub fn journal(&self, project: &str) -> Result<PathBuf, String> {
        if !self.protected || !slug(project) {
            return Err("This project cannot access private action receipts.".into());
        }
        Ok(self.root.join("actions").join(project))
    }

    pub fn actions(&self, project: &str) -> Result<Vec<journal::Action>, String> {
        if !self.protected || project.is_empty() {
            return Ok(Vec::new());
        }
        journal::list(&self.journal(project)?)
    }
}
