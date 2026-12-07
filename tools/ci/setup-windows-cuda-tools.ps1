$ErrorActionPreference = 'Stop'

function Expand-VerifiedTool([string]$Name, [string]$Url, [string]$Sha256) {
    $folder = Join-Path $env:RUNNER_TEMP $Name
    New-Item -ItemType Directory -Path $folder | Out-Null
    $archive = Join-Path $folder 'distribution.zip'
    Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $archive -TimeoutSec 120
    if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine $Sha256) {
        throw "$Name archive checksum mismatch"
    }
    $bin = Join-Path $folder 'bin'
    Expand-Archive -LiteralPath $archive -DestinationPath $bin
    $bin
}

$utf8 = [Text.UTF8Encoding]::new($false)
if (-not (Get-Command pwsh.exe -ErrorAction SilentlyContinue)) {
    $bin = Expand-VerifiedTool 'devworks-pwsh' `
        'https://github.com/PowerShell/PowerShell/releases/download/v7.5.4/PowerShell-7.5.4-win-x64.zip' `
        'b40d192ae95ba6ccc4cc362ff4e1b18ca6fb5055bebbcd3920684e12701fa8f6'
    & (Join-Path $bin 'pwsh.exe') -NoLogo -NoProfile -NonInteractive -Command '$PSVersionTable.PSVersion.ToString()'
    if ($LASTEXITCODE -ne 0) { throw 'Cannot start the portable PowerShell 7 executable' }
    [IO.File]::AppendAllText($env:GITHUB_PATH, $bin + [Environment]::NewLine, $utf8)
}

$bin = Expand-VerifiedTool 'devworks-python' `
    'https://www.python.org/ftp/python/3.12.10/python-3.12.10-embed-amd64.zip' `
    '4acbed6dd1c744b0376e3b1cf57ce906f9dc9e95e68824584c8099a63025a3c3'
& (Join-Path $bin 'python.exe') -I -c 'import hashlib, runpy, sqlite3, zipfile; print(sqlite3.sqlite_version)'
if ($LASTEXITCODE -ne 0) { throw 'Cannot start the portable Python packaging interpreter' }
[IO.File]::AppendAllText($env:GITHUB_PATH, $bin + [Environment]::NewLine, $utf8)
