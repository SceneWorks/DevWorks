Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:payloadNames = @('devworks-desktop.exe', 'devworks-test-launcher.exe', 'devworks-pdf-worker.exe', 'pdf-notices.zip')
$script:profileEku = '1.3.6.1.4.1.311.97.840169298.24257481.644551716.202800253'
$script:artifactSigningEku = '1.3.6.1.4.1.311.97.1.0'

function Get-TestInstallerTarget([ValidateSet('x64','arm64')][string]$Architecture) {
    if ($Architecture -eq 'arm64') {
        return @{ rust = 'aarch64-pc-windows-msvc'; machine = 0xaa64; msi = 'Arm64' }
    }
    @{ rust = 'x86_64-pc-windows-msvc'; machine = 0x8664; msi = 'x64' }
}

function Get-Sha256([string]$Path) {
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-ExactFiles([string]$Directory, [string[]]$Names) {
    $items = @(Get-ChildItem -LiteralPath $Directory -Force)
    if ($items.Count -ne $Names.Count) { throw "Unexpected file count in $Directory" }
    foreach ($name in $Names) {
        $item = Get-Item -LiteralPath (Join-Path $Directory $name) -Force
        if ($item.Name -cne $name -or $item.PSIsContainer -or
            ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $item.Length -eq 0) {
            throw "Expected a regular nonempty file named $name"
        }
    }
}

function Protect-TestArtifact([string]$Directory, [string]$Output, [string[]]$Names) {
    if ($env:DW421_ARCHIVE_KEY -cnotmatch '^[0-9a-f]{64}$') { throw 'Archive key unavailable' }
    Assert-ExactFiles $Directory $Names
    Push-Location -LiteralPath $Directory
    try {
        & 7z.exe a -t7z -mhe=on -mx=0 -bd "-p$env:DW421_ARCHIVE_KEY" $Output @Names
        if ($LASTEXITCODE -ne 0) { throw 'Action artifact encryption failed' }
    } finally {
        Pop-Location
    }
}

function Expand-TestArtifact([string]$Archive, [string]$ExpectedHash, [string]$Destination, [string[]]$Names) {
    if ($env:DW421_ARCHIVE_KEY -cnotmatch '^[0-9a-f]{64}$' -or
        $ExpectedHash -cnotmatch '^[0-9a-f]{64}$' -or (Get-Sha256 $Archive) -cne $ExpectedHash) {
        throw 'Action artifact identity is invalid'
    }
    New-Item -ItemType Directory -Path $Destination | Out-Null
    # Flat extraction keeps archive member paths out of the filesystem layout.
    & 7z.exe e -bd "-p$env:DW421_ARCHIVE_KEY" "-o$Destination" $Archive
    if ($LASTEXITCODE -ne 0) { throw 'Action artifact decryption failed' }
    Assert-ExactFiles $Destination $Names
}

function Get-TestPeSubsystem([string]$Path, [UInt16]$Machine) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw 'Missing MZ signature' }
        $reader.BaseStream.Position = 0x3c
        $header = $reader.ReadUInt32()
        $reader.BaseStream.Position = $header
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne $Machine) {
            throw ("Expected PE machine {0:x4} at {1}" -f $Machine, $Path)
        }
        $optional = $header + 24
        $reader.BaseStream.Position = $optional
        if ($reader.ReadUInt16() -ne 0x20b) { throw "Expected a PE32+ header at $Path" }
        $reader.BaseStream.Position = $optional + 68
        $reader.ReadUInt16()
    } finally {
        $reader.Dispose()
    }
}

function Get-X64PeSubsystem([string]$Path) {
    Get-TestPeSubsystem $Path 0x8664
}

function Assert-UnsignedTestPe([string]$Path, [UInt16]$Machine) {
    $subsystem = Get-TestPeSubsystem $Path $Machine
    if ([IO.Path]::GetFileName($Path) -ceq 'devworks-test-launcher.exe' -and $subsystem -ne 2) {
        throw "Expected a Windows GUI launcher at $Path"
    }
    if ((Get-AuthenticodeSignature -LiteralPath $Path).Status -ne 'NotSigned') {
        throw "Expected unsigned input at $Path"
    }
}

