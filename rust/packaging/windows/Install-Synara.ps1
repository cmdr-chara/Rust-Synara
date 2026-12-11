param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Synara"),
    [string]$PackageDir = "",
    [switch]$DesktopShortcut
)

$ErrorActionPreference = "Stop"

if (-not $PackageDir) {
    $candidate = Join-Path $PSScriptRoot "package"
    $PackageDir = if (Test-Path (Join-Path $candidate "Synara.exe")) { $candidate } else { $PSScriptRoot }
}
foreach ($name in @("Synara.exe", "index.exe", "assets")) {
    if (-not (Test-Path (Join-Path $PackageDir $name))) { throw "Package is missing $name in $PackageDir" }
}

$appDir = Join-Path $InstallDir "app"
New-Item -ItemType Directory -Force -Path $appDir | Out-Null
Copy-Item (Join-Path $PackageDir "Synara.exe") (Join-Path $appDir "Synara.exe") -Force
Copy-Item (Join-Path $PackageDir "index.exe") (Join-Path $appDir "index.exe") -Force
if (Test-Path (Join-Path $appDir "assets")) { Remove-Item (Join-Path $appDir "assets") -Recurse -Force }
Copy-Item (Join-Path $PackageDir "assets") (Join-Path $appDir "assets") -Recurse -Force
if (Test-Path (Join-Path $PackageDir "VERSION.txt")) {
    Copy-Item (Join-Path $PackageDir "VERSION.txt") (Join-Path $appDir "VERSION.txt") -Force
}
Copy-Item (Join-Path $PSScriptRoot "Update-Synara.ps1") (Join-Path $InstallDir "Update-Synara.ps1") -Force -ErrorAction SilentlyContinue

$version = "unknown"
$versionFile = Join-Path $appDir "VERSION.txt"
if (Test-Path $versionFile) { $version = (Get-Content $versionFile -Raw).Trim() }
$exe = Join-Path $appDir "Synara.exe"

$shell = New-Object -ComObject WScript.Shell
$startMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
$shortcutPath = Join-Path $startMenu "Synara.lnk"
$shortcut = $shell.CreateShortcut($shortcutPath)
$shortcut.TargetPath = $exe
$shortcut.WorkingDirectory = $appDir
$shortcut.IconLocation = "$exe,0"
$shortcut.Save()
if ($DesktopShortcut) {
    $desktopLink = Join-Path ([Environment]::GetFolderPath("Desktop")) "Synara.lnk"
    $shortcut = $shell.CreateShortcut($desktopLink)
    $shortcut.TargetPath = $exe
    $shortcut.WorkingDirectory = $appDir
    $shortcut.IconLocation = "$exe,0"
    $shortcut.Save()
}

$uninstallScript = Join-Path $InstallDir "Uninstall-Synara.ps1"
$uninstallBody = @'
$ErrorActionPreference = "Stop"
$installDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Get-Process Synara,index -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith($installDir, [System.StringComparison]::OrdinalIgnoreCase) } | Stop-Process -Force
Remove-Item (Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Synara.lnk") -Force -ErrorAction SilentlyContinue
Remove-Item (Join-Path ([Environment]::GetFolderPath("Desktop")) "Synara.lnk") -Force -ErrorAction SilentlyContinue
Remove-Item "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Synara" -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item $installDir -Recurse -Force -ErrorAction SilentlyContinue
'@
Set-Content -Path $uninstallScript -Value $uninstallBody -Encoding ascii

$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Synara"
New-Item -Path $uninstallKey -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name DisplayName -Value "Synara" -PropertyType String -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name DisplayVersion -Value $version -PropertyType String -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name InstallLocation -Value $InstallDir -PropertyType String -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name DisplayIcon -Value $exe -PropertyType String -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name Publisher -Value "Synara" -PropertyType String -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name UninstallString -Value "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$uninstallScript`"" -PropertyType String -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name NoModify -Value 1 -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $uninstallKey -Name NoRepair -Value 1 -PropertyType DWord -Force | Out-Null

Write-Output "Installed Synara $version to $appDir"
