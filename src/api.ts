// e — bridge to the Rust backend via Tauri.

/** What a provider says about one of its models, plus what the user chose.
 *  Advertised and chosen values are separate so a /models refresh can never
 *  overwrite a setting made by hand. */
export type ModelMeta = {
  /** Context window the provider advertised, in tokens. */
  advertised_window?: number | null;
  /** The user's own window for this model; wins over the advertised one. */
  window_override?: number | null;
  /** Whether the model takes a reasoning level. Absent means the provider
   *  never said — which is not the same as "no". */
  reasoning?: boolean | null;
  /** The levels the provider enumerated, when it enumerated any. */
  reasoning_efforts?: string[];
  /** The level to ask for. Unset sends no reasoning field at all. */
  reasoning_effort?: string | null;
};

export type ProviderMode = {
  kind: "direct" | "azure" | "local" | "copilot" | "copilot_byok";
  wire: "chat" | "responses";
  auth: "key" | "entra" | "vault";
  revision: number;
  account: string;
};

/** A non-secret snapshot of what the composer showed, not authorization. */
export type Destination = {
  model: string;
  provider: string;
  mode: ProviderMode;
  base_url: string;
};

export type ProviderItem = {
  id: string;
  name: string;
  base_url: string;
  mode: ProviderMode;
  /** Write only. Saved credentials are never included in a response. */
  api_key?: string;
  has_key?: boolean;
  key_action?: "keep" | "replace" | "remove";
  models: string[];
  context_window?: number | null;
  /** Per-model window and reasoning capability, keyed by model id. */
  model_meta?: Record<string, ModelMeta>;
  /** Off keeps the provider (and its key) but hides all of its models. */
  enabled: boolean;
  /** Opt-out list, so a /models refresh surfaces new models by default. */
  disabled_models: string[];
};

/** One entry of a provider's /models listing, as parsed by the backend. */
export type ModelInfo = {
  id: string;
  context_window?: number | null;
  reasoning?: boolean | null;
  reasoning_efforts?: string[];
};


/** One entry of the flat, cross-provider catalogue the model picker shows. */
export type ModelChoice = {
  model: string;
  provider_id: string;
  provider_name: string;
  kind: ProviderMode["kind"];
  wire: ProviderMode["wire"];
  /** The window this model is budgeted against, after all fallbacks. */
  context_window: number;
  /** False when that number is only the global default rather than a real
   *  per-model or per-provider figure. */
  window_known: boolean;
  reasoning?: boolean | null;
  reasoning_efforts: string[];
  reasoning_effort?: string | null;
};

export type Config = {
  revision: number;
  base_url: string;
  protected: boolean;
  protected_host?: boolean;
  key_entry_allowed?: boolean;
  model: string;
  temperature: number;
  system: string;
  workspace: string;
  /** Auto-approve risky tools (powershell, write_file) instead of prompting. */
  yolo: boolean;
  /** Run command tools inside MXC containers: writes fenced to the workspace,
   *  sensitive locations denied, no per-command approval prompts. */
  sandbox: boolean;
  /** Create an app-managed Git worktree for each new task. */
  task_worktrees: boolean;
  models: string[];
  /** Usable context window in tokens for the active model. */
  context_window: number;
  /** Provider that serves `model`; the backend re-derives the connection. */
  provider_id: string;
  providers: ProviderItem[];
  /** Plugins the user switched off in Settings → Extensions. */
  disabled_plugins?: string[];
};


export type EngineEvents = { runId?: string; sequence?: number } & (
  | { type: "token"; text: string; sid: string }
  | { type: "tool_call"; sid: string; id: string; name: string; arguments: string; args?: Record<string, unknown> }
  | { type: "tool_result"; sid: string; id: string; name: string; success: boolean; output: string }
  | { type: "message_end"; sid: string }
  | { type: "reasoning"; text: string; sid: string }
  | { type: "plugin_tool_call"; sid: string; name: string; arguments: string }
  | { type: "plugin_veto_request"; id: string; sid: string; tool: string; arguments: string }
  | { type: "done"; stopped: boolean; sid: string }
  | { type: "activity"; sid: string; phase: string; tool: string | null; step: number }
  | { type: "retry"; sid: string; attempt: number; max: number; delayMs: number; status: number; reason: string }
  | { type: "summary"; sid: string; steps: number; tools: number; stopped: boolean; error: string | null; tokensIn: number; tokensOut: number; contextTokens: number; cost: number | null }
  | { type: "error"; message: string; sid: string }
  | { type: "approval_request"; id: string; sid: string; tool: string; preview: string }
  | { type: "approval_close"; id: string; sid: string }
  // Frontend-only events. The engine never emits these — they exist because a
  // pane view has to know which chat it belongs to, and "the current chat" is
  // not an answer when a background chat is streaming into another tab.
  | { type: "chat_open"; sid: string }
  | { type: "chat_switch"; sid: string; previous: string });