function New-TestLauncher([string]$Root, [string]$Payload, [ValidateSet('x64','arm64')][string]$Architecture = 'x64',
    [switch]$CudaQualification) {
    # MSVC can emit side files. Stage only the executable in the sealed payload.
    $build = New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP 'launcher-build')
    $launcher = Join-Path $build.FullName 'devworks-test-launcher.exe'
    $target = Get-TestInstallerTarget $Architecture
    $options = if ($CudaQualification) { @('--cfg', 'cuda_qualification') } else { @() }
    rustc --edition 2024 --target $target.rust -D warnings -O -C strip=symbols @options `
        (Join-Path $Root 'packaging/windows/devworks-test-launcher.rs') -o $launcher
    if ($LASTEXITCODE -ne 0) { throw 'Windows Start launcher build failed' }
    Assert-UnsignedTestPe $launcher $target.machine
    Copy-Item -LiteralPath $launcher -Destination $Payload
}

function Assert-TestInteractiveDesktop {
    $session = (Get-Process -Id $PID).SessionId
    if ($session -eq 0 -or -not [Environment]::UserInteractive) {
        throw "The runner process is in Windows session $session and cannot launch an interactive DevWorks window. Run its listener in an interactive desktop session."
    }
    Write-Host "DevWorks qualification is running in interactive Windows session $session"
}

function Write-TestShortcutDiagnostics([string]$Profile) {
    foreach ($name in @('shortcut-launch.log', 'shortcut-desktop.stderr')) {
        $path = Join-Path $Profile $name
        if (Test-Path -LiteralPath $path -PathType Leaf) {
            Write-Host "--- $name ---"
            Get-Content -LiteralPath $path -Tail 40 -ErrorAction Continue | Write-Host
        } else {
            Write-Host "Start shortcut did not create $name"
        }
    }
}

function Start-TestShortcutWindow(
    [string]$Shortcut, [string]$Desktop, [string]$Title, [int]$WaitSeconds, [string]$DiagnosticProfile
) {
    Start-Process -FilePath $Shortcut
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $name = [IO.Path]::GetFileNameWithoutExtension($Desktop)
    while ($clock.Elapsed.TotalSeconds -lt $WaitSeconds) {
        $window = Get-Process -Name $name -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq $Desktop -and $_.MainWindowTitle -eq $Title } | Select-Object -First 1
        if ($window) { return $window }
        if ($DiagnosticProfile) {
            $log = Join-Path $DiagnosticProfile 'shortcut-launch.log'
            if ((Test-Path -LiteralPath $log -PathType Leaf) -and
                (Select-String -LiteralPath $log -Pattern '^launcher: (desktop exited|could not start)' -Quiet)) {
                Write-TestShortcutDiagnostics $DiagnosticProfile
                throw 'The Start shortcut launcher or desktop exited before opening its window'
            }
        }
        Start-Sleep -Milliseconds 250
    }
    if ($DiagnosticProfile) {
        Write-TestShortcutDiagnostics $DiagnosticProfile
        Get-Process -Name $name -ErrorAction SilentlyContinue |
            Where-Object Path -eq $Desktop | ForEach-Object {
                Write-Host "Desktop PID $($_.Id) in session $($_.SessionId), window title '$($_.MainWindowTitle)'"
            }
    }
    throw "The Start shortcut did not open '$Title' on the runner desktop"
}

function Invoke-TestDesktopRelease([string]$Desktop, [string]$Output, [string]$Stderr) {
    $process = Start-Process -FilePath $Desktop -ArgumentList '--release-evidence' -PassThru `
        -RedirectStandardOutput $Output -RedirectStandardError $Stderr
    if (-not $process.WaitForExit(25000)) {
        $process.Kill()
        $null = $process.WaitForExit(5000)
        Get-Content -LiteralPath $Stderr -Tail 40 -ErrorAction Continue | Write-Host
        throw 'The desktop did not answer the release-evidence probe'
    }
    if ($process.ExitCode -ne 0) {
        Get-Content -LiteralPath $Stderr -Tail 40 -ErrorAction Continue | Write-Host
        $status = '{0:X8}' -f $process.ExitCode
        if ($status -eq 'C0000135') {
            throw 'Windows could not load a required native desktop DLL (0xC0000135)'
        }
        throw "Desktop release-evidence process exited with 0x$status"
    }
}

