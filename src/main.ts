// e — UI controller.
import { renderMarkdown } from "./markdown";
import { attachTurnCopy, decorateCodeBlocks, wireCopy } from "./copy";
import { bootCodemode } from "./codemode";
import { projectSetupStep, renderConnections, type SetupStep } from "./connections";
import { configuredProviders, connectionChoices, connectionEditor } from "./providerEditor";
import { reviewChanges } from "./review";
import * as api from "./api";
import type { Config, ProviderItem } from "./api";

const conv = document.getElementById("conversation") as HTMLElement;
const empty = document.getElementById("empty") as HTMLElement;
const input = document.getElementById("input") as HTMLTextAreaElement;
const sendBtn = document.getElementById("send") as HTMLButtonElement;
const statusWrap = document.getElementById("status") as HTMLElement;
const statusText = document.getElementById("status-text") as HTMLElement;
const modelPill = document.getElementById("model-pill") as HTMLButtonElement;
const composer = document.getElementById("composer-wrap")!;
const messageBox = document.getElementById("composer")!;
const composerControls = document.getElementById("composer-controls")!;
const effortControl = document.getElementById("effort-control")!;
const effortSelect = document.getElementById("reasoning-effort") as HTMLSelectElement;
const composerHint = document.getElementById("composer-hint")!;
const waitingChat = document.getElementById("waiting-chat") as HTMLButtonElement;
const sideToggle = document.getElementById("mark") as HTMLButtonElement;
const chatTitle = document.getElementById("chat-title") as HTMLElement;
const activity = document.getElementById("activity") as HTMLElement;
const actText = document.getElementById("act-text") as HTMLElement;
const actStep = document.getElementById("act-step") as HTMLElement;
const actTime = document.getElementById("act-time") as HTMLElement;
const themeBtn = document.getElementById("btn-theme") as HTMLElement;

function applyTheme(t: string): void {
  document.documentElement.dataset.theme = t;
  themeBtn.textContent = t === "light" ? "☀" : "☾";
}
const savedTheme = localStorage.getItem("e:theme") || "dark";
applyTheme(savedTheme);
themeBtn.addEventListener("click", () => {
  const next = document.documentElement.dataset.theme === "light" ? "dark" : "light";
  localStorage.setItem("e:theme", next);
  applyTheme(next);
});

// ---------- status bar ----------
const sbWs = document.getElementById("sb-ws") as HTMLButtonElement;
const usage = document.getElementById("sb-usage") as HTMLButtonElement;
const usageDetails = document.getElementById("usage-details")!;
const contextValue = document.getElementById("context-value")!;
const contextMeter = document.getElementById("context-meter") as HTMLMeterElement;
const contextDescription = document.getElementById("context-description")!;
const contextSource = document.getElementById("context-source")!;
const usageTotals = document.getElementById("usage-totals")!;
const sbArrows = document.getElementById("sb-arrows") as HTMLElement;
const sbCtx = document.getElementById("sb-context") as HTMLElement;
const sbCost = document.getElementById("sb-cost") as HTMLElement;
const permissions = document.getElementById("sb-permissions") as HTMLButtonElement;

let protectedHost = false;
let autoApprove = false;
let sandboxOn = false;
let checkingSandbox = false;
let modelSync = 0;
let restartNeeded = false;
let setupStep: SetupStep | undefined;
let checkNumber = 0;

function updatePermissions(): void {
  const route = activeChat()?.route;
  const local = selectedChoice()?.kind === "local";
  const readOnly = !!route?.review || protectedHost || local;
  permissions.textContent = route?.review ? "Read-only review" : local ? "Read only"
    : protectedHost ? "Protected" : checkingSandbox ? "Checking sandbox…" : sandboxOn ? "Windows sandbox" : autoApprove ? "Auto-approve" : "Ask before changes";
  if (restartNeeded) permissions.textContent += " · Restart pending";
  permissions.classList.toggle("caution", !readOnly && (sandboxOn || autoApprove));
  permissions.title = protectedHost ? "Project access · Local tools are read only" : "Run settings";
}

permissions.onclick = () => void openSettings(protectedHost ? "access" : "run");

// ---------- per-chat run state ----------
// Everything about "is something happening" is scoped to a chat id. These used
// to be module-level singletons, so switching chats carried the previous chat's
// spinner, timer, token counters and queued message into the new one — leaving
// the new chat stuck in a fake busy state.
type Approval = { id: string; tool: string; preview: string };
type Attachment = { url: string; name: string; reading?: FileReader };
type Outgoing = { text: string; images: Attachment[]; target: api.Destination };
type WorktreeProgress = { phase: "preparing" | "error"; message: string };
type ChatUI = {
  running: boolean;
  localAction?: boolean;
  reviewCurrent?: boolean | null;
  draft: string;
  draftTarget?: api.Destination;
  images: Attachment[];
  queued: Outgoing | null;
  startedAt: number;
  activityText: string;
  activityStep: string;
  /** Streamed text/reasoning not yet persisted, so switching away and back mid-run keeps it. */
  liveText: string;
  liveReason: string;
  baseIn: number;
  baseOut: number;
  liveIn: number;
  liveOut: number;
  /**
   * Prompt tokens of the last provider call — the *actual* size of the context
   * window. Distinct from `baseIn`, which is a lifetime sum across every run
   * and every step and so grows far faster than the context does.
   */
  ctxIn: number;
  contextEstimate?: number;
  money: number;
  costKnown: boolean;
  approval: Approval | null;
  errored: boolean;
  /** True while a send_text call is in flight and the backend hasn't registered the run yet. */
  sending: boolean;
  /**
   * Stop was pressed. The button goes live the moment the UI says "running",
   * which is before the backend has a run to cancel — attachments, the context
   * check and a compaction pass all happen first. Without this the press hit an
   * unknown session, was reported as a stale flag, and the run started anyway:
   * Stop looked like it did nothing. `startRun` checks it at the hand-off.
   */
  stopping: boolean;
  /** True while history is being summarised, so the UI can say so. */
  compacting: boolean;
  /** Background checkout progress shown in the chat instead of an OS console. */
  worktree: WorktreeProgress | null;
  /**
   * A throttled provider call being backed off. Held as a deadline rather than
   * a formatted string so the strip can count the wait down live: a silent
   * multi-second pause is indistinguishable from a hang.
   */
  retry: { until: number; attempt: number; max: number; reason: string } | null;
};

const chatUI = new Map<string, ChatUI>();

function ui(sid: string): ChatUI {
  let s = chatUI.get(sid);
  if (!s) {
    s = {
      running: false, draft: "", images: [], queued: null, startedAt: 0, activityText: "", activityStep: "",
      liveText: "", liveReason: "",
      baseIn: 0, baseOut: 0, liveIn: 0, liveOut: 0, ctxIn: 0, money: 0, costKnown: false,
      approval: null, errored: false, sending: false, stopping: false, compacting: false,
      worktree: null, retry: null,
    };
    chatUI.set(sid, s);
  }
  return s;
}
const cur = (): ChatUI => ui(currentSession);
const isRunning = (): boolean => !!currentSession && cur().running;

/** The global setting, used until a chat's own model reports something better. */
let defaultCtxWindow = 1_000_000;
/**
 * Usable context window per chat. Per chat rather than one global number
 * because a chat can sit on a model from any provider: a queued run in a
 * background chat has to budget against *its* model, not whichever one the
 * visible chat happens to be on.
 */
const ctxWindows = new Map<string, number>();
const winOf = (sid: string): number => ctxWindows.get(sid) || defaultCtxWindow;

/**
 * Re-read a chat's context window from the backend, following its own model.
 * Deliberately never compacts: picking a smaller model is often a misclick, and
 * summarising history the moment it happens cannot be undone. The budget moves
 * straight away; the history is only collapsed by the next send.
 */
async function refreshCtxWindow(sid: string): Promise<number> {
  const win = await api.contextBudget(sid || undefined).catch(() => 0);
  if (win > 0) ctxWindows.set(sid, win);
  return winOf(sid);
}

/** Compact once the live context passes this share of the window. */
const COMPACT_AT = 0.85;
const shortTokens = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

function sbUpdate(): void {
  const s = cur();
  const model = selectedChoice();
  const copilot = !!model?.kind.startsWith("copilot");
  const win = model?.context_window || winOf(currentSession);
  const known = !!model?.window_known;
  const managed = copilot && !known;
  // Context usage is the live window (last prompt + what we're about to add),
  // never the lifetime token total.
  const ctx = Math.round((s.contextEstimate ?? s.ctxIn) + s.liveIn);
  const estimated = ctx > 0 && (s.contextEstimate !== undefined || s.liveIn > 0);
  const used = `${estimated ? "≈" : ""}${shortTokens.format(ctx)}`;
  const percent = win > 0 ? 100 * ctx / win : 0;
  const over = !!model && !s.compacting && !copilot && s.ctxIn + s.liveIn >= win * COMPACT_AT && !activeChat()?.route?.review;
  usage.hidden = !model && !(s.baseIn || s.baseOut || s.costKnown);
  contextMeter.hidden = managed || !model;
  contextMeter.value = Math.min(100, percent);
  usage.classList.toggle("over", over);
  contextValue.textContent = !model ? "Unavailable" : managed ? "Managed by Copilot"
    : `${used} / ${shortTokens.format(win)}${known ? "" : " default"}`;
  const counts = !model ? "This model is unavailable." : managed ? "Copilot manages the context window and does not report a limit."
    : `${estimated ? "About " : ""}${ctx.toLocaleString()} of ${win.toLocaleString()} tokens used (${percent.toFixed(1)}%).`;
  usage.setAttribute("aria-label", `Context window: ${counts} Show usage details`);
  if (usageDetails.matches(":popover-open")) {
    const inT = Math.round(s.baseIn + s.liveIn);
    const outT = Math.round(s.baseOut + s.liveOut);
    contextDescription.textContent = counts;
    contextSource.textContent = managed || !model ? "" : !known ? "The service didn’t report a limit. This is e’s default budget."
      : "The window tracks the latest prompt, not the total for the whole chat.";
    usageTotals.hidden = !(inT || outT || s.costKnown);
    const approx = s.liveIn || s.liveOut ? "Estimated: " : "";
    sbArrows.textContent = `${approx}${inT.toLocaleString()} tokens sent · ${outT.toLocaleString()} received`;
    sbCost.textContent = s.costKnown ? `Reported cost: $${s.money.toFixed(3)}` : "Cost not reported";
  }
  sbCtx.classList.toggle("over", over);
  sbCtx.textContent = s.compacting ? "Summarizing…" : over ? "Older messages may be summarized on send" : "";
}
usageDetails.addEventListener("toggle", sbUpdate);
/** Name of the provider serving the current model, for the status bar. */
function providerLabel(): string {
  const hit = catalog.find((c) => c.provider_id === currentProviderId);
  if (hit) return hit.provider_name;
  const p = providers.find((x) => x.id === currentProviderId);
  if (p) return p.name || p.id;
  return currentProviderId ? "Unavailable" : "";
}

const setBusy = (b: boolean) => {
  statusWrap.classList.toggle("busy", b);
  if (b) statusWrap.classList.remove("error");
};

function prettyArgs(args: string): string {
  try {
    return JSON.stringify(JSON.parse(args), null, 2);
  } catch {
    return args;
  }
}

function clampOut(out: string, max = 6000): string {
  if (out.length <= max) return out;
  return out.slice(0, max) + `\n… (truncated ${out.length - max} chars)`;
}

/// Markdown and its copy buttons always go up together — a bare `innerHTML =
/// renderMarkdown(...)` would drop the buttons on the floor.
function renderInto(el: HTMLElement, md: string): void {
  el.innerHTML = renderMarkdown(md);
  decorateCodeBlocks(el);
}

// ---------- conversation rendering ----------
type ToolBlock = { el: HTMLElement; stateEl: HTMLElement; outputEl: HTMLElement };
type Turn = {
  el: HTMLElement;
  body: HTMLElement;
  textEl: HTMLElement;
  /** Whose turn this is. A user turn has `textEl === body`, so anything the
   *  run appends to it is destroyed the moment its text is re-rendered. */
  role: "user" | "assistant";
  raw: string;
  hasCaret: boolean;
  tools: Map<string, ToolBlock>;
  thinkEl?: HTMLElement;
  thinkOpen?: boolean;
};

let turns: Turn[] = [];
const lastTurn = (): Turn | undefined => turns[turns.length - 1];

/// The turn a run's own output belongs in. Never the user's bubble: a run that
/// fails before the model says anything (a 429 on send, say) would otherwise
/// hang its error card inside the message that triggered it, where the `done`
/// re-render then wipes it — a failure that left nothing on screen at all.
function outputTurn(): Turn {
  const t = lastTurn();
  return t && t.role === "assistant" ? t : addAssistantTurn();
}

/// A quiet divider standing in for history that was summarised away. The
/// summary text itself is deliberately not shown — compaction is plumbing, not
/// conversation.
function compactionMark(): HTMLElement {
  const el = document.createElement("div");
  el.className = "compacted";
  el.innerHTML = `<span class="compacted-rule"></span><span class="compacted-label">Older messages summarized</span><span class="compacted-rule"></span>`;
  el.title = "Earlier messages were summarised to free up context";
  return el;
}

function addUserTurn(text: string): void {
  const el = document.createElement("div");
  el.className = "turn user";
  el.innerHTML = `<div class="role">you</div><div class="body user"></div>`;
  const body = el.querySelector(".body") as HTMLElement;
  body.textContent = text;
  attachTurnCopy(el, "message", () => text);
  conv.appendChild(el);
  turns.push({ el, body, textEl: body, role: "user", raw: text, hasCaret: false, tools: new Map() });
  scrollBottom();
}

function addAssistantTurn(): Turn {
  const el = document.createElement("div");
  el.className = "turn assistant";
  el.innerHTML = `<div class="role">e</div><div class="body assistant"><div class="text"></div></div>`;
  const body = el.querySelector(".body") as HTMLElement;
  const textEl = el.querySelector(".text") as HTMLElement;
  conv.appendChild(el);
  const t: Turn = { el, body, textEl, role: "assistant", raw: "", hasCaret: true, tools: new Map() };
  attachTurnCopy(el, "reply", () => t.raw);
  turns.push(t);
  scrollBottom();
  return t;
}

function removeCaret(t: Turn): void {
  t.hasCaret = false;
  const c = t.textEl.querySelector(".caret");
  if (c) c.remove();
}
/// Streaming path: plain text + caret (cheap, O(1) per token).
/// Full markdown is rendered once, on message_end / done.
function setText(t: Turn): void {
  t.textEl.textContent = t.raw;
  const c = document.createElement("span");
  c.className = "caret";
  t.textEl.appendChild(c);
  t.hasCaret = true;
}

/// The collapsible "Thinking" panel for a turn, created on demand. Uses the
/// stylesheet's `.think` rules instead of the three copies of inline CSS this
/// used to carry around.
///
/// Always starts collapsed, including while reasoning is still streaming: an
/// open panel shoves the actual answer off screen for as long as the model
/// thinks. The summary carries a one-line preview so a collapsed panel still
/// shows movement.
function thinkBody(t: Turn): HTMLElement {
  if (!t.thinkEl) {
    const d = document.createElement("details");
    d.className = "think live";
    d.innerHTML = `<summary>Thinking<span class="think-preview"></span></summary><div class="think-body"></div>`;
    t.body.insertBefore(d, t.textEl);
    t.thinkEl = d;
  }
  return t.thinkEl.querySelector(".think-body") as HTMLElement;
}

/// Mirror the tail of the reasoning into the collapsed summary, and keep an
/// expanded panel pinned to the newest text — but only when the user is already
/// at the bottom, so scrolling back to read isn't yanked away.
function thinkTouch(t: Turn): void {
  const body = thinkBody(t);
  const prev = t.thinkEl?.querySelector(".think-preview") as HTMLElement | null;
  if (prev) {
    const line = body.textContent!.replace(/\s+/g, " ").trimEnd();
    prev.textContent = line.length > 160 ? "…" + line.slice(-160) : line;
  }
  if (body.scrollHeight - body.scrollTop - body.clientHeight < 40) {
    body.scrollTop = body.scrollHeight;
  }
}

function addToolCard(t: Turn, id: string, name: string, args: string): void {
  const card = document.createElement("div");
  card.className = "tool pending";
  card.innerHTML = `
    <button class="tool-head" type="button" aria-expanded="false">
      <span class="tool-name"></span>
      <span class="tool-preview"></span>
      <span class="tool-state">Running</span>
      <span class="chev"><svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M6 3l5 5-5 5"/></svg></span>
    </button>
    <div class="tool-body">
      <div class="label">input</div>
      <pre class="in"></pre>
      <div class="tool-out-row" hidden><span class="label">output</span><button class="tool-copy" type="button">Copy</button></div>
      <pre class="out"></pre>
    </div>`;
  card.querySelector(".tool-name")!.textContent = name;
  const argsStr = typeof args === "string" ? args : JSON.stringify(args);
  const preview = argsStr.length > 90 ? argsStr.slice(0, 90) + "…" : argsStr;
  (card.querySelector(".tool-preview") as HTMLElement).textContent = preview;
  (card.querySelector(".in") as HTMLElement).textContent = prettyArgs(args);
  const stateEl = card.querySelector(".tool-state") as HTMLElement;
  const outputEl = card.querySelector(".out") as HTMLElement;
  const head = card.querySelector(".tool-head") as HTMLElement;
  head.addEventListener("click", () => {
    head.setAttribute("aria-expanded", String(card.classList.toggle("open")));
  });
  t.body.appendChild(card);
  t.tools.set(id, { el: card, stateEl, outputEl });
  scrollBottom();
}

function resolveTool(id: string, success: boolean, output: string): void {
  for (const t of turns) {
    const b = t.tools.get(id);
    if (b) {
      b.el.classList.remove("pending");
      b.el.classList.add(success ? "ok" : "err");
      b.stateEl.textContent = success ? "Done" : "Error";
      b.el.querySelector<HTMLElement>(".tool-out-row")!.hidden = false;
      const copyBtn = b.el.querySelector(".tool-copy") as HTMLButtonElement;
      wireCopy(copyBtn, () => output);
      const inTxt = ((b.el.querySelector(".in") as HTMLElement).textContent || "");
      const diffy = output.split("\n").filter((l) => /^[+-]/.test(l)).length > 3;
      if (diffy || /^(git (diff|apply))/.test(inTxt.trim())) {
        b.outputEl.classList.add("diff");
        // `+` was tested before `-`, so removals were painted as additions.
        b.outputEl.innerHTML = output.split("\n").map((l) => {
          const esc = l.replace(/&/g, "&amp;").replace(/</g, "&lt;");
          if (/^\+/.test(l)) return '<span class="dl-add">' + esc + "</span>";
          if (/^-/.test(l)) return '<span class="dl-del">' + esc + "</span>";
          return esc;
        }).join("\n");
      } else {
        b.outputEl.textContent = clampOut(output);
      }
      if (output.length > 2400) {
        b.outputEl.classList.add("clamped");
        const more = document.createElement("button");
        more.className = "text-btn expand-output";
        more.textContent = "Show more";
        more.setAttribute("aria-expanded", "false");
        more.onclick = () => {
          const collapsed = b.outputEl.classList.toggle("clamped");
          more.textContent = collapsed ? "Show more" : "Show less";
          more.setAttribute("aria-expanded", String(!collapsed));
        };
        b.outputEl.after(more);
      }
      return;
    }
  }
}

// ---------- empty state & helpers ----------
function activeChat() {
  return sessions.find(s => s.id === currentSession);
}

function activeProject() {
  return projects.find(p => p.id === (activeChat()?.project || currentProject));
}

function selectedChoice() {
  const saved = cur().draftTarget ?? activeChat()?.route;
  const connection = providers.find(p => p.id === currentProviderId);
  if (saved && (!connection || saved.provider !== currentProviderId || saved.model !== currentModel || saved.mode.revision !== connection.mode.revision
    || saved.mode.kind !== connection.mode.kind || saved.mode.wire !== connection.mode.wire
    || saved.mode.auth !== connection.mode.auth || saved.mode.account !== connection.mode.account)) return undefined;
  return catalog.find(c => c.provider_id === currentProviderId && c.model === currentModel);
}

function destination(choice: api.ModelChoice): api.Destination {
  const provider = providers.find(p => p.id === choice.provider_id);
  if (!provider) throw new Error("This connection is no longer available. Choose a model.");
  return { provider: provider.id, model: choice.model, mode: { ...provider.mode }, base_url: provider.base_url };
}

function rememberDraft() {
  const s = cur();
  s.draft = input.value;
  if (!s.draft && !s.images.length) s.draftTarget = undefined;
  else if (!s.draftTarget) {
    const choice = selectedChoice();
    if (choice) s.draftTarget = destination(choice);
  }
}

function attachmentBlock(s: ChatUI) {
  if (s.images.some(image => image.reading)) return "Reading pasted image…";
  if (s.images.some(image => !image.url)) return "Remove the unreadable image or paste it again.";
  return "";
}

function needsProtectedMode(): boolean {
  return !protectedHost && (!!activeChat()?.route?.grant || providers.some(p => p.id === currentProviderId && p.mode.auth !== "key"));
}

