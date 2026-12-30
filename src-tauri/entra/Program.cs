using System.Buffers.Binary;
using System.Diagnostics;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Text.Json;
using Microsoft.Identity.Client;
using Microsoft.Win32.SafeHandles;

namespace E.Entra;

// The native parent accepts only these codes, never an exception or service text.
internal static class Exit
{
    internal const int Unavailable = 10, Window = 11, Cancelled = 12, Reauth = 13,
        Identity = 14, Scope = 15, Failed = 16;
}

internal static class Program
{
    [DllImport("kernel32.dll")] static extern nint GetStdHandle(int handle);
    [DllImport("kernel32.dll")] static extern bool GetNamedPipeServerProcessId(nint pipe, out uint pid);
    [DllImport("user32.dll")] static extern nint GetForegroundWindow();
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(nint window, out uint pid);

    static bool At(string? path, string expected)
    {
        if (path is null) return false;
        if (path.StartsWith(@"\\?\", StringComparison.Ordinal)) path = path[4..];
        return expected.Equals(path, StringComparison.OrdinalIgnoreCase);
    }

    // No command-line or console token service: both private pipes must be
    // supplied by the same installed native host in this Windows session.
    static Process Host()
    {
        string root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), "e");
        string arch = RuntimeInformation.ProcessArchitecture switch
        {
            Architecture.Arm64 => "win-arm64",
            Architecture.X64 => "win-x64",
            _ => throw new Failure(Exit.Unavailable)
        };
        if (!Path.IsPathFullyQualified(root)
            || !At(Environment.ProcessPath, Path.Combine(root, "entra", "v1", arch, "e-entra.exe"))
            || !GetNamedPipeServerProcessId(GetStdHandle(-10), out uint input))
            throw new Failure(Exit.Unavailable);
        var host = Process.GetProcessById(checked((int)input));
        using var current = Process.GetCurrentProcess();
        if (host.SessionId != current.SessionId || host.StartTime > current.StartTime
            || !(At(host.MainModule?.FileName, Path.Combine(root, "e.exe"))
                || At(host.MainModule?.FileName, Path.Combine(root, "e-rpc.exe"))))
            throw new Failure(Exit.Unavailable);
        return host;
    }

    internal static AnonymousPipeClientStream ReplyChannel(Stream input, int hostId)
    {
        Span<byte> bytes = stackalloc byte[8];
        input.ReadExactly(bytes);
        nint handle = checked((nint)BinaryPrimitives.ReadInt64LittleEndian(bytes));
        if (handle <= 0 || handle == GetStdHandle(-10) || handle == GetStdHandle(-11)
            || handle == GetStdHandle(-12) || !GetNamedPipeServerProcessId(handle, out uint owner)
            || owner != hostId)
            throw new Failure(Exit.Unavailable);
        return new AnonymousPipeClientStream(PipeDirection.Out, new SafePipeHandle(handle, ownsHandle: true));
    }

    static nint Owner(Process host)
    {
        nint window = GetForegroundWindow();
        if (!host.ProcessName.Equals("e", StringComparison.OrdinalIgnoreCase) || window == 0
            || GetWindowThreadProcessId(window, out uint pid) == 0 || pid != host.Id)
            throw new Failure(Exit.Window);
        return window;
    }

    static async Task<int> Main(string[] args)
    {
        try
        {
            if (args.Length != 0 || !OperatingSystem.IsWindowsVersionAtLeast(10, 0, 17763))
                return Exit.Unavailable;
            using var host = Host();
            using var input = Console.OpenStandardInput();
            using var output = ReplyChannel(input, host.Id);
            var prefix = new byte[4];
            input.ReadExactly(prefix);
            int length = BinaryPrimitives.ReadInt32LittleEndian(prefix);
            if (length is < 1 or > 1024) return Exit.Failed;
            var data = new byte[length];
            input.ReadExactly(data);
            var request = JsonSerializer.Deserialize<Request>(data) ?? throw new Failure(Exit.Failed);
            using var cancel = new CancellationTokenSource(TimeSpan.FromSeconds(request.Interactive ? 240 : 45));
            // The parent keeps its write end open until completion. EOF is Stop,
            // including when the GUI disappears without sending another message.
            _ = Task.Run(() =>
            {
                try { input.ReadByte(); }
                finally { cancel.Cancel(); }
            });
            var reply = await Broker.Acquire(request, request.Interactive ? Owner(host) : 0, cancel.Token);
            if (cancel.IsCancellationRequested || host.HasExited) return Exit.Cancelled;
            JsonSerializer.Serialize(output, reply);
            return 0;
        }
        catch (Failure failure) { return failure.Code; }
        catch (OperationCanceledException) { return Exit.Cancelled; }
        catch (MsalException e) when (e.ErrorCode is MsalError.AuthenticationCanceledError or "access_denied")
        {
            return Exit.Cancelled;
        }
        catch (MsalException e) when (e.ErrorCode is "invalid_scope" or "invalid_resource")
        {
            return Exit.Scope;
        }
        catch (MsalUiRequiredException) { return Exit.Reauth; }
        catch { return Exit.Failed; }
    }
}
