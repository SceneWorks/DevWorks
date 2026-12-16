# Run inside the disposable installed qualification procedure after MSI layout verification.
function Get-OrdinaryQualificationDirectory([string]$Path) {
    $entry = Get-Item -LiteralPath $Path -Force -ErrorAction Stop
    if (!$entry.PSIsContainer -or ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Expected an ordinary directory in the qualification storage path.'
    }
    $entry.FullName
}

function Test-QualificationProfileJunction([string]$Profile, [string]$Target) {
    $entry = Get-Item -LiteralPath $Profile -Force -ErrorAction SilentlyContinue
    $entry -and $entry.LinkType -ceq 'Junction' -and @($entry.Target).Count -eq 1 -and
        [IO.Path]::GetFullPath([string](@($entry.Target)[0])) -ieq $Target
}

function Enter-QualificationProfileStorage([string]$Profile, [string]$PrivateWork) {
    $profilePath = [IO.Path]::GetFullPath($Profile)
    $localAppData = [Environment]::GetFolderPath('LocalApplicationData')
    if ([IO.Path]::GetDirectoryName($profilePath) -ine $localAppData -or
        [IO.Path]::GetFileName($profilePath) -cnotmatch '^DevWorks CUDA Qualification [0-9]+-[0-9]+ Data$' -or
        (Get-Item -LiteralPath $profilePath -Force -ErrorAction SilentlyContinue)) {
        throw 'The verified disposable CUDA installer profile must be absent in LocalAppData.'
    }
    if (!$env:DEV_HOST_ROOT) { throw 'The qualification process needs the existing DevHost root.' }
    $root = Get-OrdinaryQualificationDirectory ([IO.Path]::GetFullPath($env:DEV_HOST_ROOT))
    $work = Get-OrdinaryQualificationDirectory ([IO.Path]::GetFullPath($PrivateWork))
    $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($root))
    if (!$work.StartsWith($root.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase) -or
        !(Test-Path -LiteralPath (Join-Path $root '.dev-host-root') -PathType Leaf) -or
        $drive.DriveType -ne [IO.DriveType]::Fixed -or $drive.DriveFormat -ine 'NTFS' -or
        [IO.Path]::GetPathRoot($profilePath) -ieq $drive.Name) {
        throw 'Expected scoped work on the existing local NTFS DevHost drive.'
    }
    for ($ancestor = $work; $ancestor; $ancestor = [IO.Path]::GetDirectoryName($ancestor)) {
        $null = Get-OrdinaryQualificationDirectory $ancestor
    }
    $available = $drive.AvailableFreeSpace
    $targetName = 'installed-cuda-profile-' + [Guid]::NewGuid().ToString('N')
    $target = (New-Item -ItemType Directory -Path $work -Name $targetName -ErrorAction Stop).FullName
    try {
        $null = New-Item -ItemType Junction -Path $profilePath -Target $target -ErrorAction Stop
        if (!(Test-QualificationProfileJunction $profilePath $target)) {
            throw 'The new qualification junction does not resolve to the owned target.'
        }
    } catch {
        if (Test-QualificationProfileJunction $profilePath $target) {
            [IO.Directory]::Delete($profilePath)
        }
        [IO.Directory]::Delete($target)
        throw
    }
    @{profile=$profilePath; target=$target; freeBytes=$available; unlinked=$false}
}

function Exit-QualificationProfileStorage($Scope) {
    if (!$Scope.unlinked) {
        if (!(Test-QualificationProfileJunction $Scope.profile $Scope.target)) {
            throw 'The qualification junction changed before cleanup.'
        }
        $null = Get-OrdinaryQualificationDirectory $Scope.target
        [IO.Directory]::Delete($Scope.profile)
        $Scope.unlinked = $true
    }
    if (Get-Item -LiteralPath $Scope.target -Force -ErrorAction SilentlyContinue) {
        $null = Get-OrdinaryQualificationDirectory $Scope.target
        [IO.Directory]::Delete($Scope.target, $true)
    }
}
