param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Synara"),
    [string]$Source = "",
    [string]$Repo = "cmdr-chara/Rust-Synara",
    [switch]$Launch
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$appDir = Join-Path $InstallDir "app"
if (-not (Test-Path (Join-Path $appDir "Synara.exe"))) { throw "Synara is not installed in $InstallDir" }

$tempRoot = Join-Path ([IO.Path]::GetTempPath()) ("synara-update-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tempRoot | Out-Null
$zipPath = Join-Path $tempRoot "update.zip"
$cleanup = $true

try {
    if ($Source) {
        if (Test-Path $Source) {
            Copy-Item $Source $zipPath -Force
        } elseif ($Source -match '^https?://') {
            Invoke-WebRequest -Uri $Source -OutFile $zipPath -UseBasicParsing
        } else {
            throw "Update source does not exist: $Source"
        }
    } else {
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "Synara-Updater" }
        $asset = $release.assets | Where-Object { $_.name -like "Synara-windows-x64*.zip" } | Select-Object -First 1
        if (-not $asset) { throw "No Windows x64 zip asset found in the latest release" }
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -UseBasicParsing
        $hashAsset = $release.assets | Where-Object { $_.name -eq ($asset.name + ".sha256") } | Select-Object -First 1
        if ($hashAsset) {
            $hashText = (Invoke-WebRequest -Uri $hashAsset.browser_download_url -UseBasicParsing).Content.Trim()
            $expected = ($hashText -split '\s+')[0].ToLowerInvariant()
            $actual = (Get-FileHash $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $expected) { throw "Downloaded update hash mismatch" }
        }
    }

    $extractDir = Join-Path $tempRoot "extract"
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $packageDir = $extractDir
    if (-not (Test-Path (Join-Path $packageDir "Synara.exe"))) {
        $nested = Join-Path $extractDir "package"
        if (Test-Path (Join-Path $nested "Synara.exe")) { $packageDir = $nested }
    }
    foreach ($name in @("Synara.exe", "index.exe", "assets")) {
        if (-not (Test-Path (Join-Path $packageDir $name))) { throw "Update package is missing $name" }
    }

    Get-Process Synara,index -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith($appDir, [System.StringComparison]::OrdinalIgnoreCase) } |
        Stop-Process -Force

    $backupDir = Join-Path $InstallDir ("backup-" + (Get-Date -Format "yyyyMMddHHmmss"))
    New-Item -ItemType Directory -Force -Path $backupDir | Out-Null
    Copy-Item (Join-Path $appDir "*") $backupDir -Recurse -Force

    try {
        Copy-Item (Join-Path $packageDir "Synara.exe") (Join-Path $appDir "Synara.exe") -Force
        Copy-Item (Join-Path $packageDir "index.exe") (Join-Path $appDir "index.exe") -Force
        Remove-Item (Join-Path $appDir "assets") -Recurse -Force -ErrorAction SilentlyContinue
        Copy-Item (Join-Path $packageDir "assets") (Join-Path $appDir "assets") -Recurse -Force
        if (Test-Path (Join-Path $packageDir "VERSION.txt")) {
            Copy-Item (Join-Path $packageDir "VERSION.txt") (Join-Path $appDir "VERSION.txt") -Force
        }
        if (-not (Test-Path (Join-Path $appDir "Synara.exe")) -or -not (Test-Path (Join-Path $appDir "index.exe"))) {
            throw "Updated installation is incomplete"
        }
    } catch {
        Remove-Item (Join-Path $appDir "*") -Recurse -Force -ErrorAction SilentlyContinue
        Copy-Item (Join-Path $backupDir "*") $appDir -Recurse -Force
        throw
    }

    Get-ChildItem $InstallDir -Directory -Filter "backup-*" |
        Sort-Object Name -Descending |
        Select-Object -Skip 2 |
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue

    $version = "unknown"
    $versionFile = Join-Path $appDir "VERSION.txt"
    if (Test-Path $versionFile) { $version = (Get-Content $versionFile -Raw).Trim() }
    Write-Output "Updated Synara to $version"
    if ($Launch) { Start-Process (Join-Path $appDir "Synara.exe") -WorkingDirectory $appDir }
} finally {
    if ($cleanup) { Remove-Item $tempRoot -Recurse -Force -ErrorAction SilentlyContinue }
}
