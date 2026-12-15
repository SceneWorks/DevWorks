# Run from an administrator-owned copy of the reviewed Windows proof scripts.
param(
    [Parameter(Mandatory)][string]$Directory,
    [Parameter(Mandatory)][ValidatePattern('^[a-f0-9]{32}$')][string]$Session,
    [Parameter(Mandatory)][string]$RunnerSid,
    [Parameter(Mandatory)][ValidateRange(1,65535)][int]$DesktopSession,
    [Parameter(Mandatory)][string]$Desktop,
    [Parameter(Mandatory)][string]$Profile,
    [Parameter(Mandatory)][ValidatePattern('^[a-f0-9]{64}$')][string]$DesktopSha,
    [Parameter(Mandatory)][ValidatePattern('^DevWorks-DW472-[A-Za-z0-9-]{1,128}$')][string]$RuleName,
    [Parameter(Mandatory)][ValidateRange(1,360)][int]$Minutes,
    [switch]$HealthOnly
)
$ErrorActionPreference = 'Stop'
# The operator installs this script in a protected directory. Keep the script
# compiler's temporary files there as well.
$env:TEMP = $PSScriptRoot
$env:TMP = $PSScriptRoot

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

public static class DwAuditExchange {
    [StructLayout(LayoutKind.Sequential)]
    struct FileInfo {
        public uint Attributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME Created, Accessed, Written;
        public uint Volume, SizeHigh, SizeLow, Links, IndexHigh, IndexLow;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct SecurityAttributes {
        public int Length;
        public IntPtr Descriptor;
        public int InheritHandle;
    }
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    struct RenameInfo {
        public uint Flags;
        public IntPtr RootDirectory;
        public uint FileNameLength;
        public char FileName;
    }
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security,
        uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFileW(string path, uint access, uint share, ref SecurityAttributes security,
        uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool GetFileInformationByHandle(SafeFileHandle file, out FileInfo info);
    [DllImport("kernel32.dll")] static extern uint GetFileType(SafeFileHandle file);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool SetFileInformationByHandle(SafeFileHandle file, int kind, byte[] info, uint size);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateDirectoryW(string path, ref SecurityAttributes security);

    static FileInfo Inspect(SafeFileHandle file, bool directory) {
        FileInfo info;
        if (!GetFileInformationByHandle(file, out info)) throw new Win32Exception();
        // Reject reparse points, devices, and files with another name.
        if (((info.Attributes & 0x10) != 0) != directory || (info.Attributes & 0x400) != 0 ||
            GetFileType(file) != 1 || (!directory && info.Links != 1))
            throw new IOException("The audit exchange requires physical files and directories.");
        return info;
    }
    public static SafeFileHandle KeepDirectory(string path) {
        // Open the entry itself and keep it from being renamed while it is trusted.
        var file = CreateFileW(path, 0x80, 3, IntPtr.Zero, 3, 0x02200000, IntPtr.Zero);
        try {
            if (file.IsInvalid) throw new Win32Exception();
            Inspect(file, true);
            return file;
        } catch { file.Dispose(); throw; }
    }
    public static void CreateDirectory(string path, byte[] descriptor) {
        var buffer = GCHandle.Alloc(descriptor, GCHandleType.Pinned);
        try {
            var security = new SecurityAttributes {
                Length = Marshal.SizeOf(typeof(SecurityAttributes)),
                Descriptor = buffer.AddrOfPinnedObject()
            };
            // Create it with the final owner and DACL. An existing entry is an error.
            if (!CreateDirectoryW(path, ref security)) throw new Win32Exception();
        } finally { buffer.Free(); }
    }
    public static string ReadRequest(string path) {
        using (var file = CreateFileW(path, 0x80000000, 1, IntPtr.Zero, 3, 0x00200000, IntPtr.Zero)) {
            if (file.IsInvalid) {
                var error = Marshal.GetLastWin32Error();
                // The bounded polling loop can retry an unpublished or still-open request.
                if (error == 2 || error == 32) return null;
                throw new Win32Exception(error);
            }
            var info = Inspect(file, false);
            if (info.SizeHigh != 0 || info.SizeLow == 0 || info.SizeLow > 4096)
                throw new IOException("The audit request has an invalid size.");
            using (var stream = new FileStream(file, FileAccess.Read))
            using (var reader = new BinaryReader(stream)) {
                var bytes = reader.ReadBytes((int)info.SizeLow);
                if (bytes.Length != info.SizeLow) throw new IOException("Incomplete audit request.");
                return new UTF8Encoding(false, true).GetString(bytes);
            }
        }
    }
    public static void PublishResponse(string pending, string response, byte[] bytes, byte[] descriptor) {
        var buffer = GCHandle.Alloc(descriptor, GCHandleType.Pinned);
        try {
            var security = new SecurityAttributes {
                Length = Marshal.SizeOf(typeof(SecurityAttributes)),
                Descriptor = buffer.AddrOfPinnedObject()
            };
            const uint GenericWriteAndDelete = 0x40010000;
            using (var file = CreateFileW(pending, GenericWriteAndDelete, 0, ref security, 1, 0x80, IntPtr.Zero)) {
                if (file.IsInvalid) throw new Win32Exception();
                using (var output = new FileStream(file, FileAccess.Write)) {
                    output.Write(bytes, 0, bytes.Length);
                    output.Flush();
                    ReplaceResponse(file, response);
                }
            }
        } finally { buffer.Free(); }
    }
    static void ReplaceResponse(SafeFileHandle pending, string response) {
        const int FileRenameInfoEx = 22;
        const uint ReplaceIfExists = 1, PosixSemantics = 2;
        byte[] name = Encoding.Unicode.GetBytes(response);
        int nameOffset = Marshal.OffsetOf(typeof(RenameInfo), "FileName").ToInt32();
        int lengthOffset = Marshal.OffsetOf(typeof(RenameInfo), "FileNameLength").ToInt32();
        byte[] info = new byte[nameOffset + name.Length + 2];
        Buffer.BlockCopy(BitConverter.GetBytes(ReplaceIfExists | PosixSemantics), 0, info, 0, 4);
        Buffer.BlockCopy(BitConverter.GetBytes(name.Length), 0, info, lengthOffset, 4);
        Buffer.BlockCopy(name, 0, info, nameOffset, name.Length);
        for (int attempt = 0; attempt != 50; ++attempt) {
            if (SetFileInformationByHandle(pending, FileRenameInfoEx, info, (uint)info.Length)) return;
            int error = Marshal.GetLastWin32Error();
            // A temporary open during the atomic replacement can surface as
            // ACCESS_DENIED as well as SHARING_VIOLATION or LOCK_VIOLATION.
            if (error != 5 && error != 32 && error != 33) throw new Win32Exception(error);
            Thread.Sleep(100);
        }
        throw new IOException("The audit response could not be replaced.");
    }
}
'@

function New-ExchangeDirectory($Path, [switch]$Requests) {
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true, $false)
    $acl.SetOwner($administrators)
    foreach ($sid in @($administrators, $system)) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $sid, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
    }
    $rights = if ($Requests) { 'ReadAndExecute,CreateFiles' } else { 'ReadAndExecute' }
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($runner, $rights, 'Allow'))
    if ($Requests) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $runner, 'Modify', 'ObjectInherit', 'InheritOnly', 'Allow'))
    } else {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $runner, 'ReadAndExecute', 'ObjectInherit', 'InheritOnly', 'Allow'))
    }
    [DwAuditExchange]::CreateDirectory($Path, $acl.GetSecurityDescriptorBinaryForm())
}

