import { invoke, isTauri, type ProviderMode } from "./api";

const emptyBinding = {
  client_id: "", tenant: "", allowed: [] as string[], writes: false,
  organization: "", project: "", repository: "", pipeline: 0, pipeline_version: 0, windows_image: "",
  subscription: "", resource_group: "", resource_id: "", logs_workspace: "", foundry_resource: "",
  vault: "", secret: "", // Key Vault reference name only.
};
type Binding = typeof emptyBinding;
type AccessInfo = {
  protected: boolean;
  project: string;
  recipient: string;
  bound: boolean;
  binding: Binding | null;
  signed_in: string[];
  sign_in_error: string;
  pinned?: boolean;
  auth?: "key" | "entra" | "vault" | null;
  restriction?: string | null;
  plugins: { id: string; name: string; description: string; enabled: boolean; operations: string[] }[];
  actions: { id: string; operation: string; status: string; external_id: string }[];
};

export type SetupStep = {
  message: string;
  action?: "access" | "tools" | "folder" | "connection" | "new" | "retry";
};

/** This reads only local, non-secret state. Never prompt for sign-in on a chat switch. */
export async function projectSetupStep(sid: string, auth: ProviderMode["auth"]): Promise<SetupStep | undefined> {
  const info = await invoke<AccessInfo>("access_info", { sid });
  if (!info.project) return { message: "Private Azure access needs a project folder.", action: "folder" };
  if (!info.plugins.some(p => p.id === "identity" && p.enabled)) {
    return { message: "Turn on Azure Identity to use this chat.", action: "tools" };
  }
  if (!info.bound && info.pinned) return { message: "This chat’s original project access is no longer available.", action: "new" };
  if (!info.bound) return { message: `Approve this model for ${info.project} before sending.`, action: "access" };
  if (auth === "key") return;
  if (info.sign_in_error) return { message: info.sign_in_error, action: "access" };
  const audience = auth === "vault" ? "vault" : "inference";
  if (!info.signed_in.includes(audience)) {
    const service = auth === "vault" ? "Key Vault" : "Azure OpenAI";
    return { message: `Sign in to ${service} for ${info.project} before sending.`, action: "access" };
  }
}

const privateIds = ["foundry", "devops", "monitor", "graph", "vault", "windows"];
const needs = (id: string) => id === "windows" ? "devops" : id === "vault" ? "foundry" : "";
type Field = Exclude<keyof Binding, "allowed" | "writes">;
const fields: [Field, string, ...string[]][] = [
  ["client_id", "Entra application (client) ID"],
  ["tenant", "Directory (tenant) ID"],
  ["organization", "DevOps organization", "devops"],
  ["project", "DevOps project name", "devops"],
  ["repository", "Repository ID", "devops"],
  ["pipeline", "Verification pipeline ID", "windows"],
  ["pipeline_version", "Pipeline version", "windows"],
  ["windows_image", "Hosted Windows image", "windows"],
  ["subscription", "Subscription ID", "graph", "monitor", "foundry"],
  ["resource_group", "Resource group", "graph", "monitor", "foundry"],
  ["resource_id", "Full ARM resource ID", "monitor", "graph"],
  ["logs_workspace", "Log Analytics workspace ID", "monitor"],
  ["foundry_resource", "Azure OpenAI / Foundry account name", "foundry"],
  ["vault", "Key Vault name", "vault"],
  ["secret", "Secret reference name for Foundry (never the value)", "vault"],
];

function element<K extends keyof HTMLElementTagNameMap>(tag: K, text = "", cls = "") {
  const node = document.createElement(tag);
  if (text) node.textContent = text;
  if (cls) node.className = cls;
  return node;
}

function summary(title: string, state: string) {
  const header = element("summary");
  const caption = element("span", "", "conn-caption");
  caption.append(element("span", title), element("span", state, "conn-state"));
  header.append(caption);
  return header;
}

function button(text: string, name: string, click: (source: HTMLButtonElement) => void) {
  const control = element("button", text);
  control.type = "button";
  control.name = name;
  control.onclick = () => click(control);
  return control;
}