type Unlisten = () => void;

let inTauri = false;
try {
  // A preview inside another Tauri application can have its own unrelated
  // bridge. Only talk to the native host on e's bundled or development origin.
  const ownOrigin = location.hostname === "tauri.localhost" || location.protocol === "tauri:"
    || (location.port === "1420" && ["localhost", "127.0.0.1", "[::1]"].includes(location.hostname));
  inTauri = ownOrigin && !!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
} catch {
  inTauri = false;
}
export const isTauri = inTauri;

export async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const mod = await import("@tauri-apps/api/core");
  return mod.invoke<T>(cmd, args);
}

export async function getConfig(): Promise<Config> {
  if (!inTauri) return { revision: 0, base_url: "", protected: false, model: "", temperature: 0.7, system: "", workspace: "", yolo: false, sandbox: false, task_worktrees: true, models: [], context_window: 1_000_000, provider_id: "", providers: [], key_entry_allowed: false };
  return invoke<Config>("get_config");
}

export async function saveConfig(cfg: Config): Promise<void> {
  if (!inTauri) throw new Error("Open e for Windows to save settings.");
  await invoke("save_config", { config: cfg, revision: cfg.revision });
}

export async function copilotInstalled(): Promise<boolean> {
  return inTauri && invoke<boolean>("copilot_installed");
}

/// Whether this machine can spawn MXC process containers — what Settings
/// shows next to the sandbox toggle, so "off because unsupported" is visible
/// rather than mysterious.
export async function sandboxAvailable(): Promise<boolean> {
  if (!inTauri) return false;
  return invoke<boolean>("sandbox_available");
}

/// Every model on offer across every enabled provider, tagged with its owner.
export async function listModels(): Promise<ModelChoice[]> {
  if (!inTauri) return [];
  return invoke<ModelChoice[]>("list_models");
}


/// Fetch a provider's model listing and fold it into that provider: ids, plus
/// whatever it advertises about each model's window and reasoning support.
/// Returns an updated copy — nothing is saved until Settings is saved.
export async function refreshModels(provider: ProviderItem): Promise<ProviderItem> {
  if (!inTauri) throw new Error("Open e for Windows to look up models.");
  return invoke<ProviderItem>("refresh_models", { provider });
}

export async function readAttachment(sid: string, path: string): Promise<{ path: string; content: string }> {
  if (!inTauri) return { path, content: "" };
  return invoke("read_attachment", { sid, path });
}

export type ProjectMeta = { id: string; name: string; workspace: string; created: number; scratch?: boolean };

export type PluginToolDef = { name: string; description: string; parameters?: unknown; plugin?: string };

/** A plugin folder as the backend found it: identity, provenance, and why it
 *  cannot load when it cannot. */
export type PluginInfo = {
  name: string;
  display: string;
  version: string;
  description: string;
  capabilities: string[];
  entry: string;
  dir: string;
  scope: "global" | "project";
  enabled: boolean;
  error: string;
};

export type SkillMeta = { name: string; display: string; description: string; path: string; scope: "global" | "project" };

export type McpStatus = {
  name: string;
  command: string;
  scope: "global" | "project";
  state: "ready" | "starting" | "disabled" | "error";
  tools: string[];
  error: string;
};

export async function listPlugins(workspace?: string): Promise<PluginInfo[]> {
  if (!inTauri) return [];
  return invoke("list_plugins", { workspace });
}

export async function getPlugin(name: string, workspace?: string): Promise<{ manifest: PluginInfo; source: string }> {
  if (!inTauri) return { manifest: {} as PluginInfo, source: "" };
  return invoke("get_plugin", { name, workspace });
}

