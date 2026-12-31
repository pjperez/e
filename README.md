<p align="center">
  <img src="design/brand/e-banner.svg" alt="e - agent harness" width="760">
</p>

<h3 align="center">A minimal, expandable agent harness.</h3>

<p align="center">
  Your models. Your keys. Your tools.<br>
  A fast native workspace for agents you can see, steer, and extend.
</p>

<p align="center">
  <a href="https://github.com/pjperez/e/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/pjperez/e?style=flat-square&label=release&color=8b5cf6"></a>
  <a href="https://eharness.dev"><img alt="Windows x64 and Arm64" src="https://img.shields.io/badge/Windows-x64%20%7C%20Arm64-8b5cf6?style=flat-square"></a>
  <a href="https://eharness.dev"><img alt="eharness.dev" src="https://img.shields.io/badge/%E2%86%92-eharness.dev-8b5cf6?style=flat-square"></a>
</p>

<p align="center">
  <a href="#why-e">Why e</a> ·
  <a href="#install">Install</a> ·
  <a href="#extend-e">Extend</a> ·
  <a href="#trust">Trust</a> ·
  <a href="#develop">Develop</a>
</p>

## Why e

`e` keeps the agent workspace focused: connect a model, open a project, and get
to work.

| | |
|---|---|
| **Bring the model you want** | Use compatible Chat Completions or Responses endpoints, Azure OpenAI deployments, Foundry Local, the optional Copilot SDK, or several at once. Each chat remembers its destination. |
| **Watch the work happen** | Follow responses, reasoning, tool calls, results, and retries as they happen. Usage and reported costs appear when available. |
| **Stay in control** | Approve built-in command and file-writing tools, stop a run at any point, or steer it with a new instruction. Other chats can keep working in the background. |
| **Keep projects clean** | Organize persistent chats by project. Fork and search conversations, and optionally give new Git tasks their own managed worktree. |
| **Make it yours** | Add reusable skills, JavaScript plugins, MCP servers, custom tools, commands, guards, file browsers, terminals, and side-pane views. |
| **Investigate with the agent** | Discover included Microsoft Learn and Azure tools on demand. Bind private reads to one project and model recipient; approve changes separately. |
| **Do more per turn** | Codemode: the agent writes a small sandboxed JavaScript program that drives its tools in loops and in parallel — every call still approved like its own — so one turn can do the work of many. |

No `e` account is required. Add your provider, choose a folder, and start.

## Install

Windows x64 or Arm64, using the built-in Windows PowerShell 5.1:

```powershell
irm https://eharness.dev/install.ps1 -OutFile $env:TEMP\e.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File $env:TEMP\e.ps1
```

The bootstrapper selects the right installer and verifies it against the signed
release manifest before launch.

> The installer is not yet Authenticode-signed, so Windows shows an unknown
> publisher.

## Get started

1. Choose a service under **Connect a model**. To add another later, open **Settings → Connections → Add connection**.
2. Enter a model ID or Azure deployment name. On supported services, **Find models** lets you choose from a list. Select **Save and use model**. This does not send a test prompt or sign you in.
3. Select **Open folder** for project work, or work without a folder. Pick the model below the message box.
4. Ask `e` to investigate, build, fix, review, or automate.

Use <kbd>Ctrl</kbd>+<kbd>N</kbd> or `/new` to start a separate chat without
clearing the current one. <kbd>Ctrl</kbd>+<kbd>K</kbd> searches chats,
<kbd>Ctrl</kbd>+<kbd>M</kbd> opens the model picker, and
<kbd>Ctrl</kbd>+<kbd>,</kbd> opens Settings. In search and the model picker,
move with the arrow keys, select with Enter and dismiss with Esc.
Press <kbd>Esc</kbd> in the composer to stop, <kbd>Ctrl</kbd>+<kbd>Enter</kbd>
to steer, type `@path` to include a file, paste an image, or use `/help` to see
the available commands. **Stop** returns queued messages to the draft rather
than sending them. Drafts and pasted images stay with the chat until you quit.

### Choose your engine