function Get-TestSignTool([ValidateSet('x64','arm64')][string]$Architecture = 'x64') {
    $kit = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $versions = @(Get-ChildItem -LiteralPath $kit -Filter signtool.exe -Recurse |
        Where-Object { $_.Directory.Parent.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending)
    $signTool = $versions | Where-Object { $_.Directory.Name -eq $Architecture } | Select-Object -First 1
    if (-not $signTool -and $Architecture -eq 'arm64') {
        $signTool = $versions | Where-Object { $_.Directory.Name -eq 'x64' } | Select-Object -First 1
        if ($signTool) { Write-Host 'Using the x64 SDK SignTool to inspect passive ARM64 files' }
    }
    if (-not $signTool) { throw "Windows SDK SignTool unavailable for $Architecture" }
    $signTool.FullName
}

function Get-VerifiedTestSignature([string]$Path, [string]$SignTool) {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid' -or $signature.SignatureType -ne 'Authenticode' -or
        -not $signature.TimeStamperCertificate) {
        throw "Invalid timestamped Authenticode for $Path (status $($signature.Status))"
    }
    $purposes = @($signature.SignerCertificate.Extensions |
        Where-Object { $_ -is [Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension] } |
        ForEach-Object { $_.EnhancedKeyUsages | ForEach-Object Value })
    if ($script:profileEku -notin $purposes -or $script:artifactSigningEku -notin $purposes) {
        throw "Unexpected Azure signing profile for $Path"
    }
    if (-not $SignTool) { $SignTool = Get-TestSignTool }
    $report = & $SignTool verify /pa /all /tw /v $Path 2>&1
    $report | Write-Host
    if ($LASTEXITCODE -ne 0) { throw "SignTool verification failed for $Path" }
    [ordered]@{
        profileEku = $script:profileEku
        signer = $signature.SignerCertificate.Subject
        certificate = $signature.SignerCertificate.Thumbprint
        timestampSigner = $signature.TimeStamperCertificate.Subject
        sha256 = Get-Sha256 $Path
    }
}

function Assert-TestMsiArchitecture($Database, [string]$Architecture) {
    # Windows Installer's PID_TEMPLATE holds the platform followed by the language list.
    $summary = $Database.GetType().InvokeMember('SummaryInformation', 'GetProperty', $null, $Database, @(0))
    try {
        $template = $summary.GetType().InvokeMember('Property', 'GetProperty', $null, $summary, @(7))
    } finally {
        $null = [Runtime.InteropServices.Marshal]::ReleaseComObject($summary)
    }
    $expected = (Get-TestInstallerTarget $Architecture).msi
    if (($template -split ';', 2)[0] -cne $expected) {
        throw "Unexpected MSI platform: $template (expected $expected)"
    }
}