function updateEmpty(): void {
  const chat = activeChat();
  const project = activeProject();
  const choice = selectedChoice();
  const review = !!chat?.route?.review;
  const setup = !choice && !currentModel && !catalog.length;
  const blank = !turns.length && !isRunning() && !review;
  empty.classList.toggle("hidden", !blank);
  empty.classList.toggle("compose-start", blank && !!choice && !!chat && !cur().worktree);
  conv.hidden = blank;
  const hiddenBefore = composer.hidden || messageBox.hidden;
  messageBox.hidden = !(isRunning() || cur().worktree || (!setup && !review && currentSession));
  composerControls.hidden = !catalog.length && !currentModel;
  composer.hidden = messageBox.hidden && composerControls.hidden;
  if (hiddenBefore && !messageBox.hidden) autoGrow();
  document.getElementById("statusbar")!.hidden = setup && (!project?.workspace || !!project.scratch) && !restartNeeded && !protectedHost;
  document.getElementById("btn-new")!.hidden = setup && blank;
  document.getElementById("btn-search")!.hidden = !api.isTauri || (!turns.length && sessions.length < 2);
  updatePermissions();
  if (!blank) return;
  const title = document.getElementById("empty-title")!;
  const sub = document.getElementById("empty-sub")!;
  const actions = document.getElementById("empty-actions")!;
  actions.replaceChildren();
  const action = (text: string, fn: () => void) => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "empty-action";
    b.textContent = text;
    b.onclick = fn;
    actions.append(b);
  };
  if (setup && !providers.length) {
    title.textContent = "Connect a model";
    sub.textContent = "Choose where e sends your messages.";
    actions.append(connectionChoices(kind => void openSettings("connections", kind)));
  } else if (setup) {
    title.textContent = "No models enabled";
    sub.textContent = "Enable a connection and at least one model, or add another connection.";
    action("Manage connections", () => void openSettings());
  } else if (!currentSession) {
    title.textContent = "Start a chat";
    sub.textContent = "Use a project folder or start without one.";
    action("New chat", () => void newChat());
    action("Open folder…", () => void openFolder());
  } else if (!choice) {
    title.textContent = currentModel ? "Connection unavailable" : "Choose a model";
    sub.textContent = currentModel ? "This chat won’t be sent to another connection." : "Pick the model for this chat.";
    if (catalog.length) action("Choose model", openPicker);
    action("Manage connections", () => void openSettings());
  } else {
    const folder = !chat?.detached && project && !project.scratch;
    title.textContent = folder ? `New chat in ${project.name}` : chat?.detached ? "Detached chat" : "New chat";
    sub.textContent = chat?.detached ? "This chat uses its original folder, outside the current project."
      : folder ? "" : "Open a project folder or work without one.";
    if (!folder && !chat?.detached && setupStep?.action !== "folder") action("Open folder…", () => void openFolder());
    if (folder && protectedHost && !setupStep && choice.kind !== "local") {
      action("Project access", () => void openSettings("access"));
    }
  }
}

function scrollBottom(): void {
  conv.scrollTop = conv.scrollHeight;
}

// Older WebView2 versions need a fallback for field-sizing: content.
const resizesNatively = CSS.supports("field-sizing", "content");
function autoGrow(): void {
  if (resizesNatively || composer.hidden || messageBox.hidden) return;
  input.style.height = "auto";
  input.style.height = `${input.scrollHeight}px`;
}

const SEND_ICON = `<svg viewBox="0 0 24 24" width="18" height="18"><path d="M4 12l16-7-6 16-2.5-6.5L4 12z" fill="currentColor"/></svg>`;
const STOP_ICON = `<svg viewBox="0 0 24 24" width="16" height="16"><rect x="7" y="7" width="10" height="10" rx="2" fill="currentColor"/></svg>`;

function updateInputState(): void {
  const running = isRunning();
  const review = !!activeChat()?.route?.review;
  const choice = selectedChoice();
  const canSend = !!choice && !review && !needsProtectedMode() && !setupStep;
  // While running this is the Stop button, so it must stay clickable — it used
  // to be disabled by the same flag that turned it into Stop, which is why
  // Stop appeared to do nothing.
  input.readOnly = review;
  const blocked = attachmentBlock(cur());
  effortSelect.disabled = running || review || pickerMenu.inert;
  sendBtn.disabled = running ? cur().stopping : pickerMenu.inert || !input.value.trim() || (!canSend || !!blocked) && !input.value.trimStart().startsWith("/");
  sendBtn.classList.toggle("stop", running);
  sendBtn.title = running ? "Stop (Esc)" : "Send (Enter) · Shift+Enter for a new line";
  sendBtn.setAttribute("aria-label", running ? "Stop" : "Send");
  sendBtn.innerHTML = running ? STOP_ICON : SEND_ICON;
  input.placeholder = review ? "Read-only review" : running ? "Queue a follow-up…" : canSend ? "Ask e to do something…"
    : choice ? "Draft a message while finishing setup…" : "Choose a model before sending";
  composerHint.textContent = blocked || (running && !review ? "Enter to queue · Ctrl+Enter to steer · Esc to stop" : "");
}

/// Turn a raw engine/provider error into something a human can act on.
/// Provider failures arrive as `provider returned 429 …: {json}`, which is
/// unreadable dumped verbatim into the transcript.
type ErrInfo = { title: string; hint: string; code: string; tags: string[]; raw: string };

function explainError(raw: string): ErrInfo {
  // Provider headers ride on a trailing line; they stay in `raw` for Details
  // but must not break parsing of the response body.
  const [main, headers = ""] = raw.split("\n[provider headers] ");
  const code = /returned (\d{3})/.exec(main)?.[1] || "";
  const brace = main.indexOf("{");
  let data: Record<string, unknown> | null = null;
  if (brace >= 0) {
    try { data = JSON.parse(main.slice(brace)) as Record<string, unknown>; } catch { data = null; }
  }
  const pick = (o: unknown, k: string): unknown => (o && typeof o === "object" ? (o as Record<string, unknown>)[k] : undefined);
  const extra = pick(data, "extra_fields");
  const routing = pick(extra, "routing_info");
  const provider = (pick(routing, "provider") ?? pick(extra, "provider")) as string | undefined;
  const model = (pick(routing, "model") ?? pick(extra, "resolved_model_used")) as string | undefined;
  const message = (pick(pick(data, "error"), "message") ?? pick(data, "message")) as string | undefined;

  let title = "Run failed";
  let hint = message || "";
  if (/^no provider configured|^select a model|connection changed|no longer enabled/i.test(raw)) {
    title = "Connection unavailable";
    hint = "Check Connections in Settings. Use a new chat to switch destinations.";
  } else if (/reauth_required|recipient_blocked|connection_required|protected mode|sign-in unavailable/i.test(raw)) {
    title = "Project access needed";
    hint = "Check the model, project and service sign-ins in Project access.";
  } else if (/outcome_unknown/i.test(raw)) {
    title = "Check the result in Azure";
    hint = "This action may already have happened. Check its receipt in Project access before trying again.";
  } else if (/^install the optional windows copilot/i.test(raw)) {
    title = "Copilot component not found";
    hint = raw;
  } else if (/^workspace folder does not exist/i.test(raw)) {
    title = "Workspace folder is missing";
    hint = raw.replace(/^workspace folder does not exist:\s*/i, "Folder: ");
  } else if (code === "429") {
    const quota = /^provider returned 429[^:]* \(quota exhausted\):/.test(main);
    const wait = /^provider returned 429[^:]* \(retry after (\d+)s\):/.exec(main)?.[1];
    const body = main.slice(main.indexOf(": ") + 2).trim();
    const reason = message || (body.startsWith("{") ? "" : body);
    title = quota ? "Provider quota exhausted" : "Rate limited";
    const advice = quota
      ? "Wait for the quota to reset, or switch models or providers."
      : wait
        ? `Wait at least ${wait}s before sending again, or switch models.`
        : "Wait before sending again, or switch models.";
    const limits = headers ? `Provider limits: ${headers}` : "";
    hint = [reason, advice, limits].filter(Boolean).join(" ");
  } else if (/insufficient tool messages|must be followed by tool messages|tool_call_id/i.test(raw)) {
    // History with a tool call that never got a result — the app was closed or
    // crashed mid-tool. Every later send replays it and fails identically, so
    // say what happened instead of showing a raw 400.
    title = "Interrupted tool call";
    hint = "This chat was closed while a tool was still running, leaving its history incomplete. It has been repaired — send again.";
  } else if (/^request failed/i.test(raw)) {
    title = "Can't reach the provider";
    hint = "Check your connection and the base URL in Settings.";
  } else if (/timed out/i.test(raw)) {
    title = "Timed out";
    hint = hint || "The provider took too long to respond.";
  } else if (code === "401" || code === "403") {
    title = "Authentication failed";
    hint = "Check the connection’s credentials and any required project sign-ins.";
  } else if (code === "404") {
    title = "Model not available";
    hint = "The provider doesn't serve this model. Pick another from the model picker.";
  } else if (code.startsWith("5")) {
    title = "Provider error";
    hint = hint || "The provider failed server-side, and automatic retries didn't clear it.";
  } else if (code === "400") {
    title = "Request rejected";
  }

  const tags = [provider, model].filter((t): t is string => !!t);
  return { title, hint, code, tags, raw };
}

function errorCard(raw: string): HTMLElement {
  const info = explainError(raw);
  const el = document.createElement("div");
  el.className = "errcard";

  const head = document.createElement("div");
  head.className = "errcard-head";
  const ico = document.createElement("span");
  ico.className = "errcard-ico";
  ico.textContent = "⚠";
  const title = document.createElement("span");
  title.className = "errcard-title";
  title.textContent = info.title;
  head.append(ico, title);
  if (info.code) {
    const code = document.createElement("span");
    code.className = "errcard-code";
    code.textContent = info.code;
    head.appendChild(code);
  }
  el.appendChild(head);

  if (info.hint) {
    const hint = document.createElement("p");
    hint.className = "errcard-hint";
    hint.textContent = info.hint;
    el.appendChild(hint);
  }
  const access = /reauth_required|recipient_blocked|connection_required|protected mode|sign-in unavailable|outcome_unknown/i.test(raw);
  if (access || info.title === "Connection unavailable" || info.title === "Authentication failed" || info.title === "Copilot component not found") {
    const fix = document.createElement("button");
    fix.className = "text-btn";
    fix.textContent = access ? "Open project access" : "Manage connections";
    fix.onclick = () => void openSettings(access ? "access" : "connections");
    el.append(fix);
  }
  if (info.tags.length) {
    const meta = document.createElement("div");
    meta.className = "errcard-meta";
    info.tags.forEach((t) => {
      const s = document.createElement("span");
      s.textContent = t;
      meta.appendChild(s);
    });
    el.appendChild(meta);
  }

  const det = document.createElement("details");
  det.className = "errcard-raw";
  const sum = document.createElement("summary");
  sum.textContent = "Details";
  const pre = document.createElement("pre");
  pre.textContent = info.raw;
  const copy = document.createElement("button");
  copy.className = "errcard-copy";
  copy.textContent = "copy";
  wireCopy(copy, () => info.raw);
  det.append(sum, pre, copy);
  el.appendChild(det);
  return el;
}

function setError(msg: string): void {
  if (currentSession) {
    chatState[currentSession] = "error";
    cur().errored = true;
    renderSessions();
  }
  statusWrap.classList.add("error");
  statusText.textContent = "error";
  hideActivity();
  // The card lives in the turn body, not in `textEl`: `done` re-renders the
  // text from `raw`, which would otherwise wipe the message a moment later.
  const t = outputTurn();
  removeCaret(t);
  t.body.appendChild(errorCard(msg));
  if (currentSession) cur().running = false;
  setBusy(false);
  updateInputState();
  updateEmpty();
  scrollBottom();
}

// ---------- send / events ----------
/** Last-saved provider list; Settings edits a copy so Cancel really cancels. */
let providers: ProviderItem[] = [];
let currentWs = "";
/** Every model on offer across all enabled providers — what the picker shows. */
let catalog: api.ModelChoice[] = [];
let currentModel = "";
/** Provider serving the current model; the same id can exist in several. */
let currentProviderId = "";

// ---------- queued-message chip ----------
// A message typed while a chat is busy belongs to *that* chat and is shown
// explicitly, so it is never a mystery where it went.
const queuedChip = document.createElement("div");
queuedChip.id = "queued";
queuedChip.hidden = true;
queuedChip.innerHTML = `<span class="q-tag">Queued</span><span class="q-text"></span><button class="q-x" type="button" title="Return queued message to your draft">Edit</button>`;
const queuedText = queuedChip.querySelector(".q-text") as HTMLElement;
function returnToDraft(s: ChatUI, message: Outgoing): void {
  s.draft = [message.text, s.draft].filter(Boolean).join("\n\n");
  s.draftTarget = message.target;
  s.images.unshift(...message.images);
  if (s === cur()) restoreDraft();
}

function unqueue(s: ChatUI): void {
  if (!s.queued) return;
  const message = s.queued;
  s.queued = null;
  returnToDraft(s, message);
  if (s === cur()) renderQueued();
}

queuedChip.querySelector("button")!.addEventListener("click", () => {
  unqueue(cur());
  input.focus();
});
document.getElementById("composer-wrap")!.insertBefore(queuedChip, document.getElementById("composer"));

function renderQueued(): void {
  const q = cur().queued;
  queuedChip.hidden = !q;
  const count = q?.images.length ?? 0;
  queuedText.textContent = (q?.text ?? "") + (count ? ` · ${count} image${count === 1 ? "" : "s"}` : "");
  queuedChip.title = q ? "Will be sent to this chat when the current run finishes" : "";
}

// ---------- activity strip ----------
const actApprove = document.getElementById("act-approve") as HTMLButtonElement;
const actDeny = document.getElementById("act-deny") as HTMLButtonElement;
let actTimer = 0;

function fmtElapsed(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  return String(Math.floor(s / 60)).padStart(2, "0") + ":" + String(s % 60).padStart(2, "0");
}

function tickTimer(): void {
  const s = currentSession ? cur() : null;
  actTime.textContent = s && s.running && s.startedAt ? fmtElapsed(Date.now() - s.startedAt) : "";
  // The retry countdown rides the same tick, so the remaining wait visibly
  // shrinks instead of being a single number frozen on screen.
  if (s && s.retry && !s.approval) actText.textContent = retryLabel(s.retry);
}

/// What a backoff looks like to the user: the cause, the time left, and which
/// attempt is coming. Recomputed per tick so it counts down.
function retryLabel(r: NonNullable<ChatUI["retry"]>): string {
  const left = Math.max(0, r.until - Date.now());
  const action = r.attempt ? "retrying" : "starting";
  const when = left > 0 ? `${action} in ${Math.ceil(left / 1000)}s` : `${action}…`;
  return `${r.reason} — ${when} (attempt ${r.attempt + 1} of ${r.max})`;
}

/// Repaint the whole strip from the *current* chat's state. Called on every
/// state change and after switching chats, so the strip can never show
/// leftovers from another conversation.
function renderActivity(): void {
  const s = currentSession ? cur() : null;
  const running = !!s && s.running;
  const approval = s ? s.approval : null;
  const retry = s && !approval ? s.retry : null;
  const worktree = s && !approval ? s.worktree : null;

  activity.hidden = !running && !approval && !worktree;
  if (approval) {
    actText.textContent = approval.tool === "powershell" ? "Run this PowerShell command?" : "Write this file?";
    actStep.textContent = approval.preview;
    actStep.title = "";
    actStep.tabIndex = 0;
    actTime.textContent = "";
  } else if (worktree) {
    actText.textContent = worktree.message;
    actStep.textContent = "";
    actStep.title = "";
  } else {
    actText.textContent = retry ? retryLabel(retry) : s ? s.activityText || "thinking…" : "";
    actStep.textContent = s ? s.activityStep : "";
    actStep.title = "";
  }
  actApprove.hidden = !approval;
  actDeny.hidden = !approval;
  if (!approval) actStep.removeAttribute("tabindex");
  activity.classList.toggle("awaiting", !!approval);
  activity.classList.toggle("retrying", !!retry);
  activity.classList.toggle("failed", worktree?.phase === "error");

  tickTimer();
  if (running && !actTimer) actTimer = window.setInterval(tickTimer, 1000);
  if (!running && actTimer) {
    window.clearInterval(actTimer);
    actTimer = 0;
  }
  updateStatus();
}

function hideActivity(): void {
  if (currentSession) {
    const s = cur();
    s.activityText = "";
    s.activityStep = "";
    s.retry = null;
    s.startedAt = 0;
  }
  renderActivity();
}

/// Restore every piece of chrome for whichever chat is on screen now.
function applyChatUI(): void {
  renderActivity();
  renderQueued();
  updateInputState();
  updateEmpty();
  updateChatBanner();
  sbUpdate();
}

function updateStatus(): void {
  const s = currentSession ? cur() : null;
  const preparing = s?.worktree?.phase === "preparing";
  setBusy(!s?.approval && (isRunning() || preparing));
  statusWrap.classList.toggle("error", !!s && s.errored && !s.running);
  statusWrap.classList.toggle("awaiting", !!s?.approval);
  statusText.textContent = !api.isTauri ? "Browser preview" : s?.approval ? "Awaiting approval" : preparing ? "Preparing"
    : s?.stopping ? "Stopping" : s?.running ? "Working" : s?.errored ? "Error" : "";
  statusWrap.hidden = !statusText.textContent;
}

actApprove.addEventListener("click", () => resolveApproval(true));
actDeny.addEventListener("click", () => resolveApproval(false));

async function resolveApproval(ok: boolean): Promise<void> {
  const s = currentSession ? cur() : null;
  if (!s || !s.approval) return;
  const id = s.approval.id;
  actDeny.disabled = actApprove.disabled = true;
  try {
    await api.approvalResolve(id, ok);
    if (s.approval?.id === id) s.approval = null;
    renderActivity();
    renderSessions();
  } catch (e) {
    notify(`Could not send your decision: ${e}`, "error");
  } finally {
    actDeny.disabled = actApprove.disabled = false;
  }
}

// ---------- slash commands + @file references (M2: control) ----------
// Group 2 is the path; the original pattern had a single group, so every
// reference resolved to `undefined` and @file silently never worked.
const ATTR_RE = String.raw`(^|\s)@([^\s@,.;:!?"'()]+)`;

async function expandAttachments(sid: string, text: string): Promise<string> {
  const paths: string[] = [];
  const re = new RegExp(ATTR_RE, "g");
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    const p = m[2];
    if (p && !paths.includes(p)) paths.push(p);
  }
  let ctx = "";
  for (const p of paths) {
    try {
      const att = await api.readAttachment(sid, p);
      if (!att.content) continue;
      ctx += "```" + p + "\n" + att.content + "\n```\n\n";
    } catch {
      /* not a file; ignore */
    }
  }
  return ctx;
}

const HELP = `**Chat shortcuts**
- \`Ctrl+N\` or \`/new\` — start a chat without clearing this one
- \`Ctrl+K\` — search chats and messages
- \`Ctrl+M\` or \`/model\` — choose a model
- \`Ctrl+,\` or \`/settings\` — open settings
- \`/extensions\` — plugins, skills and MCP servers
- \`/reload\` — reload extensions
- \`/yolo [on|off]\` — allow commands and file writes without asking
- \`/sandbox [on|off]\` — run commands in a Windows sandbox

Type \`@path\` to include a file. During a run, Enter queues a message, Ctrl+Enter stops and sends the replacement, and Esc stops without sending the queue.`;

/// Single source of truth for YOLO: the settings checkbox reads the same saved
/// config, so the two controls cannot drift apart.
async function toggleYolo(arg: string): Promise<void> {
  try {
    if (protectedHost) throw new Error("Commands and writes are off in Protected mode.");
    const cfg = await api.getConfig();
    const next = arg === "on" ? true : arg === "off" ? false : !cfg.yolo;
    if (next && !await confirmModal("Allow PowerShell and file writes without prompting, outside the Windows sandbox?", "Enable auto-approval?", "Enable", "Cancel")) return;
    cfg.yolo = next;
    if (next) cfg.sandbox = false;
    await api.saveConfig(cfg);
    await syncModelState();
    notify(next ? "Auto-approval on" : "Auto-approval off", next ? "error" : "info");
  } catch (e) {
    notify(String(e), "error");
  }
}

/// Same single source of truth for sandbox: getConfig → mutate → saveConfig,
/// so the settings checkbox (which fills from the same file) cannot drift.
async function toggleSandbox(arg: string): Promise<void> {
  try {
    if (protectedHost) throw new Error("Commands and writes are off in Protected mode.");
    const cfg = await api.getConfig();
    const next = arg === "on" ? true : arg === "off" ? false : !cfg.sandbox;
    if (next && !await api.sandboxAvailable()) throw new Error("Windows process containers are unavailable on this PC.");
    cfg.sandbox = next;
    if (next) cfg.yolo = false;
    await api.saveConfig(cfg);
    await syncModelState();
    notify(next ? "Windows sandbox on" : "Windows sandbox off");
  } catch (e) {
    notify(String(e), "error");
  }
}

function runSlash(cmd: string): void {
  const parts = cmd.trim().split(/\s+/);
  const c = parts[0];
  const arg = (parts[1] || "").toLowerCase();
  const plugin = pluginCommands[c];
  if (plugin) {
    plugin.run();
    return;
  }
  const show = (md: string) => {
    const t = addAssistantTurn();
    removeCaret(t);
    t.raw = md;
    renderInto(t.textEl, md);
  };
  switch (c) {
    case "/new":
      void newChat();
      break;
    case "/model":
      closePicker();
      openPicker();
      break;
    case "/settings":
      closePicker();
      void openSettings();
      break;
    case "/extensions":
      closePicker();
      void openSettings("extensions");
      break;
    case "/reload":
      void reloadExtensions();
      break;
    case "/yolo":
      void toggleYolo(arg);
      break;
    case "/sandbox":
      void toggleSandbox(arg);
      break;
    case "/help":
      show(HELP);
      break;
    default:
      show("Unknown command `" + c + "`. Try `/help`.");
      break;
  }
}

function sessionName(sid: string): string {
  return sessions.find((x) => x.id === sid)?.name || "chat";
}

