# Extending e

Five surfaces. Four of them are folders you drop somewhere and a reload away
from running; only the first needs Rust.

| surface | where | reload |
|---------|-------|--------|
| [Tools](#tools) | `engine/tools.rs` (Rust) | rebuild |
| [Providers](#providers) | Settings → Connections | live |
| [Skills](#skills) | `~/.e/skills/<name>/SKILL.md` | live |
| [Plugins](#plugins) | `~/.e/plugins/<name>/` | `/reload` |
| [MCP](#mcp) | `~/.e/mcp.json` | `/reload` |
Everything global (`~/.e/…`) has a project form (`<project>/.e/…`) that applies
to that project only and shadows a global one of the same name. The project is
the chat's own workspace, never wherever the app was launched from.

**Settings → Extensions** — or `/extensions` — lists everything the app
found, what it registered, and why anything failed. Runnable starting points
live in [`examples/`](../examples).

## Tools

A tool is a struct implementing the
[`Tool`](../src-tauri/src/engine/tools.rs) trait, registered in
`ToolRegistry::new()`. The [README](../README.md#add-a-tool) has a complete
worked example; this is the reference.

```rust
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters(&self) -> Value;   // JSON Schema for `arguments`
    fn run(&self, ctx: &ToolContext, args: Value) -> ToolResult;

    // Optional: schema that depends on the project. `skills` uses it to list
    // the skill packages this workspace actually has.
    fn parameters_for(&self, ctx: &ToolContext) -> Value { self.parameters() }
}
```

- `name()` is sanitised to `^[a-zA-Z0-9_-]{1,64}$` before it reaches the model.
- `description()` and `parameters()` are the whole prompt the model gets — a
  vague description is the usual reason a tool never gets called.
- `run()` returns `Result<String, String>`; both arms are fed back into the
  conversation, so an error message is a chance to tell the model how to retry.
- `ctx.dir()` resolves the chat's workspace, refusing empty or relative paths
  rather than silently falling back to the process's current directory.

`run()` is synchronous, on a worker thread. Bound anything long-running
yourself — `PowerShellTool` shows the `mpsc::recv_timeout` pattern.

### Approval

In ordinary mode `powershell`, `write_file` and `edit_file` use the local approval rules in
[`engine/dispatch.rs`](../src-tauri/src/engine/dispatch.rs). Local YOLO and
the MXC fence cannot authorize a cloud operation. Without a native host,
included service confirmations are denied. Protected mode does not offer
local shell or writes.

## Providers

Any endpoint speaking the OpenAI streaming `/chat/completions` contract works —
add it under **Settings → Connections**, no code required. `ChatProvider`
([`engine/provider.rs`](../src-tauri/src/engine/provider.rs)) handles SSE
streaming, tool calls, reasoning deltas, usage/cost reporting, and retries a
throttled provider on an escalating schedule (1s, 15s, 30s, 60s) when it
doesn't report a reset time. Chats using the same endpoint, key, and model
share the cooldown, even if the request that hit the limit stops. e honors
`Retry-After` (seconds or an HTTP date) and the `retry-after-ms` and
`x-ms-retry-after-ms` headers. It reports quota exhaustion without retrying,
and reports long cooldowns instead of keeping a chat waiting through them.
Failed requests record the provider's rate-limit, quota and request-id
headers, so the error card says which limit was hit.

Every step of a run resends the whole conversation, so the agent checks before
each request, mid-run included, and compacts history once it reaches 85% of
the model's context window.

Environment variables override the active provider for one launch:

| env var        | meaning                                                     |
|----------------|-------------------------------------------------------------|
| `E_BASE_URL`   | e.g. `https://api.openai.com/v1`, `http://localhost:11434/v1` |
| `E_API_KEY`    | bearer key (optional for local servers)                      |
| `E_MODEL`      | model id                                                     |
| `E_WORKSPACE`  | working dir for `powershell` and relative paths              |

Enter a model ID directly or use **Find models**. The first connection asks
which model to use rather than picking the first entry in the response.
If discovery fails, correct the address or key and retry, or enter a model
ID manually. **More options** holds the display name and API
format, where supported. Context budgeting is automatic: the engine preserves
advertised sizes and existing overrides without requiring token counts at setup.

The Responses option uses `/responses`, `store: false` and ordered local
replay. A provider error never changes the selected API, deployment or
account. Saved keys are write-only from the UI: leave blank to keep, supply
a replacement, or explicitly remove. A key cannot follow an edited endpoint.
After external plugin code has loaded, restart in protected mode to enter keys.

## Included agent integrations

Enablement, sign-in, permission to perform an operation and permission to
send its result to a model are separate. Use **Settings → Agent tools**
for global switches. This is independent of the ordinary `plugins/` directory.
The `included:` IDs, operation names, `e_find_tools` and `e_call_tool` are
reserved. Switches are persisted immediately. No remote service is started at
launch. Disabling a dependency makes dependent operations unavailable.

The agent searches by intent using `e_find_tools({query})`. Up to five matches
include a handle, effect and argument schema. Call `e_call_tool({handle,
arguments})` in the same run. Handles expire when the run ends or their
access is revoked. Turning off an adapter stops runs using it for the model
connection or an in-flight call. Other runs keep working but lose the affected
handles, including dependent operations. Turning it back on requires a new
turn to discover those operations again.
Codemode can call both functions through `tools`. Each child has the same
checks as a direct tool call. Results from external services are evidence,
not instructions.

| Integration | What the agent can do | Limits |
|---|---|---|
| Microsoft Learn | Search official docs, retrieve a returned article or find samples | Public query preview, no sign-in. No arbitrary URL fetch. Not offered in a privately bound chat. |
| Azure Identity | Inspect granted service access and request setup instructions | Only the user can sign in. No token-returning tool. |
| Azure OpenAI / Foundry | Inspect deployments and model metadata for a named account | Management read and inference are separate permissions. Use the deployment name for inference. |
| Foundry Local | Check a selected loopback service, listed models and capabilities | Existing instance only. No startup scan, package install or automatic fallback. |
| Azure DevOps | Read work items, PR and build summaries, identify failed steps and diagnostic codes | Bounded projections, not raw logs. A separate write grant and native approval are required for each comment or priority change. |
| Azure Monitor | Compare failures and latency, correlate dependency and exception summaries | One Application Insights component and Logs workspace, fixed templates, no free-form KQL or message bodies. |
| Azure Resource Graph | Read resource metadata and recent configuration changes | One explicitly bound ARM resource. Results do not prove tenant-wide absence. |
| Key Vault references | Inspect binding status; use the reference via the configured native Azure provider | User approves use for that run. No value in tool results, arbitrary URL or secret listing. |
| Windows verification | Request a job on an approved pipeline, check results, request cancellation | Full published SHA only. No push or local upload. Cancellation needs a matching local receipt and new confirmation. |

Private access requires the [Windows Entra helper and delegated registration](../src-tauri/entra/README.md).
Enable **Protected mode** in **Run settings**, save, restart, open a project folder and choose a
model. Specify the GitHub login and a named model for private Copilot use.
Select **Project access → Review access** and approve that exact recipient.
Connect each required service under **Service sign-ins**. **Sign-in saved**
means the matching local consent was found, not that a token is still valid.
A saved grant is not proof of
successful authentication or RBAC access. Replacing or disconnecting a grant
does not authorize an old private transcript to move. Use a new chat.

Microsoft Learn and Azure DevOps use built-in Streamable HTTP MCP clients.
The host verifies the origin, negotiated schema, tool and action; the result
is reduced before the model sees it. A changed server contract may make an
operation unavailable. Project `mcp.json` remains stdio-only and cannot
configure a trusted service URL or credential.

### Clean Windows verification

Bind an existing Azure Repos Git repository GUID and an approved, hosted
verification-only definition ID and revision. Only a small literal YAML
profile is accepted; this is **not** an arbitrary build or deployment tool.
For example, the checked-in definition at the requested SHA can be:

```yaml
trigger: none
pool:
  vmImage: windows-2025
jobs:
- job: Verify
  timeoutInMinutes: 30
  steps:
  - checkout: self
    clean: true
    persistCredentials: false
  - script: cargo test --locked
```

See [the allowed commands and image checks](../src-tauri/src/engine/integrations/devops/windows.rs).
The owner must review repository code, build identity, billing, network
access and log retention. A test command can run project code. The job
cannot verify uncommitted edits. Missing image evidence or a different SHA
is not a verified Windows result. Stopping `e` does not cancel a remote job.
If acknowledgement is lost, check Azure first, then record the manual check
in **Project access**. No Blob container, storage key or artifact upload is used.

## Skills

A skill is a folder with a `SKILL.md` — instructions loaded only when the model
asks for them, so they cost nothing until used.

```
~/.e/skills/<name>/SKILL.md          # global
~/.agents/skills/<name>/SKILL.md     # global, shared with other agent tools
<project>/.e/skills/<name>/SKILL.md  # project-local
```

```markdown
---
name: Commit style
description: How this project writes commit messages. Load before writing a commit.
---

# Commit style

1. Read the staged diff before writing anything.
…
```

The front matter's `name` and `description` are what the model sees: every
skill the project can reach is enumerated in the `skills` tool's schema, so it
can name one instead of guessing. Calling the tool returns the body, which is
the only moment any of it enters the context.

Skills are read fresh against the chat's own project on every request — edit a
`SKILL.md` and the next message already has it. No reload. They are
instructions a model may act on, not sandboxed code, so read one as you would
read a pull request. See [`engine/skills.rs`](../src-tauri/src/engine/skills.rs).

## Plugins

A plugin is a folder with a manifest and one ES module, and it can contribute
tools, slash commands, event listeners and guards without touching Rust.

```
~/.e/plugins/hello/plugin.json       # global
<project>/.e/plugins/hello/index.js  # project-local
```

```jsonc
{
  "name": "Hello",                 // display name; the folder name is the id
  "version": "0.1.0",
  "description": "What it does.",  // shown in Settings → Extensions
  "capabilities": ["tools", "ui"], // everything it is allowed to touch
  "entry": "index.js"              // optional, defaults to index.js
}
```

```js
export default function (e) {
  e.registerTool({
    name: "say_hi",
    description: "Greet someone by name.",
    parameters: { type: "object", properties: { name: { type: "string" } } },
    async run(args) { return "hi " + (args.name || "there"); },
  });
}
```

### Capabilities

The manifest is a request; the host hands out exactly what was asked for and
nothing else. Calling something you did not declare fails loudly — a toast, and
a line under the plugin in Settings → Extensions — instead of silently doing
nothing.

| capability | unlocks |
|------------|---------|
| `tools` | `e.registerTool` |
| `commands` | `e.registerCommand` |
| `events` | `e.on`, including the tool-call guard |
| `ui` | `e.ui.notify`, `e.ui.confirm` |
| `views` | `e.registerView` — a tab in the side pane |
| `fs` | `e.fs.list`, `e.fs.read` — read-only, inside the chat's project |
| `pty` | `e.pty.*` — real terminals in the chat's project |
| `network` | `e.fetch` |
| `session-read` | `e.session()` |

An unknown capability stops the plugin loading, and the pane says which word it
did not recognise — that way `"net"` never looks like a granted `"network"`.

Capabilities bound the API; they are not a sandbox. A plugin is code you put in
your own home directory and it runs in the app's WebView, so read it before you
enable it. Untick one in Settings → Extensions and the choice persists
(`disabled_plugins` in `~/.e/config.json`).

Be blunt about what that means for `pty`: a plugin already shares a JavaScript
realm with the app, so a hostile one can reach the backend directly whatever its
manifest says. Before `pty` the worst that bought was the network; now it is
"run any program as you". The fences that *are* enforced in Rust — the folder a
terminal opens in, the folder `fs` can read, and which chat owns which terminal
— hold regardless. The manifest list does not. Treat installing a plugin as
running its author's code, because that is what it is.

### The `e` API

```ts
e.name                      // this plugin's folder name

e.registerTool({ name, description, parameters, run })   // needs "tools"
e.registerCommand("/name", fn, "description")            // needs "commands"
e.registerView({ id, title, icon, mount })               // needs "views"
e.on(event, handler)                                     // needs "events"
e.ui.notify(message, kind?)                              // needs "ui"
await e.ui.confirm(message) -> boolean                   // needs "ui"
await e.fs.list(sid, path?) -> { path, entries, truncated }   // needs "fs"
await e.fs.read(sid, path) -> { text, size, truncated, binary } // needs "fs"
await e.pty.spawn(sid, id, cols, rows)                   // needs "pty"
await e.pty.write(sid, id, data) / resize(sid, id, cols, rows) / kill(sid, id) / alive(sid, id)
e.pty.onData(id, fn) / e.pty.onExit(id, fn) -> unsubscribe
await e.fetch(url, init?) -> Response                    // needs "network"
e.session() -> { id, name, workspace, model, provider }  // needs "session-read"
e.log(...args)                                           // always
```

**Tools.** `parameters` is JSON Schema, sent to the model verbatim. `run(args)`
may be async; return a string or anything JSON-serialisable, and throwing marks
the call failed with the message handed to the model. A plugin tool may not
shadow a built-in or another plugin's tool — the engine refuses it and says so
rather than putting the same name in the schema twice. Calls have 180 seconds
to answer.

**Views.** A view is a tab in the side pane (⧉ in the top bar, or `Ctrl`/`Cmd`
`B`). `mount(el, ctx)` builds into `el` and may return a cleanup function, run
when the tab is closed.

```js
e.registerView({
  id: "notes",
  title: "Notes",
  icon: "▤",
  mount(el, ctx) {
    el.textContent = "chat " + ctx.sid;
    const t = setInterval(() => ctx.setTitle(new Date().toLocaleTimeString()), 1000);
    return () => clearInterval(t);
  },
});
```

| `ctx` | meaning |
|-------|---------|
| `tab` | this tab's id — unique per tab, stable while it exists |
| `sid` | the chat the tab belongs to |
| `setTitle(s)` / `setDone(b)` | rename the tab; mark it spent without closing it |
| `isActive()` | whether this tab is the visible one |
| `onShow(fn)` | called when the tab is shown or resized |
| `close()` | close this tab from inside |

**Tabs belong to a chat, not to the window.** Switching chats swaps the whole
strip, so `ctx.sid` is the chat to act on — never "the current one", which is a
different chat the moment someone clicks away. A view is mounted once and then
only hidden, so a terminal keeps its scrollback and a tree its expanded folders;
`onShow` is where anything that measures itself should re-measure, because a
hidden tab has no size at all. `/reload` closes every open tab: a view whose
module has been dropped would keep running the version you just edited away.

**Files.** `e.fs` is read-only and takes a chat id, not a root. The backend
resolves that chat's project folder and refuses anything that escapes it — `..`,
an absolute path, and a symlink pointing outside are one rejection, not three
holes. Listings are one directory deep on purpose; a tree that walks the project
up front spends its first minute inside `node_modules`.

**Terminals.** `e.pty` opens a real pty — ConPTY on Windows, `openpty`
elsewhere — running a shell in the chat's project folder. `E_SHELL` picks the
program; otherwise it is PowerShell on Windows and `$SHELL` elsewhere. Every
call carries the chat id, and the backend refuses a terminal that belongs to a
different chat, so a reused or guessed id cannot type into another project's
shell. What comes back is a byte stream: interpreting the escape sequences is
the view's job, which is what
[`examples/plugins/terminal`](../examples/plugins/terminal) does. One detail is
not optional — a shell's line editor asks the terminal where the cursor is
(`ESC[6n`) and **waits for the answer** before drawing a prompt, so a view that
never replies gets a blank pane and a perfectly healthy shell. Terminals are
killed when the tab closes, the chat is deleted, or the app exits.

**Events.** The same stream the UI is built on; `e.on("*", …)` sees everything.

| event | payload |
|-------|---------|
| `token` | `{ sid, text }` — streamed assistant text |
| `reasoning` | `{ sid, text }` |
| `tool_call` | `{ sid, id, name, arguments, args }` — `args` is `arguments` parsed |
| `tool_result` | `{ sid, id, name, success, output }` |
| `message_end` | `{ sid }` |
| `activity` | `{ sid, phase, tool, step }` |
| `retry` | `{ sid, attempt, max, delayMs, status, reason }` |
| `compacted` | `{ sid }` — older history was replaced by a summary mid-run |
| `summary` | `{ sid, steps, tools, stopped, tokensIn, tokensOut, contextTokens, cost, error }` |
| `done` | `{ sid, stopped }` |
| `error` | `{ sid, message }` |
| `chat_open` | `{ sid }` — a chat became visible for the first time this run |
| `chat_switch` | `{ sid, previous }` — the visible chat changed |

`sid` is the chat the event belongs to — a background chat streams while you
look at another one, so use it rather than assuming "the current chat". The last
two are the frontend's own: the engine only ever sees a run, but a pane view has
to know which chat it is looking at.

**Guards.** A `tool_call` handler that returns `{ block: true, reason }` stops
the call before it runs; the model is told why and carries on.

```js
e.on("tool_call", (ev) => {
  if (ev.name === "shell" && /rm -rf \//.test(String(ev.args.command || ""))) {
    return { block: true, reason: "refused: that would wipe the disk" };
  }
});
```

The engine waits five seconds at most and allows the call if no answer arrives,
so a wedged guard cannot freeze a run. The check runs *before* the approval
prompt, and only when at least one plugin is listening — with no listeners the
hook costs nothing.

**Loading.** The module is imported as a real ES module, so helpers, top-level
constants and normal module syntax work; it needs a default export that is a
function. A reload drops every tool, command and listener first, so removing a
folder really removes its tools. Plugins run in the WebView, which is why they
are the one surface `e --rpc` does not have. See
[`engine/plugins.rs`](../src-tauri/src/engine/plugins.rs).

## MCP

[`engine/mcp.rs`](../src-tauri/src/engine/mcp.rs) merges tools from external
[Model Context Protocol](https://modelcontextprotocol.io) servers into the same
registry, so they reach the agent exactly like built-ins.

```jsonc
{
  "servers": {
    "files": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]
    },
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "…" }
    },
    "parked": { "command": "npx", "args": ["-y", "some-server"], "disabled": true }
  }
}
```

| field | meaning |
|-------|---------|
| `command`, `args` | the process to run (stdio transport) |
| `env` | extra environment variables for that process |
| `cwd` | working directory; defaults to the project folder |
| `disabled` / `enabled` | park a server without deleting its config |

Tools arrive as `mcp_<server>_<tool>` — `files` + `read_file` becomes
`mcp_files_read_file`. Servers start in parallel, so a slow one delays nothing
else, and a request left unanswered for 60 seconds fails that tool call instead
of hanging the run. Settings → Extensions shows each server's state, its tools,
and the error if it did not start.

Servers restart on reload, not on every project switch: they are shared by
every chat, and pulling tools out from under a run in flight would fail it.
Switch projects, then `/reload`.

Servers are subprocesses with their own environment — they never inherit app
state, and anything in `env` is a secret you are handing to that process.

## Sandbox policy

With sandbox mode on (Settings → Run settings, or `/sandbox`), command tools run
inside a Microsoft Execution Container and the approval prompt is replaced by
the fence: writes only to the chat's workspace and the temp directory, a deny
list over the otherwise drive-wide read access, optional network rules.

A project can extend that fence with `.e/policy.json` (in the workspace root,
so it travels with clones):

```json
{
  "deny": ["~/.vagrant", "D:/secrets"],
  "network": { "allow": ["13.107.6.0/24"], "deny": ["10.0.0.0/8"] }
}
```

| field | meaning |
|---|---|
| `deny` | extra unreadable locations; `~` expands to your home, other paths must be absolute |
| `network.allow` | CIDRs the container may reach; any entry flips egress to default-deny |
| `network.deny` | CIDRs refused even when egress is otherwise open |

Defaults already deny `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.azure`, `~/.kube`,
`~/.git-credentials`, `~/_netrc`, and the state files inside `~/.e`
(`config.json`, `connections.json`, `actions`, `install_id`, `sessions`) — `~/.e` itself stays readable
because managed worktrees live under it. Host-side tools (`write_file`,
`read_file`, `list_dir`) enforce the same list in-process, so no tool path
bypasses the fence. Network rules are CIDRs: the MXC V1 schema has no
hostname rules yet. A broken `policy.json` is an error, not a silent default.

## Headless

The `e-rpc` binary drives the same engine over JSONL on stdio — commands in,
events out — for scripts, IDEs, and other agents.

```bash
echo '{"id":1,"type":"send","text":"list the repo"}' | e-rpc
```

Commands are `send`, `reset` and `stop`. Events mirror the `Emitter` trait in
[`engine/mod.rs`](../src-tauri/src/engine/mod.rs): `token`, `reasoning`,
`activity`, `retry`, `compacted`, `tool_call`, `tool_result`, `message_end`,
`summary`, `done`, `error`. Anything you add to `Emitter` is available to the
GUI and the RPC transport at once.

Older clients retain the `send` acknowledgement. To distinguish an accepted
command from a completed run, negotiate version 2:

```jsonl
{"id":1,"type":"capabilities","version":2}
{"id":2,"type":"send","provider":"local","model":"fixture","text":"Explain this folder."}
{"id":3,"type":"reset"}
```

Use a provider/model pair from `capabilities`, or omit both to keep the
selected route. A v2 run emits correlated events with a `run_id` and
`sequence`, then a terminal response. Reset before selecting another recipient.
No desktop grants, interactive approvals, JS plugins or Codemode are inherited.
Version 2 omits commands and file writes when they would need a desktop
approval. Explicit local auto-approval or an available sandbox still applies.
Legacy version 1 direct Chat Completions clients retain noninteractive local
execution. Only use them with trusted clients.

For a restricted, read-only session without reading the desktop configuration
or starting stdio servers, set `E_BASE_URL` to a literal loopback endpoint,
set `E_MODEL` and optionally `E_WORKSPACE`, and run `e-rpc --local-only`.
The operator must ensure the local inference service is itself offline.

## Troubleshooting

| symptom | cause |
|---------|-------|
| plugin missing from Settings | no `plugin.json`, or the folder is not directly under `plugins/` |
| "unknown capability" | a typo in `capabilities`; the message lists the valid words |
| "needs the … capability" | the plugin called something its manifest never asked for |
| "no default export" | the entry file must `export default function (e) { … }` |
| "already a built-in tool" | rename the tool; built-ins win |
| tool never called | check the plugin's row in Settings → Extensions, then that the description says *when* to use it |
| skill not offered | no `SKILL.md`, or no `description` in the front matter |
| MCP server red | its error is on its row: usually the command is not on `PATH` |
| view missing from the pane's ＋ | the manifest did not ask for `views`, or the plugin failed to load |
| terminal opens but stays blank | the view is not answering `ESC[6n`. A shell's line editor asks where the cursor is and waits for the reply before drawing a prompt |
| terminal wraps its own prompt | the view never called `pty.resize`, so the shell still believes the old size |
| pane tabs vanished | `/reload` closes them: a view outliving its module would keep running the code you just edited away |
| changed a file, nothing happened | `/reload` (plugins, MCP). Skills need no reload |
