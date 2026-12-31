# Architecture

`e` is a Windows x64 and Arm64 app. Its Rust host owns routes, workspaces,
permissions, tools, local session records and events. The selected engine
owns the agent loop. No cloud service or background daemon is required.

```
       Desktop (Tauri/WebView2)             e-rpc (JSONL)
                         \                  /
                    per-chat route and run
                     /                    \
       Native Chat / Responses       Optional Copilot SDK
                     \                    /
                    Rust tool dispatcher
             local tools | included adapters | trusted extensions
```

## Engines and data boundaries

`engine/route.rs` resolves a chat's exact provider, connection revision,
endpoint, model and protocol. Catalog fallback is for choosing defaults, not
for sending, resuming or compacting an existing chat. Changing a destination
requires a new chat. A protected chat additionally pins its grant. A fork
cannot discard that constraint.

`engine/provider.rs` keeps the native streaming loop. Responses uses ordered
local replay items, including opaque provider-specific state, without remote
conversation IDs. `engine/copilot.rs` instead runs a versioned, optional
Windows companion over stdio. The SDK owns continuation, inference and the
loop; tool callbacks return to `e`. The SDK is not treated as a model URL.
See the [component contract](../src-tauri/copilot/README.md).

`engine/dispatch.rs` binds tool calls to a run, its cancellation flag and its
workspace. Both engines and each nested script call use that boundary.
`engine/integrations/` contains first-party descriptors, per-run discovery
handles, HTTP MCP, scoped service clients and local receipts. A workspace
manifest cannot declare itself an included adapter. Native cloud consent is
separate from the WebView's local approval events and has no headless default.

Each turn, compaction and pending sign-in registers its project and exact
model route before it starts. Moving or closing a project stops its work;
replacing a grant stops only work bound to that grant. Saving settings checks
each pinned route, not the model picker default. Local tools check the run's
Stop flag, so editing another connection or reloading extensions cannot
interrupt an unrelated file write.

Protected mode is decided at process start, before extension loading. It
does not try to undo already-executed JavaScript. No user JS, external MCP,
terminal or shell runs in that profile. A user binds one project and canonical
root to a selected model recipient. Only approved result projections enter the
conversation. The application does not provide machine-wide data loss
prevention: other software, ordinary trusted plugins and the selected service
operate under their own permissions and retention policies.

## Local durability

`engine/persistence.rs` stages and flushes a sibling file before replacing
the original. The session store holds a writer lock and compares validated
record revisions before saving. A failed or incomplete index load must stop
startup before orphan cleanup. An interrupted turn is never automatically
resent. The previous validated record can be recovered from `.bak` with
the app closed. Credential migration does not back up plaintext keys.

Before an approved service mutation, a project-scoped journal records
dispatch intent. A missing acknowledgement leaves a hold on new mutations.
Checking the external system and marking a receipt reviewed releases the
hold; it does not replay the request or assert success. Remote verification
never uploads a checkout, and discarding unstaged local edits has no remote effect.

## Extension surfaces

The existing extension types remain available for ordinary local chats:

| surface | lives in | reaches the agent as |
|---------|----------|----------------------|
| **Tools** | `engine/tools.rs` (Rust) | a registry entry |
| **Included integrations** | `engine/integrations/` (Rust) | a filtered search and call pair |
| **Plugins** | `~/.e/plugins/`, `<project>/.e/plugins/` (TypeScript) | a proxied registry entry |
| **Skills** | `~/.e/skills/`, `~/.agents/skills/`, `<project>/.e/skills/` | prompt text, on demand |
| **MCP servers** | `~/.e/mcp.json` (external processes) | merged registry entries |

They converge deliberately: skills, plugins and MCP servers all end up as tools,
so the engine has exactly one pipeline to reason about.

## Principles

**The core is closed by default; the edges are open.** Adding a built-in tool
means compiling Rust. Everything a user is likely to want — a custom tool, a
command, a prompt package, an external server — happens in TypeScript or in a
separate process, with no recompile.

**Discovery, not installation.** The app scans well-known folders at startup and
on reload. Whatever is there is available. Nothing is registered into a
database, and removing a folder removes the extension.

