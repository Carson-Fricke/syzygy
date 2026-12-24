<# Install or update the Windows app for this user, keeping the taskbar target stable. #>
param([string]$Workspace)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (!$Workspace) { $Workspace = $root }
$Workspace = (Get-Item -LiteralPath $Workspace -ErrorAction Stop).FullName
if (!(Test-Path -LiteralPath $Workspace -PathType Container)) { throw 'The workspace must be a directory.' }
$install = Join-Path $env:LOCALAPPDATA 'Programs\Syzygy'
$exe = Join-Path $install 'Syzygy.exe'
$programs = [Environment]::GetFolderPath('Programs')

if (Get-Process -Name Syzygy -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) {
    throw 'Close the installed Syzygy window before updating it.'
}
if (-not (Test-Path -LiteralPath (Join-Path $Workspace '.env')) -and -not $env:SYZYGY_DATABASE_URL) {
    throw 'Run scripts/postgres.ps1 to set up the local database first.'
}

$previousFxc = $env:GPUI_FXC_PATH
Push-Location -LiteralPath $root
try {
    # GPUI compiles shaders in release builds. Use the newest installed SDK
    # when the compiler isn't already configured in this shell.
    if (-not $env:GPUI_FXC_PATH -and -not (Get-Command fxc.exe -ErrorAction SilentlyContinue)) {
        $sdk = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
        $compiler = Get-ChildItem -Path "$sdk\*\x64\fxc.exe" -ErrorAction SilentlyContinue |
            Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
        if ($compiler) { $env:GPUI_FXC_PATH = $compiler.FullName }
    }
    # Keep the standard cargo build and install commands in console mode.
    cargo rustc --locked --release -p syzygy --features desktop --bin syzygy -- --cfg syzygy_windows_app
    if ($LASTEXITCODE) { throw 'Syzygy build failed.' }
    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Cannot locate the build directory.' }
    New-Item -ItemType Directory -Force -Path $install | Out-Null
    & "$PSScriptRoot\browser.ps1" -Build -Destination $install
    # Remember the persistent checkout even when building from a temporary worktree.
    [System.IO.File]::WriteAllText((Join-Path $install 'Syzygy.workspace'), $Workspace)
    Copy-Item -LiteralPath (Join-Path $metadata.target_directory 'release\syzygy.exe') -Destination $exe -Force
} finally {
    $env:GPUI_FXC_PATH = $previousFxc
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