export async function setPluginEnabled(name: string, enabled: boolean): Promise<void> {
  if (!inTauri) return;
  await invoke("set_plugin_enabled", { name, enabled });
}

/** Returns what the engine refused (shadowed or duplicate tool names). */
export async function setPluginTools(tools: PluginToolDef[]): Promise<string[]> {
  if (!inTauri) return [];
  return invoke("set_plugin_tools", { tools });
}

/** Tell the engine whether any plugin is watching tool calls. While none is,
 *  the engine skips the veto round-trip entirely. */
export async function setPluginVeto(active: boolean): Promise<void> {
  if (!inTauri) return;
  await invoke("set_plugin_veto", { active });
}

export async function pluginVetoResult(id: string, reason: string | null): Promise<void> {
  if (!inTauri) return;
  await invoke("plugin_veto_result", { id, reason });
}

export async function listSkills(workspace?: string): Promise<SkillMeta[]> {
  if (!inTauri) return [];
  return invoke("list_skills", { workspace });
}

export async function listMcpServers(): Promise<McpStatus[]> {
  if (!inTauri) return [];
  return invoke("list_mcp_servers");
}

/** Restart MCP servers for this workspace. Plugins and skills are re-read by
 *  the frontend, which owns their runtime. */
export async function reloadExtensions(workspace?: string): Promise<void> {
  if (!inTauri) return;
  await invoke("reload_extensions", { workspace });
}

export async function approvalResolve(id: string, approved: boolean): Promise<void> {
  if (!inTauri) return;
  await invoke("approval_resolve", { id, approved });
}

export async function pluginToolResult(sid: string, ok: boolean, output: string): Promise<void> {
  if (!inTauri) return;
  await invoke("plugin_tool_result", { sid, ok, output });
}

export async function listProjects(): Promise<{ projects: ProjectMeta[]; current: string }> {
  if (!inTauri) return { projects: [], current: "" };
  return invoke("list_projects");
}

export async function newProject(name?: string, workspace?: string): Promise<ProjectMeta> {
  if (!inTauri) return { id: "", name: name || "Project", workspace: workspace || "", created: 0, scratch: false };
  return invoke("new_project", { name, workspace });
}

export async function switchProject(id: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("switch_project", { id });
}

export async function projectRemove(id: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("project_remove", { id });
}

export async function renameProject(id: string, name: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("rename_project", { id, name });
}

export async function setProjectWorkspace(id: string, workspace: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("set_project_workspace", { id, workspace });
}

export async function pathIsDir(path: string): Promise<boolean> {
  if (!inTauri) return true;
  return invoke<boolean>("path_is_dir", { path }).catch(() => false);
}

export async function defaultProjectsDir(): Promise<string> {
  if (!inTauri) return "";
  return invoke<string>("default_projects_dir").catch(() => "");
}

/// Creates `<parent>\<name>` and resolves to its path; rejects with a
/// user-readable message when the name or location is unusable.
export async function createProjectFolder(parent: string, name: string): Promise<string> {
  if (!inTauri) return `${parent}\\${name}`;
  return invoke<string>("create_project_folder", { parent, name });
}

export type SessionMetaItem = {
  id: string;
  name: string;
  created: number;
  state?: string;
  project?: string;
  workspace?: string;
  model?: string;
  provider?: string;
  route?: { model: string; provider: string; mode: ProviderMode; grant?: string; review?: { source: string; head: string; files: string[] } | null } | null;
  /// The chat's folder is not its project's folder — the project it belonged to
  /// was deleted, or it was pointed elsewhere. Computed by the backend so the
  /// sidebar and the agent's own context can never disagree.
  detached?: boolean;
  /** True when e owns this task's Git worktree and will remove it on delete. */
  managed_worktree?: boolean;
  /** True when the task is owed a worktree that is built on its first run. */
  worktree_pending?: boolean;
};

export type WorktreeStatus = {
  sid: string;
  phase: "preparing" | "ready" | "error";
  message: string;
};

export async function listSessions(): Promise<{ sessions: SessionMetaItem[]; current: string; running: string[] }> {
  if (!inTauri) return { sessions: [], current: "", running: [] };
  const r = await invoke<{ sessions: SessionMetaItem[]; current: string; running?: string[] }>("list_sessions");
  return { ...r, running: r.running || [] };
}

