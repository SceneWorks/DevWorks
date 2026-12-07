param(
    [Parameter(Mandatory)][string]$PackageReceipt,
    [Parameter(Mandatory)][string]$Procedure,
    [Parameter(Mandatory)][string]$Evidence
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
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
python.exe -I (Join-Path $root 'tools/validation/installed_local_proof.py') preflight --package-receipt $receiptPath
if ($LASTEXITCODE -ne 0) { throw 'The prepared CUDA package receipt failed preflight' }
$receipt = Get-Content -LiteralPath $receiptPath -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
if ((git -C $root rev-parse HEAD) -cne $receipt.source -or $receipt.platform -cne 'cuda' -or
    $receipt.workflow.revision -cne $receipt.source -or $receipt.package.file -cne 'DevWorks-Test-windows-x64.msi') {
    throw 'Expected the exact candidate checkout and prepared CUDA MSI'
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
Assert-CleanCudaQualification $identity $layout
try {
    Invoke-TestMsi $msi '/i' (Join-Path $evidencePath 'install.log')
    $null = Confirm-TestInstallScope $msi $layout
    $desktop = Join-Path $layout.installed 'devworks-desktop.exe'
    if ((Get-Sha256 $desktop) -cne $receipt.desktop.sha256) {
        throw 'The installed CUDA desktop differs from the prepared package'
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
} finally {
    Remove-CudaQualificationInstall $msi $identity $layout (Join-Path $evidencePath 'uninstall.log')
}
