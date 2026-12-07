# Entry point called by tools/ci/with-installed-cuda-proof.ps1 in the interactive lease.
param(
    [Parameter(Mandatory)][string]$Desktop,
    [Parameter(Mandatory)][string]$Shortcut,
    [Parameter(Mandatory)][string]$Profile,
    [Parameter(Mandatory)][string]$PackageReceipt,
    [Parameter(Mandatory)][string]$Evidence
)
$ErrorActionPreference = 'Stop'
if ($env:DW472_MODE -cnotin @('discovery','campaign')) { throw 'Expected the workflow-selected native proof mode.' }
$checkout = (git rev-parse --show-toplevel)
if ($LASTEXITCODE -ne 0) { throw 'Run from the exact DevWorks package checkout.' }
$arguments = @('inside','--checkout',$checkout,'--mode',$env:DW472_MODE,'--desktop',$Desktop,
    '--shortcut',$Shortcut,'--profile',$Profile,'--package-receipt',$PackageReceipt,'--evidence',$Evidence)
if ($env:DW472_MODE -ceq 'campaign') {
    $arguments += @('--config',$env:DW472_WINDOWS_CONFIG,'--custody',$env:DW472_WINDOWS_CUSTODY)
    if ($env:DW472_WINDOWS_PREPARED_PLAN) { $arguments += @('--prepared-plan',$env:DW472_WINDOWS_PREPARED_PLAN) }
}
python.exe -B (Join-Path $PSScriptRoot 'windows-controller.py') @arguments
if ($LASTEXITCODE -ne 0) { throw "Windows qualification controller exited $LASTEXITCODE" }
