$ErrorActionPreference = 'Stop'
if (Get-Command pwsh.exe -ErrorAction SilentlyContinue) { return }

$folder = Join-Path $env:RUNNER_TEMP 'devworks-pwsh'
New-Item -ItemType Directory -Path $folder | Out-Null
$archive = Join-Path $folder 'PowerShell-7.5.4-win-x64.zip'
$url = 'https://github.com/PowerShell/PowerShell/releases/download/v7.5.4/PowerShell-7.5.4-win-x64.zip'
$sha = 'b40d192ae95ba6ccc4cc362ff4e1b18ca6fb5055bebbcd3920684e12701fa8f6'
Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive -TimeoutSec 120
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine $sha) {
    throw 'PowerShell archive checksum mismatch'
}
$bin = Join-Path $folder 'bin'
Expand-Archive -LiteralPath $archive -DestinationPath $bin
& (Join-Path $bin 'pwsh.exe') -NoLogo -NoProfile -NonInteractive -Command '$PSVersionTable.PSVersion.ToString()'
if ($LASTEXITCODE -ne 0) { throw 'Cannot start the portable PowerShell 7 executable' }
[IO.File]::AppendAllText($env:GITHUB_PATH, $bin + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))
