param(
    [Parameter(Mandatory)][string]$PackageReceipt,
    [Parameter(Mandatory)][string]$Procedure,
    [Parameter(Mandatory)][string]$Evidence,
    [string]$ProfileStorageWork
)

. (Join-Path $PSScriptRoot 'windows-test-installer.ps1')
$runtime = [Runtime.InteropServices.RuntimeInformation]
if ($runtime::OSArchitecture.ToString() -cne 'X64' -or $runtime::ProcessArchitecture.ToString() -cne 'X64' -or
    -not [Environment]::UserInteractive -or (Get-Process -Id $PID).SessionId -eq 0) {
    throw 'CUDA installed proof requires native Windows x64 in an interactive user session'
}
if ($env:DEVWORKS_PROOF_CUDA_GPU -cnotmatch '\AGPU-[0-9A-Fa-f-]{36}\z' -or
    $env:CUDA_VISIBLE_DEVICES -cne $env:DEVWORKS_PROOF_CUDA_GPU) {
    throw 'Launch the installed proof through the shared CUDA card admission helper'
}
$receiptPath = (Resolve-Path -LiteralPath $PackageReceipt).Path
$procedurePath = (Resolve-Path -LiteralPath $Procedure).Path
$evidencePath = (Resolve-Path -LiteralPath $Evidence).Path
$candidate = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0) { throw 'Run from the exact DevWorks package checkout' }
$root = (Resolve-Path -LiteralPath $candidate).Path
python.exe -I (Join-Path $root 'tools/validation/installed_local_proof.py') preflight --package-receipt $receiptPath
if ($LASTEXITCODE -ne 0) { throw 'The prepared CUDA package receipt failed preflight' }
$receipt = Get-Content -LiteralPath $receiptPath -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
if ((git -C $root rev-parse HEAD) -cne $receipt.source -or $receipt.platform -cne 'cuda' -or
    $receipt.workflow.revision -cne $receipt.source -or $receipt.package.file -cne 'DevWorks-Test-windows-x64.msi') {
    throw 'Expected the exact candidate checkout and prepared CUDA MSI'
}
$execution = Get-Content -LiteralPath (Join-Path $evidencePath 'execution-host.json') -Raw -Encoding utf8 |
    ConvertFrom-Json -AsHashtable
if ($execution.selectedCudaUuid -cne $env:DEVWORKS_PROOF_CUDA_GPU -or $execution.source -cne $receipt.source -or
    $execution.runtime.commit -cne $receipt.runtime.commit -or
    $execution.packageReceiptSha256 -cne (Get-Sha256 $receiptPath)) {
    throw 'The active CUDA card admission does not match this exact package'
}
$identity = Get-CudaQualificationIdentity $receipt.workflow.runId $receipt.workflow.runAttempt
$layout = Get-TestInstallLayout -CudaQualification $identity
$msi = Join-Path (Split-Path -Parent $receiptPath) $receipt.package.file
if ((Get-Sha256 $msi) -cne $receipt.package.sha256 -or
    (Get-AuthenticodeSignature -LiteralPath $msi).Status -ne 'NotSigned') {
    throw 'Expected the exact unsigned CUDA MSI'
}
$api = New-Object -ComObject WindowsInstaller.Installer
$database = $api.OpenDatabase($msi, 0)
try {
    Assert-TestMsiArchitecture $database x64
    Assert-CudaQualificationMsi $database $identity
} finally {
    $null = [Runtime.InteropServices.Marshal]::ReleaseComObject($database)
}
$userSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$mutex = [Threading.Mutex]::new($false, (Get-CudaQualificationMutexName $userSid $identity.productCode))
$ownsMutex = $false
try {
    try {
        $ownsMutex = $mutex.WaitOne(0)
    } catch [Threading.AbandonedMutexException] {
        $ownsMutex = $true
    }
    if (-not $ownsMutex) { throw 'This Windows user is already qualifying the same CUDA MSI' }
    Assert-CleanCudaQualification $identity $layout
    $proofFailure = $null
    $storage = $null
    try {
        Invoke-TestMsi $msi '/i' (Join-Path $evidencePath 'install.log')
        $null = Confirm-TestInstallScope $msi $layout
        $desktop = Join-Path $layout.installed 'devworks-desktop.exe'
        if ((Get-Sha256 $desktop) -cne $receipt.desktop.sha256) {
            throw 'The installed CUDA desktop differs from the prepared package'
        }
        $releasePath = Join-Path $evidencePath 'execution-release-evidence.json'
        Invoke-TestDesktopRelease $desktop $releasePath (Join-Path $evidencePath 'execution-release.stderr')
        if ((Get-Sha256 $releasePath) -cne $receipt.releaseEvidence.sha256) {
            throw 'The installed CUDA runtime does not report the prepared release evidence on this host'
        }
        if ($ProfileStorageWork) {
            . (Join-Path $PSScriptRoot '../validation/windows-installed-proof/windows-profile-storage.ps1')
            $storage = Enter-QualificationProfileStorage $layout.profile $ProfileStorageWork
            $storage | ConvertTo-Json -Compress |
                Set-Content -LiteralPath (Join-Path $ProfileStorageWork 'installed-profile-scope.json') -Encoding utf8
        }
        $arguments = @{
            Desktop = $desktop
            Shortcut = $layout.shortcut
            Profile = $layout.profile
            PackageReceipt = $receiptPath
            Evidence = $evidencePath
        }
        & $procedurePath @arguments
        if (-not $?) { throw 'The installed CUDA proof procedure failed' }
    } catch {
        $proofFailure = $_
        throw
    } finally {
        try {
            try {
                Remove-CudaQualificationInstall $msi $identity $layout (Join-Path $evidencePath 'uninstall.log') `
                    -ProfileOwnedByProcedure:([bool]$ProfileStorageWork)
            } finally {
                if ($storage) {
                    $paths = @($desktop, (Join-Path $layout.installed $layout.launcher))
                    if (Get-Process -Name 'devworks-desktop', 'devworks-test-launcher' -ErrorAction SilentlyContinue |
                        Where-Object { $_.Path -in $paths }) {
                        throw 'The exact CUDA installation still has an active process.'
                    }
                    for ($attempt = 0; $attempt -lt 3; $attempt++) {
                        try {
                            Exit-QualificationProfileStorage $storage
                            break
                        } catch {
                            if ($attempt -eq 2) { throw }
                            Start-Sleep -Milliseconds 250
                        } finally {
                            $storage | ConvertTo-Json -Compress | Set-Content -LiteralPath (
                                Join-Path $ProfileStorageWork 'installed-profile-scope.json') -Encoding utf8
                        }
                    }
                }
            }
            if ($ProfileStorageWork) { Assert-CleanCudaQualification $identity $layout }
        } catch {
            if (-not $proofFailure) { throw }
            Write-Warning "CUDA installer cleanup also failed: $_"
        }
    }
} finally {
    try {
        if ($ownsMutex) { $mutex.ReleaseMutex() }
    } finally {
        $mutex.Dispose()
    }
}