**The event bus is the contract.** Plugins observe the same events the UI
does. If it exists on the `Emitter` trait in `engine/mod.rs`, a plugin can
listen to it.

**Capabilities are declared and enforced.** A plugin manifest lists what it
wants to touch — `tools`, `commands`, `events`, `ui`, `network`,
`session-read` — and the host hands out exactly that. A call to something the
manifest never asked for is refused and surfaced in Settings → Extensions, and
a capability nobody recognises stops the plugin loading. This bounds the API,
not the runtime: a plugin is still code you have chosen to run.

**Loaded on demand, reloadable.** A skill's `SKILL.md` is read when the model
asks for it; plugin modules and MCP servers reload without a restart
(`/reload`). Startup cost stays near zero.

## Tools

The `Tool` trait and `ToolRegistry` in
[`engine/tools.rs`](../src-tauri/src/engine/tools.rs). The registry is shared
across concurrently running sessions behind a mutex, and lookups clone the
`Arc<dyn Tool>` out before the tool runs, so a slow tool never blocks another
session.

Built-ins: `powershell`, `process_poll`, `process_kill`, `read_file`,
`write_file`, `edit_file`, `list_dir`, `skills`, `codemode`. See
[EXTENDING.md](EXTENDING.md) for the trait and a worked example.