async function doSend(steer = false): Promise<void> {
  const text = input.value.trim();
  if (!text || input.readOnly || composer.inert || pickerMenu.inert) return;

  // Slash commands are UI actions, not model input: they need no chat and are
  // never queued behind an in-flight run.
  if (text.startsWith("/")) {
    input.value = "";
    rememberDraft();
    autoGrow();
    updateInputState();
    closeSlash();
    runSlash(text);
    return;
  }

  if (!currentSession) {
    notify("No chat selected", "error");
    return;
  }
  const choice = selectedChoice();
  if (!choice) {
    if (catalog.length) openPicker();
    else void openSettings();
    return;
  }
  if (needsProtectedMode()) {
    void openSettings("run");
    return;
  }
  if (setupStep) {
    document.querySelector<HTMLButtonElement>("#chat-banner button")?.focus();
    return;
  }
  const sid = currentSession;
  const s = ui(sid);
  if (attachmentBlock(s)) {
    updateInputState();
    return;
  }
  if (s.images.length && choice.kind.startsWith("copilot")) {
    notify("Copilot accepts text only. Remove the images to send.", "error");
    return;
  }
  const message = { text, images: s.images.splice(0), target: s.draftTarget ?? destination(choice) };
  input.value = s.draft = "";
  s.draftTarget = undefined;
  renderAttachments();
  autoGrow();
  updateInputState();

  if (s.running) {
    if (s.queued) {
      s.queued.text += "\n\n" + text;
      s.queued.images.push(...message.images);
    } else s.queued = message;
    renderQueued();
    if (steer) await stopCurrent(true);
    return;
  }

  await startRun(sid, message);
}

/// Summarise old history when the *live context* is close to the model's
/// window. Deliberately a no-op most of the time: the old check compared a
/// lifetime token counter against a fixed number, so it fired constantly on
/// long-lived chats whose actual context was nowhere near full.
///
/// This is the *only* place compaction is triggered, which is what makes
/// switching to a smaller model safe: the budget on screen shrinks at once, but
/// nothing is summarised until the user actually sends a turn to that model.
async function maybeCompact(sid: string, target: api.Destination): Promise<void> {
  const s = ui(sid);
  // Re-read rather than trust the cache. This chat may have been moved to a
  // smaller model since its last run, and a queued chat is by definition not
  // the one on screen, so the visible chat's window is the wrong budget for it.
  const win = await refreshCtxWindow(sid);
  const used = s.ctxIn + s.liveIn;
  if (!win || used < win * COMPACT_AT) return;

  s.compacting = true;
  s.activityText = "Summarizing older messages…";
  if (sid === currentSession) {
    sbUpdate();
    renderActivity();
  }
  try {
    const r = await api.compactSession(sid, target);
    // The backend stops a compaction mid-summary when Stop is pressed during
    // its backoff wait. Treat that as the stop it was, not as a failure.
    if (r.stopped) s.stopping = true;
    if (r.compacted) {
      // The next run reports the real size; treat the window as reset until then.
      s.ctxIn = 0;
      s.contextEstimate = undefined;
      // Re-rendering history here would drop the user turn that startRun has
      // already put on screen but not yet persisted, so splice the marker in
      // ahead of it instead.
      if (sid === currentSession) {
        const pending = turns[turns.length - 1];
        if (pending) conv.insertBefore(compactionMark(), pending.el);
        else conv.appendChild(compactionMark());
      }
    }
  } catch (error) {
    throw new Error(`Could not summarize older messages. Nothing was sent to continue the chat. ${error}`);
  } finally {
    s.compacting = false;
    // Don't talk over a stop the user asked for while we were compacting.
    s.activityText = s.stopping ? "stopping…" : "thinking…";
    // A backoff during compaction ends with it; leaving it would strand a dead
    // countdown over the run that follows.
    s.retry = null;
    if (sid === currentSession) {
      sbUpdate();
      renderActivity();
    }
  }
}

/// Start a run against an explicit chat. Safe to call for a chat that is not
/// on screen (that's how a queued message is flushed).
async function startRun(sid: string, message: Outgoing): Promise<void> {
  const { text, images, target } = message;
  const s = ui(sid);
  const onScreen = sid === currentSession;

  s.liveText = "";
  s.liveReason = "";
  s.localAction = false;
  s.running = true;
  s.stopping = false;
  s.errored = false;
  s.startedAt = Date.now();
  s.activityText = "thinking…";
  s.activityStep = "";
  s.retry = null;
  chatState[sid] = "busy";

  if (onScreen) {
    addUserTurn(text);
    empty.classList.add("hidden");
    applyChatUI();
  }
  renderSessions();

  const meta = sessions.find((x) => x.id === sid);
  if (meta && /^(New task|Chat)/.test(meta.name)) {
    const nm = (text.length > 40 ? text.slice(0, 40) + "…" : text).trim();
    if (nm) {
      void api.renameSession(sid, nm).then(async () => {
        await refreshSessions();
        updateChatTitle();
        updateChatBanner();
      }).catch(e => notify(`Could not update the chat title: ${e}`, "error"));
    }
  }

  try {
    s.sending = true;
    const ctx = await expandAttachments(sid, text);
    const urls = images.map(a => a.url);
    s.liveIn = Math.floor((text.length + ctx.length) / 4);
    if (sid === currentSession) sbUpdate();
    if (!s.stopping) await maybeCompact(sid, target);
    // Stop pressed while we were still preparing (reading @files, checking the
    // context, compacting): there was no run to cancel, so honour it here
    // instead of starting the one the user just stopped.
    if (s.stopping) {
      abortBeforeStart(sid, message);
      return;
    }
    await api.sendText(sid, ctx ? text + "\n\n## Referenced files\n" + ctx : text, urls, target);
    // Stop landed while the send itself was in flight, before the backend had
    // registered the run. There is a flag to set now, so re-issue it.
    if (s.stopping) void api.cancelRun(sid).catch(e => stopFailed(sid, e));
  } catch (e) {
    unqueue(s);
    returnToDraft(s, message);
    s.running = false;
    s.stopping = false;
    s.startedAt = 0;
    s.liveIn = 0;
    s.errored = true;
    chatState[sid] = "error";
    renderSessions();
    if (sid === currentSession) {
      removeUnsentTurn(text);
      setError(String(e));
    }
    else notify("“" + sessionName(sid) + "”: " + String(e), "error");
  } finally {
    s.sending = false;
  }
}

const finishedRuns = new Set<string>();
api.onEngineEvent((ev) => {
  if (ev.runId) {
    if (finishedRuns.has(ev.runId)) return;
    if (ev.type === "done") {
      finishedRuns.add(ev.runId);
      if (finishedRuns.size > 64) finishedRuns.delete(finishedRuns.values().next().value!);
    }
  }
  dispatchToPlugins(ev);

  // Plugin tool calls carry a correlation id in `sid`, not a chat id.
  if (ev.type === "plugin_tool_call") {
    const fn = pluginReg.get(ev.name);
    if (!fn) {
      void api.pluginToolResult(ev.sid, false, "unknown plugin tool: " + ev.name);
      return;
    }
    let args: Record<string, unknown> = {};
    try { args = JSON.parse(ev.arguments); } catch { /* ignore */ }
    void (async () => {
      try {
        const out = await fn(args);
        void api.pluginToolResult(ev.sid, true, typeof out === "string" ? out : JSON.stringify(out));
      } catch (e) {
        void api.pluginToolResult(ev.sid, false, String(e));
      }
    })();
    return;
  }

  // A guard plugin gets to refuse a tool call before it runs.
  if (ev.type === "plugin_veto_request") {
    void answerVeto(ev);
    return;
  }

  const sid = (ev as unknown as { sid?: string }).sid || "";
  if (!sid) return;
  const chat = ui(sid);
  const onScreen = sid === currentSession;

  // Any sign of forward progress ends a backoff countdown — the wait is over
  // the moment the retried request starts answering (or finally gives up).
  if (ev.type !== "retry" && chat.retry) {
    chat.retry = null;
    // Repaint now rather than leaving a dead countdown on the strip: the
    // token/tool events that follow a successful retry don't touch it.
    if (onScreen) renderActivity();
  }

  // ---- bookkeeping: happens for every chat, on screen or not ----
  let sidebarDirty = false;
  switch (ev.type) {
    case "tool_result":
      if (ev.success && (ev.name === "powershell" || ev.name === "write_file")) chat.localAction = true;
      break;
    case "retry":
      // A backoff announced after the user pressed Stop is one we are about to
      // cut short; showing its countdown would bury the "stopping…" that says
      // the press landed.
      if (chat.stopping) break;
      // Held as a deadline; the activity strip counts it down every second.
      chat.retry = { until: Date.now() + (ev.delayMs || 0), attempt: ev.attempt, max: ev.max, reason: ev.reason };
      break;
    case "token":
      chat.liveText += ev.text;
      chat.liveOut += ev.text.length / 4;
      break;
    case "reasoning":
      chat.liveReason += ev.text;
      break;
    case "message_end":
      chat.liveText = "";
      chat.liveReason = "";
      break;
    case "activity":
      chat.activityText = ev.tool ? "running " + ev.tool : ev.phase === "thinking" ? "thinking…" : ev.phase;
      chat.activityStep = ev.step ? "step " + ev.step : "";
      break;
    case "approval_request":
      chat.approval = { id: ev.id, tool: ev.tool, preview: ev.preview || "" };
      sidebarDirty = true;
      if (!onScreen) notify("“" + sessionName(sid) + "” needs approval for " + ev.tool, "info");
      break;
    case "approval_close":
      if (chat.approval && chat.approval.id === ev.id) chat.approval = null;
      sidebarDirty = true;
      break;
    case "summary":
      chat.baseIn += ev.tokensIn || 0;
      chat.baseOut += ev.tokensOut || 0;
      if (ev.contextTokens) {
        chat.ctxIn = ev.contextTokens;
        chat.contextEstimate = undefined;
      } else if (!ev.error && (chat.liveIn || chat.liveOut)) {
        // Some endpoints omit usage. Estimate for display only, not compaction.
        chat.contextEstimate = (chat.contextEstimate ?? chat.ctxIn) + chat.liveIn + chat.liveOut;
      }
      chat.liveIn = 0;
      chat.liveOut = 0;
      if (typeof ev.cost === "number" && !isNaN(ev.cost)) {
        chat.costKnown = true;
        chat.money += ev.cost;
      }
      break;
    case "error":
      chat.errored = true;
      chat.running = false;
      chat.stopping = false;
      chat.retry = null;
      chat.startedAt = 0;
      chat.approval = null;
      chatState[sid] = "error";
      sidebarDirty = true;
      // A background chat used to fail with nothing but a dot in the sidebar.
      if (!onScreen) notify("“" + sessionName(sid) + "” failed — " + explainError(ev.message).title, "error");
      break;
    case "done":
      chat.running = false;
      chat.stopping = false;
      // A run that ends during a backoff leaves the deadline behind; the next
      // run would open under a countdown that expired minutes ago.
      chat.retry = null;
      chat.startedAt = 0;
      chat.activityText = "";
      chat.activityStep = "";
      chat.approval = null;
      chat.liveText = "";
      chat.liveReason = "";
      if (!chat.errored) chatState[sid] = "idle";
      sidebarDirty = true;
      break;
  }
  if (ev.type === "token" || ev.type === "tool_call" || ev.type === "reasoning") {
    if (!chat.running) chat.running = true;
    if (chatState[sid] !== "busy") {
      chatState[sid] = "busy";
      sidebarDirty = true;
    }
  }
  if (sidebarDirty) renderSessions();

  // ---- DOM: only for the chat currently on screen ----
  if (onScreen) {
    switch (ev.type) {
      case "token": {
        let t = lastTurn();
        if (!t || !t.hasCaret) t = addAssistantTurn();
        t.raw += ev.text;
        setText(t);
        if (usageDetails.matches(":popover-open")) sbUpdate();
        scrollBottom();
        break;
      }
      case "reasoning": {
        let t = lastTurn();
        if (!t || !t.hasCaret) t = addAssistantTurn();
        thinkBody(t).textContent += ev.text;
        thinkTouch(t);
        scrollBottom();
        break;
      }
      case "tool_call": {
        let t = lastTurn();
        if (!t || !t.hasCaret) t = addAssistantTurn();
        addToolCard(t, ev.id, ev.name, ev.arguments);
        break;
      }
      case "tool_result":
        resolveTool(ev.id, ev.success, ev.output);
        break;
      case "message_end": {
        const t = lastTurn();
        if (t && t.role === "assistant") {
          removeCaret(t);
          if (t.thinkEl) t.thinkEl.classList.remove("live");
          renderInto(t.textEl, t.raw);
        }
        break;
      }
      case "activity":
      case "retry":
        renderActivity();
        break;
      case "approval_request":
      case "approval_close":
        renderActivity();
        break;
      case "summary":
        sbUpdate();
        addSummaryCard(ev);
        break;
      case "done": {
        // Only ever re-render an assistant turn: a user turn's text element
        // *is* its body, so re-rendering one drops the error and summary cards
        // a failed run just put there.
        const t = lastTurn();
        if (t && t.role === "assistant") {
          removeCaret(t);
          renderInto(t.textEl, t.raw);
        }
        applyChatUI();
        break;
      }
      case "error":
        setError(ev.message);
        break;
    }
  }

  // ---- flush this chat's queued message once it's free ----
  if (ev.type === "done") {
    if (chat.errored) unqueue(chat);
    else flushQueued(sid);
    void refreshSessions().then(() => {
      if (sid === currentSession) updateChatBanner();
    }).catch(e => notify(`Could not refresh chat status: ${e}`, "error"));
  }
});

function flushQueued(sid: string): void {
  const s = ui(sid);
  if (!s.queued) return;
  const message = s.queued;
  s.queued = null;
  if (sid === currentSession) renderQueued();
  void startRun(sid, message);
}

// ---------- model picker (every enabled model, grouped by provider) ----------
const pickerMenu = document.getElementById("picker-menu") as HTMLElement;
const pickerInput = document.getElementById("picker-input") as HTMLInputElement;
const pickerList = document.getElementById("picker-list") as HTMLElement;

/** Levels to offer when a provider says a model reasons but not with which
 *  levels. The OpenAI-compatible set, which is what `reasoning_effort` means. */
const DEFAULT_EFFORTS = ["minimal", "low", "medium", "high"];

/** Levels to show for a model: the ones its provider named, or the standard
 *  set when it only said "this one reasons". */
function effortsFor(c: api.ModelChoice): string[] {
  const named = (c.reasoning_efforts || []).filter((e) => e.trim());
  return named.length ? named : DEFAULT_EFFORTS;
}

function renderReasoning(c: api.ModelChoice | undefined): void {
  effortSelect.replaceChildren();
  effortControl.hidden = !c || c.kind.startsWith("copilot") || c.reasoning === false || !!activeChat()?.route?.review;
  if (!c || effortControl.hidden) return;
  effortSelect.add(new Option("Auto", ""));
  const levels = new Set(effortsFor(c));
  if (c.reasoning_effort) levels.add(c.reasoning_effort);
  for (const level of levels) {
    const label = level === "xhigh" ? "Extra high" : level.charAt(0).toUpperCase() + level.slice(1);
    effortSelect.add(new Option(label, level));
  }
  effortSelect.value = c.reasoning_effort || "";
  effortSelect.title = `Reasoning effort for ${c.model}. Auto uses the service default.`;
}
effortSelect.onchange = () => {
  const choice = selectedChoice();
  if (choice && !effortSelect.disabled && !effortControl.hidden) void selectModel(choice, effortSelect.value);
};

const connectionLabels: Record<api.ProviderMode["kind"], string> = {
  direct: "OpenAI compatible", azure: "Azure", local: "Local",
  copilot: "GitHub Copilot", copilot_byok: "Copilot · My API",
};

function needsNewChat(c: api.ModelChoice): boolean {
  const saved = activeChat()?.route;
  if (saved?.review || isRunning()) return true;
  if (!turns.length && !cur().draftTarget) return false;
  if (!selectedChoice() || c.provider_id !== currentProviderId) return true;
  return c.model !== currentModel && (!!saved?.grant || c.kind.startsWith("copilot") || c.kind === "azure" || c.wire === "responses");
}

function renderPicker(): void {
  const q = pickerInput.value.trim().toLowerCase();
  // Matching the provider name too means "openai" finds that provider's whole
  // shelf, not just models that happen to spell it out in their id.
  const list = q
    ? catalog.filter(c => [c.model, c.provider_name, connectionLabels[c.kind]].some(value => value.toLowerCase().includes(q)))
    : catalog;
  pickerList.innerHTML = "";
  if (!list.length) {
    const e = document.createElement("div");
    e.className = "picker-empty";
    e.textContent = catalog.length
      ? "No matching models"
      : "Enable a connection and a model to start chatting.";
    pickerList.appendChild(e);
    return;
  }
  let group = "";
  const active = selectedChoice();
  for (const c of [...list].sort((a, b) => Number(a.kind.startsWith("copilot")) - Number(b.kind.startsWith("copilot")))) {
    if (c.provider_id !== group) {
      group = c.provider_id;
      const h = document.createElement("div");
      h.className = "picker-group";
      const label = connectionLabels[c.kind];
      h.textContent = c.provider_name === label ? label : `${label} · ${c.provider_name}`;
      const provider = providers.find(p => p.id === c.provider_id);
      const target = provider?.mode.account ? `@${provider.mode.account}` : provider?.base_url;
      if (target && target !== c.provider_name) {
        const detail = document.createElement("span");
        detail.textContent = target;
        h.append(detail);
      }
      pickerList.appendChild(h);
    }
    const it = document.createElement("button");
    it.type = "button";
    it.className = "picker-item mdl" + (active === c ? " active" : "");
    it.setAttribute("aria-pressed", String(active === c));
    const name = document.createElement("span");
    name.className = "mdl-name";
    name.textContent = c.model;
    it.append(name);
    it.title = `${c.provider_name} · ${c.model}`;
    const fresh = active !== c && needsNewChat(c);
    it.setAttribute("aria-label", `${c.provider_name}, ${c.model}${fresh ? ", start a new chat" : ""}`);
    if (fresh) {
      const note = document.createElement("span");
      note.className = "mdl-new";
      note.textContent = "Start new chat";
      it.append(note);
    }
    it.onclick = () => {
      if (c === selectedChoice()) {
        closePicker();
        modelPill.focus();
      } else if (fresh) {
        closePicker();
        void newChat(undefined, c);
      } else if (needsNewChat(c)) {
        renderPicker();
        pickerInput.focus();
      } else void selectModel(c);
    };
    pickerList.appendChild(it);
  }
}
function openPicker(): void {
  if (pickerMenu.inert) return;
  usageDetails.hidePopover();
  closeSlash();
  closeRowMenu();
  if (!catalog.length && !currentModel) {
    void openSettings();
    return;
  }
  pickerInput.value = "";
  renderPicker();
  pickerMenu.hidden = false;
  modelPill.setAttribute("aria-expanded", "true");
  pickerInput.focus();
}
function closePicker(): void {
  pickerMenu.hidden = true;
  modelPill.setAttribute("aria-expanded", "false");
}
/// Point the app at a model, optionally setting the reasoning level to ask it
/// for. `effort` is only written when passed, so plain model switching never
/// disturbs a level that was already dialled in.
async function selectModel(c: api.ModelChoice, effort?: string): Promise<void> {
  if (pickerMenu.inert) return;
  pickerMenu.inert = true;
  updateInputState();
  const sid = currentSession;
  let changed = false;
  try {
    const target = destination(c);
    const cfg = await api.getConfig();
    if (sid !== currentSession) return;
    if (effort !== undefined) {
      // Effort belongs to one model on one connection. Changing it must not
      // rebind this chat or change the default model for other chats.
      const p = (cfg.providers || []).find((x) => x.id === c.provider_id);
      if (c !== selectedChoice() || !p || p.mode.revision !== target.mode.revision || !p.models.includes(c.model)) {
        throw new Error("The connection changed. Choose a model again before setting reasoning effort.");
      }
      const meta = p.model_meta ?? {};
      const old = Object.hasOwn(meta, c.model) ? meta[c.model] : {};
      p.model_meta = { ...meta, [c.model]: { ...old, reasoning_effort: effort || null } };
    } else {
      if (sid) {
        await api.setSessionModel(sid, target);
        changed = true;
        if (ui(sid).draftTarget) ui(sid).draftTarget = target;
        if (sid !== currentSession) return;
        currentModel = c.model;
        currentProviderId = c.provider_id;
        await refreshSessions();
      }
      cfg.model = c.model;
      cfg.provider_id = c.provider_id;
    }
    await api.saveConfig(cfg);
    if (sid !== currentSession) return;
    await syncModelState();
  } catch (e) {
    renderDestination();
    notify(changed ? `Chat model changed, but the default could not be updated. ${e}` : String(e), "error");
  } finally {
    pickerMenu.inert = false;
    closePicker();
    updateInputState();
    if (sid === currentSession && !document.querySelector("dialog[open]")) {
      if (effort === undefined && !messageBox.hidden) input.focus();
      else if (document.activeElement === document.body) effortSelect.focus();
    }
  }
}
pickerInput.addEventListener("input", renderPicker);
modelPill.addEventListener("click", (e) => {
  e.stopPropagation();
  if (pickerMenu.hidden) openPicker();
  else closePicker();
});
document.getElementById("manage-connections")!.onclick = () => {
  closePicker();
  void openSettings();
};
function navigateResults(event: KeyboardEvent, search: HTMLInputElement, list: HTMLElement) {
  if (event.target instanceof HTMLSelectElement || event.isComposing || event.altKey || event.ctrlKey || event.metaKey) return;
  const items = Array.from(list.querySelectorAll<HTMLButtonElement>("button.picker-item"));
  if (!items.length) return;
  if (event.key === "Enter" && event.target === search) {
    event.preventDefault();
    items[0].click();
    return;
  }
  if (event.target !== search && (event.key === "Home" || event.key === "End")) {
    event.preventDefault();
    items[event.key === "Home" ? 0 : items.length - 1].focus();
    return;
  }
  if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
  event.preventDefault();
  const i = items.findIndex(item => item === event.target);
  const j = event.key === "ArrowDown" ? i + 1 : i === -1 ? items.length - 1 : i - 1;
  (items[j] ?? search).focus();
}
pickerMenu.onkeydown = ev => {
  if (ev.key === "Escape") {
    ev.preventDefault();
    closePicker();
    modelPill.focus();
  } else navigateResults(ev, pickerInput, pickerList);
};
document.getElementById("picker")!.addEventListener("focusout", ev => {
  if (ev.relatedTarget instanceof Node && !document.getElementById("picker")!.contains(ev.relatedTarget)) closePicker();
});
document.addEventListener("click", (e) => {
  const t = e.target as HTMLElement;
  if (!pickerMenu.hidden && !t.closest("#picker")) closePicker();
  if (!slashMenu.hidden && !t.closest("#composer")) closeSlash();
});

