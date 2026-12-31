using E.Entra;
using Microsoft.Identity.Client;
using System.IO.Pipes;
using System.Text.Json;

// Synthetic MSAL results only. Never create a broker client or read a real account.
var tenant = Guid.NewGuid();
var account = new E.Entra.Account(Guid.NewGuid(), Guid.NewGuid(), Guid.NewGuid());
var request = new Request(Guid.NewGuid(), tenant, "DevOpsRead", false, account);
string[] reads = ["openid", "profile", "offline_access", "pipelines.read", "repos.read", "wit.read"];
var expiry = DateTimeOffset.UtcNow.AddMinutes(30);
AuthenticationResult Result(string[]? scopes = null, Guid? owner = null, TokenSource source = TokenSource.Broker,
    DateTimeOffset? expires = null) => new(
    "synthetic.marker", false, account.LocalId.ToString(), expires ?? expiry, expiry,
    (owner ?? tenant).ToString(), account, "", scopes ?? reads, Guid.NewGuid(), "Bearer",
    new AuthenticationResultMetadata(source));

static void Denied(int expected, Action action)
{
    try { action(); }
    catch (Failure failure) when (failure.Code == expected) { return; }
    throw new Exception($"Missing broker rejection {expected}.");
}

var first = Broker.Verify(request with { Interactive = true, Account = null }, Result());
if (first.Account != account || JsonSerializer.Serialize(first).Contains("synthetic.marker"))
    throw new Exception("Connect must return only the guest and home account identifiers.");
var silent = Broker.Verify(request, Result());
if (silent.Token != "synthetic.marker" || silent.ToString().Contains("synthetic.marker"))
    throw new Exception("Only the private silent response may carry the synthetic bearer.");
Denied(Exit.Identity, () => Broker.Verify(request, Result(owner: Guid.NewGuid())));
Denied(Exit.Identity, () => Broker.Verify(request with { Account = account with { HomeId = Guid.NewGuid() } }, Result()));
Denied(Exit.Identity, () => Broker.Verify(request with { Account = account with { LocalId = Guid.NewGuid() } }, Result()));
Denied(Exit.Reauth, () => Broker.Verify(request, Result(expires: DateTimeOffset.UtcNow)));
Denied(Exit.Unavailable, () => Broker.Verify(request, Result(source: TokenSource.IdentityProvider)));
var foreign = Result();
foreign.Account = new ForeignAccount(foreign.Account);
Denied(Exit.Identity, () => Broker.Verify(request, foreign));

Denied(Exit.Scope, () => Broker.Verify(request, Result([.. reads, "Ado.Mcp.Tools"])));
Denied(Exit.Scope, () => Broker.Verify(request, Result([.. reads, "wit.write"])));
Denied(Exit.Scope, () => Broker.Verify(request, Result(["pipelines.read", "repos.read"])));
Denied(Exit.Scope, () => Broker.Verify(request, Result(["https://other.invalid/pipelines.read", "repos.read", "wit.read"])));
Denied(Exit.Scope, () => Broker.Verify(request with { Audience = "DevOpsWrite" }, Result()));
Denied(Exit.Scope, () => Broker.Verify(request with { Audience = "Pipelines" }, Result(["user_impersonation"])));
Denied(Exit.Scope, () => Broker.Verify(request with { Audience = "Inference" }, Result(["https://vault.azure.net/user_impersonation"])));
Denied(Exit.Scope, () => Resource.For("https://other.invalid"));
Broker.Verify(request with { Audience = "Pipelines" }, Result(["vso.code", "vso.build", "vso.build_execute"]));
Broker.Verify(request with { Audience = "DevOpsWrite" }, Result(["repos.write", "wit.write", "wit.read"]));
foreach (var service in new[] { "Management", "Inference", "DevOpsRead", "DevOpsWrite", "Pipelines", "Monitor", "Vault" })
    Broker.Verify(request with { Audience = service }, Result(Resource.For(service).Scopes));

if (OperatingSystem.IsWindows())
{
    using var pipe = new AnonymousPipeServerStream(PipeDirection.In, HandleInheritability.None);
    var client = pipe.ClientSafePipeHandle;
    var frame = BitConverter.GetBytes(client.DangerousGetHandle().ToInt64());
    Denied(Exit.Unavailable, () => E.Entra.Program.ReplyChannel(new MemoryStream(frame), 0));
    using var writer = E.Entra.Program.ReplyChannel(new MemoryStream(frame), Environment.ProcessId);
    client.SetHandleAsInvalid(); // writer owns the same test handle now.
    writer.WriteByte(42);
    if (pipe.ReadByte() != 42) throw new Exception("Private reply pipe failed.");
}
Console.WriteLine("Synthetic broker result checks passed.");

sealed class ForeignAccount(IAccount original) : IAccount
{
    public string Username => "";
    public string Environment => "login.microsoftonline.us";
    public AccountId HomeAccountId => original.HomeAccountId;
}
