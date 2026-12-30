# Optional Copilot component for e (Windows)

This is a separate Cargo package. Neither the SDK nor a Copilot runtime is linked into the desktop app. Native chats do not require this component. There is no automatic download, update, account discovery or fallback to another provider.

## Build and install

1. From this directory, with Windows MSVC Rust **1.94+** for the same architecture as e, run:

   ```powershell
   cargo test -j 1 --locked
   cargo build --release -j 1 --locked
   ```

   The [official SDK 2.0.16](https://github.com/microsoft/copilot-sdk/tree/v2.0.16/rust) is pinned. Its `runtime` feature alone can acquire binaries at **build** time. `default-features = false` plus `local-runtime` prevents that acquisition, including when building from another directory. The adapter explicitly chooses `SpawnedStdio`; it does not load an in-process runtime.

2. Review [GitHub's runtime license](https://github.com/github/copilot-cli/blob/v1.0.129/LICENSE.md) and, **only if desired**, obtain one intact GitHub Copilot CLI 1.0.129 runtime package from the [official release](https://github.com/github/copilot-cli/releases/tag/v1.0.129):

   | Windows architecture | File | Download bytes |
   | --- | --- | ---: |
   | x64 | `github-copilot-1.0.129-win32-x64.tgz` | 161,355,818 |
   | Arm64 | `github-copilot-1.0.129-win32-arm64.tgz` | 164,520,048 |

   Do **not** substitute the standalone CLI ZIP, a `PATH` entry, a project binary or a partial extraction. GitHub lists PowerShell 6+ for the Windows CLI. See the SDK's [external runtime layout](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/docs/setup/local-cli.md).

3. Point the **trusted build** at the local file, for example on Arm64:

   ```powershell
   .\target\release\e-copilot.exe install "$HOME\Downloads\github-copilot-1.0.129-win32-arm64.tgz"
   $component = "$env:LOCALAPPDATA\e\copilot\2.0.16\e-copilot.exe"
   ```

   `install` checks length and the SHA-256 pinned in the published SDK's `cli-version-in-process.txt`, extracts the package intact and probes the runtime version and protocol (4) before publishing the directory by rename. The probe does not submit a prompt. An interrupted `.install-*` directory is never active. Each launch checks the installed wrapper and `runtime.node` against the local install receipt. Protect this per-user directory like any installed executable: a process able to replace the companion or receipt is **not** isolated by these checks.

## Choose one route per chat

- **Copilot account**: an eligible GitHub.com user and an approved [GitHub OAuth app with device flow enabled](https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps#device-flow) are required. In an interactive terminal, run `& $component sign-in 'YOUR_APPROVED_CLIENT_ID'` with the app's **public client ID**, not a token or client secret. Open the displayed GitHub address yourself, check the app, account and `read:user` permission, and enter the displayed code. No OpenAI key is needed. The component stores the grant in Windows Credential Manager, not the CLI profile. An expired grant requires explicit sign-in again. Stop active chats before `& $component sign-out`; this forgets the local credential, not the authorization on GitHub.
- **Copilot BYOK**: choose an explicit OpenAI-compatible HTTPS base URL, named model and bearer key in e. Keyless loopback endpoints (`127.0.0.1`, `[::1]`) may also use HTTP. Use Chat Completions or Responses. No GitHub identity is loaded. CAPI is disabled; the [SDK HTTP callback](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/rust/src/copilot_request_handler.rs) permits only that session, model, operation URL and e function tools. It attaches the key itself, rejects redirects and WebSockets, and sets `store: false` for Responses. Server-managed continuations, hosted tools, alternate models and auxiliary destinations are rejected, not silently substituted. Azure-specific key headers, vault values and Entra BYOK are not supported.

The host accepts text only and supplies the current tool schemas, including an empty list for a tool-free review. When a recipient is pinned, both the stored GitHub login and the runtime-authenticated login must match it case-insensitively before the prompt is submitted. SDK-native permissions are denied. Custom tool handlers return to e's dispatcher for actual authorization. A turn owns a fresh Windows Job and no listening port. A job controls lifetime, **not** OS access. Empty mode, isolated state, restricted tools and telemetry settings do not constitute an offline or sandbox guarantee. A selected remote model still receives authorized content.

## Recovery and removal

The SDK's private local state is in `%LOCALAPPDATA%\e\copilot\state\<chat-id>`. It can contain prompts, permitted tool output and model replies. Resume requires the original account or endpoint, API, model and exact ID. Interrupted operations must be reconciled before resuming; no pending SDK work is replayed automatically. Deleting the stopped chat in e removes its app-owned continuation without starting Copilot.

To disable or reinstall, stop Copilot chats and move `2.0.16` out of the component directory. Install a fresh verified copy or restore a trusted matching build. Credentials and continuations are separate. Do not redistribute the runtime from this build: it is user-supplied. Any future packaging must satisfy the linked license conditions, preserve the unmodified runtime and notices, and include the SDK's [MIT notice](https://github.com/microsoft/copilot-sdk/blob/v2.0.16/LICENSE) and applicable dependency notices.

The automated fixtures use in-memory SDK RPC, synthetic state, a loopback failure response and Windows test processes. They do not validate a real runtime, sign-in, model behavior, network scope, retention or billing. Verify those separately on both Windows architectures with explicit consent before enabling protected workloads.
