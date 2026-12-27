# Only run the ignored perf_probe fixtures. Other ignored tests can use live accounts.
[CmdletBinding()]
param(
    [string] $Root,
    [string] $TargetDir,
    [switch] $NoPostgres
)
$ErrorActionPreference = 'Stop'
if (!$Root) { $Root = Split-Path $PSScriptRoot -Parent }
$settings = @{
    SYZYGY_TEST_LOOPBACK_ONLY = '1'
    HTTP_PROXY = 'http://127.0.0.1:1'
    HTTPS_PROXY = 'http://127.0.0.1:1'
    ALL_PROXY = 'http://127.0.0.1:1'
    NO_PROXY = 'localhost,127.0.0.1,::1'
}
$arguments = @('test', '--offline', '--locked', '--manifest-path', (Join-Path $Root 'Cargo.toml'),
    '--workspace', '--all-features', '--tests', '--no-fail-fast')
if ($TargetDir) { $arguments += @('--target-dir', $TargetDir) }
if ($NoPostgres) {
    $arguments += @('--exclude', 'syzygy-adapter-postgres')
} else {
    $database = $env:SYZYGY_TEST_DATABASE_URL
    $dotenv = Join-Path (Split-Path $PSScriptRoot -Parent) '.env'
    if (!$database -and (Test-Path -LiteralPath $dotenv)) {
        $line = Get-Content -LiteralPath $dotenv |
            Where-Object { $_ -match '^SYZYGY_TEST_DATABASE_URL=' } | Select-Object -First 1
        $database = $line -replace '^SYZYGY_TEST_DATABASE_URL=', ''
    }
    $uri = $null
    if (![Uri]::TryCreate($database, [UriKind]::Absolute, [ref]$uri) -or
            $uri.Scheme -notin @('postgres', 'postgresql') -or
            $uri.Host -notin @('localhost', '127.0.0.1', '[::1]') -or $uri.Query) {
        throw 'Configure a local SYZYGY_TEST_DATABASE_URL or use -NoPostgres.'
    }
    $settings.SYZYGY_TEST_DATABASE_URL = $database
}
$previous = @{}
try {
    foreach ($key in $settings.Keys) {
        $previous[$key] = [System.Environment]::GetEnvironmentVariable($key)
        [System.Environment]::SetEnvironmentVariable($key, $settings[$key])
    }
    & cargo @arguments perf_probe -- --ignored --nocapture --test-threads=1
    if ($LASTEXITCODE) { throw 'Performance probes failed.' }
} finally {
    foreach ($key in $previous.Keys) {
        [System.Environment]::SetEnvironmentVariable($key, $previous[$key])
    }
}
