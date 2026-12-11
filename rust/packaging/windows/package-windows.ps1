param(
    [string]$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..\..")).Path,
    [string]$ShellBinary = "",
    [string]$BackendBinary = "",
    [string]$OutDir = "",
    [string]$Version = ""
)

$ErrorActionPreference = "Stop"

if (-not $ShellBinary) { $ShellBinary = Join-Path $RepoRoot "rust\shell\target\release\synara-shell.exe" }
if (-not $BackendBinary) { $BackendBinary = Join-Path $RepoRoot "rust\app\target\release\index.exe" }
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot "dist\windows" }
if (-not $Version) {
    $git = Get-Command git -ErrorAction SilentlyContinue
    $Version = if ($git) { (& git -C $RepoRoot rev-parse --short=9 HEAD).Trim() } else { "local" }
}

foreach ($path in @($ShellBinary, $BackendBinary)) {
    if (-not (Test-Path $path)) { throw "Missing build artifact: $path" }
}
$assetSource = Join-Path $RepoRoot "rust\shell\assets"
if (-not (Test-Path $assetSource)) { throw "Missing shell assets: $assetSource" }

$packageName = "Synara-windows-x64-rune-$Version"
$stage = Join-Path $OutDir "$packageName-stage"
$packageDir = Join-Path $stage "package"
Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $packageDir | Out-Null

Copy-Item $ShellBinary (Join-Path $packageDir "Synara.exe")
Copy-Item $BackendBinary (Join-Path $packageDir "index.exe")
Copy-Item $assetSource (Join-Path $packageDir "assets") -Recurse
Copy-Item (Join-Path $PSScriptRoot "Install-Synara.ps1") (Join-Path $stage "Install-Synara.ps1")
Copy-Item (Join-Path $PSScriptRoot "Update-Synara.ps1") (Join-Path $stage "Update-Synara.ps1")
Set-Content -Path (Join-Path $packageDir "VERSION.txt") -Value $Version -Encoding ascii

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$zipPath = Join-Path $OutDir "$packageName.zip"
Remove-Item $zipPath -Force -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zipPath -CompressionLevel Optimal
$hash = (Get-FileHash $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -Path "$zipPath.sha256" -Value "$hash  $(Split-Path $zipPath -Leaf)" -Encoding ascii
Remove-Item $stage -Recurse -Force

Write-Output $zipPath
