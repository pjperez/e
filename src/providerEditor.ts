import * as api from "./api";
import type { Config, ProviderItem, ProviderMode } from "./api";

type Kind = ProviderMode["kind"];
const choices: [Kind, string, string][] = [
  ["direct", "OpenAI or compatible service", "Connect with an API key or a custom server"],
  ["copilot", "GitHub Copilot", "Use your GitHub account or your own service"],
  ["azure", "Azure OpenAI or Foundry", "Use a deployment from your organization"],
  ["local", "Foundry Local", "Use a model already running on this PC"],
];

export function connectionChoices(choose: (kind: Kind) => void): HTMLElement {
  const list = document.createElement("div");
  list.className = "connection-choices";
  for (const [kind, name, description] of choices) {
    const button = document.createElement("button");
    button.type = "button";
    button.dataset.kind = kind;
    const label = document.createElement("strong");
    const detail = document.createElement("span");
    label.textContent = name;
    detail.textContent = description;
    button.append(label, detail);
    button.onclick = () => choose(kind);
    list.append(button);
  }
  return list;
}

export function configuredProviders(cfg: Config): ProviderItem[] {
  // Older launches synthesize an empty "default" for environment overrides.
  return (cfg.providers ?? []).filter(p => p.id !== "default" || p.base_url || p.has_key
    || p.models.length || p.mode.kind !== "direct");
}