function Invoke-Egress($Mode, [hashtable]$Values = @{}) {
    $command = @('-NoLogo','-NoProfile','-NonInteractive','-File',$egressScript,'-Mode',$Mode,
        '-Desktop',$Desktop,'-Profile',$Profile,'-DesktopSha',$DesktopSha,'-RuleName',$RuleName)
    foreach ($name in $Values.Keys) { $command += @("-$name", [string]$Values[$name]) }
    $json = & (Join-Path $PSHOME 'powershell.exe') @command
    if ($LASTEXITCODE -ne 0) { throw "The scoped Windows Security check failed ($Mode)." }
    $json | ConvertFrom-Json
}

function Test-PositiveInteger($Value) {
    ($Value -is [int] -or $Value -is [long]) -and $Value -gt 0
}

$administrators = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
$system = [Security.Principal.SecurityIdentifier]::new('S-1-5-18')
$runner = [Security.Principal.SecurityIdentifier]::new($RunnerSid)
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (!$principal.IsInRole($administrators) -or $runner -in @($system,$administrators)) {
    throw 'Run the witness as an administrator with the limited desktop account as its reader.'
}
$responseAcl = [Security.AccessControl.FileSecurity]::new()
$responseAcl.SetAccessRuleProtection($true, $false)
$responseAcl.SetOwner($administrators)
foreach ($sid in @($administrators, $system, $runner)) {
    $rights = if ($sid -eq $runner) { 'ReadAndExecute' } else { 'FullControl' }
    $responseAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, $rights, 'Allow'))
}
$responseDescriptor = $responseAcl.GetSecurityDescriptorBinaryForm()