function Get-CudaQualificationIdentity([string]$RunId = $env:GITHUB_RUN_ID, [string]$RunAttempt = $env:GITHUB_RUN_ATTEMPT) {
    if ($RunId -cnotmatch '\A[1-9][0-9]{0,19}\z' -or $RunAttempt -cnotmatch '\A[1-9][0-9]{0,19}\z') {
        throw 'CUDA qualification requires a GitHub run ID and attempt'
    }
    $identity = @{ runId = $RunId; runAttempt = $RunAttempt; name = "DevWorks CUDA Qualification $RunId-$RunAttempt" }
    # Windows Installer tracks components independently of products. Give each scoped
    # component its own GUID so the shared test installation never owns these resources.
    foreach ($key in @('productCode', 'upgradeCode', 'payloadComponent', 'shortcutComponent')) {
        $bytes = [Text.Encoding]::ASCII.GetBytes("SceneWorks/DevWorks/cuda-qualification/$RunId/$RunAttempt/$key")
        $digest = [Security.Cryptography.SHA256]::HashData($bytes)
        $guidBytes = [byte[]]$digest[0..15]
        # Set the UUID version (custom version 8) and RFC variant in .NET's byte order.
        $guidBytes[7] = ($guidBytes[7] -band 0x0f) -bor 0x80
        $guidBytes[8] = ($guidBytes[8] -band 0x3f) -bor 0x80
        $identity[$key] = [guid]::new($guidBytes).ToString('B').ToUpperInvariant()
    }
    $identity
}

function Assert-CudaQualificationRun([System.Collections.IDictionary]$Receipt, [hashtable]$Identity) {
    if ($Receipt['runId'] -cne $Identity.runId -or $Receipt['runAttempt'] -cne $Identity.runAttempt -or
        $Receipt['workflowRevision'] -cne $env:GITHUB_SHA) {
        throw 'The CUDA qualification receipt comes from a different workflow run, attempt, or revision'
    }
}

function Get-TestMsiRow($Database, [string]$Query, [int]$FieldCount) {
    $view = $Database.OpenView($Query)
    try {
        $null = $view.Execute()
        $record = $view.Fetch()
        if (-not $record) { return }
        for ($field = 1; $field -le $FieldCount; $field++) {
            $record.StringData($field)
        }
        if ($view.Fetch()) { throw "Unexpected MSI table rows for $Query" }
    } finally {
        $null = $view.Close()
    }
}

function Assert-CudaQualificationMsi($Database, [hashtable]$Identity) {
    $checks = @{
        'SELECT `Value` FROM `Property` WHERE `Property`=''ProductCode''' = $Identity.productCode
        'SELECT `Value` FROM `Property` WHERE `Property`=''UpgradeCode''' = $Identity.upgradeCode
        'SELECT `Value` FROM `Property` WHERE `Property`=''ProductName''' = $Identity.name
        'SELECT `ComponentId` FROM `Component` WHERE `Component`=''TestPayload''' = $Identity.payloadComponent
        'SELECT `ComponentId` FROM `Component` WHERE `Component`=''TestShortcut''' = $Identity.shortcutComponent
        'SELECT `Root`, `Key`, `Component_` FROM `Registry` WHERE `Name`=''Installed''' =
            @('1', "Software\SceneWorks\$($Identity.name)", 'TestPayload')
        'SELECT `Root`, `Key`, `Component_` FROM `Registry` WHERE `Name`=''Shortcut''' =
            @('1', "Software\SceneWorks\$($Identity.name)", 'TestShortcut')
    }
    foreach ($query in $checks.Keys) {
        $expected = @($checks[$query])
        $actual = @(Get-TestMsiRow $Database $query $expected.Count)
        if ($actual.Count -ne $expected.Count) { throw "Missing CUDA MSI metadata for $query" }
        for ($index = 0; $index -lt $expected.Count; $index++) {
            if ($actual[$index] -cne $expected[$index]) { throw "Unexpected CUDA MSI metadata for $query" }
        }
    }
    $directory = @(Get-TestMsiRow $Database 'SELECT `Directory_Parent`, `DefaultDir` FROM `Directory` WHERE `Directory`=''INSTALLFOLDER''' 2)
    if ($directory.Count -ne 2 -or $directory[0] -cne 'LocalAppDataFolder' -or
        ($directory[1] -split '\|')[-1] -cne $Identity.name) {
        throw 'Unexpected CUDA MSI install directory'
    }
    $shortcut = @(Get-TestMsiRow $Database 'SELECT `Directory_`, `Name`, `Target`, `WkDir`, `Arguments` FROM `Shortcut` WHERE `Shortcut`=''StartMenu''' 5)
    if ($shortcut.Count -ne 5 -or $shortcut[0] -cne 'ProgramMenuFolder' -or
        ($shortcut[1] -split '\|')[-1] -cne $Identity.name -or
        $shortcut[2] -cne '[INSTALLFOLDER]devworks-test-launcher.exe' -or $shortcut[3] -cne 'INSTALLFOLDER' -or
        $shortcut[4] -cne ('--data-dir "[LocalAppDataFolder]{0} Data"' -f $Identity.name)) {
        throw 'Unexpected CUDA MSI Start shortcut or profile'
    }
    if ((Get-TestMsiRow $Database 'SELECT `Name` FROM `_Tables` WHERE `Name`=''Upgrade''' 1) -and
        (Get-TestMsiRow $Database 'SELECT `UpgradeCode` FROM `Upgrade`' 1)) {
        throw 'The isolated CUDA MSI must have no upgrade targets'
    }
}