export async function runningSessions(): Promise<string[]> {
  if (!inTauri) return [];
  return invoke<string[]>("running_sessions");
}

/// `project` puts the chat in a specific folder instead of the current one.
export async function newSession(name?: string, workspace?: string, model?: string, provider?: string, project?: string): Promise<SessionMetaItem> {
  if (!inTauri) return { id: "", name: name || "Chat", created: 0 };
  return invoke("new_session", { name, workspace, model, provider, project });
}

export async function deleteSession(id: string, worktree?: string): Promise<void> {
  if (!inTauri) return;
  await invoke("delete_session", { id, worktree: worktree ?? null });
}

export async function forkSession(id: string, name?: string): Promise<SessionMetaItem> {
  if (!inTauri) return { id: "", name: name || "Fork", created: 0 };
  return invoke("fork_session", { id, name });
}

export async function renameSession(id: string, name: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("rename_session", { id, name });
}

export type CompactResult = { messages: number; compacted: boolean; dropped?: number; stopped?: boolean };

export async function compactSession(id: string, target: Destination): Promise<CompactResult> {
  if (!inTauri) return { messages: 0, compacted: false };
  return invoke("compact_session", { id, target });
}

/// Usable context window (tokens) for a chat's model, or the global one.
export async function contextBudget(sid?: string): Promise<number> {
  if (!inTauri) return 1_000_000;
  return invoke<number>("context_budget", { sid: sid || null });
}

export async function switchSession(id: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("switch_session", { id });
}

export async function getSession(id: string): Promise<{ messages: { role: string; content: string; reasoning?: string; error?: string }[]; model: string; provider: string; route?: SessionMetaItem["route"]; review_current?: boolean | null; running: boolean; context_estimate: number }> {
  if (!inTauri) return { messages: [], model: "", provider: "", running: false, context_estimate: 0 };
  return invoke("get_session", { id });
}

export async function setSessionModel(id: string, target: Destination): Promise<void> {
  if (!inTauri) return;
  await invoke("set_session_model", { id, target });
}

export async function getStatus
(): Promise<{ model: string; tools: number; ready: boolean }> {
  if (!inTauri) return { model: "(preview)", tools: 0, ready: false };
  return invoke("get_status");
}

/// Send a message to a specific chat. `sid` is always explicit so a message
/// typed in one chat can never be delivered to another one.
export async function sendText(sid: string, text: string, images: string[], target: Destination): Promise<string> {
  if (!inTauri) throw new Error("not-running-in-tauri");
  return invoke<string>("send_text", { text, images, sid, target });
}

export async function cancelRun(sid?: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke<boolean>("cancel_run", { sid: sid || null });
}

/// The window's close button is intercepted in Rust; this fires so the UI can
/// confirm. Nothing shuts down until `confirmClose` is called.
export function onCloseRequested(cb: (running: string[]) => void): Unlisten {
  if (!inTauri) return () => undefined;
  let un: Unlisten = () => undefined;
  void (async () => {
    const evt = await import("@tauri-apps/api/event");
    un = await evt.listen<{ running?: string[] }>("e:close_requested", (e) => cb(e.payload?.running || []));
    // Only now can the prompt actually be drawn, so only now may the backend
    // start intercepting the close button.
    await uiReady();
  })();
  return () => un();
}

/// A task's folder changed underneath the sidebar — its worktree finished
/// building in the background, so it now runs somewhere else and closing it
/// destroys real work. The list has to be re-read rather than trusted.
export function onSessionsChanged(cb: () => void): Unlisten {
  if (!inTauri) return () => undefined;
  let un: Unlisten = () => undefined;
  void (async () => {
    const evt = await import("@tauri-apps/api/event");
    un = await evt.listen("e:sessions_changed", () => cb());
  })();
  return () => un();
}

/// The backend re-read a provider's listing and what it advertises about its
/// models (reasoning levels, windows) changed.
export function onModelsChanged(cb: () => void): Unlisten {
  if (!inTauri) return () => undefined;
  let un: Unlisten = () => undefined;
  void (async () => {
    const evt = await import("@tauri-apps/api/event");
    un = await evt.listen("e:models_changed", () => cb());
  })();
  return () => un();
}