$egressScript = Join-Path $PSScriptRoot 'windows-egress.ps1'
$root = [IO.Path]::GetFullPath($Directory)
$managed = [IO.Path]::GetFullPath((Join-Path $env:DEV_HOST_ROOT "hosts/$env:COMPUTERNAME/runner")).TrimEnd('\') + '\'
$Desktop = [IO.Path]::GetFullPath($Desktop)
$Profile = [IO.Path]::GetFullPath($Profile)
$profileMatch = [IO.Path]::GetFileName($Profile)
if (!$root.StartsWith($managed, [StringComparison]::OrdinalIgnoreCase) -or
    $profileMatch -cnotmatch '^DevWorks CUDA Qualification \d+-\d+ Data$' -or
    [IO.Path]::GetFileName($Desktop) -cne 'devworks-desktop.exe' -or
    [IO.Path]::GetFileName([IO.Path]::GetDirectoryName($Desktop)) + ' Data' -cne $profileMatch) {
    throw 'Bind the witness to the managed runner directory and exact disposable Windows installation.'
}
if (Test-Path -LiteralPath $root) { throw 'Choose a fresh audit witness directory.' }

$locks = [Collections.Generic.List[Microsoft.Win32.SafeHandles.SafeFileHandle]]::new()
try {
    $parents = [Collections.Generic.List[string]]::new()
    for ($parent = [IO.DirectoryInfo]::new($root).Parent; $parent; $parent = $parent.Parent) {
        $parents.Insert(0, $parent.FullName)
    }
    foreach ($parent in $parents) { $locks.Add([DwAuditExchange]::KeepDirectory($parent)) }
    New-ExchangeDirectory $root
    $locks.Add([DwAuditExchange]::KeepDirectory($root))
    $requests = Join-Path $root 'requests'
    $responses = Join-Path $root 'responses'
    New-ExchangeDirectory $requests -Requests
    New-ExchangeDirectory $responses
    $locks.Add([DwAuditExchange]::KeepDirectory($requests))
    $locks.Add([DwAuditExchange]::KeepDirectory($responses))
    $requestFile = Join-Path $requests 'request.json'
    $responseFile = Join-Path $responses 'response.json'
    $pendingResponse = Join-Path $responses 'pending.json'
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    $sequence = 0
    $lastRequest = $null
    $mark = $null
    $boot = $null
    $desktopProcess = $null
    while ($deadline.Elapsed.TotalMinutes -lt $Minutes) {
        $raw = [DwAuditExchange]::ReadRequest($requestFile)
        if (!$raw) { Start-Sleep -Milliseconds 100; continue }
        $request = $raw | ConvertFrom-Json
        if (!(Test-PositiveInteger $request.sequence)) { throw 'Missing Windows witness sequence.' }
        if ($request.sequence -eq $sequence -and $raw -ceq $lastRequest) {
            Start-Sleep -Milliseconds 100
            continue
        }
        if ($request.sequence -ne $sequence + 1 -or $request.session -isnot [string] -or $request.session -cne $Session -or
            $request.nonce -isnot [string] -or $request.nonce -cnotmatch '^[a-f0-9]{32}$' -or
            $request.kind -isnot [string] -or $request.kind -cnotin @('health','policy','process','audit')) {
            throw 'Invalid Windows witness request.'
        }
        $fields = @('session','sequence','nonce','kind')
        if ($request.kind -cin @('process','audit')) { $fields += @('pid','startedMs') }
        if ($request.kind -ceq 'audit') { $fields += @('record','final') }
        if (Compare-Object $fields @($request.PSObject.Properties.Name) -CaseSensitive) {
            throw 'Unexpected Windows witness request fields.'
        }
        if ($HealthOnly -ne ($request.kind -ceq 'health')) { throw 'Request differs from the approved witness mode.' }

        switch -CaseSensitive ($request.kind) {
            'health' { $result = Invoke-Egress 'health' }
            'policy' {
                if ($mark) { throw 'Finish the previous audit before marking another boot.' }
                $mark = Invoke-Egress 'policy'
                $markedMs = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
                $result = @{addresses=@($mark.addresses); ruleName=$mark.ruleName; record=$mark.record}
            }
            'process' {
                if (!$mark -or $boot -or !(Test-PositiveInteger $request.pid) -or $request.pid -gt [int]::MaxValue -or
                    !(Test-PositiveInteger $request.startedMs) -or $request.startedMs -lt $markedMs) {
                    throw 'Invalid new boot identity.'
                }
                $desktopProcess = Get-Process -Id $request.pid
                # Keep this handle until the final query so Windows cannot reuse its PID.
                $null = $desktopProcess.Handle
                $creation = [DateTimeOffset]::new($desktopProcess.StartTime).ToUnixTimeMilliseconds()
                $identity = Invoke-Egress 'process' @{
                    AppPid=$request.pid; ExpectedOwnerSid=$RunnerSid; ExpectedSession=$DesktopSession
                }
                if ($identity.creationMs -ne $creation -or $creation -lt $request.startedMs) {
                    throw 'Desktop process does not match its launch boundary.'
                }
                $boot = @{pid=$request.pid; startedMs=$request.startedMs; creationMs=$identity.creationMs}
                $result = $identity
            }
            'audit' {
                if (!$mark -or !$boot -or !(Test-PositiveInteger $request.pid) -or $request.pid -ne $boot.pid -or
                    !(Test-PositiveInteger $request.startedMs) -or $request.startedMs -ne $boot.startedMs -or
                    !(Test-PositiveInteger $request.record) -or $request.record -ne $mark.record -or $request.final -isnot [bool]) {
                    throw 'Invalid installed boot audit interval.'
                }
                if ($desktopProcess.HasExited -ne $request.final) { throw 'The bound process is in the wrong audit phase.' }
                if ($request.final -and $desktopProcess.ExitCode -ne 0) { throw 'The bound process did not close cleanly.' }
                if ($request.final) { Start-Sleep -Seconds 2 }
                $result = Invoke-Egress 'audit' @{
                    AppPid=$boot.pid; StartedMs=$boot.creationMs; BeforeRecord=$mark.record; MarkerSha=$mark.markerSha
                }
                if ($request.final) {
                    $desktopProcess.Dispose()
                    $desktopProcess = $null
                    $mark = $null
                    $boot = $null
                }
            }
        }
        $response = @{session=$Session; sequence=$request.sequence; nonce=$request.nonce; kind=$request.kind; result=$result} |
            ConvertTo-Json -Depth 8 -Compress
        $bytes = [Text.Encoding]::UTF8.GetBytes($response)
        if ($bytes.Length -gt 262144) { throw 'The scoped Windows witness response exceeded its limit.' }
        [DwAuditExchange]::PublishResponse($pendingResponse, $responseFile, $bytes, $responseDescriptor)
        $sequence = $request.sequence
        $lastRequest = $raw
        if ($HealthOnly) { return }
    }
} finally {
    if ($desktopProcess) { $desktopProcess.Dispose() }
    foreach ($handle in $locks) { $handle.Dispose() }
}
