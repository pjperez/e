# Optional Windows Entra broker

`e` uses Microsoft Authentication Library (MSAL.NET) 4.94.0 with Windows Web Account Manager (WAM). This component is separate from the base installer. It is not a CLI, service or token endpoint. It does not run at startup. Without the installed component, supported Windows desktop session and a verified registration, delegated routes are unavailable; there is no fallback to an ambient account, Azure CLI, PAT, browser, embedded login or another provider.

## Registration and consent

1. Have the publisher or tenant administrator verify a **public client** registration in the intended public-cloud Microsoft Entra organization. Use the actual application (client) GUID and directory (tenant) GUID, not a service's resource ID, a domain, `common`, `organizations` or a personal account.
2. In **Authentication → Mobile and desktop applications**, register `ms-appx-web://microsoft.aad.brokerplugin/{client_id}`, substituting that application's GUID. Configure it as a native public client; enable **Allow public client flows** where required by the service. Do not create secrets, web callbacks or implicit grants. See [Microsoft's WAM setup](https://learn.microsoft.com/entra/msal/dotnet/acquiring-tokens/desktop-mobile/wam).
3. In **API permissions**, remove unrelated defaults and select only the **delegated** permissions for the enabled operations below. Arrange tenant-admin consent where required. Verify the resource enterprise application exists in this tenant, and minimize the user's Azure RBAC / DevOps project permissions independently. Public application IDs and scope names below are resource identifiers, **not** an app registration for `e`.
4. In trusted settings, save access for the exact project and destination. Connect each authorized audience separately, keeping `e` in the foreground and selecting the same work/school account each time. A missing right, unexpected additional scope, disabled broker or policy challenge is a stop, not authorization to try broader permissions.

| Audience | MSAL scope(s) in public Azure | Registration and service requirements |
| --- | --- | --- |
| Management | `https://management.azure.com//.default` | Azure Service Management `user_impersonation`; read rights at the selected resources. The [double slash is deliberate](https://learn.microsoft.com/entra/identity-platform/scopes-oidc#trailing-slash-and-default). |
| Inference | `https://cognitiveservices.azure.com/.default` | [Azure OpenAI data plane](https://learn.microsoft.com/azure/developer/ai/how-to/switching-endpoints), delegated Cognitive Services access (`user_impersonation` where exposed), e.g. [Cognitive Services OpenAI User](https://learn.microsoft.com/azure/foundry-classic/openai/how-to/role-based-access-control) on the selected resource. Not ARM or a generic Foundry project API. |
| DevOpsRead | `2a72489c-aab2-4b65-b93a-a91edccf33b8/` + `pipelines.read`, `repos.read`, `wit.read` | [Azure DevOps MCP](https://learn.microsoft.com/azure/devops/mcp-server/remote-mcp-server?view=azure-devops#oauth-scopes); Entra-backed organization. The native adapter must also constrain tools, actions and projects and set read-only mode. |
| DevOpsWrite | Same MCP resource ID + `repos.write`, `wit.write` | Separate consent for PR and work item comments. These scopes grant more than comments; the host must approve and restrict each action. Never grant `Ado.Mcp.Tools`. |
| Pipelines | `499b84ac-1321-427f-aa17-267ca6975798/` + `vso.code`, `vso.build_execute` (includes `vso.build`) | [Azure DevOps REST](https://learn.microsoft.com/azure/devops/integrate/get-started/authentication/entra-oauth?view=azure-devops), not MCP. [Read pinned YAML](https://learn.microsoft.com/rest/api/azure/devops/git/items/get?view=azure-devops-rest-7.1) and [run a verified pipeline](https://learn.microsoft.com/rest/api/azure/devops/pipelines/runs/run-pipeline?view=azure-devops-rest-7.1) only with project/repository/definition restrictions. If the tenant doesn't expose the [granular scopes](https://learn.microsoft.com/azure/devops/integrate/get-started/authentication/oauth?view=azure-devops#oauth-scopes), do not enable this route; no broad `user_impersonation` fallback. |
| Monitor | `https://api.loganalytics.io/Data.Read` | [Log Analytics API](https://learn.microsoft.com/azure/azure-monitor/logs/api/access-api), delegated `Data.Read` and query permission on the selected workspace. The current query endpoint is `api.loganalytics.azure.com`; this does not change the token resource. |
| Vault | `https://vault.azure.net/user_impersonation` | [Azure Key Vault](https://learn.microsoft.com/entra/identity-platform/scopes-oidc), delegated `user_impersonation`; only the secret-get rights required for the approved binding. |

[Entra may combine previously granted permissions](https://learn.microsoft.com/entra/identity-platform/delegated-access-primer) for one resource/client/user, and initial `.default` consent can cover all statically configured APIs. Minimize and pre-consent registrations accordingly. Do not combine MCP read and write permissions on the same client when this produces a superset. The broker rejects mixed/broader results. Use separate clients and project grants, or leave writes disabled if the host supports only one grant. An interactive connection to one service never silently enables another.

## Build and installation

Use a Windows .NET 10 SDK. From the repository root:

```powershell
dotnet restore .\src-tauri\entra\e-entra.csproj --locked-mode
dotnet publish .\src-tauri\entra\e-entra.csproj -c Release -r win-arm64 --no-restore
dotnet publish .\src-tauri\entra\e-entra.csproj -c Release -r win-x64 --no-restore
dotnet run --project .\src-tauri\entra\tests\BrokerChecks.csproj -c Release
```

Publish **all** files in `src-tauri\entra\bin\Release\net10.0\<rid>\publish` as a verified, versioned payload for the matching host CPU. An administrator installs the complete payload under the machine's default `Program Files\e\entra\v1\<rid>\` (`win-arm64` or `win-x64`) with standard non-user-writable Program Files ACLs. Install the matching machine-wide .NET 10 runtime. Require a supported interactive Windows session (minimum build 17763). No automatic download, registration, provisioning or runtime installation is performed. Do not run the helper directly.

Only the installed `Program Files\e\e.exe` can start interactive acquisition. An installed `e-rpc.exe` in that same directory is silent-only. Development checkouts, custom install roots, alternate helpers on `PATH` and shell/console clients are intentionally excluded. The host supplies private pipes and a minimal environment. The helper validates the pipe owner, executable paths and Windows session; a prompt must have a foreground window belonging to the GUI. There are no token arguments, log messages or RPC returns. Both output streams are discarded; the silent reply travels over a dedicated, non-inheritable pipe to the native adapter. Never expose `token` via a command, plugin, tool or event.

## Lifecycle and release gate

The native host must issue a fresh opaque binding ID on resource, project, policy or destination changes. It must recheck authorization before consuming a bearer and constrain its destination and redirects. `sign_in` pins the WAM home identity and tenant-local object, tenant, client and approved audiences in non-roaming Windows Credential Manager. App records contain no tokens. `token` uses only the pinned account, coalesces identical in-flight acquisitions and never prompts. On `reauth_required`, start a new trusted sign-in, not a replay of an operation. Stop or disconnect invalidates pending acquisition. `disconnect` forgets this app's binding, not Windows accounts, WAM's cache, tenant consent or already accepted service jobs. Version the helper and credential namespace together when changing these scope sets.

The Windows Arm64 feasibility build (SDK 10.0.405, MSAL native interop 0.20.8) produced **5,376,900 bytes** for `win-arm64` and **5,204,832 bytes** for `win-x64` before signing or compression, excluding .NET. This measures the optional payload, not the installer. The synthetic MSAL checks ran on Arm64; isolated Rust tests also ran as x64 under emulation. No actual broker, credentials, organization or resource were used.

Synthetic tests and cross-publishing do **not** prove live sign-in. Before release, verify trusted installation, actual WAM window parenting, cancellation, account removal, reauthentication, guest identity, consent, returned scopes/audiences, access denial, disconnect and protected-host isolation in an approved non-production tenant on **both native CPUs**. No client registration or tenant is shipped. Verify the distribution's origin, signatures and package integrity as part of installation; the host checks installed paths, not publisher signatures.