function New-TestInstaller(
    [string]$Root, [string]$Payload, [string]$Installer,
    [ValidateSet('x64','arm64')][string]$Architecture = 'x64', [switch]$ManagedRelease,
    [hashtable]$CudaQualification
) {
    Assert-ExactFiles $Payload $script:payloadNames
    $recipe = Join-Path $Root 'packaging\windows\devworks-test.wxs'
    $namesExpected = $script:payloadNames
    $definitions = @("-dPayload=$Payload")
    if ($CudaQualification) {
        if ($ManagedRelease -or $Architecture -cne 'x64') { throw 'Expected an x64 CUDA test installer' }
        $definitions += @(
            "-dQualificationName=$($CudaQualification.name)"
            "-dTestProductCode=$($CudaQualification.productCode)"
            "-dTestUpgradeCode=$($CudaQualification.upgradeCode)"
            "-dTestPayloadComponent=$($CudaQualification.payloadComponent)"
            "-dTestShortcutComponent=$($CudaQualification.shortcutComponent)"
        )
    }
    if ($ManagedRelease) {
        $recipe = Join-Path $Root 'packaging\windows\devworks-release.wxs'
        $namesExpected = @('DevWorks.exe', 'current', 'devworks-desktop.exe', 'devworks-pdf-worker.exe', 'pdf-notices.zip')
        $digest = Get-Sha256 (Join-Path $Payload 'devworks-desktop.exe')
        $pointer = Join-Path $env:RUNNER_TEMP 'managed-release-current'
        [IO.File]::WriteAllText($pointer, $digest, [Text.Encoding]::ASCII)
        $definitions += @("-dVersionDigest=$digest", "-dPointer=$pointer")
    }
    $object = [IO.Path]::ChangeExtension($Installer, 'wixobj')
    & (Join-Path $env:WIX 'bin\candle.exe') -nologo -arch $Architecture @definitions -out $object $recipe | Write-Host
    if ($LASTEXITCODE -ne 0) { throw 'WiX recipe compilation failed' }
    & (Join-Path $env:WIX 'bin\light.exe') -nologo -spdb -out $Installer $object | Write-Host
    if ($LASTEXITCODE -ne 0) { throw 'WiX installer linking or validation failed' }
    Remove-Item -LiteralPath $object
    $installerApi = New-Object -ComObject WindowsInstaller.Installer
    $database = $installerApi.OpenDatabase($Installer, 0)
    Assert-TestMsiArchitecture $database $Architecture
    if ($CudaQualification) { Assert-CudaQualificationMsi $database $CudaQualification }
    $files = $database.OpenView('SELECT FileName FROM File')
    $null = $files.Execute()
    $names = @()
    while ($record = $files.Fetch()) { $names += ($record.StringData(1) -split '\|')[-1] }
    $null = $files.Close()
    if (Compare-Object ($names | Sort-Object) ($namesExpected | Sort-Object) -CaseSensitive) {
        throw 'The MSI carries an unexpected file inventory'
    }
    $streams = $database.OpenView('SELECT Name FROM _Streams')
    $null = $streams.Execute()
    $embedded = @()
    while ($stream = $streams.Fetch()) { $embedded += $stream.StringData(1) }
    $null = $streams.Close()

    $media = $database.OpenView('SELECT Cabinet FROM Media')
    $null = $media.Execute()
    $cabinetCount = 0
    while ($row = $media.Fetch()) {
        $cabinet = $row.StringData(1)
        if (-not $cabinet.StartsWith('#') -or $cabinet.Substring(1) -cnotin $embedded) {
            throw "The MSI media entry '$cabinet' does not reference an embedded cabinet"
        }
        $cabinetCount++
    }
    $null = $media.Close()
    if ($cabinetCount -eq 0) { throw 'The MSI has no embedded cabinets' }
    $cabinetCount
}