// ---------- image paste + run summary ----------
function restoreDraft(): void {
  input.value = cur().draft;
  closeSlash();
  renderAttachments();
  autoGrow();
  updateInputState();
}

function renderAttachments(): void {
  const attachments = cur().images;
  const box = document.getElementById("attachments") as HTMLElement;
  box.innerHTML = "";
  attachments.forEach((a, i) => {
    const t = document.createElement("div");
    t.className = "att";
    if (a.url) t.style.backgroundImage = `url(${a.url})`;
    else t.textContent = a.reading ? "Reading…" : "Failed";
    t.title = a.name;
    const x = document.createElement("button");
    x.className = "att-x";
    x.setAttribute("aria-label", `Remove ${a.name}`);
    x.textContent = "×";
    x.addEventListener("click", () => {
      attachments.splice(i, 1);
      a.reading?.abort();
      rememberDraft();
      renderAttachments();
      updateInputState();
    });
    t.appendChild(x);
    box.appendChild(t);
  });
  box.style.display = attachments.length ? "flex" : "none";
}

input.addEventListener("paste", (e: ClipboardEvent) => {
  const items = e.clipboardData?.items;
  if (!items || !currentSession || input.readOnly) return;
  for (const it of items) {
    if (it.kind !== "file" || !it.type.startsWith("image/")) continue;
    const file = it.getAsFile();
    if (!file) continue;
    e.preventDefault();
    if (selectedChoice()?.kind.startsWith("copilot")) {
      notify("This Copilot connection accepts text only.", "error");
      return;
    }
    const chat = cur();
    const reader = new FileReader();
    // Reserve the slot before reading. A fast Enter must not send only the
    // text and leave this image attached to a later message.
    const image: Attachment = { name: file.name || "Pasted image", url: "", reading: reader };
    chat.images.push(image);
    rememberDraft();
    renderAttachments();
    updateInputState();
    reader.onloadend = () => {
      if (!chat.images.includes(image)) return;
      image.reading = undefined;
      if (typeof reader.result === "string") image.url = reader.result;
      if (chat === cur()) {
        renderAttachments();
        updateInputState();
      }
    };
    reader.readAsDataURL(file);
  }
});

function addSummaryCard(s: { steps: number; tools: number; stopped: boolean; error: string | null }): void {
  const t = outputTurn();
  const source = selectedChoice();
  const bits: string[] = [`${s.steps} step${s.steps === 1 ? "" : "s"}`];
  if (source) bits.push(`${connectionLabels[source.kind]} · ${source.provider_name}`);
  if (s.tools) bits.push(`${s.tools} tool call${s.tools === 1 ? "" : "s"}`);
  const div = document.createElement("div");
  div.className = "summary" + (s.error ? " err" : "");
  // The error itself is already shown as a card by the `error` event; repeating
  // the raw provider payload here is what made failures look like a wall of JSON.
  div.textContent = s.error
    ? `failed — ${bits.join(" · ")}`
    : `${s.stopped ? "stopped" : "done"} — ${bits.join(" · ")}`;
  const meta = sessions.find(item => item.id === currentSession);
  if (!s.error && !s.stopped && source && !meta?.route?.review && !meta?.route?.grant
    && !activeProject()?.scratch && providers.find(p => p.id === source.provider_id)?.mode.auth === "key") {
    const others = catalog.filter(c => (c.provider_id !== source.provider_id || c.model !== source.model)
      && providers.find(p => p.id === c.provider_id)?.mode.auth === "key");
    if (others.length) {
      const sid = currentSession;
      const review = document.createElement("button");
      review.type = "button";
      review.className = "revert-btn";
      review.textContent = "Review with…";
      review.onclick = () => void reviewChanges(sid, others, providers, async id => {
        await refreshSessions();
        await loadSession(id);
      }).catch(e => notify(String(e), "error"));
      div.append(review);
    }
  }
  if (!s.error && cur().localAction && !meta?.route?.review && !meta?.route?.grant && !protectedHost) {
    const sid = currentSession;
    const rv = document.createElement("button");
    rv.className = "revert-btn";
    rv.textContent = "Discard unstaged changes…";
    rv.title = "All unstaged edits to tracked files, including edits outside this run";
    rv.addEventListener("click", () => {
      void (async () => {
        rv.disabled = true;
        rv.textContent = "Waiting for confirmation…";
        const ok = await api.workspaceRevert(sid);
        rv.textContent = ok ? "Unstaged changes discarded" : "Discard unstaged changes…";
        rv.disabled = ok;
        if (!ok) notify("Could not restore working files.", "error");
      })().catch(e => {
        rv.disabled = false;
        rv.textContent = "Discard unstaged changes…";
        notify(String(e), "error");
      });
    });
    div.appendChild(rv);
  }
  t.body.appendChild(div);
  scrollBottom();
}

// ---------- projects + sessions (left sidebar) ----------
/// Name of the built-in bucket for work that belongs to no project. Chats there
/// run in a scratch folder, not in whatever project was opened last.
const sidebar = document.getElementById("sidebar") as HTMLElement;
const sessList = document.getElementById("sess-list") as HTMLElement;
const projAdd = document.getElementById("proj-add") as HTMLButtonElement;
const pinBtn = document.getElementById("sess-pin") as HTMLButtonElement;
let projects: api.ProjectMeta[] = [];
let currentProject = "";
let sessions: api.SessionMetaItem[] = [];
let currentSession = "";
/// Chats already announced with `chat_open`. A plugin should hear "this chat
/// appeared" once, not again every time you switch back to it.
const seenChats = new Set<string>();
const chatState: Record<string, string> = {};
const openProjs = new Set<string>();

async function pickFolder(): Promise<string | null> {
  if (!api.isTauri) throw new Error("Open e for Windows to choose a project folder.");
  const { open } = await import("@tauri-apps/plugin-dialog");
  const r: unknown = await open({ directory: true, multiple: false, title: "Choose project folder" });
  return typeof r === "string" ? r : null;
}
let pinned = localStorage.getItem("e:pin") === "1";
const narrow = matchMedia("(max-width: 900px)");

function setSidebar(open: boolean) {
  sidebar.inert = !open;
  sidebar.classList.toggle("open", open);
  sideToggle.setAttribute("aria-expanded", String(open));
  pinBtn.setAttribute("aria-pressed", String(pinned));
  pinBtn.textContent = narrow.matches ? "Close" : pinned ? "Unpin" : "Pin";
  pinBtn.title = `${pinBtn.textContent} sidebar`;
  if (!document.getElementById("rightpane")!.hidden) applyPaneWidth(paneWidth);
}
setSidebar(pinned && !narrow.matches);
narrow.addEventListener("change", () => setSidebar(pinned && !narrow.matches));

function addStaticAssistant(content: string, reasoning = ""): Turn {
  const el = document.createElement("div");
  el.className = "turn assistant";
  el.innerHTML = `<div class="role">e</div><div class="body assistant"><div class="text"></div></div>`;
  const textEl = el.querySelector(".text") as HTMLElement;
  const bodyEl = el.querySelector(".body") as HTMLElement;
  renderInto(textEl, content);
  conv.appendChild(el);
  const t: Turn = { el, body: bodyEl, textEl, role: "assistant", raw: content, hasCaret: false, tools: new Map() };
  attachTurnCopy(el, "reply", () => t.raw);
  if (reasoning) {
    // Persisted thinking starts collapsed; live reasoning appends into it.
    thinkBody(t).textContent = reasoning;
    thinkTouch(t);
    t.thinkEl?.classList.remove("live");
  }
  turns.push(t);
  return t;
}

function updateChatTitle(): void {
  const p = activeProject();
  const s = activeChat();
  const project = s?.detached ? "Detached" : p?.scratch ? "" : p?.name;
  chatTitle.title = chatTitle.textContent = [project, s?.name].filter(Boolean).join(" / ");
}

function updateChatBanner(): void {
  const banner = document.getElementById("chat-banner")!;
  const chat = activeChat();
  const choice = selectedChoice();
  banner.replaceChildren();
  function show(message: string, label: string, action: () => void) {
    const b = document.createElement("button");
    b.className = "text-btn";
    b.textContent = label;
    b.onclick = action;
    banner.append(message, b);
  }
  if (chat?.route?.review) {
    const link = chat.route.review;
    const state = cur().reviewCurrent;
    const note = state == null ? "Read-only review" : state ? "Matched when opened" : "Out of date or source unavailable";
    const source = sessions.find(s => s.id === link.source);
    if (source) show(`Review of ${link.head.slice(0, 10)} · ${note}`, "Back to source", () => void loadSession(link.source));
    else banner.textContent = "Read-only review · Source unavailable";
  } else if (needsProtectedMode()) {
    show(restartNeeded ? "Restart e to turn on Protected mode." : "This chat needs Protected mode.", "Run settings", () => void openSettings("run"));
  } else if (choice && setupStep) {
    const { message, action } = setupStep;
    switch (action) {
      case "folder": show(message, "Open folder…", () => void openFolder()); break;
      case "access": show(message, "Project access", () => void openSettings("access")); break;
      case "tools": show(message, "Agent tools", () => void openSettings("tools")); break;
      case "connection": show(message, "Setup details", () => void openSettings("connections", undefined, choice.provider_id)); break;
      case "new": show(message, "New chat", () => void newChat()); break;
      case "retry": show(message, "Check again", renderDestination); break;
      default: banner.textContent = message;
    }
  } else if (!choice && turns.length && !isRunning()) {
    show("This chat has no usable connection. Its history hasn’t moved.", "Manage connections", () => void openSettings());
  }
  banner.hidden = !banner.childNodes.length;
}

/// Seed context size for a chat we have never run in this app session. The
/// provider's real count replaces this after the first run; without it a large
/// restored history would sail past the window before we ever measured it.
function seedContextEstimate(sid: string, estimate: number): void {
  const s = ui(sid);
  if (!s.ctxIn && estimate > 0) {
    s.ctxIn = estimate;
    s.contextEstimate = estimate;
  }
}

function renderHistory(messages: { role: string; content: string; reasoning?: string; error?: string }[]): void {
  conv.innerHTML = "";
  turns = [];
  for (const m of messages) {
    if (m.role === "compaction") conv.appendChild(compactionMark());
    else if (m.role === "user" && m.content) addUserTurn(m.content);
    else if (m.role === "assistant" && (m.content || m.reasoning || m.error)) {
      const t = addStaticAssistant(m.content, m.reasoning || "");
      // Failures are part of the transcript, so a chat that died stays
      // explained after a switch or restart instead of just showing a red dot.
      if (m.error) t.body.appendChild(errorCard(m.error));
    }
  }
  updateEmpty();
  scrollBottom();
}

/// Row overflow menu (the `⋯` on projects and chats). Lives in `body` because
/// the sidebar's list scrolls with `overflow` set, which would clip a menu
/// anchored inside a row.
type RowMenuItem = { label: string; danger?: boolean; run: () => void };
let rowMenu: HTMLElement | null = null;
let rowMenuOwner: HTMLElement | null = null;

function closeRowMenu(): void {
  rowMenu?.remove();
  rowMenu = null;
  rowMenuOwner?.classList.remove("menu-open");
  rowMenuOwner = null;
}

function openRowMenu(anchor: HTMLElement, owner: HTMLElement, items: RowMenuItem[]): void {
  closeRowMenu();
  const menu = document.createElement("div");
  menu.className = "row-menu";
  menu.onkeydown = ev => {
    const buttons = Array.from(menu.querySelectorAll("button"));
    const i = buttons.findIndex(button => button === ev.target);
    if (i < 0 || !["ArrowUp", "ArrowDown", "Home", "End"].includes(ev.key)) return;
    ev.preventDefault();
    const index = ev.key === "Home" ? 0 : ev.key === "End" ? buttons.length - 1
      : (i + (ev.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
    buttons[index].focus();
  };
  for (const it of items) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "row-menu-item" + (it.danger ? " danger" : "");
    b.textContent = it.label;
    b.addEventListener("click", (e) => {
      e.stopPropagation();
      anchor.focus({ preventScroll: true });
      closeRowMenu();
      it.run();
    });
    menu.appendChild(b);
  }
  document.body.appendChild(menu);
  rowMenu = menu;
  rowMenuOwner = owner;
  owner.classList.add("menu-open");
  // Right-align under the button, then flip up / pull inside the viewport so a
  // row near the bottom of the list doesn't push the menu off screen.
  const r = anchor.getBoundingClientRect();
  const w = menu.offsetWidth;
  const h = menu.offsetHeight;
  menu.style.left = Math.max(8, Math.min(r.right - w, window.innerWidth - w - 8)) + "px";
  menu.style.top = (r.bottom + 4 + h > window.innerHeight ? Math.max(8, r.top - 4 - h) : r.bottom + 4) + "px";
  menu.querySelector("button")?.focus();
}

document.addEventListener("click", (e) => {
  if (rowMenu && !(e.target as HTMLElement).closest(".row-menu")) closeRowMenu();
});
// Capture, so Escape dismisses the menu instead of reaching the composer and
// stopping the run behind it.
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && rowMenu) {
    e.preventDefault();
    e.stopPropagation();
    rowMenuOwner?.querySelector<HTMLButtonElement>(".more")?.focus();
    closeRowMenu();
  }
}, true);
window.addEventListener("resize", closeRowMenu);
sessList.addEventListener("scroll", closeRowMenu);

function renderSessions(): void {
  const focused = document.activeElement instanceof HTMLElement && sessList.contains(document.activeElement)
    ? document.activeElement.dataset.control : undefined;
  const pending = sessions.filter(s => s.id !== currentSession && ui(s.id).approval);
  waitingChat.hidden = !pending.length;
  waitingChat.textContent = `${pending.length} other ${pending.length === 1 ? "chat needs" : "chats need"} approval`;
  waitingChat.title = pending.map(s => s.name).join("\n");
  waitingChat.onclick = () => { if (pending[0]) void loadSession(pending[0].id); };
  closeRowMenu();
  sessList.innerHTML = "";
  projects.forEach((p) => {
    const open = openProjs.has(p.id);
    const row = document.createElement("div");
    row.className = "sess-item proj-folder" + (p.id === currentProject ? " active" : "");
    const lab = document.createElement("button");
    lab.className = "sess-label";
    lab.dataset.control = `project:${p.id}`;
    lab.textContent = (open ? "▾ " : "▸ ") + (p.name || p.id);
    lab.setAttribute("aria-expanded", String(open));
    const padd = document.createElement("button");
    padd.className = "sess-act add";
    padd.dataset.control = `new:${p.id}`;
    padd.textContent = "+";
    padd.title = `New chat in ${p.name}`;
    padd.setAttribute("aria-label", padd.title);
    const pmore = document.createElement("button");
    pmore.className = "sess-act more";
    pmore.dataset.control = `project-menu:${p.id}`;
    pmore.textContent = "⋯";
    pmore.title = `More actions for ${p.name}`;
    pmore.setAttribute("aria-label", pmore.title);
    row.append(lab, padd, pmore);
    padd.addEventListener("click", (e) => {
      e.stopPropagation();
      void newChat(p.id);
    });
    pmore.addEventListener("click", (e) => {
      e.stopPropagation();
      openRowMenu(pmore, row, [
        { label: "Edit project…", run: () => openRenameModal(p.id, p.name || p.id, p.workspace || "") },
        // Chats orphaned by any other deletion fall back to the scratch project,
        // so it gets no Close entry at all rather than one that quietly fails.
        ...(p.scratch
          ? []
          : [{
              label: "Close project…",
              danger: true,
              run: () => void (async () => {
                if (!(await confirmModal("Its chats stay on this PC and keep their original working folders.", `Close ${p.name}?`, "Close project", "Cancel"))) return;
                if (!await api.projectRemove(p.id)) throw new Error("The project could not be closed. Check the project list.");
                await refreshSessions();
                if (currentSession) await loadSession(currentSession);
              })().catch(e => notify(String(e), "error")),
            }]),
      ]);
    });
    lab.addEventListener("click", () => {
      if (open) openProjs.delete(p.id);
      else openProjs.add(p.id);
      renderSessions();
    });
    sessList.appendChild(row);
    if (!open) return;
    sessions
      .filter((s) => s.project === p.id)
      .forEach((s) => {
        const c = document.createElement("div");
        c.className = "sess-item sub" + (s.id === currentSession ? " active" : "");
        const st = ui(s.id).approval ? "awaiting" : chatState[s.id] || s.state || "idle";
        const dot = document.createElement("span");
        dot.className = "sess-dot " + st;
        dot.title = st;
        const label = document.createElement("button");
        label.className = "sess-label";
        label.dataset.control = `chat:${s.id}`;
        label.textContent = st === "awaiting" ? `Approval: ${s.name}` : s.name;
        if (s.id === currentSession) label.setAttribute("aria-current", "true");
        // A detached chat sits under this project but runs somewhere else, so
        // say where rather than letting the folder it is filed under imply it.
        label.title = s.detached
          ? `Open: ${s.name}\nRuns in ${s.workspace} — not this project's folder (its original project was deleted).`
          : "Open: " + s.name;
        const more = document.createElement("button");
        more.className = "sess-act more";
        more.dataset.control = `chat-menu:${s.id}`;
        more.textContent = "⋯";
        more.title = `More actions for ${s.name}`;
        more.setAttribute("aria-label", more.title);
        c.append(dot, label, more);
        label.addEventListener("click", () => void loadSession(s.id));
        more.addEventListener("click", (e) => {
          e.stopPropagation();
          openRowMenu(more, c, [
            { label: "Rename", run: () => openChatRename(s.id, s.name) },
            { label: "Fork", run: () => void (async () => {
              const fork = await api.forkSession(s.id);
              await refreshSessions();
              await loadSession(fork.id);
            })().catch(e => notify(String(e), "error")) },
            {
              label: "Delete chat…",
              danger: true,
              run: () => void (async () => {
                if (ui(s.id).running || ui(s.id).sending) {
                  notify("Stop this chat before deleting it.", "error");
                  return;
                }
                const worktree = s.managed_worktree ? s.workspace : undefined;
                const cleanup = worktree
                  ? `Delete this chat’s history and its working copy, including uncommitted changes?\n\n${worktree}`
                  : "This permanently deletes this chat’s history. Project files are kept.";
                if (!await confirmModal(cleanup, `Delete “${s.name}”?`, worktree ? "Delete chat and working copy" : "Delete chat", "Cancel")) return;
                const wasCurrent = s.id === currentSession;
                await api.deleteSession(s.id, worktree);
                for (const image of ui(s.id).images.splice(0)) image.reading?.abort();
                chatUI.delete(s.id);
                delete chatState[s.id];
                // A chat's terminals must not outlive it: the shells would keep
                // running against a project folder nothing on screen refers to.
                closePaneTabsFor(s.id);
                await refreshSessions();
                if (wasCurrent && currentSession) await loadSession(currentSession);
                else if (wasCurrent) {
                  restoreDraft();
                  renderHistory([]);
                  updateChatTitle();
                  applyChatUI();
                }
              })().catch(async e => {
                notify(String(e), "error");
                await refreshSessions().catch(err => notify(`Could not reload chats: ${err}`, "error"));
              }),
            },
          ]);
        });
        sessList.appendChild(c);
      });
  });
  if (focused) Array.from(sessList.querySelectorAll("button"))
    .find(item => item.dataset.control === focused)?.focus({ preventScroll: true });
}

async function refreshSessions(): Promise<void> {
  const request = ++sessionRefresh;
  const [r, pr] = await Promise.all([api.listSessions(), api.listProjects()]);
  if (request !== sessionRefresh) return;
  sessions = r.sessions;
  const previous = currentSession;
  if (!sessions.some(s => s.id === previous)) currentSession = r.current;
  projects = pr.projects;
  currentProject = activeChat()?.project || pr.current;
  if (currentProject && (previous !== currentSession || !openProjs.size && !previous)) openProjs.add(currentProject);
  // This is the other place the visible chat can change (boot, or a chat being
  // deleted out from under the current one), so the pane has to follow it here
  // as well as in `loadSession` — otherwise the tab strip keeps showing the
  // previous chat's tabs.
  if (previous !== currentSession) {
    restoreDraft();
    renderPaneTabs();
    notifyPaneShown();
    if (currentSession) emitChatEvent({ type: "chat_switch", sid: currentSession, previous });
  }
  if (currentSession && !seenChats.has(currentSession)) {
    seenChats.add(currentSession);
    emitChatEvent({ type: "chat_open", sid: currentSession });
  }

  // The backend is the source of truth for "is this chat running". Persisted
  // `state` in the index can be stale (e.g. app killed mid-run), which used to
  // leave chats showing a spinner forever.
  const live = new Set(r.running);
  for (const s of sessions) {
    const u = ui(s.id);
    // Pending means a worktree is still owed, not that Git is running now. The
    // backend event is the source of truth for visible provisioning progress.
    if (!s.worktree_pending) {
      u.worktree = null;
    }
    if (u.sending) continue; // send in flight, not registered yet
    u.running = live.has(s.id);
    if (!u.running && u.startedAt) {
      u.startedAt = 0;
      u.activityText = "";
      u.activityStep = "";
      u.retry = null;
      u.approval = null;
    }
    // A chat that died in a previous app session has its failure persisted but
    // no in-memory flag, so adopt the stored state — otherwise a restart makes
    // every past failure look like a clean idle chat.
    if (!u.running && s.state === "error") u.errored = true;
    chatState[s.id] = u.running ? "busy" : u.errored ? "error" : "idle";
  }
  // Drop UI state for chats that no longer exist.
  const alive = new Set(sessions.map((s) => s.id));
  for (const id of [...chatUI.keys()]) if (!alive.has(id)) chatUI.delete(id);

  renderSessions();
  if (currentSession) renderActivity();
  updateChatTitle();
  await updateWorkspaceLabel();
}