Chat APIs are stateless, so every model call resends the conversation, and
the transcript is exactly what is sent — nothing is rewritten or dropped
behind the user's back (Pi's rule). Size is controlled where output is
produced instead: every tool result is capped at 2000 lines / 50KB
(`tools::cap_output`; command output keeps its tail, anything else its head),
with the full text saved under `%TEMP%\e-output\` and the path in the result,
and `read_file` pages with `offset`/`limit`. `edit_file` changes files by
exact replacement so a fix is not a full rewrite. `process_poll` blocks until
a job exits or its output settles, so waiting on a job costs one model call,
not one every few seconds. When a chat nears the model's window it is
compacted, visibly.

## Sandbox (MXC)

Sandbox mode moves the trust boundary from an approval prompt to the
operating system: command tools run inside Microsoft Execution Containers
(process containers, AppContainer-backed), and the approval gate is replaced
by the fence. `engine/mxc.rs` owns everything MXC — the policy
(`<workspace>/.e/policy.json`, see [EXTENDING.md](EXTENDING.md)), the
container request, and the host-side file-tool gates.

The recipe is not negotiable, because each piece of it was earned the hard
way (see `examples/mxc-spike.rs`): `ui.disable: false` or console executables
die at init with `0xC0000142`; the system drive read-only or desktop
PowerShell will not start; a deny list on top of that grant, because the deny
list — not omission — is what actually protects secrets; an explicit working
directory; and both pipes drained concurrently or a full stderr pipe freezes
stdout. Host-side tools (`write_file`, `read_file`, `list_dir`) never pass
through a container, so the same policy is enforced in-process at those
tools — the fence must not have a door that skips the OS.

Foreground commands run through the SDK's `run` (120s timeout, output
formatted identically to the plain path); background jobs keep their registry
and polling but hold the container handle instead of a pid (`jobs.rs`),
killing through it. Availability is probed once — a machine without
container support quietly behaves as prompt mode rather than breaking runs,
and Settings says so. Everything is inert until the toggle is on.

## Codemode

`codemode` (in `engine/codemode.rs`, the pattern is Pi's) lets the model emit
a JavaScript *program* instead of one tool call at a time: loops, retries,
filtering, `Promise.all` — with only the distilled result returning to the
conversation. One LLM round-trip replaces dozens.

The script never runs in Rust. The webview is the app's only JavaScript
runtime — the same rule plugins follow — so the tool ships the source across
as an event (`e:codemode_run`) and blocks. The frontend runs it in a
sandboxed iframe (`allow-scripts` only, CSP `default-src 'none'`), where the
only capability is a `tools` proxy: no filesystem, network, timers, or
imports. Each call the script makes round-trips back through
`codemode_tool_call`, which authorises it against the run in flight and gates
it exactly like a call the model made itself — plugin veto, approval for
risky tools, then execution. A script therefore cannot do anything the model
could not have done one call at a time; it can only do it with fewer
round-trips. Calls to `codemode` itself are refused (no recursion), a run
times out engine-side (600s — approvals count), and `e-rpc`, having no
JavaScript runtime, gets a fast refusal rather than a hang.

## Plugins

A plugin is a reviewable folder — a manifest and a module:

```
~/.e/plugins/hello/plugin.json
~/.e/plugins/hello/index.js
```

```json
{
  "name": "hello",
  "version": "0.1.0",
  "capabilities": ["tools", "events", "ui"],
  "entry": "index.js"
}
```

```js
export default function (e) {
  e.registerTool({
    name: "say_hi",
    description: "Echo a greeting.",
    parameters: { type: "object", properties: { name: { type: "string" } } },
    async run(args) { return "hi " + (args.name || "there"); }
  });
}
```

The module runs in the WebView that is already there — no embedded JS engine, no
second runtime. It is imported as a real ES module, so a plugin is written the
way any module is written. A plugin tool reaches the engine through a registry
proxy that emits `e:plugin_tool_call` and waits for `plugin_tool_result`,
guarded by a timeout, so a wedged plugin cannot hang a run; a tool whose name
would shadow a built-in is refused rather than silently ignored. Plugins can
also contribute `/commands`, raise toasts and confirmations, and refuse a tool
call outright: a `tool_call` listener returning `{ block: true, reason }` stops
it before it runs, and the hook is skipped entirely while no plugin is
listening.

## Skills

A skill is a folder containing a `SKILL.md` — YAML front matter with `name` and
`description`, then the instructions. Only the front matter is shown to the
model — every skill the project can see is enumerated in the `skills` tool's
schema, so it can name one instead of guessing — and the body is loaded when it
calls that tool, so a large skill costs nothing until it is needed.

Skills follow the Agent Skills convention, and `~/.agents/skills/` is scanned
alongside `~/.e/skills/`, so a skill written for another agent works here
unchanged. They are resolved against the chat's own project on every request,
which is why editing one needs no reload.

## MCP

Servers listed in `~/.e/mcp.json` (or a project's `.e/mcp.json`) are spawned as
subprocesses, handshaken, queried with `tools/list`, and merged into the
registry as `mcp_<server>_<tool>`. Calls round-trip through `tools/call`.

```json
{
  "servers": {
    "files": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] }
  }
}
```

Each server starts on its own thread and is read by another, with per-request
timeouts, so one that is slow to start delays nothing else and one that goes
quiet fails a single tool call rather than the run. The module is inert without
an `mcp.json`, so the cost of not using MCP is zero.

## Headless

The `e-rpc` binary runs the same engine with no GUI, speaking JSONL over stdio —
one JSON command per line in, events and responses out. That makes `e` embeddable
in editors, scripts, and other agents. Configured stdio servers start only in ordinary
mode. Desktop grants, native confirmations, Codemode and JavaScript plugins
are not inherited over stdio. See
[EXTENDING.md](EXTENDING.md#headless).

## Security

- **Plugins are folders, not binaries.** The manifest — name, version, requested
  capabilities — and the module source are all plain files you can read before
  running anything, and Settings → Extensions shows them, what each plugin
  registered, and anything that failed.
- **Capabilities are enforced, but they are not a sandbox.** The host hands a
  plugin exactly what its manifest declared and refuses the rest out loud. The
  module still runs in the app's WebView, so a plugin is only as trustworthy as
  its source; unticking it is one click and is remembered.
- **Skills are instructions the model may act on.** They are prompt content, not
  sandboxed code, and deserve the same review as any prompt you would paste in.
- **Risky tools are gated.** `powershell`, `write_file` and `edit_file` require explicit approval
  unless YOLO mode is on, and a plugin guard can refuse a call before the prompt
  is even shown.
- **MCP servers are separate processes** with their own stdio, their own `env`,
  and per-server enablement.

## Deliberately not built

- **No embedded plugin runtime.** No Node in Rust, no bundled JS engine —
  plugins run in the WebView the app already has.
- **No plugin framework.** A plugin is a folder with a manifest and a module. If
  that is not enough, it becomes a bigger plugin, not a bigger core.
- **No second SDK language.** The `Tool` trait is the only Rust surface;
  everything else is data in, events out.
- **No plugin registry or installer.** Copying a folder is the install step.
