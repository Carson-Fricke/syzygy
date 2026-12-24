# Build the small sandbox host or provision a pinned CEF Minimal distribution on first use.
param([switch]$Build, [string]$Destination, [string]$Cache)
$ErrorActionPreference = 'Stop'
# Windows PowerShell launched by a Rust process may inherit PowerShell 7's
# module path. Load the utility cmdlets shipped with this interpreter.
Import-Module (Join-Path $PSHOME 'Modules\Microsoft.PowerShell.Utility\Microsoft.PowerShell.Utility.psd1')
if ([Console]::IsOutputRedirected) { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) }
$root = Split-Path -Parent $PSScriptRoot
if (!$Cache) {
    if ($Build) { $Cache = Join-Path $root 'target' }
    else { $Cache = Join-Path $env:LOCALAPPDATA 'Syzygy\browser' }
}
$version = '158.0.7+g8900448+chromium-158.0.8127.108'
$sha256 = '023833365C59078555FC083642083DFDD047213BC91F2FBF54074089BFC3E9AF'
$name = "cef_binary_$($version)_windows64_minimal.tar.bz2"
$archive = Join-Path $Cache $name
$sdk = Join-Path $Cache "cef-$version"
function Get-BrowserSdk {
    if ((Test-Path -LiteralPath "$sdk\.verified") -and (Get-Content -LiteralPath "$sdk\.verified") -eq $sha256) { return }
    New-Item -ItemType Directory -Force -Path $Cache | Out-Null
    if (!(Test-Path -LiteralPath $archive) -or (Get-FileHash -LiteralPath $archive).Hash -ne $sha256) {
        $url = 'https://cef-builds.spotifycdn.com/' + $name.Replace('+','%2B')
        $part = "$archive.$PID.partial"
        curl.exe -fLsS --max-time 600 --retry 1 -o $part $url
        if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $part).Hash -ne $sha256) {
            throw 'Could not download and verify CEF Minimal. Check your connection and try again.'
        }
        Move-Item -LiteralPath $part -Destination $archive -Force
    }
    $staging = "$sdk.$([Guid]::NewGuid()).tmp"
    New-Item -ItemType Directory -Path $staging | Out-Null
    tar.exe -xf $archive -C $staging --strip-components 1
    if ($LASTEXITCODE) { throw 'Could not unpack CEF Minimal.' }
    Set-Content -LiteralPath "$staging\.verified" -Value $sha256
    Rename-Item -LiteralPath $staging -NewName (Split-Path -Leaf $sdk)
}

$dll = 'syzygy-browser.dll'
if ($Build) {
    Get-BrowserSdk
    $buildDir = Join-Path $Cache 'cef-build'
    cmake -S "$root\src\app\browser" -B $buildDir -G 'Visual Studio 17 2022' -A x64 "-DCEF_ROOT=$sdk" -DUSE_SANDBOX=ON | Out-Host
    if ($LASTEXITCODE) { throw 'Could not configure the browser host.' }
    cmake --build $buildDir --config Release --target syzygy-browser --parallel 5 | Out-Host
    if ($LASTEXITCODE) { throw 'Could not build the browser host.' }
    $hostDll = Join-Path $buildDir "Release\$dll"
    if ($Destination) {
        # Reuse the verified download for a local installation on the same volume.
        $local = Join-Path $env:LOCALAPPDATA 'Syzygy\browser'
        if ([IO.Path]::GetPathRoot($archive) -eq [IO.Path]::GetPathRoot($local) -and
            (Test-Path -LiteralPath $archive) -and !(Test-Path -LiteralPath "$local\$name")) {
            New-Item -ItemType Directory -Path $local -Force | Out-Null
            New-Item -ItemType HardLink -Path "$local\$name" -Target $archive -ErrorAction SilentlyContinue | Out-Null
        }
        Copy-Item -LiteralPath $hostDll, $PSCommandPath -Destination $Destination -Force
        return
    }
} else {
    $hostDll = Join-Path $PSScriptRoot $dll
}
$hash = (Get-FileHash -LiteralPath $hostDll).Hash
$dir = Join-Path $Cache "browser-$version-$($hash.Substring(0,16))"
if (!(Test-Path -LiteralPath "$dir\syzygy-browser.exe")) {
    Get-BrowserSdk
    $stage = "$dir.$([Guid]::NewGuid()).tmp"
    New-Item -ItemType Directory -Path $stage | Out-Null
    # Hard links let host upgrades share the same immutable CEF runtime.
    $files = Get-ChildItem -Path "$sdk\Release\*.dll","$sdk\Release\*.bin","$sdk\Release\*.json","$sdk\LICENSE.txt","$sdk\CREDITS.html"
    foreach ($file in $files) {
        New-Item -ItemType HardLink -Path (Join-Path $stage $file.Name) -Target $file.FullName | Out-Null
    }
    Copy-Item -Path "$sdk\Resources\*" -Destination $stage -Recurse
    Copy-Item -LiteralPath "$sdk\Release\bootstrapc.exe" -Destination "$stage\syzygy-browser.exe"
    Copy-Item -LiteralPath $hostDll -Destination $stage
    Rename-Item -LiteralPath $stage -NewName (Split-Path -Leaf $dir)
}
if ((Get-FileHash -LiteralPath "$dir\$dll").Hash -ne $hash) { throw 'Browser host mismatch.' }
Write-Output "$dir\syzygy-browser.exe"
