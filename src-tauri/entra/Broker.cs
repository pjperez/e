using Microsoft.Identity.Client;
using Microsoft.Identity.Client.Broker;

namespace E.Entra;

// Home identity survives guest access. LocalId is the object in the chosen tenant.
internal sealed record Account(Guid HomeId, Guid HomeTenant, Guid LocalId) : IAccount
{
    string IAccount.Username => string.Empty;
    string IAccount.Environment => "login.microsoftonline.com";
    AccountId IAccount.HomeAccountId => new($"{HomeId:D}.{HomeTenant:D}", HomeId.ToString("D"), HomeTenant.ToString("D"));

    internal void Validate()
    {
        if (HomeId == Guid.Empty || LocalId == Guid.Empty || !Broker.Organizational(HomeTenant))
            throw new Failure(Exit.Identity);
    }
}

internal sealed record Request(Guid ClientId, Guid Tenant, string Audience, bool Interactive, Account? Account);
internal sealed record Reply(Guid ClientId, Guid Tenant, string Audience, Account Account, long Expires, string? Token)
{
    public override string ToString() => nameof(Reply);
}
internal sealed class Failure(int code) : Exception
{
    internal int Code { get; } = code;
}

internal sealed record Resource(string Id, string[] Rights, bool UseDefault = false, params string[] Aliases)
{
    const string Mcp = "2a72489c-aab2-4b65-b93a-a91edccf33b8";
    const string DevOps = "499b84ac-1321-427f-aa17-267ca6975798";

    internal static Resource For(string audience) => audience switch
    {
        "Management" => new("https://management.azure.com/", ["user_impersonation"], true,
            "https://management.core.windows.net"),
        "Inference" => new("https://cognitiveservices.azure.com", ["user_impersonation"], true),
        "DevOpsRead" => new(Mcp, ["pipelines.read", "repos.read", "wit.read"], false,
            $"api://{Mcp}", "https://mcp.dev.azure.com"),
        "DevOpsWrite" => new(Mcp, ["repos.write", "wit.write"], false,
            $"api://{Mcp}", "https://mcp.dev.azure.com"),
        "Pipelines" => new(DevOps, ["vso.code", "vso.build_execute"], false, "https://app.vssps.visualstudio.com"),
        "Monitor" => new("https://api.loganalytics.io", ["Data.Read"]),
        "Vault" => new("https://vault.azure.net", ["user_impersonation"]),
        _ => throw new Failure(Exit.Scope)
    };

    internal string[] Scopes => UseDefault ? [$"{Id}/.default"] : Rights.Select(r => $"{Id}/{r}").ToArray();

    // Entra can return a superset of scopes already consented to this client.
    // Check WAM's granted scopes, not a decoded Microsoft-owned access token.
    internal bool Accepts(IEnumerable<string> granted)
    {
        var actual = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var scope in granted)
        {
            if (scope is "openid" or "profile" or "offline_access" or "email")
                continue;
            int slash = scope.LastIndexOf('/');
            if (slash >= 0)
            {
                string resource = scope[..slash].TrimEnd('/');
                if (!resource.Equals(Id.TrimEnd('/'), StringComparison.OrdinalIgnoreCase)
                    && !Aliases.Contains(resource, StringComparer.OrdinalIgnoreCase))
                    return false;
            }
            var right = scope[(slash + 1)..];
            if (right == ".default" && slash < 0) return false;
            actual.Add(right);
        }
        // Some responses explicitly list the corresponding inherited reads.
        if (Id == DevOps && actual.Contains("vso.build_execute")) actual.Remove("vso.build");
        if (Id == Mcp && actual.Contains("repos.write")) actual.Remove("repos.read");
        if (Id == Mcp && actual.Contains("wit.write")) actual.Remove("wit.read");
        return actual.SetEquals(Rights) || (UseDefault && actual.SetEquals([".default"]));
    }
}

internal static class Broker
{
    internal static bool Organizational(Guid tenant) => tenant != Guid.Empty
        && tenant != Guid.Parse("9188040d-6c67-4c5b-b112-36a304b66dad");

    internal static async Task<Reply> Acquire(Request request, nint owner, CancellationToken cancel)
    {
        cancel.ThrowIfCancellationRequested();
        if (!Organizational(request.Tenant) || request.ClientId == Guid.Empty)
            throw new Failure(Exit.Identity);
        if (request.Interactive && owner == 0)
            throw new Failure(Exit.Window);
        if (!request.Interactive && request.Account is null)
            throw new Failure(Exit.Reauth);
        request.Account?.Validate();
        var resource = Resource.For(request.Audience);
        var app = PublicClientApplicationBuilder.Create(request.ClientId.ToString("D"))
            .WithAuthority(AzureCloudInstance.AzurePublic, request.Tenant)
            .WithRedirectUri($"ms-appx-web://microsoft.aad.brokerplugin/{request.ClientId:D}")
            .WithBroker(new BrokerOptions(BrokerOptions.OperatingSystems.Windows) { Title = "e" })
            .Build();
        if (app is not PublicClientApplication client || !client.IsBrokerAvailable())
            throw new Failure(Exit.Unavailable);

        // MSAL normally falls back to a browser when a broker is unavailable.
        // This registration and this user gesture are specifically for WAM.
        var result = request.Interactive
            ? await app.AcquireTokenInteractive(resource.Scopes)
                .WithPrompt(Prompt.SelectAccount)
                .WithParentActivityOrWindow(owner)
                .WithUseEmbeddedWebView(false)
                .WithSystemWebViewOptions(new SystemWebViewOptions {
                    OpenBrowserAsync = _ => throw new Failure(Exit.Unavailable)
                })
                .ExecuteAsync(cancel)
            : await app.AcquireTokenSilent(resource.Scopes, request.Account!).ExecuteAsync(cancel);
        cancel.ThrowIfCancellationRequested();
        return Verify(request, result);
    }

    internal static Reply Verify(Request request, AuthenticationResult result)
    {
        if (result.AuthenticationResultMetadata?.TokenSource != TokenSource.Broker)
            throw new Failure(Exit.Unavailable);
        if (result.Account?.Environment?.ToLowerInvariant() is not
                ("login.microsoftonline.com" or "login.windows.net" or "login.microsoft.com" or "sts.windows.net")
            || !Guid.TryParse(result.TenantId, out var tenant) || tenant != request.Tenant
            || !Guid.TryParse(result.Account.HomeAccountId?.ObjectId, out var homeId)
            || !Guid.TryParse(result.Account.HomeAccountId.TenantId, out var homeTenant)
            || !Guid.TryParse(result.UniqueId, out var localId))
            throw new Failure(Exit.Identity);
        var account = new Account(homeId, homeTenant, localId);
        account.Validate();
        if (request.Account is not null && request.Account != account)
            throw new Failure(Exit.Identity);
        if (result.Scopes is null || !Resource.For(request.Audience).Accepts(result.Scopes))
            throw new Failure(Exit.Scope);
        if (!string.Equals(result.TokenType, "Bearer", StringComparison.OrdinalIgnoreCase)
            || string.IsNullOrEmpty(result.AccessToken) || result.ExpiresOn <= DateTimeOffset.UtcNow.AddMinutes(1))
            throw new Failure(Exit.Reauth);

        return new(request.ClientId, tenant, request.Audience, account,
            result.ExpiresOn.ToUnixTimeSeconds(), request.Interactive ? null : result.AccessToken);
    }
}