export function onWorktreeStatus(cb: (status: WorktreeStatus) => void): Unlisten {
  if (!inTauri) return () => undefined;
  let un: Unlisten = () => undefined;
  void (async () => {
    const evt = await import("@tauri-apps/api/event");
    un = await evt.listen<WorktreeStatus>("e:worktree_status", (e) => cb(e.payload));
  })();
  return () => un();
}

export async function confirmClose(): Promise<void> {
  if (!inTauri) return;
  await invoke("confirm_close");
}

/// The user chose to stay, so the next close attempt prompts again.
export async function closeDismissed(): Promise<void> {
  if (!inTauri) return;
  await invoke("close_dismissed").catch(() => undefined);
}

/// Tell the backend the close handler is live. Until this lands the close
/// button behaves normally, so a frontend that fails to boot can't lock the
/// user into an app they cannot quit.
export async function uiReady(): Promise<void> {
  if (!inTauri) return;
  await invoke("ui_ready").catch(() => undefined);
}

export function onEngineEvent(cb: (ev: EngineEvents) => void): Unlisten {
  if (!inTauri) return () => undefined;
  const un: Unlisten[] = [];
  void (async () => {
    const evt = await import("@tauri-apps/api/event");
    un.push(await evt.listen<{ sid: string; text: string }>("e:token", (e) => cb({ type: "token", ...e.payload })));
    un.push(await evt.listen<Record<string, string>>("e:tool_call", (e) => cb({ type: "tool_call", ...e.payload } as never)));
    un.push(await evt.listen<Record<string, unknown>>("e:tool_result", (e) => cb({ type: "tool_result", ...e.payload } as never)));
    un.push(await evt.listen<{ sid: string }>("e:message_end", (e) => cb({ type: "message_end", ...e.payload })));
    un.push(await evt.listen<{ sid: string; text: string }>("e:reasoning", (e) => cb({ type: "reasoning", ...e.payload })));
    un.push(await evt.listen<{ sid: string; name: string; arguments: string }>("e:plugin_tool_call", (e) => cb({ type: "plugin_tool_call", ...e.payload })));
    un.push(await evt.listen<{ id: string; sid: string; tool: string; arguments: string }>("e:plugin_veto_request", (e) => cb({ type: "plugin_veto_request", ...e.payload })));
    un.push(await evt.listen<Record<string, unknown>>("e:summary", (e) => cb({ type: "summary", ...e.payload } as never)));;
    un.push(await evt.listen<Record<string, unknown>>("e:activity", (e) => cb({ type: "activity", ...e.payload } as never)));
    un.push(await evt.listen<Record<string, unknown>>("e:retry", (e) => cb({ type: "retry", ...e.payload } as never)));
    un.push(await evt.listen<{ sid: string; stopped: boolean }>("e:done", (e) => cb({ type: "done", ...e.payload })));
    un.push(await evt.listen<{ id: string; sid: string; tool: string; preview: string }>("e:approval_request", (e) => cb({ type: "approval_request", ...e.payload })));
    un.push(await evt.listen<{ id: string; sid: string }>("e:approval_close", (e) => cb({ type: "approval_close", ...e.payload })));
    un.push(await evt.listen<{ sid: string; message: string }>("e:error", (e) => cb({ type: "error", ...e.payload })));
  })();
  return () => {
    un.forEach((f) => f());
  };
}

export async function workspaceSnapshot(id: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("workspace_snapshot", { id });
}

export async function workspaceRevert(id: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("workspace_revert", { id });
}

export async function searchSessions(query: string): Promise<{ results: { session_id: string; session_name: string; snippet: string; role?: string; project?: string }[] }> {
  if (!inTauri) return { results: [] };
  return invoke("search_sessions", { query });
}

// ---------- codemode ----------

/// One script the engine wants run: `sid` identifies the run (and authorises
/// its tool calls), `session` the chat on whose behalf the calls are gated.
export type CodemodeRun = { sid: string; session: string; code: string; timeoutMs: number };

/// A tool call made from inside a running codemode script. Refusals — plugin
/// veto, a denied approval, a failed tool — are results carrying the reason
/// (`ok: false`), so a rejected invoke means the run itself is dead; both
/// reject the script's promise, and must stay distinguishable.
export async function codemodeToolCall(sid: string, session: string, callId: string, name: string, args: Record<string, unknown>): Promise<{ ok: boolean; output: string }> {
  if (!inTauri) return { ok: false, output: "not-running-in-tauri" };
  return invoke("codemode_tool_call", { sid, session, callId, name, arguments: args });
}

