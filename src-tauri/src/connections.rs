use crate::{
    engine::{
        self,
        agent::Config,
        approval,
        integrations::{self, entra, Binding, Grant},
        route::{Mode, Route},
        sessions::{SessionMeta, SessionStore},
    },
    AppState,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::State;

/// What was displayed when the user pressed Send. Resolve against the native
/// catalog; the client can restrict a destination, never supply a new one.
#[derive(serde::Deserialize)]
pub(crate) struct Destination {
    pub model: String,
    pub provider: String,
    pub mode: Mode,
    pub base_url: String,
}

impl Destination {
    pub fn check(&self, route: &Route) -> Result<(), String> {
        if self.model != route.model || self.provider != route.provider || self.mode != route.mode
            || self.mode.endpoint(&self.base_url)? != route.endpoint
        {
            return Err("The connection changed. Choose a model before sending this message.".into());
        }
        Ok(())
    }
}

pub(crate) fn route(cfg: &Config, meta: &SessionMeta, empty: bool) -> Result<Route, String> {
    if let Some(route) = &meta.route {
        return Ok(route.clone());
    }
    if meta.model.is_empty() {
        if !empty {
            return Err("This older chat has no saved model. Select its original connection first.".into());
        }
        return Route::resolve(cfg, &cfg.model, &cfg.provider_id);
    }
    let route = Route::resolve(cfg, &meta.model, &meta.provider)?;
    if !empty && (route.mode.kind != engine::route::Kind::Direct || route.mode.revision != 0) {
        return Err("Cannot verify this legacy chat's original destination. Start a new chat.".into());
    }
    Ok(route)
}

/// Never inherit the project in the foreground when a background chat asks for access.
pub(crate) fn scope(st: &SessionStore, meta: &SessionMeta) -> (String, PathBuf) {
    let project = st.project_context(&meta.id);
    if !project.detached && !project.scratch {
        if let Ok(path) = PathBuf::from(st.project_workspace(&meta.project)).canonicalize() {
            return (meta.project.clone(), path);
        }
    }
    (String::new(), PathBuf::new())
}

struct Target {
    project: String,
    name: String,
    root: PathBuf,
    route: Option<Route>,
    display: String,
    disabled: Vec<String>,
}

impl Target {
    fn same_recipient(&self, other: &Self) -> bool {
        self.project == other.project && self.root == other.root && self.route == other.route
    }
}

fn target(state: &AppState, sid: &str) -> Result<Target, String> {
    let cfg = state.config();
    let st = state.store.lock().map_err(|_| "Cannot access sessions.")?;
    let meta = st.session(sid).ok_or("Select a chat first.")?;
    let (project, root) = scope(&st, &meta);
    let name = if project.is_empty() {
        String::new()
    } else {
        st.project_context(sid).name
    };
    let route = route(&cfg, &meta, true).ok().filter(|r| r.review.is_none() && r.check(&cfg).is_ok());
    let display = route
        .as_ref()
        .map(|r| {
            let destination = if !r.endpoint.is_empty() {
                r.endpoint.clone()
            } else if !r.mode.account.is_empty() {
                format!("GitHub @{}", r.mode.account)
            } else {
                "Copilot account".into()
            };
            let via = if r.mode.kind.copilot() { " via Copilot" } else { "" };
            format!("{}{via} at {destination}", r.model)
        })
        .unwrap_or_default();
    Ok(Target {
        project,
        name,
        root,
        route,
        display,
        disabled: cfg.disabled_plugins,
    })
}

fn access_summary(b: &Binding) -> String {
    let mut lines = vec![format!("Tenant: {}\nApplication: {}", b.tenant, b.client_id)];
    if b.allows("devops") {
        let rights = if b.writes { "read, comment and update work items" } else { "read only" };
        lines.push(format!("Azure DevOps ({rights}): {} / {}\nRepository: {}", b.organization, b.project, b.repository));
    }
    if b.allows("windows") {
        lines.push(format!("Windows verification: pipeline {}, version {}, {}", b.pipeline, b.pipeline_version, b.windows_image));
    }
    if b.allows("graph") || b.allows("monitor") || b.allows("foundry") {
        lines.push(format!("Subscription: {}\nResource group: {}", b.subscription, b.resource_group));
    }
    if b.allows("monitor") || b.allows("graph") {
        lines.push(format!("Resource: {}", b.resource_id));
    }
    if b.allows("monitor") {
        lines.push(format!("Azure Monitor workspace: {}", b.logs_workspace));
    }
    if b.allows("graph") {
        lines.push("Azure Resource Graph: read resource details and changes".into());
    }
    if b.allows("foundry") {
        lines.push(format!("Azure OpenAI / Foundry: {}", b.foundry_resource));
    }
    if b.allows("vault") {
        lines.push(format!("Key Vault reference: {} / {}", b.vault, b.secret));
    }
    lines.join("\n")
}

#[tauri::command(async)]
pub(crate) fn access_info(state: State<'_, AppState>, sid: String) -> Result<Value, String> {
    if sid.is_empty() {
        return Ok(json!({
            "protected":state.host.protected, "project":"", "recipient":"", "bound":false,
            "binding":null, "plugins":integrations::plugins(&state.config().disabled_plugins), "actions":[],
            "signed_in":[], "sign_in_error":""
        }));
    }
    let mut t = target(&state, &sid)?;
    let grant = state.host.grant(&t.project)?;
    let bound = grant
        .as_ref()
        .filter(|_| state.host.protected && !t.project.is_empty())
        .filter(|g| t.route.as_ref().is_some_and(|r| g.matches(r, &t.root)));
    let (signed_in, sign_in_error) = if let Some(g) = bound {
        let status = entra::signed_in(&g.id, &g.binding, &t.disabled);
        let live = target(&state, &sid)?;
        if !t.same_recipient(&live) || state.host.grant(&t.project)?.is_none_or(|next| next.id != g.id) {
            return Err("Project access changed. Reopen Project access to refresh it.".into());
        }
        t.disabled = live.disabled;
        match status {
            Ok(mut names) => {
                names.retain(|name| entra::enabled_audience(&g.binding, name, &t.disabled).is_ok());
                (names, String::new())
            }
            Err(error) => (Vec::new(), error),
        }
    } else {
        (Vec::new(), String::new())
    };
    Ok(json!({
        "protected":state.host.protected, "project":t.name, "recipient":t.display, "bound":bound.is_some(),
        "pinned":t.route.as_ref().is_some_and(|route| route.grant.is_some()),
        "auth":t.route.as_ref().map(|route| route.mode.auth),
        "restriction":t.route.as_ref().and_then(|route| Binding::validate_recipient(route).err()),
        "binding":grant.as_ref().map(|g| &g.binding), "plugins":integrations::plugins(&t.disabled),
        "signed_in":signed_in, "sign_in_error":sign_in_error,
        "actions":state.host.actions(&t.project)?
    }))
}

fn private(state: &AppState, sid: &str) -> Result<Target, String> {
    if !state.host.protected {
        return Err("Restart in protected mode first.".into());
    }
    let t = target(state, sid)?;
    if t.project.is_empty() {
        return Err("Select a resolved project first.".into());
    }
    Ok(t)
}

#[tauri::command(async)]
pub(crate) fn save_access(state: State<'_, AppState>, sid: String, binding: Binding) -> Result<(), String> {
    let t = private(&state, &sid)?;
    let mut recipient = t.route.clone().ok_or("Select a model connection first.")?;
    if recipient.grant.is_some() {
        return Err("Choose a new chat before replacing a private connection. Existing private history stays bound to its original grant.".into());
    }
    recipient.grant = None;
    binding.validate(&recipient)?;
    let preview = format!(
        "Allow this model to receive selected service results?\n\nProject: {} ({})\nModel: {}\n\n{}\n\nThis replaces any previous access for the project. Changes, paid jobs and vault use still require approval.",
        t.name, t.root.display(), t.display, access_summary(&binding));
    approval::confirm(&preview, &AtomicBool::new(false))?;
    let live = private(&state, &sid)?;
    if !t.same_recipient(&live) {
        return Err("The project or destination changed. Review it again.".into());
    }
    state.host.update(
        &t.project,
        Some(Grant {
            id: uuid::Uuid::new_v4().to_string(),
            workspace: t.root,
            recipient,
            binding,
        }),
    )
}

fn sign_in_target(
    state: &AppState,
    sid: &str,
    audience: &str,
) -> Result<(Target, Grant, entra::Audience), String> {
    let t = private(state, sid)?;
    let grant = state.host.grant(&t.project)?.ok_or("Save project access first.")?;
    if !t.route.as_ref().is_some_and(|r| grant.matches(r, &t.root)) {
        return Err("Select the model destination approved for this project.".into());
    }
    let scope = entra::enabled_audience(&grant.binding, audience, &t.disabled)?;
    Ok((t, grant, scope))
}

#[tauri::command]
pub(crate) async fn connect_access(
    state: State<'_, AppState>,
    sid: String,
    audience: String,
) -> Result<(), String> {
    const CHANGED: &str = "The project connection changed during sign-in.";
    let (target, grant, scope) = sign_in_target(&state, &sid, &audience)?;
    let lease = state.host.watch_sign_in(&target.project, &grant, &audience)?;
    let stop = Arc::new(AtomicBool::new(false));
    lease.watch(&stop);
    let b = &grant.binding;
    // Cover the gap before registration and chat-level model changes during WAM.
    let current = || {
        sign_in_target(&state, &sid, &audience).is_ok_and(|(live, next, service)| {
            target.same_recipient(&live)
                && next.id == grant.id
                && next.binding.client_id == b.client_id
                && next.binding.tenant == b.tenant
                && service == scope
        }) && !stop.load(Ordering::SeqCst)
    };
    if !current() {
        return Err(CHANGED.into());
    }
    let result = entra::sign_in(&grant.id, &b.client_id, &b.tenant, scope, &stop).await;
    if !current() {
        if result.is_ok() {
            entra::disconnect(&grant.id)?;
        }
        return Err(CHANGED.into());
    }
    result
}

#[tauri::command(async)]
pub(crate) fn disconnect_access(state: State<'_, AppState>, sid: String) -> Result<(), String> {
    let t = private(&state, &sid)?;
    approval::confirm(
        &format!(
            "Disconnect {}? Its private chats remain local. This does not cancel remote jobs.",
            t.name
        ),
        &AtomicBool::new(false),
    )?;
    state.host.update(&t.project, None)
}

#[tauri::command(async)]
pub(crate) fn resolve_action(state: State<'_, AppState>, sid: String, id: String) -> Result<(), String> {
    let t = private(&state, &sid)?;
    let action = state
        .host
        .actions(&t.project)?
        .into_iter()
        .find(|a| a.id == id)
        .ok_or("Unknown receipt.")?;
    approval::confirm(&format!("Have you checked the outcome of {} in Azure for {}?\nReceipt: {}\n\nThis removes the hold on new actions. It does not retry, cancel or confirm the remote operation.", action.operation, t.name, id), &AtomicBool::new(false))?;
    integrations::journal::mark_checked(&state.host.journal(&t.project)?, &id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_lists_requested_services_without_unselected_form_fields() {
        let mut binding = Binding {
            allowed: vec!["devops".into()], organization: "org".into(), project: "work".into(),
            repository: "repo".into(), windows_image: "windows-2025".into(), vault: "unused".into(),
            ..Binding::default()
        };
        let summary = access_summary(&binding);
        assert!(summary.contains("read only") && summary.contains("org / work") && summary.contains("repo"));
        assert!(!summary.contains("unused") && !summary.contains("windows-2025"));
        binding.writes = true;
        binding.allowed.push("windows".into());
        let summary = access_summary(&binding);
        assert!(summary.contains("comment and update") && summary.contains("windows-2025"));
    }

    #[test]
    fn a_displayed_model_id_alone_does_not_authorize_another_destination() {
        let shown = Destination {
            model: "shared".into(),
            provider: "work".into(),
            base_url: "https://work.invalid/v1/".into(),
            mode: Mode::default(),
        };
        let mut route = Route {
            model: shown.model.clone(), provider: shown.provider.clone(),
            endpoint: "https://work.invalid/v1".into(), ..Route::default()
        };
        shown.check(&route).unwrap();
        route.provider = "personal".into();
        assert!(shown.check(&route).is_err());
        route.provider = "work".into();
        route.mode.revision += 1;
        assert!(shown.check(&route).is_err());
        route.mode = Mode::default();
        route.endpoint = "https://personal.invalid/v1".into();
        assert!(shown.check(&route).is_err());
    }
}
