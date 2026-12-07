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

function Invoke-Proof([string]$Phase, [string]$Config, [string]$SharedPlan = "") {
    $script:stage = $Phase
    $env:DW472_MODE = $Mode
    $env:DW472_WINDOWS_CONFIG = $Config
    $env:DW472_WINDOWS_PREPARED_PLAN = $SharedPlan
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
        $cursor = Get-Item -LiteralPath $configuration
        while ($cursor.FullName -ine $hostRunner) {
            if ($cursor.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) { throw 'Redirected campaign directory' }
            $cursor = $cursor.Parent
            if (!$cursor) { throw 'Campaign directory did not resolve below the executing runner' }
        }
        if ($cursor.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) { throw 'Redirected runner directory' }
        $receipt = Get-Content -LiteralPath $PackageReceipt -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
        $manifestPath = Join-Path $configuration 'manifest.json'
        $manifestFile = Get-Item -LiteralPath $manifestPath
        if ($manifestFile.PSIsContainer -or $manifestFile.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
            $manifestFile.Length -gt 64KB) { throw 'Expected a bounded physical campaign manifest' }
        # Establish a private ACL before placing any owner-provisioned document in the job work area.
        $private = New-Item -ItemType Directory -Path (Join-Path $Work ("custody-" + [Guid]::NewGuid().ToString('N')))
        $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
        $acl = [Security.AccessControl.DirectorySecurity]::new()
        $acl.SetOwner($sid)
        $acl.SetAccessRuleProtection($true, $false)
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, 'FullControl',
            'ContainerInherit,ObjectInherit', 'None', 'Allow'))
        Set-Acl -LiteralPath $private.FullName -AclObject $acl
        $actualAcl = Get-Acl -LiteralPath $private.FullName
        $rules = @($actualAcl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]))
        if (!$actualAcl.AreAccessRulesProtected -or $actualAcl.GetOwner([Security.Principal.SecurityIdentifier]) -ne $sid -or
            $rules.Count -ne 1 -or $rules[0].IdentityReference -ne $sid -or $rules[0].AccessControlType -ne 'Allow') {
            throw 'Campaign work copies do not have a verified owner-only Windows DACL'
        }
        # Consume only the bytes copied into the private directory. Verify each copy,
        # including the root manifest, before any phase can read it.
        $manifestBytes = [IO.File]::ReadAllBytes($manifestPath)
        if ($manifestBytes.Length -gt 64KB) { throw 'Invalid campaign manifest size' }
        $stagedManifest = Join-Path $private.FullName 'manifest.json'
        [IO.File]::WriteAllBytes($stagedManifest, $manifestBytes)
        $manifest = Get-Content -LiteralPath $stagedManifest -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
        if ($manifest.kind -cne 'DW-592WindowsCampaign' -or $manifest.schemaVersion -ne 1 -or
            $manifest.source -cne $source -or $manifest.runtimeCommit -cne $receipt.runtime.commit -or
            $manifest.files.Count -ne 4) { throw 'Staged manifest differs from the admitted candidate and runtime' }
        $custodyHashes = @{manifest = (Get-FileHash -LiteralPath $stagedManifest -Algorithm SHA256).Hash.ToLowerInvariant()}
        foreach ($name in @('custody.json', 'offline.json', 'mixed.json', 'observations.json')) {
            $file = Get-Item -LiteralPath (Join-Path $configuration $name)
            if ($file.PSIsContainer -or $file.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
                $file.Length -gt 2MB -or $manifest.files[$name] -cnotmatch '^[a-f0-9]{64}$') {
                throw 'Invalid provisioned Windows campaign procedure file'
            }
            $copy = Join-Path $private.FullName $name
            $bytes = [IO.File]::ReadAllBytes($file.FullName)
            if ($bytes.Length -gt 2MB) { throw 'Invalid staged campaign procedure size' }
            [IO.File]::WriteAllBytes($copy, $bytes)
            $digest = (Get-FileHash -LiteralPath $copy -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($digest -cne $manifest.files[$name]) { throw 'Staged campaign input checksum did not match the manifest' }
            $custodyHashes[$name] = $digest
        }
        $custodyHashes | ConvertTo-Json -Compress | Set-Content -LiteralPath (Join-Path $published 'campaign-input-digests.json') -Encoding utf8
        $offline = Join-Path $private.FullName 'offline.json'
        $mixed = Join-Path $private.FullName 'mixed.json'
        $specification = Join-Path $private.FullName 'observations.json'
        $env:DW472_WINDOWS_CUSTODY = Join-Path $private.FullName 'custody.json'
        try {
            Invoke-Proof 'offline' $offline
            Invoke-Proof 'mixed' $mixed (Join-Path $Work 'offline/prepared/plan.json')
            $script:stage = 'seal'
            $arguments = @('--work',$Work,'--specification',$specification,'--package-receipt',$PackageReceipt)
            python.exe -I (Join-Path $PSScriptRoot 'windows-evidence.py') @arguments
            if ($LASTEXITCODE -ne 0) { throw 'The installed CUDA seal did not pass' }
        } finally {
            Remove-Item Env:DW472_WINDOWS_CONFIG,Env:DW472_WINDOWS_CUSTODY,Env:DW472_WINDOWS_PREPARED_PLAN -ErrorAction SilentlyContinue
        }
    }
    $script:completed = $true
} finally {
    # Publish allowlisted controller receipts, separate from the installation and its private profile.
    foreach ($phase in @('discovery', 'offline', 'mixed')) {
        $phaseDirectory = Join-Path $Work $phase
        foreach ($member in @('desktop-controller.json', 'prepared/plan.json', 'wfp-readiness.json')) {
            $file = Join-Path $phaseDirectory $member
            if (Test-Path -LiteralPath $file -PathType Leaf) {
                Copy-Item -LiteralPath $file -Destination (Join-Path $published "$phase-$([IO.Path]::GetFileName($member))")
            }
        }
        if (Test-Path -LiteralPath $phaseDirectory -PathType Container) {
            foreach ($boot in Get-ChildItem -LiteralPath $phaseDirectory -File) {
                if ($boot.Name -cmatch '^egress-boot-[0-9]+\.json$') {
                    Copy-Item -LiteralPath $boot.FullName -Destination (Join-Path $published "$phase-$($boot.Name)")
                }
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
