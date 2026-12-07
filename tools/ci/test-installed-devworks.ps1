param(
    [Parameter(Mandatory)][string]$Package,
    [Parameter(Mandatory)][string]$Tests,
    [Parameter(Mandatory)][string]$Output,
    [Parameter(Mandatory)][string]$Source,
    [ValidateRange(1, [int]::MaxValue)][int]$ExpectedSchema,
    [string]$CandidateSchema,
    [ValidateSet('x64','arm64')][string]$Architecture = 'x64',
    [switch]$ProbeIncomingMcp,
    [switch]$ManagedRelease,
    [switch]$LocalInference,
    [switch]$UnsignedQualification
)

. (Join-Path $PSScriptRoot 'windows-test-installer.ps1')
$target = Get-TestInstallerTarget $Architecture
$runtime = [Runtime.InteropServices.RuntimeInformation]
if ($runtime::OSArchitecture.ToString() -ine $Architecture -or $runtime::ProcessArchitecture.ToString() -ine $Architecture) {
    throw "Expected native $Architecture Windows and PowerShell"
}
if ($LocalInference) {
    if ($Architecture -cne 'x64') { throw 'The CUDA LLM runtime requires Windows x64' }
    $gpuDriver = @(nvidia-smi.exe --query-gpu=name,driver_version --format=csv,noheader)
    if ($LASTEXITCODE -ne 0 -or $gpuDriver.Count -eq 0) { throw 'No qualified NVIDIA driver is available' }
}
if ($UnsignedQualification -and (-not $LocalInference -or $ManagedRelease)) {
    throw 'Unsigned qualification only supports the CUDA test installer'
}
if ($UnsignedQualification) {
    if (-not $CandidateSchema -or $ExpectedSchema) {
        throw 'Unsigned qualification requires the exact candidate migration metadata'
    }
    $schema = Get-Content -LiteralPath $CandidateSchema -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
    $ExpectedSchema = [int]$schema.version
} elseif ($ExpectedSchema -notin @(76, 78, 79, 80, 82, 87, 91, 92) -or $CandidateSchema) {
    throw 'Expected an approved signed installer schema'
}
if (-not $UnsignedQualification) { $signTool = Get-TestSignTool $Architecture }
$msiName = if ($ManagedRelease) { "DevWorks-0.1.0-windows-$Architecture.msi" } else {
    "DevWorks-Test-windows-$Architecture.msi"
}
$msi = Join-Path $Package $msiName
$receiptName = if ($UnsignedQualification) { 'unsigned.json' } else { 'signed.json' }
$receipt = Get-Content -LiteralPath (Join-Path $Package $receiptName) -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
$cudaIdentity = $null
$msiHash = if ($UnsignedQualification) {
    $cudaIdentity = Get-CudaQualificationIdentity
    Assert-CudaQualificationRun $receipt $cudaIdentity
    if ($receipt.installer.productCode -cne $cudaIdentity.productCode -or
        $receipt.installer.upgradeCode -cne $cudaIdentity.upgradeCode) {
        throw 'Unexpected CUDA qualification installer identity in the receipt'
    }
    if ($receipt.signing -cne 'unsigned' -or (Get-AuthenticodeSignature -LiteralPath $msi).Status -ne 'NotSigned') {
        throw 'Expected an unsigned qualification MSI'
    }
    Get-Sha256 $msi
} else { (Get-VerifiedTestSignature $msi $signTool).sha256 }
if ($receipt.source -cne $Source -or $receipt.architecture -cne $Architecture -or
    $msiHash -cne $receipt.installer.sha256) {
    throw 'MSI provenance does not match the approved build'
}
$installerApi = New-Object -ComObject WindowsInstaller.Installer
$database = $installerApi.OpenDatabase($msi, 0)
try {
    Assert-TestMsiArchitecture $database $Architecture
    if ($cudaIdentity) { Assert-CudaQualificationMsi $database $cudaIdentity }
} finally {
    $null = [Runtime.InteropServices.Marshal]::ReleaseComObject($database)
}