/// The working folder belongs to this chat, not the last project expanded.
async function updateWorkspaceLabel(): Promise<void> {
  const chat = activeChat();
  const ws = activeWorkspace();
  const scratch = !!activeProject()?.scratch && !chat?.detached;
  const label = chat?.managed_worktree ? "Worktree" : chat?.detached ? "Detached" : "";
  sbWs.textContent = scratch || !ws ? "Open folder…" : [label, ws].filter(Boolean).join(" · ");
  sbWs.title = scratch ? "Open a project folder" : ws;
  sbWs.onclick = () => {
    if (scratch || !ws) void openFolder();
    else if (sidebar.inert) openSessions();
    else setSidebar(false);
  };
  sbWs.classList.remove("missing");
  const ok = !ws || scratch || await api.pathIsDir(ws);
  if (chat !== activeChat() || ws !== activeWorkspace()) return;
  sbWs.classList.toggle("missing", !ok && !scratch);
  if (!ok) {
    sbWs.textContent = `Folder not found · ${ws}`;
    sbWs.title = `Folder not found: ${ws}. Choose Edit project in the project menu to change it.`;
  }
}

let sessionRefresh = 0;
let loadingSession = 0;
let creatingChat = false;
async function newChat(project = activeProject()?.id, choice = selectedChoice()): Promise<void> {
  if (creatingChat) return;
  if (!api.isTauri) {
    notify("Open e for Windows to create a chat.", "error");
    return;
  }
  creatingChat = true;
  try {
    const meta = await api.newSession("", undefined, choice?.model, choice?.provider_id, project);
    await refreshSessions();
    await loadSession(meta.id);
  } catch (e) {
    notify("Could not start a chat: " + String(e), "error");
  } finally {
    creatingChat = false;
  }
}

async function loadSession(id: string): Promise<void> {
  const request = ++loadingSession;
  ++sessionRefresh;
  composer.inert = true;
  closePicker();
  usageDetails.hidePopover();
  try {
    const g = await api.getSession(id);
    if (request !== loadingSession) return;
    if (!await api.switchSession(id)) throw new Error("Chat no longer available.");
    if (request !== loadingSession) return;
    await showSession(id, g);
  } catch (e) {
    if (request !== loadingSession) return;
    notify(`Could not open chat: ${e}`, "error");
    restoreDraft();
  } finally {
    if (request === loadingSession) {
      composer.inert = false;
      if (!messageBox.hidden && !input.readOnly && !document.querySelector("dialog[open]")) input.focus();
    }
  }
}

async function showSession(id: string, g: Awaited<ReturnType<typeof api.getSession>>): Promise<void> {
  const project = sessions.find(x => x.id === id)?.project;
  if (project) openProjs.add(project);
  const previous = currentSession;
  currentSession = id;
  if (project) currentProject = project;
  updateChatTitle();
  const folder = updateWorkspaceLabel();
  // The pane belongs to the chat, so it has to swap before anything else can
  // render against it — a tab left from the previous chat is a terminal
  // pointing at the previous project's folder.
  renderPaneTabs();
  notifyPaneShown();
  if (previous !== id) emitChatEvent({ type: "chat_switch", sid: id, previous });
  if (!seenChats.has(id)) {
    seenChats.add(id);
    emitChatEvent({ type: "chat_open", sid: id });
  }
  renderHistory(g.messages);
  seedContextEstimate(id, g.context_estimate);

  // Trust the backend about whether this chat is actually running; the UI's own
  // flag can be stale if a run finished while we were looking elsewhere.
  const s = ui(id);
  s.reviewCurrent = g.review_current;
  s.running = s.sending || !!g.running;
  if (!s.running && !s.approval) {
    s.startedAt = 0;
    s.activityText = "";
    s.activityStep = "";
    s.retry = null;
    s.liveText = "";
    s.liveReason = "";
    s.approval = null;
  } else if (s.liveText || s.liveReason) {
    // Re-attach the in-flight message so switching away mid-run loses nothing.
    const t = addAssistantTurn();
    if (s.liveReason) {
      thinkBody(t).textContent = s.liveReason;
      thinkTouch(t);
    }
    t.raw = s.liveText;
    setText(t);
    scrollBottom();
  }
  chatState[id] = s.running ? "busy" : chatState[id] === "error" || s.errored ? "error" : "idle";
  restoreDraft();
  await Promise.all([applySessionModel(g.model, g.provider), folder]);
  if (currentSession !== id) return;
  closeSessions();
  await refreshSessions();
  if (currentSession !== id) return;
  applyChatUI();
  updateChatTitle();
}

function openSessions(): void {
  setSidebar(true);
  void refreshSessions().catch(e => notify(String(e), "error"));
}
function closeSessions(): void {
  if (!pinned || narrow.matches) setSidebar(false);
}

sideToggle.addEventListener("click", (e) => {
  e.stopPropagation();
  if (sidebar.inert) {
    openSessions();
    if (!e.detail) document.getElementById("sess-search")!.focus();
  } else setSidebar(false);
});
pinBtn.addEventListener("click", () => {
  if (narrow.matches) {
    setSidebar(false);
    sideToggle.focus();
    return;
  }
  pinned = !pinned;
  localStorage.setItem("e:pin", pinned ? "1" : "0");
  setSidebar(true);
});
document.addEventListener("pointerdown", ev => {
  if (!(ev.target as HTMLElement).closest("#sidebar, #mark, #sb-ws, .row-menu, dialog")) closeSessions();
});
sidebar.onkeydown = ev => {
  if (ev.key === "Escape") {
    setSidebar(false);
    sideToggle.focus();
  }
};
projAdd.addEventListener("click", () => openProjModal());
document.getElementById("btn-search")!.onclick = document.getElementById("sess-search")!.onclick = () => toggleKpal(true);

// ---------- slash command popup ----------
type SlashCmd = { name: string; desc: string };

const BUILTIN_SLASH: SlashCmd[] = [
  { name: "/new", desc: "New chat · Ctrl+N" },
  { name: "/model", desc: "Choose model · Ctrl+M" },
  { name: "/settings", desc: "Open settings · Ctrl+," },
  { name: "/extensions", desc: "plugins, skills and MCP servers" },
  { name: "/reload", desc: "re-read plugins, skills and MCP servers" },
  { name: "/yolo", desc: "toggle auto-approval of risky tools" },
  { name: "/sandbox", desc: "Toggle the Windows sandbox" },
  { name: "/help", desc: "list commands" },
];

function slashCommands(): SlashCmd[] {
  const plugins = Object.entries(pluginCommands).map(([name, c]) => ({ name, desc: c.desc }));
  return [...BUILTIN_SLASH, ...plugins];
}

const slashMenu = document.createElement("div");
slashMenu.className = "picker-menu";
slashMenu.id = "slash-menu";
slashMenu.hidden = true;
slashMenu.innerHTML = `<div class="picker-list" id="slash-list"></div>`;
(document.getElementById("composer") as HTMLElement).appendChild(slashMenu);
const slashList = slashMenu.querySelector("#slash-list") as HTMLElement;
let slashMatches: SlashCmd[] = [];
let slashSel = 0;

function closeSlash(): void {
  slashMenu.hidden = true;
  slashMatches = [];
  slashSel = 0;
}

function renderSlash(): void {
  slashList.innerHTML = "";
  slashMatches.forEach((c, i) => {
    const it = document.createElement("div");
    it.className = "picker-item" + (i === slashSel ? " active" : "");
    const name = document.createElement("span");
    name.className = "slash-name";
    name.textContent = c.name;
    const desc = document.createElement("span");
    desc.className = "slash-desc";
    desc.textContent = c.desc;
    it.append(name, desc);
    it.addEventListener("mouseenter", () => {
      slashSel = i;
      renderSlash();
    });
    it.addEventListener("click", () => pickSlash());
    slashList.appendChild(it);
  });
  slashList.children[slashSel]?.scrollIntoView({ block: "nearest" });
}

/// The popup only lives while the input is a bare command token — as soon as an
/// argument or ordinary prose is typed it gets out of the way.
function refreshSlash(): void {
  const m = /^\/(\S*)$/.exec(input.value);
  if (!m) {
    closeSlash();
    return;
  }
  const q = "/" + m[1].toLowerCase();
  slashMatches = slashCommands().filter((c) => c.name.toLowerCase().startsWith(q));
  if (!slashMatches.length) {
    closeSlash();
    return;
  }
  slashSel = Math.min(slashSel, slashMatches.length - 1);
  slashMenu.hidden = false;
  renderSlash();
}

function moveSlash(delta: number): void {
  const n = slashMatches.length;
  slashSel = (slashSel + delta + n) % n;
  renderSlash();
}

function completeSlash(): void {
  const c = slashMatches[slashSel];
  if (!c) return;
  input.value = c.name;
  rememberDraft();
  closeSlash();
  autoGrow();
  updateInputState();
}

function pickSlash(): void {
  const c = slashMatches[slashSel];
  if (!c) return;
  input.value = "";
  rememberDraft();
  closeSlash();
  autoGrow();
  updateInputState();
  runSlash(c.name);
}

// ---------- input wiring ----------
input.addEventListener("input", () => {
  rememberDraft();
  autoGrow();
  updateInputState();
  refreshSlash();
});
input.addEventListener("keydown", (e) => {
  if (e.isComposing) return;
  // The popup claims its keys first: otherwise Enter would send the raw "/text"
  // as a message and Escape would cancel the run instead of closing the list.
  if (!slashMenu.hidden) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      moveSlash(e.key === "ArrowDown" ? 1 : -1);
      return;
    }
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      pickSlash();
      return;
    }
    if (e.key === "Tab" || e.key === " ") {
      e.preventDefault();
      completeSlash();
      return;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      closeSlash();
      return;
    }
  }
  // Ctrl+Enter = steer: stop the current run, then send this text to the same
  // chat as soon as it winds down.
  if (e.key === "Enter" && e.ctrlKey && isRunning()) {
    e.preventDefault();
    void doSend(true);
    return;
  }
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    void doSend();
    return;
  }
  if (e.key === "Escape" && isRunning()) {
    e.preventDefault();
    void stopCurrent();
  }
});

function stopFailed(sid: string, error: unknown) {
  const s = ui(sid);
  s.stopping = false;
  unqueue(s);
  s.activityText = "Could not stop. Try again.";
  if (currentSession === sid) applyChatUI();
  notify(`Could not stop “${sessionName(sid)}”: ${error}`, "error");
}

async function stopCurrent(steer = false): Promise<void> {
  if (!currentSession) return;
  const sid = currentSession;
  const s = ui(sid);
  if (!s.running) return;
  if (!steer) unqueue(s);
  if (s.stopping) return;
  if (s.approval) {
    // A run parked on an approval prompt is waiting on the user, not the model.
    resolveApproval(false);
  }
  // Record the intent first: the run may not have reached the backend yet, and
  // this is what stops `startRun` handing it over after the fact.
  s.stopping = true;
  s.activityText = "stopping…";
  s.activityStep = "";
  // Drop any backoff countdown. It is recomputed on every tick and takes
  // priority over the activity text, so leaving it up means a press during a
  // retry wait shows nothing at all — the button looks broken while it works.
  s.retry = null;
  renderActivity();
  updateInputState();
  let ok: boolean;
  try {
    ok = await api.cancelRun(sid);
  } catch (e) {
    stopFailed(sid, e);
    return;
  }
  if (ok || s.sending || !s.stopping) return;
  // Backend has no run for this chat and none is on its way: our flag was stale.
  s.stopping = false;
  s.running = false;
  s.startedAt = 0;
  chatState[sid] = "idle";
  unqueue(s);
  renderSessions();
  if (sid === currentSession) applyChatUI();
}

/// Undo a run the user stopped before the backend ever accepted it. No `done`
/// event is coming for a run that never started, so everything that event would
/// have settled has to be settled here.
function abortBeforeStart(sid: string, message: Outgoing): void {
  const s = ui(sid);
  s.stopping = false;
  s.running = false;
  s.startedAt = 0;
  s.activityText = "";
  s.activityStep = "";
  s.retry = null;
  s.liveIn = 0;
  chatState[sid] = "idle";
  renderSessions();

  if (sid === currentSession) removeUnsentTurn(message.text);
  if (s.queued) flushQueued(sid);
  else {
    returnToDraft(s, message);
    if (sid === currentSession) applyChatUI();
  }
}

function removeUnsentTurn(text: string) {
  const t = lastTurn();
  if (t?.role === "user" && t.raw === text) {
    t.el.remove();
    turns.pop();
  }
}

sendBtn.addEventListener("click", () => {
  if (isRunning()) void stopCurrent();
  else void doSend();
});
document.getElementById("btn-new")!.onclick = () => void newChat();

// ---------- settings ----------
type SettingsPage = "connections" | "tools" | "access" | "run" | "extensions";
const sections: [SettingsPage, string][] = [
  ["connections", "Connections"], ["tools", "Agent tools"], ["access", "Project access"],
  ["run", "Run settings"], ["extensions", "Extensions"],
];
const overlay = document.createElement("dialog");
overlay.className = "settings modal";
overlay.setAttribute("aria-labelledby", "settings-title");
overlay.innerHTML = `
  <header><h1 id="settings-title">Settings</h1><button class="icon-btn" id="cfg-close" aria-label="Close settings" title="Close settings (Esc)">×</button></header>
  <div class="settings-layout">
    <nav aria-label="Settings"></nav>
    <section id="settings-body" aria-label="Settings content"></section>
  </div>`;
document.body.appendChild(overlay);
const el = <T extends HTMLElement = HTMLElement>(sel: string): T => overlay.querySelector<T>(sel)!;
const settingsBody = el("#settings-body");
const settingsNav = el("nav");
let settingsRequest = 0;

async function canLeaveSettings(): Promise<boolean> {
  if (settingsBody.querySelector('[aria-busy="true"]:not(#prov-edit), #prov-edit #cfg-cancel:disabled')) return false;
  return !settingsBody.querySelector('[data-dirty="true"]')
    || confirmModal("Your changes haven’t been saved.", "Discard changes?", "Discard", "Keep editing");
}

for (const [page, title] of sections) {
  const tab = document.createElement("button");
  tab.type = "button";
  tab.dataset.page = page;
  tab.textContent = title;
  tab.onclick = async () => { if (await canLeaveSettings()) void openSettings(page); };
  settingsNav.append(tab);
}

function closeSettings(): void {
  ++settingsRequest;
  settingsBody.replaceChildren();
  overlay.close();
}

function settingsProblem(message: string, retry: () => void) {
  const page = document.createElement("div");
  page.className = "settings-scroll";
  const text = document.createElement("p");
  text.setAttribute("role", "alert");
  text.textContent = message;
  const again = document.createElement("button");
  again.className = "text-btn";
  again.textContent = "Try again";
  again.onclick = () => {
    again.disabled = true;
    retry();
  };
  page.append(text, again);
  settingsBody.replaceChildren(page);
  again.focus();
}

el("#cfg-close").onclick = async () => { if (await canLeaveSettings()) closeSettings(); };
overlay.oncancel = ev => {
  ev.preventDefault();
  el("#cfg-close").click();
};
document.getElementById("btn-settings")!.onclick = () => void openSettings();

async function openSettings(page: SettingsPage = "connections", setup?: api.ProviderMode["kind"], editId?: string): Promise<void> {
  const request = ++settingsRequest;
  closePicker();
  closeSlash();
  closeRowMenu();
  overlay.classList.toggle("setup", !!setup);
  settingsNav.hidden = !!setup;
  el("#settings-title").textContent = setup ? "Connect a model" : "Settings";
  if (!overlay.open) overlay.showModal();
  for (const tab of settingsNav.querySelectorAll("button")) {
    if (tab.dataset.page === page) tab.setAttribute("aria-current", "page");
    else tab.removeAttribute("aria-current");
  }
  const active = settingsNav.querySelector<HTMLButtonElement>("[aria-current]")!;
  if (!setup) active.focus();
  const scroll = document.createElement("div");
  scroll.className = "settings-scroll";
  const heading = document.createElement("h2");
  heading.textContent = active.textContent;
  const status = document.createElement("p");
  status.className = "note";
  status.setAttribute("role", "status");
  status.textContent = "Loading…";
  scroll.append(heading, status);
  settingsBody.replaceChildren(scroll);
  try {
    if (page === "extensions") {
      status.textContent = protectedHost ? "External plugins and MCP servers are off in Protected mode." : "Plugin switches apply immediately. Reload after editing files on disk.";
      const reload = document.createElement("button");
      reload.id = "cfg-extreload";
      reload.className = "text-btn";
      reload.textContent = "Reload extensions";
      reload.hidden = protectedHost || !api.isTauri;
      const body = document.createElement("div");
      body.id = "ext-body";
      scroll.append(reload, body);
      reload.onclick = async () => {
        reload.disabled = true;
        try {
          await reloadExtensions();
          if (body.isConnected) await renderExtensions();
          status.textContent = "Extensions reloaded.";
        } catch (e) {
          status.textContent = `Could not reload extensions: ${e}`;
        } finally { reload.disabled = false; }
      };
      await renderExtensions();
      return;
    }
    if (page === "tools" || page === "access") {
      status.remove();
      const target = document.createElement("div");
      scroll.append(target);
      await renderConnections(target, currentSession, page, syncModelState, next => {
        if (next === "folder" || next === "model") {
          closeSettings();
          if (next === "folder") void openFolder();
          else openPicker();
        } else void openSettings(next);
      });
      return;
    }
    if (api.isTauri && page === "connections" && !protectedHost && !pluginsReady) {
      status.textContent = "Checking extension access…";
      await workspaceReady;
      if (request !== settingsRequest) return;
    }
    const cfg = await api.getConfig();
    if (request !== settingsRequest) return;
    if (page === "run") {
      renderRunSettings(cfg);
    } else if (api.isTauri && !protectedHost && !pluginsReady) {
      settingsProblem(loadingPlugins ? "Extensions are still loading." : "Could not check extension access. Reload extensions or restart in Protected mode.",
        () => void openSettings(page, setup, editId));
    } else {
      renderProviderList(cfg, scroll, status, setup, editId);
    }
  } catch (error) {
    if (request === settingsRequest) settingsProblem(`Could not open ${active.textContent}: ${error}`, () => void openSettings(page, setup, editId));
  }
}

function renderProviderList(cfg: Config, scroll: HTMLElement, status: HTMLElement, setup?: api.ProviderMode["kind"], editId?: string): void {
  const list = configuredProviders(cfg);
  const edit = (kind: api.ProviderMode["kind"], previous?: ProviderItem) => {
    const form = connectionEditor(cfg, kind, previous, async () => {
      if (setup) {
        if (await canLeaveSettings()) closeSettings();
      }
      else {
        settingsBody.replaceChildren(scroll);
        const back = previous ? Array.from(scroll.querySelectorAll<HTMLButtonElement>(".prov-item .text-btn"))[list.indexOf(previous)]
          : scroll.querySelector<HTMLButtonElement>(`[data-kind="${kind}"]`);
        back?.focus();
      }
    }, async (next, firstModel) => {
      if (!next && previous && !await confirmModal("Remove its saved key and models? Existing chats will keep their history but cannot use this connection.", `Remove ${previous.name}?`, "Remove", "Cancel")) return;
      const change = previous && next && (next.mode.auth !== previous.mode.auth || next.mode.wire !== previous.mode.wire
        || next.mode.account !== previous.mode.account || next.base_url !== previous.base_url || next.key_action !== "keep");
      if (change && !await confirmModal("Existing chats and project grants stay tied to the old connection. You’ll need a new chat to use the changed connection.", "Change this connection?", "Save changes", "Cancel")) return;
      const updated = list.filter(p => p !== previous);
      if (next) updated.splice(previous ? list.indexOf(previous) : updated.length, 0, next);
      const selected = next && firstModel ? { model: firstModel, provider_id: next.id } : {};
      await api.saveConfig({ ...cfg, ...selected, providers: updated });
      form.dataset.dirty = "false";
      form.querySelector<HTMLInputElement>("#cfg-key")!.value = "";
      await afterSave(next ? "Connection saved" : "Connection removed", !setup && !firstModel ? "connections" : undefined);
    });
    settingsBody.replaceChildren(form);
    if (setup) {
      const title = el("#connection-title");
      el("#settings-title").textContent = title.textContent;
      title.hidden = true;
      el("#cfg-cancel").textContent = "Back";
    }
    const first = kind === "copilot" ? (previous ? "#cfg-account" : "#cfg-kind") : "#cfg-base";
    el(first).focus();
  };
  if (setup) return edit(setup);
  if (!list.length) {
    status.textContent = "Choose a service for your first chat.";
    scroll.append(connectionChoices(edit));
    return;
  }
  status.textContent = "Turning a connection off pauses chats that use it. Their history stays here.";
  const add = document.createElement("button");
  add.className = "primary";
  add.id = "cfg-addprov";
  add.textContent = "Add connection";
  add.onclick = () => {
    const choices = connectionChoices(edit);
    scroll.querySelector("h2")!.textContent = "Add connection";
    status.textContent = "Choose a service.";
    const back = document.createElement("button");
    back.className = "text-btn";
    back.textContent = "Back to connections";
    back.onclick = () => void openSettings();
    scroll.replaceChildren(scroll.querySelector("h2")!, status, choices, back);
    choices.querySelector("button")!.focus();
  };
  scroll.append(add);
  for (const p of list) {
    const row = document.createElement("div");
    row.className = "prov-item";
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.checked = p.enabled;
    toggle.setAttribute("aria-label", `Enable ${p.name}`);
    const label = document.createElement("div");
    const title = document.createElement("strong");
    title.textContent = p.name;
    const detail = document.createElement("span");
    const count = p.models.filter(m => !p.disabled_models.includes(m)).length;
    const target = p.mode.account ? `@${p.mode.account}` : p.base_url;
    const kind = connectionLabels[p.mode.kind];
    detail.textContent = [p.name !== kind && kind, target, `${count} model${count === 1 ? "" : "s"}`, !p.enabled && "Off"].filter(Boolean).join(" · ");
    label.append(title, detail);
    const manage = document.createElement("button");
    manage.className = "text-btn";
    manage.textContent = "Edit";
    manage.setAttribute("aria-label", `Edit ${p.name}`);
    manage.onclick = () => edit(p.mode.kind, p);
    row.append(toggle, label, manage);
    scroll.append(row);
    toggle.onchange = async () => {
      scroll.inert = true;
      scroll.setAttribute("aria-busy", "true");
      try {
        await api.saveConfig({ ...cfg, providers: list.map(item => item === p ? { ...p, enabled: toggle.checked } : item) });
        await afterSave(`${p.name} ${toggle.checked ? "enabled" : "disabled"}`, "connections");
        settingsBody.querySelectorAll<HTMLInputElement>(".prov-item input")[list.indexOf(p)]?.focus();
      } catch (e) {
        toggle.checked = p.enabled;
        status.textContent = `Could not update ${p.name}: ${e}`;
        status.setAttribute("role", "alert");
        scroll.inert = false;
        scroll.removeAttribute("aria-busy");
        toggle.focus();
      }
    };
  }
  const requested = list.find(p => p.id === editId);
  if (requested) edit(requested.mode.kind, requested);
}

