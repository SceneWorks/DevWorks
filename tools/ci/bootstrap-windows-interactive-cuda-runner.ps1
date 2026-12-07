[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
if ($env:GITHUB_REPOSITORY -cne 'SceneWorks/DevWorks' -or
    $env:GITHUB_REF -cne 'refs/heads/feature/dw-f22' -or
    $env:GITHUB_EVENT_NAME -cne 'workflow_dispatch' -or
    $env:COMPUTERNAME -ine 'MICHAEL-TRX50') {
    throw 'This operation requires the approved DevWorks feature and shared Windows host'
}
if (-not $env:ACTIONS_RUNNER_INPUT_TOKEN) {
    throw 'The scoped runner registration token is missing'
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$interactiveSessions = @(
    Get-CimInstance Win32_Process -Filter "Name = 'explorer.exe' AND SessionId > 0" |
        ForEach-Object {
            $desktopOwner = Invoke-CimMethod -InputObject $_ -MethodName GetOwnerSid
            if ($desktopOwner.ReturnValue -eq 0 -and $desktopOwner.Sid -eq $identity.User.Value) {
                $_.SessionId
            }
        } | Sort-Object -Unique
)
if ($interactiveSessions.Count -eq 0) {
    throw 'The runner account has no signed-in Windows desktop'
}

$devHostRoot = (Resolve-Path -LiteralPath $env:DEV_HOST_ROOT).ProviderPath
if (-not (Test-Path -LiteralPath (Join-Path $devHostRoot '.dev-host-root') -PathType Leaf)) {
    throw 'The configured dev-host root lacks its marker'
}
$localHost = Join-Path (Join-Path $devHostRoot 'hosts') $env:COMPUTERNAME
$runnerHome = Join-Path $localHost 'runner'
if (-not (Test-Path -LiteralPath $localHost -PathType Container)) {
    throw 'The shared Windows host has no managed dev-host directory'
}
foreach ($directory in @($devHostRoot, (Join-Path $devHostRoot 'hosts'), $localHost)) {
    if ((Get-Item -LiteralPath $directory).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw 'Runner installation requires a physical dev-host directory'
    }
}
if (-not (Test-Path -LiteralPath $runnerHome -PathType Container)) {
    New-Item -ItemType Directory -Path $runnerHome | Out-Null
}
if ((Get-Item -LiteralPath $runnerHome).Attributes -band [IO.FileAttributes]::ReparsePoint) {
    throw 'Runner installation requires a physical dev-host runner directory'
}

$runnerName = 'devworks-windows-cuda-interactive'
$taskName = 'DevWorks Windows CUDA Qualification Listener'
$installation = Join-Path $runnerHome $runnerName
if ((Test-Path -LiteralPath $installation) -or (Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue)) {
    throw 'The dedicated runner directory or task already exists'
}
New-Item -ItemType Directory -Path $installation | Out-Null
$acl = Get-Acl -LiteralPath $installation
$acl.SetAccessRuleProtection($true, $false)
foreach ($sid in @($identity.User.Value, 'S-1-5-18', 'S-1-5-32-544')) {
    $principalSid = [Security.Principal.SecurityIdentifier]::new($sid)
    $permission = [Security.AccessControl.FileSystemAccessRule]::new(
        $principalSid, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow')
    $acl.SetAccessRule($permission)
}
Set-Acl -LiteralPath $installation -AclObject $acl

$archiveName = 'actions-runner-win-x64-2.338.2.zip'
$archive = Join-Path $installation $archiveName
Invoke-WebRequest -UseBasicParsing -TimeoutSec 180 -OutFile $archive -Uri (
    "https://github.com/actions/runner/releases/download/v2.338.2/$archiveName")
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine
    'a1f17aa987fc8158bc7521d284912267a0d01b7c2c4684b33c86783b5e8221cc') {
    throw 'The GitHub Actions runner archive checksum did not match'
}
Expand-Archive -LiteralPath $archive -DestinationPath $installation
Remove-Item -LiteralPath $archive

$configArguments = @(
    '--unattended', '--url', 'https://github.com/SceneWorks', '--name', $runnerName,
    '--runnergroup', 'devworks-interactive-cuda',
    '--labels', 'cuda,real-weights,devworks-cuda,devworks-cuda-interactive', '--work', '_work'
)
Push-Location $installation
try {
    & .\config.cmd @configArguments
    if ($LASTEXITCODE -ne 0) { throw 'GitHub Actions runner registration failed' }
} finally {
    Remove-Item Env:ACTIONS_RUNNER_INPUT_TOKEN -ErrorAction SilentlyContinue
    Pop-Location
}

$launcher = Join-Path $installation 'start-interactive.cmd'
@'
@echo off
for %%I in ("%~dp0..\..\..\..") do set "DEV_HOST_ROOT=%%~fI"
call "%~dp0run.cmd"
'@ | Set-Content -LiteralPath $launcher -Encoding Ascii
$actionArguments = '-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -Command "& .\start-interactive.cmd"'
$action = New-ScheduledTaskAction -Execute (Join-Path $PSHOME 'powershell.exe') -Argument $actionArguments -WorkingDirectory $installation
$principal = New-ScheduledTaskPrincipal -UserId $identity.Name -LogonType Interactive -RunLevel Limited
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity.Name
$settings = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -ExecutionTimeLimit ([TimeSpan]::Zero)
Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Trigger $trigger -Settings $settings | Out-Null
Start-ScheduledTask -TaskName $taskName

$listener = Join-Path $installation 'bin/Runner.Listener.exe'
$deadline = [DateTime]::UtcNow.AddSeconds(60)
do {
    $process = Get-CimInstance Win32_Process -Filter "Name = 'Runner.Listener.exe' AND SessionId > 0" |
        Where-Object { $_.ExecutablePath -ieq $listener -and $_.SessionId -in $interactiveSessions } |
        Select-Object -First 1
    if ($process) {
        Write-Host "The dedicated listener is running in Windows desktop session $($process.SessionId)"
        return
    }
    Start-Sleep -Seconds 2
} while ([DateTime]::UtcNow -lt $deadline)
$taskResult = (Get-ScheduledTaskInfo -TaskName $taskName).LastTaskResult
throw "The dedicated listener did not reach the signed-in desktop. Scheduled task result $taskResult."