function grantEditor(info: AccessInfo, apply: (source: HTMLButtonElement, binding: Binding) => void) {
  const saved = info.bound && info.binding ? info.binding : emptyBinding;
  const form = element("form");
  form.autocomplete = "off";
  form.onsubmit = (event) => event.preventDefault();
  const services = element("fieldset");
  services.append(element("legend", "Services the agent may use"));
  const choices = element("div", "", "conn-choices");
  const checks = new Map<string, HTMLInputElement>();
  function check(parent: HTMLElement, title: string, checked: boolean) {
    const label = element("label", "", "conn-check");
    const box = element("input");
    box.type = "checkbox";
    box.checked = checked;
    label.append(box, title);
    parent.append(label);
    return box;
  }
  const unavailable = new Set(info.plugins.filter(p => !p.enabled).map(p => p.id));
  const required = (id: string) => id === "foundry" && (info.auth === "entra" || info.auth === "vault")
    || id === "vault" && info.auth === "vault";
  for (const { id, name } of info.plugins) {
    if (!privateIds.includes(id) || id === "vault" && info.auth !== "vault") continue;
    const suffix = unavailable.has(id) ? " (off)" : required(id) ? " (required)" : "";
    checks.set(id, check(choices, name + suffix, required(id) || saved.allowed.includes(id)));
  }
  services.append(choices, element("p", "Windows verification requires Azure DevOps."));
  if (privateIds.some(id => required(id) && unavailable.has(id))) {
    services.append(element("p", "Turn on the required services in Agent tools before granting access.", "ext-err"));
  }
  const writes = check(services, "Allow DevOps comments and work item updates", info.bound && saved.writes);
  form.append(services);

  const inputs = fields.map(([key, title, ...forServices]) => {
    const label = element("label", title);
    const input = key === "windows_image" ? element("select") : element("input");
    input.name = key;
    input.required = true;
    if (input instanceof HTMLSelectElement) {
      input.add(new Option("Choose an image", ""));
      for (const image of ["windows-2022", "windows-2025", "windows-2025-vs2026"]) input.add(new Option(image, image));
    } else if (key === "pipeline" || key === "pipeline_version") {
      input.type = "number";
      input.min = "1";
      input.max = "2147483647";
    } else {
      input.spellcheck = false;
      if (["client_id", "tenant", "repository", "subscription", "logs_workspace"].includes(key)) {
        input.pattern = "[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}";
        input.title = "Use a GUID in the form xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx.";
      } else if (["organization", "foundry_resource", "vault", "secret"].includes(key)) {
        input.pattern = "[a-zA-Z0-9\\-]{1,127}";
        input.title = "Enter a name using letters, digits and hyphens only.";
      }
    }
    input.value = String(saved[key] || "");
    label.append(input);
    form.append(label);
    return { label, input, key, forServices };
  });

  const selected = (id: string) => !!checks.get(id)?.checked;
  const save = button("Review access…", "save_access", source => {
    if (!form.reportValidity()) return;
    const binding = { ...emptyBinding, allowed: privateIds.filter(selected), writes: selected("devops") && writes.checked };
    for (const { input, key } of inputs) {
      if (input.disabled) continue;
      if (key === "pipeline" || key === "pipeline_version") binding[key] = Number(input.value);
      else binding[key] = input.value.trim();
    }
    apply(source, binding);
  });
  const row = element("div", "", "prov-row access-actions");
  save.classList.add("primary");
  row.append(save);
  const note = element("p", info.binding
    ? "Approving a replacement signs out the previous connection. Existing private chats keep their original recipient."
    : "Confirm in Windows to save access. Then sign in for each service.");
  form.append(note, row);

  function update() {
    for (const [id, box] of checks) {
      const missing = !!needs(id) && !selected(needs(id));
      box.disabled = unavailable.has(id) || required(id) || missing;
      if (missing && !required(id)) box.checked = false;
    }
    writes.parentElement!.hidden = !selected("devops");
    if (!selected("devops")) writes.checked = false;
    const any = privateIds.some(selected);
    for (const { input, label, forServices } of inputs) {
      label.hidden = input.disabled = forServices.length ? !forServices.some(selected) : !any;
    }
    // Replacing even an identical grant revokes its existing sign-ins.
    const same = info.bound && saved.writes === writes.checked
      && privateIds.every(id => selected(id) === saved.allowed.includes(id))
      && inputs.every(({ input, key }) => input.disabled || input.value.trim() === String(saved[key]));
    save.disabled = !any || same || privateIds.some(id => required(id) && unavailable.has(id));
  }
  form.oninput = form.onchange = () => { form.dataset.dirty = "true"; update(); };
  update();
  return form;
}