async function afterSave(message: string, stay?: SettingsPage): Promise<void> {
  try {
    await syncModelState();
    if (stay) {
      await openSettings(stay);
      const status = settingsBody.querySelector<HTMLElement>('[role="status"]');
      if (status) status.textContent = message;
    } else {
      closeSettings();
      notify(message);
      if (!messageBox.hidden) input.focus();
    }
  } catch (e) {
    // The write already committed. Retry only the read, never key replacement.
    if (overlay.open) settingsProblem(`${message}. Could not reload settings: ${e}`, () => void afterSave(message, stay));
    else notify(`${message}. Could not reload settings: ${e}`, "error");
  }
}

function renderRunSettings(cfg: Config) {
  const form = document.createElement("form");
  form.className = "settings-page";
  form.innerHTML = `
    <div class="settings-scroll">
      <h2>Run settings</h2>
      <label class="setting-check"><input type="checkbox" id="cfg-protected"/> Protected mode</label>
      <p class="note">Required for private Azure access. Allows project reads and included tools. Turns off commands, writes, external plugins and MCP servers.</p>
      <p class="note" id="cfg-restart" role="status"></p>
      <div class="field">
        <label for="cfg-policy">Commands and file writes</label>
        <select id="cfg-policy">
          <option value="ask">Ask before running</option>
          <option value="sandbox" disabled>Run in a Windows sandbox</option>
          <option value="auto">Run without asking</option>
        </select>
        <p class="note" id="cfg-policy-note"></p>
      </div>
      <label class="setting-check"><input id="cfg-worktrees" type="checkbox"/> Give each new task its own Git worktree</label>
      <details id="cfg-options"><summary>Model defaults</summary>
        <div class="field"><label for="cfg-sys">System prompt</label><textarea id="cfg-sys" rows="5"></textarea></div>
        <div class="field"><label for="cfg-temp">Temperature</label><input id="cfg-temp" type="number" step="any" min="0" max="2" required/></div>
      </details>
    </div>
    <div class="settings-footer">
      <p class="note ext-err" id="cfg-error" role="alert"></p>
      <div class="modal-actions"><button id="cfg-cancel" type="button">Cancel</button><button id="cfg-save" class="primary" type="submit">Save changes</button></div>
    </div>`;
  settingsBody.replaceChildren(form);
  const profile = el<HTMLInputElement>("#cfg-protected");
  const worktrees = el<HTMLInputElement>("#cfg-worktrees");
  const policy = el<HTMLSelectElement>("#cfg-policy");
  const note = el("#cfg-policy-note");
  const restart = el("#cfg-restart");
  const error = el("#cfg-error");
  const system = el<HTMLTextAreaElement>("#cfg-sys");
  const temperature = el<HTMLInputElement>("#cfg-temp");
  if (!api.isTauri) {
    el<HTMLButtonElement>("#cfg-save").disabled = true;
    const note = document.createElement("p");
    note.className = "note preview-only";
    note.textContent = "Preview only. Open e for Windows to save settings.";
    el(".settings-footer").prepend(note);
  }
  profile.checked = cfg.protected;
  worktrees.checked = cfg.task_worktrees;
  policy.value = cfg.sandbox ? "sandbox" : cfg.yolo ? "auto" : "ask";
  policy.disabled = protectedHost;
  temperature.value = String(cfg.temperature);
  system.value = cfg.system;
  let available: boolean | undefined;
  function describe() {
    restart.textContent = profile.checked === protectedHost ? "" : `Restart e after saving to turn Protected mode ${profile.checked ? "on" : "off"}.`;
    note.textContent = protectedHost ? "Commands and writes are off in this window."
      : policy.value === "auto" ? "Commands run with your Windows permissions and can change files without approval."
      : available === false ? "Windows process containers are unavailable. Commands and writes require approval."
      : policy.value === "sandbox" ? "No prompts. Writes are confined to the workspace and temporary folder." : "";
  }
  if (!protectedHost && api.isTauri) {
    void api.sandboxAvailable().then(ok => {
      available = ok;
      policy.options[1].disabled = !ok;
      describe();
    }).catch(e => { error.textContent = `Could not check Windows sandbox support: ${e}`; });
  }
  describe();
  form.oninput = () => { form.dataset.dirty = "true"; describe(); };
  el("#cfg-cancel").onclick = closeSettings;
  form.onsubmit = async ev => {
    ev.preventDefault();
    if (form.inert || !api.isTauri) return;
    if (!cfg.yolo && policy.value === "auto" && !await confirmModal("PowerShell and file writes will run without prompting outside the Windows sandbox.", "Enable auto-approval?", "Enable", "Cancel")) return;
    form.inert = true;
    form.setAttribute("aria-busy", "true");
    try {
      await api.saveConfig({
        ...cfg, system: system.value, temperature: temperature.valueAsNumber,
        protected: profile.checked, task_worktrees: worktrees.checked,
        yolo: policy.value === "auto", sandbox: policy.value === "sandbox",
      });
      await afterSave(profile.checked !== protectedHost ? "Restart e to apply Protected mode changes." : "Run settings saved");
    } catch (e) {
      form.inert = false;
      form.removeAttribute("aria-busy");
      error.textContent = String(e);
    }
  };
}

/// Everything the app found on disk, in one place: what loaded, what did not,
/// and why. A plugin that is broken or was refused a capability has to be
/// visible here — that is the whole review surface.
async function renderExtensions(): Promise<void> {
  const body = el<HTMLElement>("#ext-body");
  const ws = activeWorkspace();
  if (!api.isTauri) {
    body.textContent = "Open e for Windows to manage installed plugins, skills and MCP servers.";
    return;
  }
  let skills: api.SkillMeta[];
  let servers: api.McpStatus[];
  try {
    [skills, servers] = await Promise.all([api.listSkills(ws || undefined), api.listMcpServers()]);
  } catch (e) {
    body.setAttribute("role", "alert");
    body.textContent = `Could not list extensions: ${e}`;
    return;
  }
  if (!body.isConnected) return;
  body.removeAttribute("role");
  body.textContent = "";
  const scope = document.createElement("p");
  scope.className = "note";
  scope.textContent = ws ? `This project: ${ws}` : "No project folder — global extensions only.";
  body.appendChild(scope);

  const section = (title: string, count: number, hint: string): HTMLElement => {
    const wrap = document.createElement("div");
    wrap.className = "ext-group";
    const h = document.createElement("div");
    h.className = "ext-head";
    h.innerHTML = `<span>${title}</span><span class="prov-count">${count}</span>`;
    wrap.appendChild(h);
    if (!count) {
      const p = document.createElement("p");
      p.className = "note";
      p.textContent = hint;
      wrap.appendChild(p);
    }
    body.appendChild(wrap);
    return wrap;
  };

  const chip = (text: string, cls = ""): HTMLElement => {
    const s = document.createElement("span");
    s.className = "ext-chip " + cls;
    s.textContent = text;
    return s;
  };

  const plugins = section("Plugins", pluginStatus.length, "Nothing in ~/.e/plugins yet — see docs/EXTENDING.md.");
  for (const p of pluginStatus) {
    const row = document.createElement("div");
    row.className = "ext-row";
    const top = document.createElement("div");
    top.className = "ext-top";
    // Only the box and the name toggle the plugin: a label wrapping the whole
    // row would turn a click on a capability chip into "switch this off".
    const toggle = document.createElement("label");
    toggle.className = "ext-toggle";
    const box = document.createElement("input");
    box.type = "checkbox";
    box.checked = p.enabled;
    box.addEventListener("change", () => {
      void (async () => {
        box.disabled = true;
        await api.setPluginEnabled(p.name, box.checked);
        await loadPlugins();
        if (body.isConnected) await renderExtensions();
      })().catch(e => {
        box.checked = p.enabled;
        box.disabled = false;
        const error = document.createElement("p");
        error.className = "ext-err";
        error.setAttribute("role", "alert");
        error.textContent = String(e);
        row.append(error);
      });
    });
    const title = document.createElement("span");
    title.className = "ext-name";
    title.textContent = p.display + (p.version ? " " + p.version : "");
    toggle.appendChild(box);
    toggle.appendChild(title);
    top.appendChild(toggle);
    top.appendChild(chip(p.scope, "scope"));
    for (const c of p.capabilities) top.appendChild(chip(c, "cap"));
    if (p.tools.length) top.appendChild(chip(p.tools.length + (p.tools.length === 1 ? " tool" : " tools")));
    if (p.commands.length) top.appendChild(chip(p.commands.join(" ")));
    // Name the views, not just how many: "2 views" tells you nothing about
    // which tab in the pane came from which folder on disk.
    for (const key of p.views) {
      const v = paneViews.get(key);
      top.appendChild(chip((v ? (v.icon ? v.icon + " " : "") + v.title : key) + " view"));
    }
    row.appendChild(top);

    const detail = document.createElement("p");
    detail.className = "note ext-note";
    detail.textContent = p.description || p.dir;
    row.appendChild(detail);

    const problems = [p.failure, ...p.notes].filter(Boolean);
    for (const problem of problems) {
      const err = document.createElement("p");
      err.className = "note ext-err";
      err.textContent = problem;
      row.appendChild(err);
    }
    if (!problems.length && p.enabled && !p.loaded) {
      const err = document.createElement("p");
      err.className = "note ext-err";
      err.textContent = "not loaded yet — hit Reload extensions";
      row.appendChild(err);
    }
    plugins.appendChild(row);
  }

  const skillGroup = section("Skills", skills.length, "Nothing in ~/.e/skills — a skill is a folder with a SKILL.md.");
  for (const s of skills) {
    const row = document.createElement("div");
    row.className = "ext-row";
    const top = document.createElement("div");
    top.className = "ext-top";
    const name = document.createElement("span");
    name.className = "ext-name";
    name.textContent = s.display;
    top.appendChild(name);
    top.appendChild(chip(s.scope, "scope"));
    top.appendChild(chip(s.name, "cap"));
    row.appendChild(top);
    const detail = document.createElement("p");
    detail.className = "note ext-note";
    detail.textContent = s.description || s.path;
    row.appendChild(detail);
    skillGroup.appendChild(row);
  }

  const mcp = section("MCP servers", servers.length, "No ~/.e/mcp.json — add one to merge an MCP server's tools.");
  for (const m of servers) {
    const row = document.createElement("div");
    row.className = "ext-row";
    const top = document.createElement("div");
    top.className = "ext-top";
    const name = document.createElement("span");
    name.className = "ext-name";
    name.textContent = m.name;
    top.appendChild(name);
    top.appendChild(chip(m.scope, "scope"));
    top.appendChild(chip(m.state, m.state === "error" ? "bad" : m.state === "ready" ? "ok" : ""));
    if (m.tools.length) top.appendChild(chip(m.tools.length + (m.tools.length === 1 ? " tool" : " tools")));
    row.appendChild(top);
    const detail = document.createElement("p");
    detail.className = "note ext-note";
    detail.textContent = m.command;
    row.appendChild(detail);
    if (m.error) {
      const err = document.createElement("p");
      err.className = "note ext-err";
      err.textContent = m.error;
      row.appendChild(err);
    }
    mcp.appendChild(row);
  }

  // Servers start in the background, so a row that says "starting" is a
  // promise to come back — otherwise Reload leaves the pane stuck on it.
  if (servers.some((m) => m.state === "starting")) {
    setTimeout(() => {
      if (body.isConnected) void renderExtensions();
    }, 700);
  }
}

function renderDestination(): void {
  const check = ++checkNumber;
  const sid = currentSession;
  const choice = selectedChoice();
  const connection = providers.find(p => p.id === currentProviderId);
  const target = connection?.base_url || connection?.mode.account || "";
  modelPill.replaceChildren();
  if (choice) {
    const service = document.createElement("span");
    service.className = "model-source";
    service.textContent = providerLabel();
    const model = document.createElement("span");
    model.className = "model-selected";
    model.textContent = currentModel;
    modelPill.append(service, model);
  } else modelPill.textContent = currentModel ? `Unavailable · ${currentModel}` : "Choose model";
  renderReasoning(choice);
  const label = choice ? `${providerLabel()} · ${currentModel}` : modelPill.textContent;
  modelPill.setAttribute("aria-label", `Choose model: ${label}`);
  modelPill.title = [label, target, "Choose model (Ctrl+M)"].filter(Boolean).join(" · ");
  setupStep = undefined;
  if (api.isTauri && sid && choice && connection && !activeChat()?.route?.review && !needsProtectedMode()) {
    const copilot = choice.kind.startsWith("copilot");
    const privateAccess = connection.mode.auth !== "key" || !!activeChat()?.route?.grant;
    if (copilot || privateAccess) {
      setupStep = { message: "Checking this connection on your PC…" };
      void (async (): Promise<SetupStep | undefined> => {
        if (copilot && !await api.copilotInstalled()) {
          return { message: "Install the Copilot component for e before sending.", action: "connection" };
        }
        if (privateAccess) return projectSetupStep(sid, connection.mode.auth);
      })().catch((e): SetupStep => ({ message: `Could not check this connection: ${e}`, action: "retry" }))
        .then(step => {
          if (check !== checkNumber || sid !== currentSession) return;
          setupStep = step;
          applyChatUI();
        });
    }
  }
  applyChatUI();
}

/// Catalog defaults are for empty chats only. A disabled route stays visible.
async function syncModelState(paint = true): Promise<void> {
  const request = ++modelSync;
  const [models, cfg] = await Promise.all([api.listModels(), api.getConfig()]);
  if (request !== modelSync) return;
  catalog = models;
  protectedHost = cfg.protected_host === true;
  restartNeeded = cfg.protected !== protectedHost;
  currentWs = cfg.workspace;
  defaultCtxWindow = cfg.context_window || 1_000_000;
  autoApprove = cfg.yolo;
  sandboxOn = false;
  checkingSandbox = !protectedHost && cfg.sandbox;
  if (checkingSandbox) {
    void api.sandboxAvailable().then(ok => {
      if (request !== modelSync) return;
      checkingSandbox = false;
      sandboxOn = ok;
      updatePermissions();
    }).catch(e => {
      if (request !== modelSync) return;
      checkingSandbox = false;
      updatePermissions();
      notify(`Could not verify sandbox support: ${e}`, "error");
    });
  }
  // Editing providers can move any chat's window, so no cached budget survives
  // a sync. Each chat re-reads its own on its next render or send.
  ctxWindows.clear();
  providers = configuredProviders(cfg);
  // A missing route is an error, never consent to forward the current chat.
  if (!activeChat()?.route && !activeChat()?.model && !turns.length && !cur().draftTarget) {
    currentModel = cfg.model || "";
    currentProviderId = cfg.provider_id || "";
  }
  if (!paint) return;
  renderDestination();
  await refreshCtxWindow(currentSession);
  sbUpdate();
}

/// Point the UI at the model a chat is on. A chat can sit on a model from any
/// provider, so the provider label and the context budget move with it.
async function applySessionModel(model: string, provider: string): Promise<void> {
  const sid = currentSession;
  const draft = cur().draftTarget;
  if (draft && !model) {
    currentModel = draft.model;
    currentProviderId = draft.provider;
  } else if (model) {
    currentModel = model;
    const matches = catalog.filter((c) => c.model === model);
    currentProviderId = provider || (matches.length === 1 ? matches[0].provider_id : "");
  } else {
    const cfg = await api.getConfig();
    if (sid !== currentSession) return;
    currentModel = cfg.model;
    currentProviderId = cfg.provider_id;
  }
  await refreshCtxWindow(sid);
  if (sid === currentSession) renderDestination();
}


// ---------- init ----------
async function init(): Promise<void> {
  try {
    // Don't paint a setup or empty-chat screen over a returning user's
    // conversation while the local session index is still being read.
    await syncModelState(!api.isTauri);
    if (!api.isTauri) return;
    await refreshSessions();
    if (currentSession) {
      const g = await api.getSession(currentSession);
      renderHistory(g.messages);
      seedContextEstimate(currentSession, g.context_estimate);
      ui(currentSession).running = !!g.running;
      ui(currentSession).reviewCurrent = g.review_current;
      await applySessionModel(g.model, g.provider);
    } else renderDestination();
    updateChatTitle();
    applyChatUI();
    if (!messageBox.hidden && !input.readOnly) input.focus();
    // Plugins load once projects are known, so a project's own .e/plugins is
    // in scope rather than only the global folder.
    await loadPlugins();
    // Codemode scripts run in this window's webview — the app's only
    // JavaScript runtime — and every tool call they make passes the plugin
    // veto armed just above, so the host boots with the rest of the engine
    // wiring. The run listener is already live (registered when the codemode
    // module loads, before init); this handshake is what tells the engine it
    // may emit scripts at this window.
    await bootCodemode();
  } catch (e) {
    statusWrap.hidden = false;
    statusWrap.classList.add("error");
    statusText.textContent = "Startup failed";
    const banner = document.getElementById("chat-banner")!;
    banner.hidden = false;
    banner.textContent = `Could not open the workspace: ${e}`;
  }
}

// ---------- projects ----------
async function openFolder(): Promise<void> {
  try {
    const dir = await pickFolder();
    if (!dir) return;
    const project = projects.find(p => p.workspace === dir) ?? await api.newProject("", dir);
    await newChat(project.id);
  } catch (e) {
    notify(`Could not open a project: ${e}`, "error");
  }
}

// ---------- project modals ----------
const pm = document.createElement("dialog");
pm.className = "modal";
pm.setAttribute("aria-label", "New project");
pm.innerHTML = `
    <h3>New project</h3>
    <div class="field"><label class="lbl" for="pm-name">Name</label><input id="pm-name" spellcheck="false" placeholder="my-project"/></div>
    <div class="field">
      <label class="lbl">Location</label>
      <div class="rm-folder"><code id="pm-parent"></code><button id="pm-pick-parent" type="button">Choose&hellip;</button></div>
      <p class="note" id="pm-target"></p>
      <p class="note rm-warn" id="pm-err" hidden></p>
    </div>
    <div class="modal-actions">
      <button id="pm-cancel">Cancel</button>
      <button id="pm-open" title="Use a folder that already exists">Open existing folder&hellip;</button>
      <button id="pm-go" class="primary">Create</button>
    </div>`;
document.body.appendChild(pm);
const pmName = pm.querySelector("#pm-name") as HTMLInputElement;
const pmParent = pm.querySelector("#pm-parent") as HTMLElement;
const pmTarget = pm.querySelector("#pm-target") as HTMLElement;
const pmErr = pm.querySelector("#pm-err") as HTMLElement;
let pmParentDir = "";

function pmShowErr(msg: string): void {
  pmErr.textContent = msg;
  pmErr.hidden = !msg;
}
function pmRender(): void {
  pmParent.textContent = pmParentDir || "(not set)";
  const n = pmName.value.trim();
  pmTarget.textContent = n && pmParentDir ? `Creates ${pmParentDir.replace(/[\\/]+$/, "")}\\${n}` : "";
}
async function startProject(dir: string): Promise<void> {
  const project = projects.find(p => p.workspace === dir) ?? await api.newProject("", dir);
  pm.close();
  await newChat(project.id);
}

pmName.addEventListener("input", () => { pmShowErr(""); pmRender(); });
pmName.addEventListener("keydown", (e) => {
  if (e.key === "Enter") (pm.querySelector("#pm-go") as HTMLButtonElement).click();
});
pm.querySelector("#pm-pick-parent")!.addEventListener("click", async () => {
  const dir = await pickFolder();
  if (!dir) return;
  pmParentDir = dir;
  localStorage.setItem("e:projParent", dir);
  pmShowErr("");
  pmRender();
});
pm.querySelector("#pm-cancel")!.addEventListener("click", () => pm.close());
pm.querySelector("#pm-open")!.addEventListener("click", () => {
  pm.close();
  void openFolder();
});
pm.querySelector("#pm-go")!.addEventListener("click", async () => {
  let dir: string;
  try {
    dir = await api.createProjectFolder(pmParentDir, pmName.value);
    await startProject(dir);
  } catch (e) {
    pmShowErr(String(e));
  }
});
function openProjModal(): void {
  pmName.value = "";
  pmShowErr("");
  pm.showModal();
  pmName.focus();
  void (async () => {
    pmParentDir = localStorage.getItem("e:projParent") || (await api.defaultProjectsDir());
    pmRender();
  })();
}

