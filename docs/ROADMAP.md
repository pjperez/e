# Roadmap

A terminal gives you raw output but no situational awareness. `e` is built on
the bet that an agent's inner loop becomes genuinely useful when it is
**legible, controllable, and continuous** — you can see what it is doing, steer
it, and keep the work.

Everything below is judged against that. Features that don't make the agent
easier to follow or safer to trust don't earn their bytes.

## Shipped

**Legibility — you can see what it's doing**

- Live activity strip: current phase (`thinking…`, `running powershell`), step
  counter, and elapsed timer, pinned above the composer so tool cards never push
  it off-screen.
- Streaming tokens and reasoning, with collapsible thinking panels.
- Keyboard-accessible tool details with status labels and `+`/`−` colouring for diffs.
- Run summary card: steps and tool calls, or the failure.
- On-demand token and reported-cost counters. A warning appears before older
  messages may need summarizing.

**Control — you can steer it**

- Approval gates: `powershell` and `write_file` pause the run for an inline
  **Allow once** or **Deny**, unless a sandbox or auto-approval is on.
- Sandbox mode: run commands inside Microsoft Execution Containers — writes
  fenced to the workspace, secrets denied, optional per-project network
  rules in `.e/policy.json` — replacing the approval prompt with the fence.
- Stop at any point, mid-stream, without losing what was already produced.
- Discard unstaged edits to tracked files after reviewing a Windows confirmation.
  This is not a per-run undo.
- Slash commands and `@file` references in the composer.
- Per-chat model selection with connection-specific reasoning effort.

**Continuity — the work persists**

- Named chats that persist, resume, fork and delete.
- Projects: chats grouped under their own workspace folder.
- Full-text search across chat history.
- Automatic context compaction as a chat approaches its model's window.
- Light/dark theming, persisted.

**Reach**

- Any OpenAI-compatible provider, several at once, with automatic retry on
  rate limits.
- Image input by pasting into the composer.
- Codemode: the agent can answer with a JavaScript program that runs its
  tools in loops and in parallel in a sandboxed iframe — every call still
  gated like the model's own — so one turn does the work of many.
- Skills (`SKILL.md`), plugins, and MCP servers — all landing as tools in one
  registry, global or per project, reloadable without a restart.
- Plugin capabilities enforced by the host, with a Settings → Extensions pane
  showing what loaded, what it registered, and why anything failed.
- Plugin guards: a `tool_call` listener can refuse a call before it runs.
- A side pane of plugin-contributed tabs, scoped to the chat that opened them:
  real terminals (ConPTY/openpty) and read-only project browsing, both fenced
  to that chat's own folder.
- `e-rpc`: the same engine headless over JSONL, embeddable in editors and
  scripts.

## Windows integration preview

The working tree includes strict chat routes, local crash recovery, stateless
Responses, per-run tool discovery, included service adapters and read-only
second opinions. The Copilot SDK and Windows sign-in components install
separately. Private service use requires a protected restart, an explicit
project grant and sign-in. See [the integration guide](EXTENDING.md#included-agent-integrations).
Connections, global agent tools and project access each have their own page.
Starting a new chat keeps existing history and per-chat drafts intact.

Before promoting the preview, exercise the actual SDK runtime, WAM sign-in,
service schemas and recovery in an approved non-production tenant on native
x64 and Arm64. Measure cold and warm desktop start, idle working set and
the signed installer on both. Clean Windows verification is a pinned CI job,
not a remote desktop. Interactive cloud machines remain outside this preview.

## Planned

**Streaming tool output.** Long `powershell` runs currently show a spinner until they
finish. The `Emitter::tool_delta` hook exists but nothing calls it; wiring it up
needs the PowerShell tool to read stdout/stderr incrementally.

**Plan preview.** Render the intended sequence of tool calls as an expandable
card with per-step status, so the trajectory is visible before it executes
rather than one call at a time.

**Per-run cost in the summary.** The summary card reports steps and tool calls;
tokens and cost are only in **Context** as running totals. They belong on the
card too.

**Keyboard navigation through the transcript.** Add turn-by-turn shortcuts
alongside keyboard access to tool details and copy actions.

**Richer diff rendering.** Diffs get `+`/`−` colouring today; syntax
highlighting inside the hunks would make review far faster.

## Non-goals

- **Electron or a UI framework.** The native WebView and a small hand-written
  renderer are the identity, not a limitation to grow out of.
- **An e account, cloud sync, run capsules or Blob uploads.** State stays local.
  Explicit model requests and scoped service operations still contact their recipients.
- **A second SDK language.** The `Tool` trait is the only Rust surface; plugins
  are folders.
- **Replacing the terminal.** `e` complements it by making one specific loop
  legible. The side pane's terminal is there so you do not have to leave the
  window to run one command — not an attempt to out-feature a real one. It has
  no tmux, no ligature shaping, and does not reflow wrapped lines on resize.