| Connection | What you need |
|---|---|
| OpenAI or compatible service | Choose **Use OpenAI address** and supply your key, or enter a compatible service URL. Chat Completions is the default. For supporting endpoints, choose **More options → API format → Responses**; `e` requests `store: false`. |
| Azure OpenAI or Foundry | An HTTPS resource URL, deployment name and API key, or a protected Entra/Key Vault binding. No account listing permission is needed to enter a deployment manually. |
| Foundry Local | The explicit `127.0.0.1` or `[::1]` address and port of an installed service. Project reads only; no cloud tools, automatic model downloads or server startup. |
| GitHub Copilot → My GitHub account | A compatible [optional Windows component and sign-in](src-tauri/copilot/README.md) and an eligible account. No OpenAI key. |
| GitHub Copilot → My own API | The same optional component with a fixed endpoint, model and protocol. No Copilot-hosted fallback. |

Below the message box, pick a connection and model. Set **Reasoning** beside
the picker when supported. **Auto** leaves the choice to the service.
Selecting a row marked **Start new chat** leaves the previous conversation and
draft in place. **Context** shows the current window separately from cumulative
usage. Select it for exact counts or estimates, the active limit and reported
costs. A **default** limit is e’s budget, not a capacity reported by the service.
To get another opinion, use **Review
with…** on a run summary, select tracked files and preview the exact text.
Approval creates a separate one-turn chat without tools or prior history.

### Included agent integrations (preview)

**Settings → Agent tools** lists nine independent switches. The
adapters ship with the app; the Copilot runtime and [Windows Entra broker](src-tauri/entra/README.md)
are separate components. No service is contacted just because a switch is on.

For public documentation, ask the agent to look up a Microsoft API and approve
the search terms. For private access, install the broker, enable **Run settings →
Protected mode**, save and restart. Open a real project, select a model, then
use **Project access** to review the exact recipient and sign in by service.
Protected mode is deliberately narrower: project file reads and included
operations, no shell, local writes, user JavaScript or third-party MCP servers.

Start with a read-only request such as “Explain the failed step in build 417.”
See [integration scopes and limits](docs/EXTENDING.md#included-agent-integrations)
before enabling comments or remote verification. Live account, tenant and
runtime compatibility must be confirmed in your environment.

## Extend e

Start small and add only what your workflow needs:

- **Skills** package repeatable instructions in `SKILL.md` and load only when
  needed.
- **Plugins** add tools, commands, safety guards, notifications, project views,
  file browsers, and terminals.
- **MCP servers** bring external tools into the same model-facing tool set.

Extensions can be global or live with a project. Reload plugins and MCP servers
without restarting `e`; skill edits are available on the next turn.

Working examples include a custom tool, Git guard, project browser, terminal,
skill, and MCP configuration:

- [`examples/`](examples)
- [Extension guide](docs/EXTENDING.md)

`e-rpc` provides a headless JSONL interface for editors, automation, and
embedding.

## Trust

- Chats, checkpoints, project settings and recovery receipts stay local. No Blob uploads, run capsules or background synchronization.
- Provider keys are stored in Windows Credential Manager.
- The selected model receives prompts and authorized results. Service calls send their required parameters to the selected service. Provider and CI retention rules still apply.
- Disabling an integration does not undo an accepted write. Check uncertain receipts in **Project access** before trying again.
- **Discard unstaged changes** is not a per-run undo: after confirmation it restores **all** unstaged tracked edits in the chat folder, including manual edits. It does not affect staged changes, untracked files or Azure actions.
- In the desktop app, built-in PowerShell, `write_file` and `edit_file` calls ask for approval unless you choose a sandbox or auto-approval in **Run settings**.
- Local tools run with your Windows user permissions — or, in sandbox mode,
  inside Microsoft Execution Containers: writes fenced to the workspace,
  secrets denied, network rules per project (`.e/policy.json`).
- Plugins and MCP servers are code you choose to run; install only what you
  trust.

## Develop

<details>
<summary><b>Build from source</b></summary>

Requires Node.js 18 or newer, Rust stable, MSVC build tools, and WebView2.
The renderer tests (`npm test`) use native TypeScript support in Node.js 22.18 or newer.

```powershell
npm ci
npm run tauri dev
```

Create a release build:

```powershell
npm run tauri build
```

</details>

<br>

| Documentation | |
|---|---|
| [Extending e](docs/EXTENDING.md) | Tools, skills, plugins, MCP, and `e-rpc` |
| [Architecture](docs/ARCHITECTURE.md) | Core boundaries and extension surfaces |
| [Design](docs/DESIGN.md) | Visual system and interface principles |
| [Roadmap](docs/ROADMAP.md) | Shipped work and what comes next |