function Get-TestInstallLayout([switch]$ManagedRelease, [hashtable]$CudaQualification) {
    $product = if ($ManagedRelease) { 'DevWorks' } elseif ($CudaQualification) {
        $CudaQualification.name
    } else { 'DevWorks Test' }
    $installed = if ($ManagedRelease) {
        Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs\DevWorks'
    } else { Join-Path $env:LOCALAPPDATA $product }
    $profile = if ($ManagedRelease) { Join-Path $env:APPDATA $product } else {
        Join-Path $env:LOCALAPPDATA "$product Data"
    }
    @{
        managed = $ManagedRelease.IsPresent
        installed = $installed
        profile = $profile
        launcher = if ($ManagedRelease) { 'DevWorks.exe' } else { 'devworks-test-launcher.exe' }
        shortcutArgs = if ($ManagedRelease) { '' } else { '--data-dir "{0}"' -f $profile }
        shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) "$product.lnk"
        currentUser = "HKCU:\Software\SceneWorks\$product"
        machine = @(
            "HKLM:\Software\SceneWorks\$product",
            "HKLM:\Software\WOW6432Node\SceneWorks\$product"
        )
    }
}

function Assert-CleanCudaQualification([hashtable]$Identity, [hashtable]$Layout) {
    $paths = $Layout.machine + $Layout.installed + $Layout.shortcut + $Layout.profile + $Layout.currentUser
    if ((Test-Path -LiteralPath $paths) -contains $true -or @(Get-TestProductContexts $Identity.productCode).Count) {
        throw "The CUDA runner already has state for $($Identity.name)"
    }
}

function Get-CudaQualificationMutexName([string]$UserSid, [guid]$ProductCode) {
    "Global\DevWorks-CudaQualification-$UserSid-$($ProductCode.ToString('N'))"
}

function Remove-CudaQualificationInstall([string]$Installer, [hashtable]$Identity, [hashtable]$Layout,
                                        [string]$Log, [switch]$ProfileOwnedByProcedure) {
    try {
        $desktop = Join-Path $Layout.installed 'devworks-desktop.exe'
        $launcher = Join-Path $Layout.installed $Layout.launcher
        $processes = @(Get-Process -Name 'devworks-desktop', 'devworks-test-launcher' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -in @($desktop, $launcher) })
        if ($processes.Count) {
            $processes | Stop-Process -ErrorAction SilentlyContinue
            $processes | Wait-Process -Timeout 15 -ErrorAction SilentlyContinue
        }
        if (@(Get-TestProductContexts $Identity.productCode).Count) {
            Invoke-TestMsi $Installer '/x' $Log
        }
    } finally {
        if (!$ProfileOwnedByProcedure -and (Test-Path -LiteralPath $Layout.profile)) {
            Remove-Item -LiteralPath $Layout.profile -Recurse -Force
        }
    }
    if (!$ProfileOwnedByProcedure) { Assert-CleanCudaQualification $Identity $Layout }
}