const rm = document.createElement("dialog");
rm.className = "modal";
rm.setAttribute("aria-label", "Edit project");
rm.innerHTML = `
    <h3>Edit project</h3>
    <div class="field"><label class="lbl" for="rm-input">Name</label><input id="rm-input" spellcheck="false"/></div>
    <div class="field">
      <label class="lbl">Folder</label>
      <div class="rm-folder"><code id="rm-ws"></code><button id="rm-pick" type="button">Choose&hellip;</button></div>
      <p class="note rm-warn" id="rm-warn" hidden>&#9888; This folder doesn&rsquo;t exist. Tools will fail until you pick another one.</p>
    </div>
    <div class="modal-actions">
      <button id="rm-cancel">Cancel</button>
      <button id="rm-save" class="primary">Save</button>
    </div>`;
document.body.appendChild(rm);
const rmInput = rm.querySelector("#rm-input") as HTMLInputElement;
const rmWs = rm.querySelector("#rm-ws") as HTMLElement;
const rmWarn = rm.querySelector("#rm-warn") as HTMLElement;
let renameProjId = "";
let renameProjWs = "";
let renameProjOrigWs = "";

async function showRenameWorkspace(ws: string): Promise<void> {
  renameProjWs = ws;
  // A scratch project is deliberately folder-less from the user's point of
  // view; naming its internal path would suggest a codebase that isn't there.
  // Picking a real folder turns it into an ordinary project, so re-check.
  const isScratch =
    !!projects.find((p) => p.id === renameProjId)?.scratch && ws === renameProjOrigWs;
  rmWs.textContent = isScratch ? "none — one-off work" : ws || "(not set)";
  rmWarn.hidden = isScratch ? true : ws ? await api.pathIsDir(ws) : false;
}

rm.querySelector("#rm-pick")!.addEventListener("click", () => {
  void (async () => {
    const dir = await pickFolder();
    if (dir) await showRenameWorkspace(dir);
  })().catch(e => notify(String(e), "error"));
});
rm.querySelector("#rm-cancel")!.addEventListener("click", () => rm.close());
rm.querySelector("#rm-save")!.addEventListener("click", async () => {
  const v = rmInput.value.trim();
  if (renameProjId) {
    if (v) await api.renameProject(renameProjId, v);
    if (renameProjWs && renameProjWs !== renameProjOrigWs) await api.setProjectWorkspace(renameProjId, renameProjWs);
    await refreshSessions();
  }
  rm.close();
});
function openRenameModal(id: string, name: string, workspace: string): void {
  renameProjId = id;
  renameProjOrigWs = workspace;
  rmInput.value = name;
  void showRenameWorkspace(workspace);
  rm.showModal();
  rmInput.focus();
}

// ---------- right pane ----------
// A third column beside the conversation, holding tabs contributed by plugins.
// Two rules shape everything below.
//
// Tabs belong to a chat, not to the window. Switching chats has to swap the
// whole tab strip, or a terminal opened in one project would be sitting in
// another project's chat pointing at the wrong folder.
//
// A view is mounted once and then only hidden. Tearing the DOM down on tab
// switch loses a terminal's scrollback and every folder a tree had expanded,
// which makes tabs feel like they reset themselves for no reason.

/** What a plugin hands to `e.registerView`. */
type PaneViewDef = {
  /** Unique within the plugin; the pane namespaces it as `<plugin>:<id>`. */
  id: string;
  /** Menu entry, and the default tab label. */
  title: string;
  /** Short glyph shown before the tab label. */
  icon?: string;
  /** Build the view into `el`. Return a cleanup function to release resources
   *  (a pty, a watcher) when the tab is closed. */
  mount: (el: HTMLElement, ctx: PaneViewContext) => void | (() => void) | Promise<void | (() => void)>;
};

/** What a mounted view is told about where it lives. */
type PaneViewContext = {
  /** This tab's instance id — unique per tab, stable while the tab exists. */
  tab: string;
  /** The chat the tab belongs to. Views must use this rather than "the current
   *  chat": a tab keeps running while you read another conversation. */
  sid: string;
  /** Rename the tab, so a terminal can show its cwd and a tree its folder. */
  setTitle: (t: string) => void;
  /** Mark the tab spent (a shell that exited) without closing it. */
  setDone: (done: boolean) => void;
  /** True while this tab is the visible one. */
  isActive: () => boolean;
  /** Called when the tab becomes visible or is resized — the moment a view
   *  that measures itself (a terminal working out its column count) can
   *  actually get a non-zero box. */
  onShow: (fn: () => void) => void;
  /** Close this tab from inside the view. */
  close: () => void;
};

type RegisteredView = PaneViewDef & { plugin: string; key: string };

type PaneTab = {
  tab: string;
  sid: string;
  key: string;
  title: string;
  icon: string;
  done: boolean;
  el: HTMLElement;
  cleanup: (() => void) | null;
  onShow: (() => void)[];
};

const paneViews = new Map<string, RegisteredView>();
/** Tabs per chat id. A chat with no entry has simply never opened one. */
const paneTabs = new Map<string, PaneTab[]>();
const paneActive = new Map<string, string>();

const rightPane = document.getElementById("rightpane") as HTMLElement;
const paneGrip = document.getElementById("pane-grip") as HTMLElement;
const paneTabList = document.getElementById("pane-tablist") as HTMLElement;
const paneBody = document.getElementById("pane-body") as HTMLElement;
const paneEmpty = document.getElementById("pane-empty") as HTMLElement;
const paneAdd = document.getElementById("pane-add") as HTMLButtonElement;
const paneCloseBtn = document.getElementById("pane-close") as HTMLButtonElement;
const paneMenu = document.getElementById("pane-menu") as HTMLElement;
const paneMenuList = document.getElementById("pane-menu-list") as HTMLElement;
const paneBtn = document.getElementById("btn-pane") as HTMLButtonElement;

const PANE_MIN = 260;
/// Leave the conversation a readable column no matter how far the grip is
/// dragged: a 90%-wide pane technically works and makes the app useless.
const PANE_MAX_SHARE = 0.62;
let paneOpen = localStorage.getItem("e:pane") === "1";
let paneWidth = Math.max(PANE_MIN, Number(localStorage.getItem("e:pane-w")) || 380);
let paneSeq = 0;

function paneMaxWidth(): number {
  const remaining = window.innerWidth - (narrow.matches ? 0 : sidebar.offsetWidth);
  return Math.max(PANE_MIN, Math.min(remaining - 390, Math.round(window.innerWidth * PANE_MAX_SHARE)));
}

function applyPaneWidth(w: number): void {
  paneWidth = Math.min(paneMaxWidth(), Math.max(PANE_MIN, Math.round(w)));
  document.documentElement.style.setProperty("--pane-w", paneWidth + "px");
}

function setPaneOpen(open: boolean): void {
  paneOpen = open;
  rightPane.hidden = !open;
  paneGrip.hidden = !open;
  paneBtn.classList.toggle("on", open);
  paneBtn.setAttribute("aria-pressed", open ? "true" : "false");
  localStorage.setItem("e:pane", open ? "1" : "0");
  if (open) {
    applyPaneWidth(paneWidth);
    renderPaneTabs();
    // The pane was 0×0 while hidden, so anything that measures itself has to
    // be told to look again now that it has a box.
    notifyPaneShown();
  }
}

function tabsFor(sid: string): PaneTab[] {
  let list = paneTabs.get(sid);
  if (!list) {
    list = [];
    paneTabs.set(sid, list);
  }
  return list;
}

/// Views a plugin registered, in a stable order so the menu does not reshuffle
/// itself between reloads.
function paneViewList(): RegisteredView[] {
  return [...paneViews.values()].sort((a, b) => a.plugin.localeCompare(b.plugin) || a.title.localeCompare(b.title));
}

function renderPaneTabs(): void {
  const sid = currentSession;
  const list = tabsFor(sid);
  const active = paneActive.get(sid) || "";
  paneTabList.replaceChildren();
  for (const t of list) {
    const el = document.createElement("div");
    el.className = "pane-tab" + (t.tab === active ? " active" : "") + (t.done ? " exited" : "");
    el.setAttribute("role", "tab");
    el.tabIndex = 0;
    el.onkeydown = ev => {
      if (ev.target === el && (ev.key === " " || ev.key === "Enter")) {
        ev.preventDefault();
        activatePaneTab(t.tab);
        paneTabList.querySelector<HTMLElement>(".pane-tab.active")?.focus();
      }
    };
    el.setAttribute("aria-selected", t.tab === active ? "true" : "false");
    el.title = t.title;
    const label = document.createElement("span");
    label.className = "pane-tab-label";
    label.textContent = (t.icon ? t.icon + " " : "") + t.title;
    const x = document.createElement("button");
    x.className = "pane-tab-x";
    x.type = "button";
    x.textContent = "×";
    x.title = "Close tab";
    x.setAttribute("aria-label", `Close ${t.title}`);
    x.addEventListener("click", (e) => {
      e.stopPropagation();
      closePaneTab(t.tab);
    });
    el.append(label, x);
    el.addEventListener("click", () => activatePaneTab(t.tab));
    // Middle-click closes, the way it does in every other tab strip.
    el.addEventListener("auxclick", (e) => {
      if ((e as MouseEvent).button === 1) {
        e.preventDefault();
        closePaneTab(t.tab);
      }
    });
    paneTabList.appendChild(el);
  }
  paneEmpty.hidden = list.length > 0;
  const canAdd = paneViews.size > 0;
  paneAdd.hidden = !canAdd;
  document.getElementById("pane-hint")!.textContent = protectedHost ? "Plugin views are off in Protected mode."
    : canAdd ? "Choose a view for this chat." : "No plugin views are installed.";
  const browse = document.getElementById("pane-browse")!;
  browse.textContent = canAdd ? "Add view" : "Manage extensions";
  browse.onclick = ev => {
    ev.stopPropagation();
    if (canAdd) paneAdd.click();
    else void openSettings("extensions");
  };
  // Only the current chat's views may be on screen. A tab left visible after a
  // chat switch is a terminal in the wrong project's folder.
  for (const [, all] of paneTabs) {
    for (const t of all) {
      t.el.classList.toggle("active", t.sid === sid && t.tab === active);
    }
  }
}

function notifyPaneShown(): void {
  const sid = currentSession;
  const active = paneActive.get(sid);
  const t = tabsFor(sid).find((x) => x.tab === active);
  if (!t) return;
  for (const fn of t.onShow) {
    try {
      fn();
    } catch (e) {
      console.error("pane view onShow", t.key, e);
    }
  }
}

function activatePaneTab(tab: string): void {
  const sid = currentSession;
  if (!tabsFor(sid).some((t) => t.tab === tab)) return;
  paneActive.set(sid, tab);
  renderPaneTabs();
  notifyPaneShown();
}

/// Open a view as a new tab in a chat. Returns the tab id, or "" when the view
/// is not registered — a plugin can be disabled between a menu being drawn and
/// a click landing on it.
async function openPaneTab(key: string, sid = currentSession): Promise<string> {
  const view = paneViews.get(key);
  if (!view) {
    notify(`No such view: ${key}`, "error");
    return "";
  }
  const tab = `t${++paneSeq}_${Date.now().toString(36)}`;
  const el = document.createElement("div");
  el.className = "pane-view";
  paneBody.appendChild(el);

  const entry: PaneTab = {
    tab,
    sid,
    key,
    title: view.title,
    icon: view.icon || "",
    done: false,
    el,
    cleanup: null,
    onShow: [],
  };
  tabsFor(sid).push(entry);
  paneActive.set(sid, tab);
  if (!paneOpen) setPaneOpen(true);
  renderPaneTabs();

  const ctx: PaneViewContext = {
    tab,
    sid,
    setTitle: (t) => {
      entry.title = String(t || view.title).slice(0, 80);
      if (sid === currentSession) renderPaneTabs();
    },
    setDone: (done) => {
      entry.done = !!done;
      if (sid === currentSession) renderPaneTabs();
    },
    isActive: () => paneActive.get(entry.sid) === tab && entry.sid === currentSession && paneOpen,
    onShow: (fn) => {
      entry.onShow.push(fn);
    },
    close: () => closePaneTab(tab),
  };

  try {
    const cleanup = await view.mount(el, ctx);
    entry.cleanup = typeof cleanup === "function" ? cleanup : null;
  } catch (e) {
    console.error("pane view", key, e);
    el.innerHTML = `<div class="files-error"></div>`;
    (el.querySelector(".files-error") as HTMLElement).textContent = `${view.title} failed to open: ${e instanceof Error ? e.message : String(e)}`;
  }
  // Mounting can take an await; the tab may already be the visible one by now.
  notifyPaneShown();
  return tab;
}

function closePaneTab(tab: string): void {
  for (const [sid, list] of paneTabs) {
    const i = list.findIndex((t) => t.tab === tab);
    if (i < 0) continue;
    const [t] = list.splice(i, 1);
    // Cleanup first: it is what kills the pty, and a throw here must not leave
    // the tab on screen with nothing behind it.
    try {
      t.cleanup?.();
    } catch (e) {
      console.error("pane view cleanup", t.key, e);
    }
    t.el.remove();
    if (paneActive.get(sid) === tab) {
      const next = list[Math.min(i, list.length - 1)];
      if (next) paneActive.set(sid, next.tab);
      else paneActive.delete(sid);
    }
    if (sid === currentSession) {
      renderPaneTabs();
      notifyPaneShown();
    }
    return;
  }
}

/// Drop every tab belonging to a chat — used when that chat is deleted, so its
/// shells do not outlive it.
function closePaneTabsFor(sid: string): void {
  for (const t of [...tabsFor(sid)]) closePaneTab(t.tab);
  paneTabs.delete(sid);
  paneActive.delete(sid);
}

function openPaneMenu(): void {
  const views = paneViewList();
  paneMenuList.replaceChildren();
  if (!views.length) {
    const row = document.createElement("div");
    row.className = "picker-item dim";
    row.textContent = "No views installed";
    paneMenuList.appendChild(row);
  }
  for (const v of views) {
    const row = document.createElement("button");
    row.className = "picker-item";
    row.innerHTML = `<span class="pi-name"></span><span class="pi-sub"></span>`;
    (row.querySelector(".pi-name") as HTMLElement).textContent = (v.icon ? v.icon + " " : "") + v.title;
    (row.querySelector(".pi-sub") as HTMLElement).textContent = v.plugin;
    row.addEventListener("click", () => {
      paneMenu.hidden = true;
      void openPaneTab(v.key);
    });
    paneMenuList.appendChild(row);
  }
  paneMenu.hidden = false;
}

paneAdd.addEventListener("click", (e) => {
  e.stopPropagation();
  // Toggle rather than always-open, so a second click (or an impatient
  // double-click) closes the menu instead of reopening it under the cursor.
  if (!paneMenu.hidden) {
    paneMenu.hidden = true;
    return;
  }
  const views = paneViewList();
  // One view installed makes a menu of one an obstacle, not a choice.
  if (views.length === 1) void openPaneTab(views[0].key);
  else openPaneMenu();
});
paneCloseBtn.addEventListener("click", () => setPaneOpen(false));
document.addEventListener("click", (e) => {
  if (!paneMenu.hidden && !paneMenu.contains(e.target as Node)) paneMenu.hidden = true;
});
// Escape closes the menu before anything else can read it — without this it is
// the one popup in the app you can only dismiss with the mouse.
document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape" || paneMenu.hidden || document.querySelector("dialog[open]")) return;
  e.preventDefault();
  e.stopPropagation();
  paneMenu.hidden = true;
}, true);
paneBtn.addEventListener("click", () => setPaneOpen(!paneOpen));

// Ctrl/Cmd+B is the near-universal "toggle the side panel" binding.
document.addEventListener("keydown", (e) => {
  if (document.querySelector("dialog[open]")) return;
  if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "b") {
    e.preventDefault();
    setPaneOpen(!paneOpen);
  }
});

// The grip drags on pointer events rather than mouse events so a trackpad or
// pen behaves the same, and captures the pointer so leaving the 5px strip
// mid-drag does not drop it.
paneGrip.addEventListener("pointerdown", (e) => {
  e.preventDefault();
  paneGrip.setPointerCapture(e.pointerId);
  paneGrip.classList.add("dragging");
  document.body.classList.add("pane-dragging");
  const startX = e.clientX;
  const startW = paneWidth;
  const move = (ev: PointerEvent): void => {
    // The pane is on the right, so dragging left widens it.
    applyPaneWidth(startW - (ev.clientX - startX));
  };
  const up = (): void => {
    paneGrip.releasePointerCapture(e.pointerId);
    paneGrip.classList.remove("dragging");
    document.body.classList.remove("pane-dragging");
    paneGrip.removeEventListener("pointermove", move);
    paneGrip.removeEventListener("pointerup", up);
    paneGrip.removeEventListener("pointercancel", up);
    localStorage.setItem("e:pane-w", String(paneWidth));
    notifyPaneShown();
  };
  paneGrip.addEventListener("pointermove", move);
  paneGrip.addEventListener("pointerup", up);
  paneGrip.addEventListener("pointercancel", up);
});
// Keyboard resize, so the grip is not mouse-only.
paneGrip.addEventListener("keydown", (e) => {
  const step = e.shiftKey ? 60 : 16;
  if (e.key === "ArrowLeft") applyPaneWidth(paneWidth + step);
  else if (e.key === "ArrowRight") applyPaneWidth(paneWidth - step);
  else return;
  e.preventDefault();
  localStorage.setItem("e:pane-w", String(paneWidth));
  notifyPaneShown();
});

let paneResizeTimer = 0;
window.addEventListener("resize", () => {
  applyPaneWidth(paneWidth);
  // Views re-measure on a trailing edge: a terminal reflowing on every frame
  // of a window drag is thousands of pointless resize round-trips to the pty.
  clearTimeout(paneResizeTimer);
  paneResizeTimer = window.setTimeout(notifyPaneShown, 120);
});

applyPaneWidth(paneWidth);
setPaneOpen(paneOpen);

// ---------- pty stream fan-out ----------
// Two listeners for the whole app, demultiplexed by terminal id. A listener per
// terminal would have to be unregistered on every tab close, and one missed
// teardown keeps that tab's entire scrollback (and its closure) alive forever.
const ptyDataSubs = new Map<string, Set<(data: string) => void>>();
const ptyExitSubs = new Map<string, Set<(code: number) => void>>();

function subscribe<T>(map: Map<string, Set<T>>, id: string, fn: T): () => void {
  let set = map.get(id);
  if (!set) {
    set = new Set();
    map.set(id, set);
  }
  set.add(fn);
  return () => {
    const s = map.get(id);
    if (!s) return;
    s.delete(fn);
    if (!s.size) map.delete(id);
  };
}

api.onPtyEvent((ev) => {
  if (ev.type === "data") {
    for (const fn of ptyDataSubs.get(ev.id) || []) {
      try {
        fn(ev.data);
      } catch (e) {
        console.error("pty data handler", ev.id, e);
      }
    }
    return;
  }
  for (const fn of ptyExitSubs.get(ev.id) || []) {
    try {
      fn(ev.code);
    } catch (e) {
      console.error("pty exit handler", ev.id, e);
    }
  }
  // The process is gone; nothing more can arrive under this id.
  ptyDataSubs.delete(ev.id);
  ptyExitSubs.delete(ev.id);
});

// ---------- plugins ----------
// A plugin is a folder the user put in ~/.e/plugins (or <project>/.e/plugins):
// a manifest and an ES module. The module runs here, in the webview, and only
// ever sees the API its manifest asked for — a plugin that declares "events"
// cannot quietly register a tool or reach the network.
const pluginTools: api.PluginToolDef[] = [];
const pluginReg = new Map<string, (args: Record<string, unknown>) => unknown>();
const pluginHandlers: { plugin: string; event: string; handler: (ev: api.EngineEvents) => unknown }[] = [];
const pluginCommands: Record<string, { run: () => void; desc: string; plugin: string }> = {};

/** What a plugin folder turned into: the manifest, plus what it did with it. */
type PluginStatus = api.PluginInfo & {
  loaded: boolean;
  failure: string;
  tools: string[];
  commands: string[];
  views: string[];
  notes: string[];
};
let pluginStatus: PluginStatus[] = [];
/// True while `loadPlugins` is running, so registrations made during the load
/// are published once at the end instead of once each.
let loadingPlugins = false;
let pluginsReady = false;

interface PluginAPIHost {
  /** The plugin's own folder name. */
  name: string;
  registerTool(def: api.PluginToolDef & { run: (args: Record<string, unknown>) => unknown }): void;
  on(event: string, handler: (ev: api.EngineEvents) => unknown): void;
  registerCommand(name: string, fn: () => void, desc?: string): void;
  /** Contribute a tab to the right pane. Needs "views". */
  registerView(def: PaneViewDef): void;
  ui: { notify: (msg: string, kind?: string) => void; confirm: (msg: string) => Promise<boolean> };
  /** Read-only browsing of a chat's project folder. Needs "fs". */
  fs: {
    list: (sid: string, path?: string) => Promise<api.FsListing>;
    read: (sid: string, path: string) => Promise<api.FsFile>;
  };
  /** Real terminals in a chat's project folder. Needs "pty". */
  pty: {
    spawn: (sid: string, id: string, cols: number, rows: number) => Promise<void>;
    write: (sid: string, id: string, data: string) => Promise<void>;
    resize: (sid: string, id: string, cols: number, rows: number) => Promise<void>;
    kill: (sid: string, id: string) => Promise<void>;
    alive: (sid: string, id: string) => Promise<boolean>;
    onData: (id: string, fn: (data: string) => void) => () => void;
    onExit: (id: string, fn: (code: number) => void) => () => void;
  };
  fetch: (input: string, init?: RequestInit) => Promise<Response>;
  session: () => { id: string; name: string; workspace: string; model: string; provider: string } | null;
  log: (...args: unknown[]) => void;
}

function notify(msg: string, kind = "info"): void {
  const t = document.createElement("div");
  t.className = "toast" + (kind === "error" ? " err" : "");
  t.setAttribute("role", kind === "error" ? "alert" : "status");
  t.textContent = msg;
  (document.querySelector("dialog[open]") ?? document.body).appendChild(t);
  setTimeout(() => t.classList.add("out"), 2600);
  setTimeout(() => t.remove(), 3000);
}