export function connectionEditor(
  cfg: Config,
  kind: Kind,
  existing: ProviderItem | undefined,
  cancel: () => void,
  save: (provider: ProviderItem | null, firstModel?: string) => Promise<void>,
): HTMLFormElement {
  const p: ProviderItem = existing ? structuredClone(existing) : {
    id: crypto.randomUUID(), name: "", base_url: "", models: [], disabled_models: [], enabled: true,
    mode: { kind, revision: 0, account: "", wire: "chat", auth: "key" },
  };
  const copilot = kind === "copilot" || kind === "copilot_byok";
  const azure = kind === "azure";
  const local = kind === "local";
  const first = !existing && !configuredProviders(cfg).length;
  const title = choices.find(([k]) => k === (copilot ? "copilot" : kind))![1];
  const form = document.createElement("form");
  form.autocomplete = "off";
  form.className = "settings-page";
  form.id = "prov-edit";
  form.innerHTML = `
    <div class="settings-scroll">
      <h2 id="connection-title"></h2>
      <fieldset class="edit-fields">
        <div class="field" id="cfg-copilot">
          <label for="cfg-kind">Use Copilot with</label>
          <select id="cfg-kind"><option value="copilot">My GitHub account</option><option value="copilot_byok">My own API</option></select>
        </div>
        <p class="note" id="cfg-component" role="status" hidden></p>
        <details id="cfg-help" hidden>
          <summary>Set up Copilot on Windows</summary>
          <ol class="note">
            <li>Install e’s optional Copilot component with the matching Windows runtime. Installing the GitHub CLI alone isn’t enough.</li>
            <li id="cfg-github-help">From the installed component folder, run <code>e-copilot.exe sign-in CLIENT_ID</code> using your approved GitHub app’s public client ID. Follow the GitHub device sign-in prompt.</li>
            <li id="cfg-byok-help">Choose <b>My own API</b>, enter your service URL and key, then choose a model that service provides.</li>
            <li>Reopen the connection in e after installation. Saving a connection doesn’t sign you in.</li>
          </ol>
        </details>
        <div class="field" id="cfg-account-row">
          <label for="cfg-account">GitHub username <span>Needed only for private Azure access</span></label>
          <input id="cfg-account" placeholder="Username without @" maxlength="100" spellcheck="false"/>
        </div>
        <div class="field" id="cfg-endpoint">
          <div class="model-label">
            <label for="cfg-base"></label>
            <button id="cfg-openai" class="text-btn" type="button" hidden>Use OpenAI address</button>
          </div>
          <input id="cfg-base" type="url" spellcheck="false"/>
          <p class="note" id="cfg-address-note" hidden></p>
        </div>
        <div class="field" id="cfg-credential">
          <label for="cfg-auth">Authentication</label>
          <select id="cfg-auth"><option value="key">API key</option><option value="entra">Microsoft Entra ID</option><option value="vault">Key Vault reference</option></select>
          <p class="note" id="cfg-auth-note" hidden>After saving, turn on Protected mode and restart e. Open a project folder, then grant access and sign in under Project access.</p>
        </div>
        <div class="field" id="cfg-key-row">
          <label for="cfg-key">API key</label>
          <input id="cfg-key" type="password" autocomplete="new-password" spellcheck="false"/>
          <p class="note" id="cfg-key-trust" hidden></p>
        </div>
        <label class="setting-check" id="cfg-remove-row"><input type="checkbox" id="cfg-remove"/> Remove saved key on save</label>
        <div class="field" id="cfg-model-field">
          <div class="model-label">
            <label for="cfg-madd"></label>
            <button id="cfg-refresh" class="text-btn" type="button">Find models</button>
          </div>
          <div class="model-tools" id="cfg-manual">
            <input id="cfg-madd" spellcheck="false" maxlength="256" aria-describedby="cfg-found"/>
            <button id="cfg-maddbtn" type="button" hidden>Add</button>
          </div>
          <select id="cfg-pick" hidden></select>
          <button id="cfg-type-model" type="button" class="text-btn" hidden>Enter a model ID instead</button>
          <p class="note" id="cfg-found" role="status"></p>
          <details id="cfg-managed" hidden>
            <summary id="cfg-mcount"></summary>
            <div class="model-tools" id="cfg-bulk">
              <input id="cfg-mfilter" aria-label="Filter models" placeholder="Filter models" spellcheck="false"/>
              <button id="cfg-mall" type="button">Select all</button>
              <button id="cfg-mnone" type="button">Deselect all</button>
            </div>
            <div id="cfg-models" class="model-list"></div>
          </details>
        </div>
        <details id="cfg-options">
          <summary>More options</summary>
          <div class="field"><label for="cfg-pname">Display name</label><input id="cfg-pname" spellcheck="false"/></div>
          <div class="field" id="cfg-protocol">
            <label for="cfg-wire">API format</label>
            <select id="cfg-wire"><option value="chat">Chat Completions</option><option value="responses">Responses</option></select>
          </div>
        </details>
      </fieldset>
    </div>
    <div class="settings-footer">
      <p class="note ext-err" id="cfg-error" role="alert"></p>
      <div class="modal-actions">
        <button id="cfg-delprov" class="danger" type="button">Remove connection</button>
        <button id="cfg-cancel" type="button">Cancel</button>
        <button id="cfg-save" type="submit" class="primary">Save connection</button>
      </div>
    </div>`;
  const get = <T extends HTMLElement = HTMLElement>(selector: string) => form.querySelector<T>(selector)!;
  const base = get<HTMLInputElement>("#cfg-base");
  const openai = get<HTMLButtonElement>("#cfg-openai");
  const name = get<HTMLInputElement>("#cfg-pname");
  const key = get<HTMLInputElement>("#cfg-key");
  const remove = get<HTMLInputElement>("#cfg-remove");
  const account = get<HTMLInputElement>("#cfg-account");
  const mode = get<HTMLSelectElement>("#cfg-kind");
  const auth = get<HTMLSelectElement>("#cfg-auth");
  const wire = get<HTMLSelectElement>("#cfg-wire");
  const model = get<HTMLInputElement>("#cfg-madd");
  const modelLabel = get<HTMLLabelElement>("label[for=cfg-madd]");
  const pick = get<HTMLSelectElement>("#cfg-pick");
  const manual = get<HTMLButtonElement>("#cfg-type-model");
  const filter = get<HTMLInputElement>("#cfg-mfilter");
  const manage = get<HTMLDetailsElement>("#cfg-managed");
  const add = get<HTMLButtonElement>("#cfg-maddbtn");
  const find = get<HTMLButtonElement>("#cfg-refresh");
  const found = get("#cfg-found");
  const error = get("#cfg-error");
  const submit = get<HTMLButtonElement>("#cfg-save");
  const discard = get<HTMLButtonElement>("#cfg-cancel");
  const forget = get<HTMLButtonElement>("#cfg-delprov");
  const fields = get<HTMLFieldSetElement>(".edit-fields");
  const saveLabel = first ? "Save and use model" : "Save connection";
  submit.textContent = saveLabel;
  submit.disabled = !api.isTauri;
  if (!api.isTauri) {
    const preview = document.createElement("p");
    preview.className = "note preview-only";
    preview.textContent = "Preview only. Open e for Windows to save a connection.";
    get(".settings-footer").prepend(preview);
  }

  get("#connection-title").textContent = title;
  get("#cfg-copilot").hidden = !copilot || !!existing;
  mode.value = kind;
  auth.value = p.mode.auth;
  wire.value = p.mode.wire;
  base.value = p.base_url;
  name.value = p.name;
  name.placeholder = title;
  account.value = p.mode.account;
  key.placeholder = p.has_key ? "Key saved. Leave blank to keep it." : azure ? "Azure resource key" : "Leave blank if your service has no key";
  get("#cfg-remove-row").hidden = !p.has_key;
  forget.hidden = !existing;
  if (local) get("#cfg-options").append(get("#cfg-key-row"));
  if (copilot && !existing) get("#cfg-options").append(get("#cfg-account-row"));
  get("#cfg-credential").hidden = !azure;
  get("label[for=cfg-base]").textContent = azure ? "Azure resource URL" : local ? "Local server URL" : "Service URL";
  base.placeholder = azure ? "https://resource.openai.azure.com" : local ? "http://127.0.0.1:5273/v1" : "https://api.openai.com/v1";
  const addressNote = get("#cfg-address-note");
  addressNote.hidden = !(azure || local);
  addressNote.textContent = azure ? "Use the resource address, not the full URL of a deployment."
    : "Start the local model first, then use the address and port shown by Foundry Local.";
  let installed: boolean | undefined;
  const notice = get("#cfg-component");
  function componentHelp() {
    if (installed === undefined) return;
    const github = p.mode.kind === "copilot";
    get("#cfg-help").hidden = false;
    get("#cfg-github-help").hidden = !github;
    get("#cfg-byok-help").hidden = github;
    notice.textContent = !api.isTauri ? "Copilot needs the optional Windows component."
      : !installed ? "The Copilot component is missing. You can save this connection now and install it before chatting."
      : github ? "Use the GitHub account signed in to e’s Copilot component." : "Your API handles billing. No GitHub sign-in is needed.";
  }
  if (copilot) {
    notice.hidden = false;
    notice.textContent = "Checking for the Windows Copilot component…";
    void api.copilotInstalled().then(value => {
      installed = value;
      componentHelp();
    }).catch(e => { notice.textContent = `Could not check for Copilot: ${e}`; });
  }

  function updateFields() {
    const github = p.mode.kind === "copilot";
    const delegated = azure && auth.value !== "key";
    get("#cfg-account-row").hidden = !github;
    get("#cfg-endpoint").hidden = base.disabled = github;
    base.required = !github;
    get("#cfg-protocol").hidden = github || local;
    get("#cfg-auth-note").hidden = !delegated;
    if (delegated && cfg.protected_host) get("#cfg-auth-note").textContent = "After saving, open a project folder. Use Project access to confirm which services the model can use and sign in.";
    get("#cfg-key-row").hidden = github || delegated;
    key.disabled = github || delegated || remove.checked || cfg.key_entry_allowed === false;
    get("#cfg-key-trust").hidden = cfg.key_entry_allowed !== false || !api.isTauri;
    get("#cfg-key-trust").textContent = "A plugin has run in this window. Turn on Protected mode in Run settings and restart e before entering a key.";
    if (key.disabled) key.value = "";
    find.hidden = github || azure;
    find.disabled = !api.isTauri;
    openai.hidden = !!existing || github || local || azure || !!base.value || !!key.value;
    modelLabel.textContent = azure ? "Deployment name" : github ? "Copilot model" : "Model";
    model.placeholder = existing && p.models.length ? azure ? "Add another deployment" : "Add another model"
      : azure ? "Exact name you gave the deployment" : github ? "Model ID available to your account" : "Enter the model ID";
  }

  const enabled = (id: string) => !p.disabled_models.includes(id);
  function updateCount() {
    const count = p.models.filter(enabled).length;
    get("#cfg-mcount").textContent = `${count} of ${p.models.length} ${azure ? "deployments" : "models"} enabled`;
    manage.hidden = !p.models.length || first;
    get("#cfg-bulk").hidden = p.models.length < 5;
    add.hidden = first || !model.value.trim();
  }
  function renderModels() {
    updateFields();
    updateCount();
    if (first) return;
    const list = get("#cfg-models");
    list.replaceChildren();
    const query = filter.value.trim().toLowerCase();
    for (const id of p.models.filter(id => id.toLowerCase().includes(query))) {
      const row = document.createElement("div");
      row.className = "model-row";
      const label = document.createElement("label");
      const check = document.createElement("input");
      check.type = "checkbox";
      check.checked = enabled(id);
      check.onchange = () => {
        p.disabled_models = check.checked ? p.disabled_models.filter(m => m !== id) : [...p.disabled_models, id];
        updateCount();
      };
      label.append(check, id);
      const drop = document.createElement("button");
      drop.type = "button";
      drop.className = "text-btn";
      drop.textContent = "Remove";
      drop.setAttribute("aria-label", `Remove ${id}`);
      drop.onclick = () => {
        p.models = p.models.filter(m => m !== id);
        p.disabled_models = p.disabled_models.filter(m => m !== id);
        if (p.model_meta) delete p.model_meta[id];
        form.dataset.dirty = "true";
        if (p.models.length < 5) filter.value = "";
        renderModels();
        model.focus();
      };
      row.append(label, drop);
      list.append(row);
    }
    if (!list.childElementCount) list.textContent = "No matching models";
  }

  function addModel(id = model.value.trim()) {
    if (!id) return;
    if (!p.models.includes(id)) p.models.push(id);
    p.disabled_models = p.disabled_models.filter(m => m !== id);
    filter.value = "";
    if (!first) model.value = "";
    renderModels();
    if (!first) {
      manage.open = true;
      model.focus();
    }
  }
  function manualEntry() {
    pick.hidden = manual.hidden = true;
    pick.replaceChildren();
    get("#cfg-manual").hidden = false;
    modelLabel.htmlFor = model.id;
    found.textContent = "";
  }

  function invalidateListing() {
    manualEntry();
    if (first) {
      p.models = [];
      p.disabled_models = [];
      p.model_meta = {};
    }
    updateFields();
  }
  manual.onclick = () => { manualEntry(); model.focus(); };
  openai.onclick = () => {
    base.value = "https://api.openai.com/v1";
    base.dispatchEvent(new Event("input", { bubbles: true }));
    (key.disabled ? model : key).focus();
  };
  function readFields(): boolean {
    const github = p.mode.kind === "copilot";
    p.base_url = github ? "" : base.value.trim();
    p.mode.auth = !azure ? "key" : auth.value === "entra" ? "entra" : auth.value === "vault" ? "vault" : "key";
    p.mode.wire = !local && !github && wire.value === "responses" ? "responses" : "chat";
    p.mode.account = github ? account.value.trim() : "";
    p.api_key = key.disabled ? "" : key.value.trim();
    p.key_action = remove.checked ? "remove" : p.api_key ? "replace" : "keep";
    const url = github ? undefined : new URL(p.base_url);
    const loopback = url && ["127.0.0.1", "[::1]"].includes(url.hostname);
    const replacement = p.key_action === "replace";
    const saved = p.has_key && p.key_action === "keep";
    const needsKey = p.mode.auth === "key" && (azure || url?.hostname === "api.openai.com" || copilot && !github && !loopback);
    if (needsKey && !saved && !replacement && !existing) {
      error.textContent = key.disabled
        ? "Enter the key in e for Windows after restarting in Protected mode."
        : "Enter the API key for this service.";
      if (!key.disabled) key.focus();
      return false;
    }
    if (replacement && url?.protocol === "http:" && (!loopback || copilot)) {
      error.textContent = "Use an HTTPS address before sending an API key.";
      base.focus();
      return false;
    }
    if (local && !loopback) {
      error.textContent = "Use the local server address starting with 127.0.0.1 or [::1], including its port.";
      base.focus();
      return false;
    }
    const fallback = github ? (p.mode.account ? `GitHub @${p.mode.account}` : "GitHub Copilot")
      : local ? "Foundry Local" : url?.host === "api.openai.com" ? "OpenAI" : url?.host || title;
    p.name = name.value.trim() || fallback;
    return true;
  }
  function lock(busy: boolean) {
    form.setAttribute("aria-busy", String(busy));
    fields.disabled = forget.disabled = busy;
    submit.disabled = busy || !api.isTauri;
  }
  form.oninput = e => {
    if (e.target === filter) return;
    form.dataset.dirty = "true";
    error.textContent = "";
    if (e.target === base || e.target === key || e.target === remove) invalidateListing();
    if (e.target === model) found.textContent = "";
  };
  mode.onchange = () => {
    p.mode.kind = mode.value === "copilot" ? "copilot" : "copilot_byok";
    p.models = [];
    p.disabled_models = [];
    p.model_meta = {};
    model.value = filter.value = key.value = found.textContent = "";
    invalidateListing();
    componentHelp();
    renderModels();
  };
  auth.onchange = remove.onchange = updateFields;
  add.onclick = () => addModel();
  model.oninput = updateCount;
  filter.oninput = renderModels;
  filter.onkeydown = ev => { if (ev.key === "Enter") ev.preventDefault(); };
  get("#cfg-mall").onclick = () => { p.disabled_models = []; form.dataset.dirty = "true"; renderModels(); };
  get("#cfg-mnone").onclick = () => { p.disabled_models = [...p.models]; form.dataset.dirty = "true"; renderModels(); };
  find.onclick = async () => {
    error.textContent = found.textContent = "";
    if (!base.reportValidity()) return;
    try {
      if (!readFields()) return;
      found.textContent = "Looking up models…";
      lock(true);
      const result = await api.refreshModels(p);
      if (!form.isConnected) return;
      if (!result.models.length) throw new Error("This service did not list any models.");
      p.models = result.models;
      p.model_meta = result.model_meta;
      p.disabled_models = result.disabled_models;
      form.dataset.dirty = "true";
      filter.value = "";
      renderModels();
      if (first) {
        pick.replaceChildren(new Option("Choose a model", ""));
        for (const id of p.models) pick.add(new Option(id, id));
        pick.value = p.models.includes(model.value.trim()) ? model.value.trim() : p.models.length === 1 ? p.models[0] : "";
        pick.hidden = manual.hidden = false;
        get("#cfg-manual").hidden = true;
        modelLabel.htmlFor = pick.id;
        found.textContent = "";
      } else {
        manage.open = true;
        found.textContent = "Select the models to show in the picker.";
      }
    } catch (e) {
      manualEntry();
      error.textContent = `Could not list models. Check the URL and key, or enter a model ID. ${e}`;
    } finally {
      lock(false);
      if (form.isConnected && !error.textContent) (pick.hidden ? model : pick).focus();
    }
  };
  async function finish(removeConnection: boolean) {
    if (fields.disabled || !api.isTauri) return;
    error.textContent = "";
    try {
      if (!removeConnection) {
        if (!readFields()) return;
        const id = pick.hidden ? model.value.trim() : pick.value;
        if (first && !id) {
          error.textContent = azure ? "Enter your deployment name." : pick.hidden ? "Enter a model ID." : "Choose a model to start with.";
          (pick.hidden ? model : pick).focus();
          return;
        }
        addModel(id);
        if (!p.models.length || (!existing && !p.models.some(enabled))) {
          error.textContent = azure ? "Enter a deployment name." : "Enter a model ID or enable a model from the list.";
          model.focus();
          return;
        }
        if (p.has_key && p.mode.auth !== "key" && !remove.checked) {
          error.textContent = "Remove the saved API key to change authentication.";
          remove.focus();
          return;
        }
      }
      lock(true);
      discard.disabled = true;
      submit.textContent = "Saving…";
      await save(removeConnection ? null : p, first ? (pick.hidden ? model.value.trim() : pick.value) : undefined);
    } catch (e) {
      error.textContent = String(e);
    } finally {
      lock(false);
      discard.disabled = false;
      submit.textContent = saveLabel;
    }
  }
  discard.onclick = cancel;
  forget.onclick = () => void finish(true);
  form.onsubmit = e => { e.preventDefault(); void finish(false); };
  renderModels();
  manage.open = !!existing && !p.models.some(enabled);
  return form;
}
