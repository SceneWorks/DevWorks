# Verify owner-provisioned Windows Filtering Platform policy without changing the runner.
param(
    [Parameter(Mandatory)][ValidateSet('readiness','policy','process','audit')][string]$Mode,
    [Parameter(Mandatory)][string]$Desktop,
    [Parameter(Mandatory)][string]$Profile,
    [Parameter(Mandatory)][string]$DesktopSha,
    [string]$RuleName,
    [int]$AppPid,
    [long]$BeforeRecord,
    [long]$StartedMs
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class Dw472Egress {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern uint QueryDosDevice(string name, StringBuilder path, int size);
    [DllImport("shell32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern IntPtr CommandLineToArgvW(string commandLine, out int count);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr ptr);
    [StructLayout(LayoutKind.Sequential)]
    struct AuditInfo { public Guid subcategory; public uint flag; public Guid category; }
    [DllImport("advapi32.dll", SetLastError=true)]
    static extern bool AuditQuerySystemPolicy(ref Guid category, uint count, out IntPtr output);
    [DllImport("advapi32.dll")] static extern void AuditFree(IntPtr buffer);
    public static string DevicePath(string path) {
        var result = new StringBuilder(32768);
        if (QueryDosDevice(path.Substring(0, 2), result, result.Capacity) == 0)
            throw new Win32Exception();
        return result.ToString().Split('\0')[0] + path.Substring(2);
    }
    public static string[] Args(string commandLine) {
        int count;
        var ptr = CommandLineToArgvW(commandLine, out count);
        if (ptr == IntPtr.Zero) throw new Win32Exception();
        try {
            var args = new string[count];
            for (int i = 0; i < count; i++)
                args[i] = Marshal.PtrToStringUni(Marshal.ReadIntPtr(ptr, i * IntPtr.Size));
            return args;
        } finally { LocalFree(ptr); }
    }
    public static bool ConnectionAuditEnabled() {
        var id = new Guid("0cce9226-69ae-11d9-bed3-505054503030");
        IntPtr ptr;
        if (!AuditQuerySystemPolicy(ref id, 1, out ptr)) throw new Win32Exception();
        try { return Marshal.PtrToStructure<AuditInfo>(ptr).flag == 3; }
        finally { AuditFree(ptr); }
    }
}
'@
} catch {
    if ($Mode -ne 'readiness') { throw }
}

function Is-Any($Value) {
    ($null -eq $Value) -or ((@($Value).Count -eq 1) -and [string]$Value -ceq 'Any')
}

function Confirm-Policy {
    if ($RuleName -cnotmatch '^DevWorks-DW472-[A-Za-z0-9-]{1,128}$' -or
        (Get-FileHash -LiteralPath $Desktop -Algorithm SHA256).Hash -ine $DesktopSha) {
        throw 'Owner-provisioned rule or exact installed executable digest is invalid'
    }
    if ((Get-Service BFE).Status -ne 'Running' -or (Get-Service MpsSvc).Status -ne 'Running' -or
        @((Get-NetFirewallProfile -PolicyStore ActiveStore) | Where-Object Enabled -ne True).Count -ne 0 -or
        ![Dw472Egress]::ConnectionAuditEnabled()) {
        throw 'Windows Firewall and success/failure WFP auditing must be active on the test runner'
    }
    $rules = @(Get-NetFirewallRule -PolicyStore ActiveStore -Name $RuleName)
    if ($rules.Count -ne 1) { throw 'Expected one pre-provisioned exact Windows Firewall rule' }
    $rule = $rules[0]
    $program = $rule | Get-NetFirewallApplicationFilter
    $address = $rule | Get-NetFirewallAddressFilter
    $ports = $rule | Get-NetFirewallPortFilter
    $network = $rule | Get-NetFirewallInterfaceFilter
    $networkType = $rule | Get-NetFirewallInterfaceTypeFilter
    $service = $rule | Get-NetFirewallServiceFilter
    $security = $rule | Get-NetFirewallSecurityFilter
    if ($rule.Enabled -ne 'True' -or $rule.Profile -ne 'Any' -or $rule.Direction -ne 'Outbound' -or
        $rule.Action -ne 'Block' -or [string]$rule.EnforcementStatus -ne 'Full' -or
        $program.Program -ine $Desktop -or !(Is-Any $program.Package) -or !(Is-Any $address.LocalAddress) -or
        !(Is-Any $ports.Protocol) -or !(Is-Any $ports.LocalPort) -or !(Is-Any $ports.RemotePort) -or
        !(Is-Any $network.InterfaceAlias) -or !(Is-Any $networkType.InterfaceType) -or !(Is-Any $service.Service) -or
        !(Is-Any $security.LocalUser) -or !(Is-Any $security.RemoteUser) -or !(Is-Any $security.RemoteMachine) -or
        [string]$security.Authentication -notin @('','NotRequired') -or [string]$security.Encryption -notin @('','NotRequired')) {
        throw 'Active policy must block outbound traffic for this exact desktop on every network profile and interface'
    }
    @($address.RemoteAddress)
}

function Confirm-Process {
    $process = Get-CimInstance Win32_Process -Filter "ProcessId = $AppPid"
    if (!$process -or $process.ExecutablePath -ine $Desktop -or
        $process.SessionId -ne (Get-Process -Id $PID).SessionId) { throw 'PID did not belong to the exact interactive installation' }
    $sid = (Invoke-CimMethod -InputObject $process -MethodName GetOwnerSid).Sid
    if ($sid -ne [Security.Principal.WindowsIdentity]::GetCurrent().User.Value) { throw 'Unexpected desktop Windows owner' }
    $argv = [Dw472Egress]::Args($process.CommandLine)
    if ($argv.Count -ne 3 -or $argv[0] -ine $Desktop -or $argv[1] -cne '--data-dir' -or
        [IO.Path]::GetFullPath($argv[2]) -ine [IO.Path]::GetFullPath($Profile)) {
        throw 'Installed PID was not opened against the exact disposable profile'
    }
}

if ($Mode -eq 'readiness') {
    $readiness = [ordered]@{interactive=[Environment]::UserInteractive -and (Get-Process -Id $PID).SessionId -ne 0;
        baseFilteringEngine=$false; firewallService=$false; firewallProfiles=$false;
        connectionAuditSuccessAndFailure=$false; securityLogReadable=$false}
    try { $readiness.baseFilteringEngine = (Get-Service BFE).Status -eq 'Running' } catch {}
    try { $readiness.firewallService = (Get-Service MpsSvc).Status -eq 'Running' } catch {}
    try { $profiles = @(Get-NetFirewallProfile -PolicyStore ActiveStore)
          $readiness.firewallProfiles = $profiles.Count -eq 3 -and @($profiles | Where-Object Enabled -ne True).Count -eq 0 } catch {}
    try { $readiness.connectionAuditSuccessAndFailure = [Dw472Egress]::ConnectionAuditEnabled() } catch {}
    try { $readiness.securityLogReadable = $null -ne (Get-WinEvent -LogName Security -MaxEvents 1) } catch {}
    ConvertTo-Json -InputObject $readiness -Compress
    exit
}

$addresses = @(Confirm-Policy)
if ($Mode -eq 'process') { Confirm-Process }
if ($Mode -eq 'policy') {
    $record = (Get-WinEvent -LogName Security -MaxEvents 1).RecordId
    @{addresses=$addresses; record=[long]$record} | ConvertTo-Json -Compress
    exit
}
if ($Mode -eq 'process') {
    @{addresses=$addresses; processId=$AppPid} | ConvertTo-Json -Compress
    exit
}
if ($AppPid -le 0 -or $BeforeRecord -le 0 -or $StartedMs -le 0) { throw 'Missing exact proof audit boundary' }
$first = (Get-WinEvent -LogName Security -Oldest -MaxEvents 1).RecordId
$last = (Get-WinEvent -LogName Security -MaxEvents 1).RecordId
if ($first -gt $BeforeRecord -or $last -le $BeforeRecord) { throw 'Security audit interval was lost or reset' }
$device = [Dw472Egress]::DevicePath($Desktop)
$decimal = [string]$AppPid
$variants = @($decimal, "0x$('{0:x}' -f $AppPid)", "0x$('{0:x8}' -f $AppPid)", "0x$('{0:x16}' -f $AppPid)")
$pidFilters = ($variants | ForEach-Object { "Data[@Name='ProcessID']='$_'" }) -join " or "
$query = "*[System[(EventID=5156 or EventID=5157) and EventRecordID > $BeforeRecord] and EventData[$pidFilters]]"
try {
    $audit = @(Get-WinEvent -LogName Security -FilterXPath $query)
} catch {
    if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound*') { throw }
    $audit = @()
}
$events = @(
    foreach ($event in $audit) {
        $fields = @{}
        foreach ($data in ([xml]$event.ToXml()).Event.EventData.Data) { $fields[$data.GetAttribute('Name')] = $data.InnerText }
        $at = [DateTimeOffset]::new($event.TimeCreated).ToUnixTimeMilliseconds()
        if ($at -lt $StartedMs -or $fields['Application'] -ine $device -or $fields['Direction'] -ne '%%14593') { continue }
        @{id=$event.Id; atMs=$at; address=$fields['DestAddress']; port=[int]$fields['DestPort']; record=$event.RecordId}
    }
)
@{addresses=$addresses; events=$events; lastRecord=[long]$last} | ConvertTo-Json -Depth 4 -Compress