/// The run's one answer: the shaped transcript, or the failure text. Exactly
/// once per run, on every outcome including a timeout.
export async function codemodeResult(sid: string, ok: boolean, output: string): Promise<void> {
  if (!inTauri) return;
  await invoke("codemode_result", { sid, ok, output });
}

/// The host handshake. Until it lands the engine refuses codemode outright
/// rather than blocking a whole run budget on an event nobody answers, so it
/// must only fire after the run listener is registered.
export async function setCodemodeActive(active: boolean): Promise<void> {
  if (!inTauri) return;
  await invoke("set_codemode_active", { active });
}

export function onCodemodeRun(cb: (run: CodemodeRun) => void): Unlisten {
  if (!inTauri) return () => undefined;
  let un: Unlisten = () => undefined;
  void (async () => {
    const evt = await import("@tauri-apps/api/event");
    un = await evt.listen<CodemodeRun>("e:codemode_run", (e) => cb(e.payload));
  })();
  return () => un();
}

export async function onCodemodeClose(cb: (sid: string) => void): Promise<void> {
  if (!inTauri) return;
  const evt = await import("@tauri-apps/api/event");
  await evt.listen<{ sid: string }>("e:codemode_close", e => cb(e.payload.sid));
}

// ---------- right pane: files ----------

export type FsEntry = { name: string; path: string; dir: boolean; size: number; modified: number; symlink: boolean };
export type FsListing = { path: string; entries: FsEntry[]; truncated: boolean };
export type FsFile = { path: string; text: string; size: number; truncated: boolean; binary: boolean };

/// List one directory of a chat's project folder. `path` is relative to that
/// folder; the backend resolves the root from `sid` and refuses anything that
/// escapes it, so the caller never names an absolute path.
export async function fsList(sid: string, path = ""): Promise<FsListing> {
  if (!inTauri) return { path, entries: [], truncated: false };
  return invoke("fs_list", { sid, path });
}

export async function fsRead(sid: string, path: string): Promise<FsFile> {
  if (!inTauri) return { path, text: "", size: 0, truncated: false, binary: false };
  return invoke("fs_read", { sid, path });
}

// ---------- right pane: terminals ----------

/// Open a pty running a shell in the chat's project folder. `id` is the
/// caller's handle for the stream; output arrives on `onPtyEvent` tagged with
/// it. Every later call repeats `sid`, because the backend checks that the
/// terminal really belongs to that chat before touching it.
export async function ptySpawn(sid: string, id: string, cols: number, rows: number): Promise<void> {
  if (!inTauri) throw new Error("not-running-in-tauri");
  await invoke("pty_spawn", { sid, id, cols, rows });
}

export async function ptyWrite(sid: string, id: string, data: string): Promise<void> {
  if (!inTauri) return;
  await invoke("pty_write", { sid, id, data });
}

export async function ptyResize(sid: string, id: string, cols: number, rows: number): Promise<void> {
  if (!inTauri) return;
  await invoke("pty_resize", { sid, id, cols, rows });
}

export async function ptyKill(sid: string, id: string): Promise<void> {
  if (!inTauri) return;
  await invoke("pty_kill", { sid, id }).catch(() => undefined);
}

export async function ptyAlive(sid: string, id: string): Promise<boolean> {
  if (!inTauri) return false;
  return invoke<boolean>("pty_alive", { sid, id }).catch(() => false);
}

/// Both pty streams in one subscription. The listeners are registered once for
/// the whole app and fanned out by id, because a listener per terminal would
/// have to be torn down on every tab close and one missed teardown leaks the
/// tab's entire scrollback.
export function onPtyEvent(cb: (ev: { type: "data"; id: string; data: string } | { type: "exit"; id: string; code: number }) => void): Unlisten {
  if (!inTauri) return () => undefined;
  const un: Unlisten[] = [];
  void (async () => {
    const evt = await import("@tauri-apps/api/event");
    un.push(await evt.listen<{ id: string; data: string }>("e:pty_data", (e) => cb({ type: "data", ...e.payload })));
    un.push(await evt.listen<{ id: string; code: number }>("e:pty_exit", (e) => cb({ type: "exit", ...e.payload })));
  })();
  return () => {
    un.forEach((f) => f());
  };
}