function confirmModal(msg: string, title = "Confirm", yesLabel = "Yes", noLabel = "No"): Promise<boolean> {
  return new Promise((resolve) => {
    const ov = document.createElement("dialog");
    ov.className = "modal confirmation";
    ov.setAttribute("aria-label", title);
    ov.innerHTML = `<h3></h3><p class="note"></p><form method="dialog" class="modal-actions"><button value="cancel" autofocus></button><button value="confirm" class="primary"></button></form>`;
    (ov.querySelector("h3") as HTMLElement).textContent = title;
    (ov.querySelector(".note") as HTMLElement).textContent = msg;
    const yes = ov.querySelector<HTMLButtonElement>('[value="confirm"]')!;
    const no = ov.querySelector<HTMLButtonElement>('[value="cancel"]')!;
    yes.textContent = yesLabel;
    no.textContent = noLabel;
    ov.onkeydown = ev => {
      if (ev.key === "Enter" && (ev.repeat || ev.isComposing)) ev.preventDefault();
    };
    ov.onclose = () => {
      ov.remove();
      resolve(ov.returnValue === "confirm");
    };
    document.body.appendChild(ov);
    ov.showModal();
    no.focus();
  });
}

/// A task's worktree finishes building after the task was opened, which moves
/// the folder it runs in and makes closing it destructive. Re-read the list so
/// the sidebar — and the confirmation it shows on Close — tell the truth.
api.onSessionsChanged(() => void refreshSessions().catch(e => notify(`Could not update chats: ${e}`, "error")));

// Levels and windows were re-read from the providers at startup; show them,
// including in the picker if it is already open.
api.onModelsChanged(() => {
  void syncModelState().then(() => {
    if (!pickerMenu.hidden) renderPicker();
  });
});

api.onWorktreeStatus((status) => {
  const s = ui(status.sid);
  s.worktree = status.phase === "ready"
    ? null
    : { phase: status.phase, message: status.message };
  if (status.sid === currentSession) {
    applyChatUI();
  } else if (status.phase === "error") {
    notify(`“${sessionName(status.sid)}”: ${status.message}`, "error");
  }
});

/// The window's close button is intercepted in Rust so quitting always asks
/// first — closing mid-run loses the work in flight and used to leave that
/// chat's history in a state the provider rejects outright.
let closePrompt = false;
api.onCloseRequested((running) => {
  if (closePrompt) return;
  closePrompt = true;
  void (async () => {
    try {
      const names = running.map(sessionName);
      const hasDrafts = Array.from(chatUI.values()).some(chat => chat.draft.trim() || chat.images.length || chat.queued);
      const msg = names.length
        ? `${names.length === 1 ? "“" + names[0] + "” is" : names.length + " chats are"} still running. Quitting now interrupts ${names.length === 1 ? "it" : "them"} and loses the work in flight.`
        : "Your saved chats will be here when you return.";
      const warning = hasDrafts ? " Unsent drafts and pasted images will be lost." : "";
      if (await confirmModal(msg + warning, names.length ? "Quit while running?" : "Quit e?", "Quit", "Stay")) {
        await api.confirmClose();
      } else {
        await api.closeDismissed();
      }
    } catch (e) {
      notify(`Could not close e: ${e}`, "error");
      await api.closeDismissed();
    } finally {
      closePrompt = false;
    }
  })();
});

function dispatchToPlugins(ev: api.EngineEvents): void {
  // `tool_call` carries its arguments as a JSON string. Parsing it once here
  // means every handler sees the same shape — including the veto path, which
  // builds the same event — instead of each plugin re-parsing it.
  const payload = ev.type === "tool_call" ? withParsedArgs(ev) : ev;
  for (const h of pluginHandlers) {
    if (h.event !== ev.type && h.event !== "*") continue;
    try {
      h.handler(payload);
    } catch (e) {
      console.error("plugin handler", h.plugin, e);
    }
  }
}

/// Chat lifecycle, which the engine knows nothing about — it only ever sees a
/// run. A pane view needs it: a tab is bound to one chat, so "which chat is on
/// screen" is the difference between a file tree showing this project and one
/// showing whichever project you looked at last.
function emitChatEvent(ev: Extract<api.EngineEvents, { type: "chat_open" | "chat_switch" }>): void {
  dispatchToPlugins(ev);
}

function withParsedArgs(ev: api.EngineEvents & { arguments?: string }): api.EngineEvents {
  let args: Record<string, unknown> = {};
  try { args = JSON.parse(ev.arguments || "{}"); } catch { /* leave empty */ }
  return { ...ev, args } as api.EngineEvents;
}

/// Ask every `tool_call` handler whether this call may proceed. The engine
/// waits five seconds at most, so a handler that hangs is treated as "allow"
/// rather than being allowed to freeze the run.
async function answerVeto(ev: { id: string; sid: string; tool: string; arguments: string }): Promise<void> {
  const call = withParsedArgs({
    type: "tool_call",
    sid: ev.sid,
    id: "",
    name: ev.tool,
    arguments: ev.arguments,
  } as unknown as api.EngineEvents);
  let reason: string | null = null;
  for (const h of pluginHandlers) {
    if (h.event !== "tool_call" && h.event !== "*") continue;
    try {
      const out = (await h.handler(call)) as { block?: boolean; reason?: string } | undefined;
      if (out && out.block) {
        reason = out.reason || `blocked by ${h.plugin}`;
        break;
      }
    } catch (e) {
      console.error("plugin veto handler", h.plugin, e);
    }
  }
  await api.pluginVetoResult(ev.id, reason);
}

/// Provider APIs only accept `a-z A-Z 0-9 _ -` in a tool name, so the engine
/// sanitises what it is given. The host applies the same rule *before*
/// registering: otherwise the model would be told about `say_hi` while the
/// plugin's handler was filed under `say hi`, and every call would miss.
function toolName(raw: string): string {
  const clean = raw.replace(/[^a-zA-Z0-9_-]/g, "_").slice(0, 64);
  return clean || "tool";
}

/// Terminal ids are namespaced by plugin. Without this, one plugin could write
/// into — or kill — another's shell just by guessing the id it used.
function ptyId(plugin: string, id: string): string {
  return `${plugin}::${String(id || "")}`;
}

/// Capabilities are a contract, not a suggestion: everything a plugin can
/// reach is handed out here, and only if its manifest asked for it. A refusal
/// is loud — a silently missing tool is the worst possible failure mode.
function buildPluginApi(info: api.PluginInfo, status: PluginStatus): PluginAPIHost {
  const has = (c: string): boolean => info.capabilities.includes(c);
  const deny = (cap: string, what: string): void => {
    const msg = `${info.name}: ${what} needs the "${cap}" capability — add it to plugin.json`;
    status.notes.push(msg);
    notify(msg, "error");
  };
  return {
    name: info.name,
    registerTool(def) {
      if (!has("tools")) return deny("tools", `registerTool("${def.name}")`);
      const name = toolName(def.name);
      if (name !== def.name) {
        status.notes.push(`tool "${def.name}" is exposed as "${name}" (a-z, 0-9, _ and - only)`);
      }
      pluginReg.set(name, def.run);
      pluginTools.push({
        name,
        description: def.description,
        parameters: def.parameters || { type: "object" },
        plugin: info.name,
      });
      status.tools.push(name);
      // A plugin may register late (after an await of its own). During the
      // initial load one publish at the end covers everything; afterwards each
      // registration has to reach the engine on its own.
      if (!loadingPlugins) void publishPluginTools();
    },
    on(event, handler) {
      if (!has("events")) return deny("events", `on("${event}")`);
      pluginHandlers.push({ plugin: info.name, event, handler });
      // Same late-registration case as tools: the engine has to learn that
      // someone is watching tool calls, or the guard would never be consulted.
      if (!loadingPlugins && (event === "tool_call" || event === "*")) void api.setPluginVeto(true);
    },
    registerCommand(name, fn, desc) {
      if (!has("commands")) return deny("commands", `registerCommand("${name}")`);
      const cmd = name.startsWith("/") ? name : "/" + name;
      if (BUILTIN_SLASH.some((c) => c.name === cmd)) {
        const msg = `${info.name}: ${cmd} is a built-in command`;
        status.notes.push(msg);
        notify(msg, "error");
        return;
      }
      pluginCommands[cmd] = { run: fn, desc: desc || "plugin command", plugin: info.name };
      status.commands.push(cmd);
    },
    registerView(def) {
      if (!has("views")) return deny("views", `registerView("${def && def.id}")`);
      const id = String((def && def.id) || "").trim();
      if (!id) {
        const msg = `${info.name}: a view needs an id`;
        status.notes.push(msg);
        notify(msg, "error");
        return;
      }
      if (typeof def.mount !== "function") {
        const msg = `${info.name}: view "${id}" has no mount function`;
        status.notes.push(msg);
        notify(msg, "error");
        return;
      }
      // Namespaced by plugin, so two plugins may both contribute a "terminal"
      // without one silently replacing the other.
      const key = `${info.name}:${id}`;
      if (paneViews.has(key)) {
        const msg = `${info.name}: view "${id}" is registered twice`;
        status.notes.push(msg);
        notify(msg, "error");
        return;
      }
      paneViews.set(key, {
        ...def,
        id,
        title: String(def.title || id),
        icon: def.icon ? String(def.icon).slice(0, 2) : "",
        plugin: info.name,
        key,
      });
      status.views.push(key);
    },
    ui: {
      notify: (msg, kind) => {
        if (!has("ui")) return deny("ui", "ui.notify");
        notify(`${info.display}: ${msg}`, kind);
      },
      confirm: async (msg) => {
        if (!has("ui")) {
          deny("ui", "ui.confirm");
          return false;
        }
        return confirmModal(msg, info.display);
      },
    },
    // The chat id is the argument, not a path: the backend turns it into a
    // folder. A plugin naming its own root would make this a file browser for
    // the whole disk, which is the one thing the capability must not be.
    fs: {
      list: (sid, path) => {
        if (!has("fs")) {
          deny("fs", "fs.list");
          return Promise.reject(new Error(`${info.name}: fs.list needs the "fs" capability`));
        }
        return api.fsList(sid, path || "");
      },
      read: (sid, path) => {
        if (!has("fs")) {
          deny("fs", "fs.read");
          return Promise.reject(new Error(`${info.name}: fs.read needs the "fs" capability`));
        }
        return api.fsRead(sid, path);
      },
    },
    pty: {
      spawn: (sid, id, cols, rows) => {
        if (!has("pty")) {
          deny("pty", "pty.spawn");
          return Promise.reject(new Error(`${info.name}: pty.spawn needs the "pty" capability`));
        }
        return api.ptySpawn(sid, ptyId(info.name, id), cols, rows);
      },
      write: (sid, id, data) => {
        if (!has("pty")) {
          deny("pty", "pty.write");
          return Promise.reject(new Error(`${info.name}: pty.write needs the "pty" capability`));
        }
        return api.ptyWrite(sid, ptyId(info.name, id), data);
      },
      resize: (sid, id, cols, rows) => {
        if (!has("pty")) {
          deny("pty", "pty.resize");
          return Promise.reject(new Error(`${info.name}: pty.resize needs the "pty" capability`));
        }
        return api.ptyResize(sid, ptyId(info.name, id), cols, rows);
      },
      kill: (sid, id) => {
        if (!has("pty")) {
          deny("pty", "pty.kill");
          return Promise.reject(new Error(`${info.name}: pty.kill needs the "pty" capability`));
        }
        return api.ptyKill(sid, ptyId(info.name, id));
      },
      alive: (sid, id) => {
        if (!has("pty")) {
          deny("pty", "pty.alive");
          return Promise.resolve(false);
        }
        return api.ptyAlive(sid, ptyId(info.name, id));
      },
      onData: (id, fn) => {
        if (!has("pty")) {
          deny("pty", "pty.onData");
          return () => undefined;
        }
        return subscribe(ptyDataSubs, ptyId(info.name, id), fn);
      },
      onExit: (id, fn) => {
        if (!has("pty")) {
          deny("pty", "pty.onExit");
          return () => undefined;
        }
        return subscribe(ptyExitSubs, ptyId(info.name, id), fn);
      },
    },
    fetch: (input, init) => {
      if (!has("network")) {
        deny("network", "fetch");
        return Promise.reject(new Error(`${info.name}: fetch needs the "network" capability`));
      }
      return fetch(input, init);
    },
    session: () => {
      if (!has("session-read")) {
        deny("session-read", "session()");
        return null;
      }
      if (!currentSession) return null;
      return {
        id: currentSession,
        name: sessionName(currentSession),
        workspace: activeWorkspace(),
        model: currentModel,
        provider: currentProviderId,
      };
    },
    log: (...args) => console.log(`[${info.name}]`, ...args),
  };
}

/// Plugins are ES modules with a default export. They are loaded through a
/// blob URL rather than `eval` so ordinary module syntax — helpers above the
/// export, top-level constants — works the way the author wrote it.
async function loadPluginModule(source: string): Promise<(host: PluginAPIHost) => unknown> {
  const url = URL.createObjectURL(new Blob([source], { type: "text/javascript" }));
  try {
    const mod = (await import(/* @vite-ignore */ url)) as { default?: unknown };
    if (typeof mod.default !== "function") {
      throw new Error("no default export — a plugin is `export default function (e) { … }`");
    }
    return mod.default as (host: PluginAPIHost) => unknown;
  } finally {
    URL.revokeObjectURL(url);
  }
}

function resetPluginRuntime(): void {
  pluginTools.length = 0;
  pluginReg.clear();
  pluginHandlers.length = 0;
  for (const k of Object.keys(pluginCommands)) delete pluginCommands[k];
  // Open tabs go with the code that drew them. Keeping a view mounted after
  // its module was dropped leaves a pane nobody owns: its buttons still call
  // into the old closure, and a reload that was meant to pick up an edit would
  // instead run the previous version until the tab happened to be closed.
  for (const sid of [...paneTabs.keys()]) closePaneTabsFor(sid);
  paneViews.clear();
  pluginStatus = [];
}

/// Where the current chat actually runs. Project extensions live under this
/// folder's `.e/`, so it has to be the same directory the tools use — the
/// global default would point a project at someone else's plugins.
function activeWorkspace(): string {
  return activeChat()?.workspace || activeProject()?.workspace || currentWs || "";
}

/// Discover, load and register every enabled plugin for the current project.
/// Safe to call again: everything registered is dropped first, so a reload
/// cannot leave a removed plugin's tools behind.
async function loadPlugins(): Promise<void> {
  if (!api.isTauri) return;
  pluginsReady = false;
  resetPluginRuntime();
  loadingPlugins = true;
  const ws = activeWorkspace();
  let found: api.PluginInfo[] = [];
  try {
    found = await api.listPlugins(ws || undefined);
  } catch (e) {
    console.error("plugin discovery", e);
    loadingPlugins = false;
    notify(`Could not list plugins: ${e}`, "error");
    return;
  }
  for (const info of found) {
    const status: PluginStatus = { ...info, loaded: false, failure: info.error, tools: [], commands: [], views: [], notes: [] };
    pluginStatus.push(status);
    if (!info.enabled || info.error) continue;
    try {
      const g = await api.getPlugin(info.name, ws || undefined);
      const factory = await loadPluginModule(g.source);
      await factory(buildPluginApi(info, status));
      status.loaded = true;
    } catch (e) {
      status.failure = String(e instanceof Error ? e.message : e);
      console.error("plugin", info.name, e);
      notify(`Plugin “${info.display}” failed to load`, "error");
    }
  }
  loadingPlugins = false;
  pluginsReady = true;
  renderPaneTabs();
  await publishPluginTools();
  // The engine only pays for the veto hook when something is actually
  // listening for tool calls.
  await api.setPluginVeto(pluginHandlers.some((h) => h.event === "tool_call" || h.event === "*"));
}

async function publishPluginTools(): Promise<void> {
  try {
    const refused = await api.setPluginTools(pluginTools);
    for (const r of refused) {
      // Name the tool the engine dropped: the plugin looks fine from the
      // outside, but the model would never see that tool.
      const owner = pluginStatus.find((p) => r.startsWith(`'${p.name}'`));
      if (owner) owner.notes.push(r);
      notify(r, "error");
    }
  } catch (e) {
    console.error("register plugin tools", e);
  }
}

/// Re-read every extension surface: plugin folders, skills, MCP servers. This
/// is deliberately explicit rather than automatic on project switch — MCP
/// servers and plugin tools live in one registry shared by every chat, and
/// pulling them out from under a run in flight would fail that run's tools.
async function reloadExtensions(): Promise<void> {
  const ws = activeWorkspace();
  await api.reloadExtensions(ws || undefined);
  await loadPlugins();
  notify("Extensions reloaded");
}
// ---------- chat rename ----------
const cr = document.createElement("dialog");
cr.className = "modal";
cr.setAttribute("aria-label", "Rename chat");
cr.innerHTML = `<form><h3>Rename chat</h3><div class="field"><input id="cr-input" aria-label="Chat name" required spellcheck="false"/></div><div class="modal-actions"><button type="button" id="cr-cancel">Cancel</button><button id="cr-save" class="primary">Save</button></div></form>`;
document.body.appendChild(cr);
const crInput = cr.querySelector("#cr-input") as HTMLInputElement;
let crTarget = "";
cr.querySelector("#cr-cancel")!.addEventListener("click", () => cr.close());
cr.querySelector("form")!.onsubmit = async ev => {
  ev.preventDefault();
  const v = crInput.value.trim();
  try {
    if (!v || !await api.renameSession(crTarget, v)) throw new Error("Enter a chat name.");
    await refreshSessions();
    cr.close();
  } catch (e) {
    notify(String(e), "error");
  }
};
function openChatRename(id: string, name: string): void {
  crTarget = id;
  crInput.value = name;
  cr.showModal();
  crInput.focus();
}

// ---------- history search (U9) ----------
const kpal = document.createElement("dialog");
kpal.className = "modal kpal-modal";
kpal.setAttribute("aria-label", "Search chats");
kpal.innerHTML = `
  <div class="search-line">
    <input id="kp-input" type="search" aria-label="Search chats and messages" aria-controls="kp-results" placeholder="Search chats and messages…" spellcheck="false" autocomplete="off"/>
    <button type="button" class="icon-btn" aria-label="Close search" title="Close search (Esc)">×</button>
  </div>
  <div class="picker-list" id="kp-results"></div>
  <p class="note" id="kp-status" role="status"></p>`;
document.body.appendChild(kpal);
const searchInput = kpal.querySelector("input")!;
const results = kpal.querySelector<HTMLElement>("#kp-results")!;
const searchStatus = kpal.querySelector<HTMLElement>("#kp-status")!;
kpal.querySelector("button")!.onclick = () => kpal.close();
let searchRequest = 0;
let searchTimer = 0;
kpal.onclose = () => {
  ++searchRequest;
  clearTimeout(searchTimer);
  results.replaceChildren();
  searchInput.value = "";
};

type SearchHit = Awaited<ReturnType<typeof api.searchSessions>>["results"][number];
function renderSearchResults(hits: SearchHit[], recent: boolean) {
  results.replaceChildren();
  for (const hit of hits.slice(0, 15)) {
    const item = document.createElement("button");
    item.className = "picker-item";
    const project = projects.find(p => p.id === hit.project);
    const title = document.createElement("strong");
    title.textContent = hit.session_name;
    item.append(title);
    if (project) {
      const folder = document.createElement("span");
      folder.textContent = project.scratch ? "No project folder" : project.name;
      item.append(folder);
    }
    if (hit.snippet && hit.snippet !== hit.session_name) {
      const snippet = document.createElement("span");
      snippet.className = "snippet";
      snippet.textContent = hit.snippet;
      item.append(snippet);
    }
    item.onclick = () => { kpal.close(); void loadSession(hit.session_id); };
    results.append(item);
  }
  searchStatus.textContent = hits.length ? `${recent ? "Recent chats · " : ""}↑ ↓ to move · Enter to open · Esc to close`
    : recent ? "No recent chats. Start a chat with Ctrl+N." : "No matches. Try a different name or phrase.";
}

function toggleKpal(force?: boolean): void {
  if (force ?? !kpal.open) {
    closePicker();
    closeSlash();
    closeRowMenu();
    searchInput.value = "";
    renderRecentChats();
    kpal.showModal();
    searchInput.focus();
  } else kpal.close();
}
function renderRecentChats() {
  const recent = sessions.filter(s => protectedHost || !s.route?.grant)
    .sort((a, b) => b.created - a.created)
    .map(s => ({ session_id: s.id, session_name: s.name, project: s.project, snippet: "" }));
  renderSearchResults(recent, true);
}
kpal.onkeydown = ev => {
  if (ev.key === "Escape" && !ev.isComposing) {
    ev.preventDefault();
    kpal.close();
  } else navigateResults(ev, searchInput, results);
};
searchInput.addEventListener("input", () => {
  const request = ++searchRequest;
  const q = searchInput.value.trim();
  clearTimeout(searchTimer);
  if (!q) return renderRecentChats();
  results.replaceChildren();
  searchStatus.textContent = "Searching…";
  searchTimer = window.setTimeout(async () => {
    try {
      const r = await api.searchSessions(q);
      if (kpal.open && request === searchRequest) renderSearchResults(r.results, false);
    } catch (e) {
      if (kpal.open && request === searchRequest) searchStatus.textContent = `Could not search chats: ${e}`;
    }
  }, 120);
});
document.addEventListener("keydown", (e) => {
  if (e.defaultPrevented || e.isComposing || e.repeat || e.altKey || e.shiftKey) return;
  if (document.querySelector("dialog[open]") && !kpal.open) return;
  if (!e.ctrlKey && !e.metaKey) return;
  const key = e.key.toLowerCase();
  if (key === "k") { e.preventDefault(); toggleKpal(); }
  if (kpal.open) return;
  if (key === "m") { e.preventDefault(); openPicker(); }
  if (key === ",") { e.preventDefault(); void openSettings(); }
  if (key === "n") { e.preventDefault(); void newChat(); }
});

const workspaceReady = init();
