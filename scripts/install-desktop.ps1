<# Install or update the Windows app for this user, keeping the taskbar target stable. #>
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$install = Join-Path $env:LOCALAPPDATA 'Programs\Syzygy'
$exe = Join-Path $install 'Syzygy.exe'
$programs = [Environment]::GetFolderPath('Programs')

if (Get-Process -Name Syzygy -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) {
    throw 'Close the installed Syzygy window before updating it.'
}
if (-not (Test-Path -LiteralPath (Join-Path $root '.env')) -and -not $env:SYZYGY_DATABASE_URL) {
    throw 'Run scripts/postgres.ps1 to set up the local database first.'
}

Push-Location -LiteralPath $root
try {
    # Keep the standard cargo build and install commands in console mode.
    cargo rustc --locked -p syzygy --features desktop --bin syzygy -- --cfg syzygy_windows_app
    if ($LASTEXITCODE) { throw 'Syzygy build failed.' }
    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Cannot locate the build directory.' }
    New-Item -ItemType Directory -Force -Path $install | Out-Null
    Copy-Item -LiteralPath (Join-Path $metadata.target_directory 'debug\syzygy.exe') -Destination $exe -Force
} finally {
    Pop-Location
}

$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut((Join-Path $programs 'Syzygy.lnk'))
$shortcut.TargetPath = $exe
$shortcut.Arguments = ''
$shortcut.WorkingDirectory = $install
$shortcut.IconLocation = "$exe,0"
$shortcut.Description = 'Open Syzygy'
$shortcut.Save()
Write-Host "Installed $exe and the Syzygy Start menu shortcut."