$layout = Get-TestInstallLayout -ManagedRelease:$ManagedRelease -CudaQualification $cudaIdentity
$profile = $layout.profile
if ($cudaIdentity) {
    Assert-CleanCudaQualification $cudaIdentity $layout
} else {
    $clean = $layout.machine + $layout.installed + $layout.shortcut + $profile + $layout.currentUser
    if ($ManagedRelease) { $clean += Join-Path (Split-Path -Parent $layout.installed) '.DevWorks-updates' }
    if ((Test-Path -LiteralPath $clean) -contains $true) {
        throw 'Expected a clean Windows user profile for MSI qualification'
    }
}
$work = Split-Path -Parent $Output
if ($ManagedRelease) {
    New-Item -ItemType Directory -Path $layout.installed -Force | Out-Null
    $foreign = Join-Path $layout.installed 'current'
    [IO.File]::WriteAllText($foreign, 'foreign state', [Text.Encoding]::ASCII)
    Invoke-TestMsi $msi '/i' (Join-Path $work 'foreign-install.log') -ExpectedExitCode 1603
    if ([IO.File]::ReadAllText($foreign) -cne 'foreign state' -or
        @(Get-TestProductContexts (Get-TestProductCode $msi)).Count -ne 0) {
        throw 'A rejected bootstrap changed a foreign managed install'
    }
    Remove-Item -LiteralPath $foreign
    Remove-Item -LiteralPath $layout.installed
}
Invoke-TestMsi $msi '/i' (Join-Path $work 'install.log')
$productCode = Confirm-TestInstallScope $msi $layout
$image = $layout.installed
$imageNames = $script:payloadNames
$launcher = Join-Path $layout.installed $layout.launcher
if ($ManagedRelease) {
    $pointer = Join-Path $layout.installed 'current'
    $digest = [IO.File]::ReadAllText($pointer, [Text.Encoding]::ASCII)
    if ($digest -cne $receipt.payload['devworks-desktop.exe'].sha256 -or
        (Get-VerifiedTestSignature $launcher $signTool).sha256 -cne $digest) {
        throw 'The stable launcher or initial version pointer does not match the signed image'
    }
    $image = Join-Path $layout.installed "versions\$digest"
    $imageNames = @('devworks-desktop.exe', 'devworks-pdf-worker.exe', 'pdf-notices.zip')
    Assert-ExactFiles $image $imageNames
    Invoke-TestMsi $msi '/i' (Join-Path $work 'repair.log') -ExpectedExitCode 1603 -Properties @('REINSTALL=ALL')
    if ([IO.File]::ReadAllText($pointer) -cne $digest -or
        (Get-Sha256 $launcher) -cne $digest -or (Get-Sha256 (Join-Path $image 'devworks-desktop.exe')) -cne $digest) {
        throw 'A rejected repair rewrote the managed installer state'
    }
}
foreach ($name in $imageNames) {
    $path = Join-Path $image $name
    if ($UnsignedQualification) {
        if ($name.EndsWith('.exe')) { Assert-UnsignedTestPe $path $target.machine }
        $expectedHash = $receipt.payload[$name]
        $hash = Get-Sha256 $path
    } elseif ($name.EndsWith('.exe')) {
        $expectedHash = $receipt.payload[$name].sha256
        $null = Get-TestPeSubsystem $path $target.machine
        $hash = (Get-VerifiedTestSignature $path $signTool).sha256
    } else {
        $expectedHash = $receipt.payload[$name].sha256
        $hash = Get-Sha256 $path
    }
    if ($hash -cne $expectedHash) { throw "Installed bytes differ for $name" }
}
$desktop = Join-Path $image 'devworks-desktop.exe'
$desktopSubsystem = if ($ManagedRelease) { 2 } else { 3 }
if ((Get-TestPeSubsystem $launcher $target.machine) -ne 2 -or
    (Get-TestPeSubsystem $desktop $target.machine) -ne $desktopSubsystem) {
    throw 'Installed Start launcher or desktop subsystem differs from the requested mode'
}

$releaseJson = Join-Path $work 'release-evidence.json'
$releaseStderr = Join-Path $work 'release-evidence.stderr'
$diagnosticProfile = ''
if ($UnsignedQualification) {
    Assert-TestInteractiveDesktop
    Invoke-TestDesktopRelease $desktop $releaseJson $releaseStderr
    $diagnosticProfile = $profile
}
$shortcutDesktop = Start-TestShortcutWindow $layout.shortcut $desktop 'DevWorks' 90 $diagnosticProfile
$null = $shortcutDesktop.Handle
if (-not $shortcutDesktop.CloseMainWindow() -or -not $shortcutDesktop.WaitForExit(30000) -or
    $shortcutDesktop.ExitCode -ne 0 -or -not (Test-Path -LiteralPath (Join-Path $profile 'workspace.sqlite'))) {
    if ($UnsignedQualification) { Write-TestShortcutDiagnostics $profile }
    throw 'The Start shortcut did not start and close cleanly in the isolated test profile'
}
if ($UnsignedQualification) {
    $startup = Get-Content -LiteralPath (Join-Path $profile 'shortcut-desktop.stderr') -Raw -ErrorAction SilentlyContinue
    if ($startup -notmatch 'devworks: runtime booted' -or $startup -notmatch 'devworks: window closed') {
        Write-TestShortcutDiagnostics $profile
        throw 'The Start shortcut window did not boot and close the DevWorks runtime in its pristine profile'
    }
}