function Invoke-TestMsi([string]$Installer, [string]$Action, [string]$Log, [int]$ExpectedExitCode = 0, [string[]]$Properties = @()) {
    $process = Start-Process msiexec.exe -Wait -PassThru -ArgumentList @(
        $Action, ('"{0}"' -f $Installer), '/qn', '/norestart', '/l*v', ('"{0}"' -f $Log)
        $Properties
    )
    if ($process.ExitCode -ne $ExpectedExitCode) {
        Get-Content -LiteralPath $Log -Tail 80 | Write-Host
        throw "msiexec $Action failed with exit code $($process.ExitCode)"
    }
}

function Get-TestProductCode([string]$Installer) {
    $api = New-Object -ComObject WindowsInstaller.Installer
    $database = $api.OpenDatabase($Installer, 0)
    $view = $database.OpenView("SELECT Value FROM Property WHERE Property='ProductCode'")
    $null = $view.Execute()
    $record = $view.Fetch()
    if (-not $record) { throw 'The MSI lacks a product code' }
    $productCode = [string]$record.StringData(1)
    $null = $view.Close()
    $parsed = [guid]::Empty
    if (-not [guid]::TryParseExact($productCode, 'B', [ref]$parsed)) {
        throw 'The MSI product code is invalid'
    }
    $productCode
}

function Get-TestProductContexts([string]$ProductCode) {
    if (-not ('DevWorksInstallerContext' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class DevWorksInstallerContext
{
    [DllImport("msi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern uint MsiGetProductInfoExW(string product, string sid, uint context,
        string property, StringBuilder value, ref uint valueLength);

    public static uint[] Read(string product)
    {
        const uint unknownProduct = 1605;
        var contexts = new List<uint>();
        foreach (uint context in new uint[] { 1, 2, 4 })
        {
            var state = new StringBuilder(16);
            uint length = (uint)state.Capacity;
            uint status = MsiGetProductInfoExW(product, null, context, "State", state, ref length);
            if (status == unknownProduct) continue;
            if (status != 0) throw new Win32Exception((int)status, $"MSI {product} context {context}: {status}");
            if (state.ToString() != "5") throw new InvalidOperationException($"Unexpected MSI state {state}");
            contexts.Add(context);
        }
        return contexts.ToArray();
    }
}
'@
    }
    [DevWorksInstallerContext]::Read($ProductCode)
}

function Confirm-TestInstallScope([string]$Installer, [hashtable]$Layout) {
    if (-not $Layout.managed) { Assert-ExactFiles $Layout.installed $script:payloadNames }
    $productCode = Get-TestProductCode $Installer
    $contexts = @(Get-TestProductContexts $productCode)
    if ($contexts.Count -ne 1 -or $contexts[0] -ne 2 -or
        (Test-Path -LiteralPath $Layout.machine) -contains $true -or
        (Get-ItemPropertyValue -LiteralPath $Layout.currentUser -Name Installed) -ne 1) {
        throw "Expected just an unmanaged per-user registration for $productCode, found contexts [$contexts]"
    }
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut($Layout.shortcut)
    if ($link.TargetPath -ne (Join-Path $Layout.installed $Layout.launcher) -or
        $link.WorkingDirectory.TrimEnd('\') -ne $Layout.installed -or
        $link.Arguments -ne $Layout.shortcutArgs) {
        throw 'The Start-menu shortcut does not launch the installed copy with its own profile'
    }
    $productCode
}

function Assert-TestInstallRemoved([hashtable]$Layout, [string]$ProductCode) {
    $removed = @($Layout.shortcut)
    if ($Layout.managed) {
        $removed += @((Join-Path $Layout.installed $Layout.launcher), (Join-Path $Layout.installed 'current'))
    } else { $removed += $Layout.installed }
    if ((Test-Path -LiteralPath $removed) -contains $true -or
        (Get-ItemProperty -LiteralPath $Layout.currentUser -Name Installed,Shortcut,Bootstrap -ErrorAction SilentlyContinue) -or
        @(Get-TestProductContexts $ProductCode).Count -ne 0) {
        throw 'The MSI did not remove the test installation and registration'
    }
}
