param(
    [Parameter(Mandatory)][ValidateSet('discovery','campaign')][string]$Mode,
    [Parameter(Mandatory)][string]$PackageReceipt,
    [Parameter(Mandatory)][string]$RuntimeCheckout,
    [Parameter(Mandatory)][string]$Work,
    [Parameter(Mandatory)][int]$RequiredFreeMiB
)
$ErrorActionPreference = 'Stop'
$published = Get-Item -LiteralPath (Join-Path $Work 'evidence')
$source = (git rev-parse HEAD)
if ($LASTEXITCODE -ne 0 -or $source -cnotmatch '^[a-f0-9]{40}$') { throw 'Missing exact candidate checkout' }
$script:stage = 'native-admission'
$script:completed = $false

function Invoke-Proof([string]$Phase, [string]$Config) {
    $script:stage = $Phase
    $env:DW472_MODE = $Mode
    $env:DW472_WINDOWS_CONFIG = $Config
    $output = Join-Path $Work $Phase
    $arguments = @('use-cuda','--package-receipt',$PackageReceipt,'--inference-checkout',$RuntimeCheckout,
        '--procedure',(Join-Path $PSScriptRoot 'windows-procedure.ps1'),'--evidence',$output,
        '--required-free-mib',$RequiredFreeMiB)
    python.exe -I tools/ci/installed-local-package.py @arguments
    if ($LASTEXITCODE -ne 0) { throw "The installed CUDA $Phase procedure did not complete" }
}

try {
    if ($Mode -ceq 'discovery') {
        Invoke-Proof 'discovery' ''
    } else {
        if (-not $env:DEVWORKS_CUDA_PROOF_CONFIG_DIR) { throw 'This runner has no reviewed Windows campaign configuration' }
        $configuration = (Resolve-Path -LiteralPath (Join-Path $env:DEVWORKS_CUDA_PROOF_CONFIG_DIR $source)).Path
        $hostRoot = (Resolve-Path -LiteralPath $env:DEV_HOST_ROOT).Path
        $hostRunner = Join-Path $hostRoot "hosts/$env:COMPUTERNAME/runner"
        $relation = [IO.Path]::GetRelativePath($hostRunner, $configuration)
        if ([IO.Path]::IsPathRooted($relation) -or $relation -match '(^|[\\/])\.\.([\\/]|$)' -or $relation -eq '.') {
            throw 'Campaign configuration must be provisioned in the executing host runner directory'
        }
        $receipt = Get-Content -LiteralPath $PackageReceipt -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
        $manifestPath = Join-Path $configuration 'manifest.json'
        $manifestFile = Get-Item -LiteralPath $manifestPath
        if ($manifestFile.PSIsContainer -or $manifestFile.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
            $manifestFile.Length -gt 64KB) { throw 'Expected a bounded physical campaign manifest' }
        $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
        if ($manifest.kind -cne 'DW-592WindowsCampaign' -or $manifest.schemaVersion -ne 1 -or
            $manifest.source -cne $source -or $manifest.runtimeCommit -cne $receipt.runtime.commit -or
            $manifest.files.Count -ne 3) {
            throw 'Reviewed campaign manifest does not match the exact candidate and runtime'
        }
        foreach ($name in @('offline.json', 'mixed.json', 'observations.json')) {
            $file = Get-Item -LiteralPath (Join-Path $configuration $name)
            if ($file.PSIsContainer -or $file.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
                $file.Length -gt 2MB -or $manifest.files[$name] -cnotmatch '^[a-f0-9]{64}$' -or
                (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash -ine $manifest.files[$name]) {
                throw 'Reviewed Windows campaign procedure file failed checksum or shape validation'
            }
        }
        $offline = Join-Path $configuration 'offline.json'
        $mixed = Join-Path $configuration 'mixed.json'
        $specification = Join-Path $configuration 'observations.json'
        $mixedConfig = Get-Content -LiteralPath $mixed -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
        $mixedConfig['preparedPlan'] = Join-Path $Work 'offline/prepared/plan.json'
        $mixedConfigPath = Join-Path $Work 'mixed-config.json'
        $mixedConfig | ConvertTo-Json -Depth 40 | Set-Content -LiteralPath $mixedConfigPath -Encoding utf8
        try {
            Invoke-Proof 'offline' $offline
            Invoke-Proof 'mixed' $mixedConfigPath
            $script:stage = 'seal'
            $arguments = @('--work',$Work,'--specification',$specification,'--package-receipt',$PackageReceipt)
            python.exe -I (Join-Path $PSScriptRoot 'windows-evidence.py') @arguments
            if ($LASTEXITCODE -ne 0) { throw 'The installed CUDA seal did not pass' }
        } finally {
            Remove-Item Env:DW472_WINDOWS_CONFIG -ErrorAction SilentlyContinue
        }
    }
    $script:completed = $true
} finally {
    # Publish allowlisted controller receipts, separate from the installation and its private profile.
    foreach ($phase in @('discovery', 'offline', 'mixed')) {
        $phaseDirectory = Join-Path $Work $phase
        foreach ($member in @('desktop-controller.json', 'prepared/plan.json')) {
            $file = Join-Path $phaseDirectory $member
            if (Test-Path -LiteralPath $file -PathType Leaf) {
                Copy-Item -LiteralPath $file -Destination (Join-Path $published "$phase-$([IO.Path]::GetFileName($member))")
            }
        }
        $ui = Join-Path $phaseDirectory 'uia'
        if (Test-Path -LiteralPath $ui -PathType Container) {
            foreach ($item in Get-ChildItem -LiteralPath $ui -File) {
                if ($item.Name -cmatch '^[0-9]+(?:-destination)?\.json$') {
                    Copy-Item -LiteralPath $item.FullName -Destination (Join-Path $published "$phase-uia-$($item.Name)")
                }
            }
        }
    }
    @{kind='DW-592WindowsProcedure'; schemaVersion=1; source=$source; mode=$Mode; stage=$script:stage;
        completed=$script:completed; requestedFreeMiB=$RequiredFreeMiB} | ConvertTo-Json -Compress |
        Set-Content -LiteralPath (Join-Path $published 'windows-procedure.json') -Encoding utf8
}