$png = Join-Path $work 'first-frame.png'
$stderr = Join-Path $work 'app.stderr'
$launchArgs = @('--data-dir', ('"{0}"' -f $profile), '--screenshot', ('"{0}"' -f $png), '--close-after-secs', '40')
$process = Start-Process -FilePath $desktop -ArgumentList $launchArgs -PassThru -RedirectStandardError $stderr
if (-not $process.WaitForExit(120000)) {
    $process.Kill()
    throw 'The installed desktop did not exit cleanly'
}
Get-Content -LiteralPath $stderr | Write-Host
if ($process.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $png -PathType Leaf) -or
    (Get-Item -LiteralPath $png).Length -le 64 -or
    (Get-Content -LiteralPath $stderr -Raw) -notmatch 'devworks: runtime booted' -or
    (Get-Content -LiteralPath $stderr -Raw) -notmatch 'devworks: window closed') {
    throw 'The installed desktop did not boot the real runtime and render a frame'
}
if (-not $UnsignedQualification) {
    Invoke-TestDesktopRelease $desktop $releaseJson $releaseStderr
}
$evidenceText = Get-Content -LiteralPath $releaseJson -Raw -Encoding utf8
$evidence = $evidenceText | ConvertFrom-Json -AsHashtable
if ($evidence.target -cne $target.rust -or $evidence.build -cne $Source -or
    $evidence.migrations.Count -ne $ExpectedSchema -or
    ($ManagedRelease -and $evidence.version -cne '0.1.0')) { throw 'Unexpected installed build or migration catalogue' }
if ($UnsignedQualification) {
    $latest = $evidence.migrations[-1]
    if ($latest.version -ne $schema.version -or $latest.checksum -cne $schema.checksum -or
        $latest.minimumReader -ne $schema.minimumReader -or $latest.minimumWriter -ne $schema.minimumWriter) {
        throw 'The installed migration catalogue differs from the candidate source metadata'
    }
}
if ($LocalInference) {
    $local = $evidence['localInference']
    if ($null -eq $local -or $local.Contains('catalogError')) { throw 'Cannot read the installed CUDA LLM catalog' }
    $catalog = $local['catalog']
    if ($catalog['platform'] -cne 'cuda' -or $catalog['backend'] -cne 'candle' -or
        -not $catalog['text_llm_ids'] -or $catalog['snapshot_preparer_backends'] -cnotcontains 'candle' -or
        $catalog['generator_ids'] -or $catalog['audio_backend']) {
        throw 'The installed application does not contain the LLM-only CUDA catalog'
    }
}
@'
import json
import sqlite3
import sys
from pathlib import Path

profile, release = (Path(value) for value in sys.argv[1:3])
schema = int(sys.argv[3])
expected = json.loads(release.read_text(encoding="utf-8"))["migrations"]
database = sqlite3.connect((profile / "workspace.sqlite").resolve().as_uri() + "?mode=ro", uri=True)
if sys.argv[4] == "candidate":
    writer, reader = expected[-1]["minimumWriter"], expected[-1]["minimumReader"]
else:
    writer, reader = {
        76: (76, 68), 78: (78, 68), 79: (79, 68), 80: (80, 80),
        82: (82, 70), 87: (87, 84), 91: (91, 91), 92: (91, 91),
    }[schema]
assert database.execute("SELECT schema_version, minimum_writer, minimum_reader FROM store_meta").fetchone() == (schema, writer, reader)
assert database.execute("PRAGMA user_version").fetchone() == (schema,)
assert database.execute("SELECT version, checksum FROM schema_migrations ORDER BY version").fetchall() == [
    (row["version"], row["checksum"]) for row in expected
]
assert database.execute("SELECT shutdown_state FROM app_boots ORDER BY started_at DESC LIMIT 2").fetchall() == [
    ("Clean",), ("Clean",)
]
'@ | python -I - $profile $releaseJson $ExpectedSchema $(if ($UnsignedQualification) { 'candidate' } else { 'signed' })
if ($LASTEXITCODE -ne 0) { throw 'Installed profile or boot evidence did not verify' }

if ($ProbeIncomingMcp) {
    $database = Join-Path $profile 'workspace.sqlite'
    $databaseHash = Get-Sha256 $database
    $probe = [Diagnostics.ProcessStartInfo]::new($desktop)
    $probe.UseShellExecute = $false
    $probe.CreateNoWindow = $true
    $probe.RedirectStandardOutput = $true
    $probe.RedirectStandardError = $true
    $probe.ArgumentList.Add('mcp')
    $probe.ArgumentList.Add('--data-dir')
    $probe.ArgumentList.Add($profile)
    $probe.Environment['DEVWORKS_MCP_TOKEN'] = 'unregistered-package-probe'
    $bridge = [Diagnostics.Process]::Start($probe)
    try {
        $stdout = $bridge.StandardOutput.ReadToEndAsync()
        $stderr = $bridge.StandardError.ReadToEndAsync()
        if (-not $bridge.WaitForExit(15000)) {
            $bridge.Kill()
            $bridge.WaitForExit()
            throw 'Installed MCP bridge survived without the desktop'
        }
        if ($bridge.ExitCode -eq 0 -or $stdout.Result.Length -ne 0 -or
            $stderr.Result -notmatch 'devworks mcp:' -or (Get-Sha256 $database) -cne $databaseHash) {
            throw 'Installed MCP bridge did not fail closed without changing the store'
        }
    } finally {
        $bridge.Dispose()
    }
}