export async function renderConnections(
  root: HTMLElement,
  sid: string,
  page: "tools" | "access",
  onChanged: () => Promise<void>,
  navigate: (page: "connections" | "tools" | "access" | "run" | "folder" | "model") => void,
): Promise<void> {
  root.replaceChildren();
  if (!isTauri) {
    root.append(element("p", page === "tools"
      ? "Open e for Windows to manage the included Microsoft Learn, Azure and local tools."
      : "Open a project in e for Windows to grant access and sign in. This preview has no access to accounts or files.", "note"));
    return;
  }
  const controls = element("fieldset", "", "connections");
  controls.setAttribute("aria-label", page === "tools" ? "Agent tools" : "Project access");
  const included = element("div");
  const project = element("div", "", "field");
  const signIn = element("div");
  const edit = element("details");
  const message = element("p", "Loading integrations…");
  message.setAttribute("role", "status");
  controls.append(message);
  root.append(controls);
  let editorScope = "";

  async function change(source: HTMLInputElement | HTMLButtonElement, command: string, args: Record<string, unknown>, done: string) {
    if (controls.disabled || !source.isConnected) return;
    const focused = source === document.activeElement;
    const global = included.contains(source);
    controls.disabled = true;
    controls.setAttribute("aria-busy", "true");
    message.setAttribute("role", "status");
    message.textContent = command === "connect_access" ? "Waiting for sign-in…" : "Updating…";
    source.closest(".conn-plugin, .prov-row")!.after(message);
    let error = "";
    try {
      await invoke(command, args);
    } catch (e) {
      error = String(e);
    }
    // A local update can commit even if clearing the previous sign-in fails.
    try {
      await onChanged();
    } catch (e) {
      error = `${error || done} Could not refresh models: ${e}`;
    }
    const refreshed = await refresh(error || done);
    controls.removeAttribute("aria-busy");
    if (!refreshed) return;
    controls.disabled = false;
    const next = controls.elements.namedItem(source.name);
    const section = global ? included : project;
    const target = next instanceof HTMLElement && !next.closest("details:not([open])") ? next : section.firstElementChild!;
    message.setAttribute("role", error ? "alert" : "status");
    message.textContent = error || done;
    (target.closest(".conn-plugin, .prov-row") ?? target).after(message);
    if (focused && target instanceof HTMLElement) target.focus({ preventScroll: true });
    if (error) message.scrollIntoView({ block: "nearest" });
  }

  function render(info: AccessInfo) {
    const { binding, bound, plugins } = info;
    const enabled = (id: string) => plugins.some(p => p.id === id && p.enabled);
    const blocked = !info.protected ? "Needs Protected mode" : !info.project ? "Needs a project" : !info.recipient ? "Needs a model" : "";
    const granted = (id: string) => !blocked && bound && enabled("identity") && enabled(id) &&
      binding?.allowed.includes(id) && (!needs(id) || enabled(needs(id)) && binding.allowed.includes(needs(id)));
    function state(id: string) {
      if (!enabled(id)) return "Off";
      if (id === "learn" && bound) return "Blocked here";
      if (id === "local") return "Local chats only";
      if (id === "foundry" && !granted(id)) return "API key only";
      if (!privateIds.includes(id)) return "On";
      if (blocked) return blocked;
      if (!enabled("identity")) return "Identity off";
      if (binding && !bound) return "Blocked";
      if (needs(id) && !enabled(needs(id))) return id === "windows" ? "DevOps off" : "Foundry off";
      if (!granted(id)) return "No grant";
      return id === "devops" && !binding?.writes ? "Read only" : "Granted";
    }

    const open = new Set(Array.from(included.querySelectorAll("details[open]"), d => d.getAttribute("data-plugin")));
    controls.replaceChildren(page === "tools" ? included : project);
    if (page === "tools") {
      included.replaceChildren(element("p", "These switches apply to all projects immediately. They don’t grant access or sign you in."));
      included.append(button("Manage project access", "access", () => navigate("access")));
      for (const plugin of plugins) {
        const line = element("div", "", "conn-plugin");
        const label = element("label", "", "conn-check");
        const box = element("input");
        box.type = "checkbox";
        box.name = "included:" + plugin.id;
        box.setAttribute("aria-label", `Enable ${plugin.name} for all projects`);
        box.checked = plugin.enabled;
        box.onchange = () => change(box, "set_plugin_enabled", { name: box.name, enabled: box.checked }, "Switch saved.");
        label.append(box);
        const details = element("details");
        details.dataset.plugin = plugin.id;
        details.open = open.has(plugin.id);
        const note = plugin.id === "learn" && bound ? " Learn is unavailable in chats with private grants." : "";
        details.append(summary(plugin.name, state(plugin.id)), element("p", plugin.description + note));
        if (plugin.operations.length) details.append(element("p", plugin.operations.join(", "), "conn-ops"));
        line.append(label, details);
        included.append(line);
      }
      return;
    }

    const pending = info.protected && info.project
      ? info.actions.filter(a => a.status === "uncertain" || a.status === "dispatching") : [];
    project.replaceChildren();
    if (blocked) editorScope = "";
    if (!info.protected) {
      project.append(element("h3", "Turn on Protected mode first"),
        element("p", "Private Azure tools need the Windows sign-in component. Turn on Protected mode, save, then restart e."),
        button("Open run settings", "run", () => navigate("run")));
      return;
    }
    if (!info.project) {
      project.append(element("h3", "Choose a project folder"),
        element("p", "Access belongs to a folder and a model. Open a folder, then choose the model for this project."),
        button("Open folder…", "folder", () => navigate("folder")));
      return;
    }
    project.append(element("p", `Project: ${info.project}`));
    if (pending.length) {
      project.append(element("p", "Check these actions in Azure before submitting another change. Marking one checked records your review locally. It never repeats the action."));
      for (const action of pending) {
        const row = element("div", "", "prov-row");
        const review = button("Mark checked outside e", `checked:${action.id}`, source =>
          change(source, "resolve_action", { sid, id: action.id }, "Review recorded."));
        review.setAttribute("aria-label", `Mark checked outside e: ${action.operation}, receipt ${action.id}`);
        row.append(review);
        project.append(element("p", `${action.operation} · ${action.status}`, "conn-ops"),
          element("p", `Receipt: ${action.id}` + (action.external_id ? ` · Service ID: ${action.external_id}` : "")), row);
      }
    }
    if (info.recipient) {
      project.append(element("p", `Model: ${info.recipient}`, "conn-ops"),
        element("p", "This model may receive selected service results. Changes, jobs and vault use require separate approval."));
      if (binding && !bound) project.append(element("p", "The saved grant doesn’t match this chat. Applying a new grant replaces it."));
    } else {
      project.append(element("p", "Choose a model for this chat before granting private access."),
        button("Choose model", "model", () => navigate("model")));
    }
    if (!enabled("identity")) project.append(element("p", "Turn on Azure Identity for private access."),
      button("Open agent tools", "tools", () => navigate("tools")));

    signIn.replaceChildren(element("h3", "Service sign-ins"));
    if (info.sign_in_error) signIn.append(element("p", info.sign_in_error, "ext-err"));
    function audience(id: string, purpose: string) {
      const row = element("div", "", "prov-row");
      const signedIn = info.signed_in.includes(id);
      const connect = button(signedIn ? "Sign in again" : "Sign in", `connect:${id}`, source =>
        change(source, "connect_access", { sid, audience: id }, `Sign-in completed: ${purpose}.`));
      connect.setAttribute("aria-label", `${connect.textContent} for ${purpose}`);
      row.append(element("span", purpose + (signedIn ? " · Sign-in saved" : "")), connect);
      signIn.append(row);
    }
    const management = [granted("foundry") && "Foundry deployments", granted("graph") && "Resource Graph"].filter(Boolean);
    if (granted("foundry") && info.auth === "entra") audience("inference", "Azure OpenAI for this chat");
    if (granted("vault")) audience("vault", "Key Vault for this chat");
    if (management.length) audience("management", `Azure management: ${management.join(" and ")}`);
    if (granted("devops")) audience("devops_read", "Read DevOps work items, pull requests and builds");
    if (granted("devops") && binding?.writes) audience("devops_write", "DevOps comments and work item updates");
    if (granted("windows")) audience("pipelines", "Azure Pipelines for Windows verification");
    if (granted("monitor")) audience("monitor", "Azure Monitor log queries");
    if (signIn.childElementCount > 1) project.append(signIn);
    if (binding) {
      const row = element("div", "", "prov-row");
      row.append(button("Disconnect project", "disconnect_access", source =>
        change(source, "disconnect_access", { sid }, "Project disconnected.")));
      project.append(row);
    }
    if (!info.recipient || !enabled("identity")) return;
    if (info.pinned) {
      project.append(element("p", "This chat is tied to its original access. Start a new chat to change the grant."));
      return;
    }
    if (info.restriction) {
      project.append(element("p", info.restriction), button("Manage connections", "connections", () => navigate("connections")));
      return;
    }
    // Keep unsaved fields through switch changes, never across destinations.
    const scope = JSON.stringify([info.project, info.recipient, bound, binding]);
    if (scope !== editorScope) {
      editorScope = scope;
      edit.open = !bound;
      edit.replaceChildren(element("summary", bound ? "Change access" : "Choose services and review access"),
        grantEditor(info, (source, binding) => change(source, "save_access", { sid, binding }, "Project access saved.")));
    }
    project.append(edit);
  }

  async function refresh(result = "") {
    try {
      const info = await invoke<AccessInfo>("access_info", { sid });
      if (!controls.isConnected) return false;
      render(info);
      return true;
    } catch (e) {
      if (!controls.isConnected) return false;
      controls.disabled = false;
      message.setAttribute("role", "alert");
      message.textContent = `${result} Could not load integrations: ${e}`.trim();
      const row = element("div", "", "prov-row");
      row.append(button("Reload integrations", "reload", () => renderConnections(root, sid, page, onChanged, navigate)));
      controls.replaceChildren(message, row);
      return false;
    }
  }
  await refresh();
}