$env:DEVWORKS_PDF_PACKAGED_DESKTOP = $desktop
& (Join-Path $Tests 'pdf_worker.exe') --skip native_crash_timeout_and_cancel_reap_the_worker --nocapture
if ($LASTEXITCODE -ne 0) { throw 'Installed PDF worker qualification failed' }
& (Join-Path $Tests 'document_extraction.exe') --nocapture
if ($LASTEXITCODE -ne 0) { throw 'Installed Documents qualification failed' }

$sentinel = Join-Path $profile 'retain-on-uninstall.txt'
'Retain this test profile' | Set-Content -LiteralPath $sentinel -Encoding utf8NoBOM
$before = Get-Sha256 $sentinel
$profileDatabase = Join-Path $profile 'workspace.sqlite'
$databaseBefore = Get-Sha256 $profileDatabase
if ($ManagedRelease) {
    $imageArchive = Join-Path $work 'managed-image.zip'
    Compress-Archive -LiteralPath ($imageNames | ForEach-Object { Join-Path $image $_ }) -DestinationPath $imageArchive
    $laterDigest = 'a' * 64
    $laterVersion = Join-Path $layout.installed "versions\$laterDigest"
    New-Item -ItemType Directory -Path $laterVersion | Out-Null
    $laterFile = Join-Path $laterVersion 'update-owned.txt'
    [IO.File]::WriteAllText($laterFile, 'retained update-owned bytes')
    [IO.File]::WriteAllText($pointer, $laterDigest, [Text.Encoding]::ASCII)
}
Invoke-TestMsi $msi '/x' (Join-Path $work 'uninstall.log')
Assert-TestInstallRemoved $layout $productCode
if ($ManagedRelease -and ((Test-Path -LiteralPath $image) -or
    [IO.File]::ReadAllText($laterFile) -cne 'retained update-owned bytes')) {
    throw 'Uninstall crossed the boundary between the bootstrap and update-owned files'
}
if ((Get-Sha256 $sentinel) -cne $before -or (Get-Sha256 $profileDatabase) -cne $databaseBefore) {
    throw 'Uninstall changed the test data'
}

New-Item -ItemType Directory -Path $Output | Out-Null
Copy-Item -LiteralPath $msi -Destination $Output
"$msiHash  $msiName" |
    Set-Content -LiteralPath (Join-Path $Output 'SHA256SUMS.txt') -Encoding ascii
$os = Get-CimInstance Win32_OperatingSystem
$receipt.qualification = [ordered]@{
    os = $os.Caption
    osBuild = $os.BuildNumber
    osVersion = $os.Version
    architecture = $Architecture
    scope = 'per-user'
    schemaVersion = $ExpectedSchema
    runtimeBuild = $evidence.build
    runtimeTarget = $evidence.target
    migrations = $evidence.migrations
    startShortcutOpenedAndClosedCleanly = $true
    startLauncherSubsystem = 'Windows GUI'
    renderedAndClosedCleanly = $true
    installedPdfWorker = 'passed'
    installedDocuments = 'passed'
    uninstallPreservedProfile = $true
}
if ($ProbeIncomingMcp) {
    $receipt.qualification.closedDesktopMcpBridge = 'passed'
}
if ($LocalInference) {
    $receipt.qualification.localInference = $local
    $receipt.qualification.nvidiaGpuAndDriver = $gpuDriver
}
if ($UnsignedQualification) {
    Copy-Item -LiteralPath $releaseJson -Destination $Output
}
if ($ManagedRelease) {
    Copy-Item -LiteralPath @($imageArchive, $releaseJson) -Destination $Output
    $receipt.qualification.managedUpdateImageSha256 = Get-Sha256 $imageArchive
    $receipt.qualification.managedInitialVersion = $digest
    $receipt.qualification.foreignInstallAndRepairRefused = $true
    $receipt.qualification.uninstallPreservedUpdateOwnedFiles = $true
}
$receipt | ConvertTo-Json -Depth 8 |
    Set-Content -LiteralPath (Join-Path $Output 'qualification.json') -Encoding utf8NoBOM
Write-Host "Qualified $msiName ($msiHash) from $Source on $($os.Caption) $($os.Version)"
