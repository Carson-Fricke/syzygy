<#
.SYNOPSIS
Start Syzygy's local PostgreSQL container and set its connection settings.

.DESCRIPTION
Runs PostgreSQL 17 in the "syzygy-postgres" container on loopback port 5434
and keeps its data in the "syzygy-postgres-data" volume across restarts. The
first run generates a password and saves the connection URLs for the app and
the tests in the repository's git-ignored .env file. The password reaches
Docker through the process environment and is never printed or passed as an
argument. Afterwards SYZYGY_DATABASE_URL and SYZYGY_TEST_DATABASE_URL are set
for the current PowerShell session.
#>

$ErrorActionPreference = 'Stop'
$container = 'syzygy-postgres'
$envFile = Join-Path (Split-Path $PSScriptRoot -Parent) '.env'

function Read-Settings {
    $settings = @{}
    if (Test-Path $envFile) {
        foreach ($line in Get-Content $envFile) {
            if ($line -match '^\s*(SYZYGY_[A-Z_]+)=(.*)$') {
                $settings[$Matches[1]] = $Matches[2].Trim()
            }
        }
    }
    $settings
}

$settings = Read-Settings
if (-not $settings['SYZYGY_DATABASE_URL']) {
    $bytes = [byte[]]::new(24)
    [System.Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
    $secret = [Convert]::ToHexString($bytes).ToLowerInvariant()
    $server = "postgresql://syzygy:$secret@127.0.0.1:5434"
    Add-Content -Path $envFile -Value @(
        "SYZYGY_DATABASE_URL=$server/syzygy",
        "SYZYGY_TEST_DATABASE_URL=$server/syzygy_test"
    )
    $settings = Read-Settings
}
$secret = ([Uri]$settings['SYZYGY_DATABASE_URL']).UserInfo.Split(':', 2)[1]

if ((docker ps -a --format '{{.Names}}') -contains $container) {
    docker start $container | Out-Null
} else {
    $env:POSTGRES_PASSWORD = $secret
    try {
        docker run -d --name $container --restart unless-stopped `
            -p 127.0.0.1:5434:5432 `
            -e POSTGRES_USER=syzygy -e POSTGRES_DB=syzygy -e POSTGRES_PASSWORD `
            -v syzygy-postgres-data:/var/lib/postgresql/data postgres:17 | Out-Null
    } finally {
        Remove-Item Env:POSTGRES_PASSWORD
    }
}
if ($LASTEXITCODE -ne 0) {
    throw "Docker could not start $container"
}

# The image's first-run setup serves only its local socket, so a TCP check
# passes once the real server is up.
$deadline = (Get-Date).AddSeconds(60)
while ($true) {
    docker exec $container pg_isready -q -h 127.0.0.1 -U syzygy -d syzygy 2>$null
    if ($LASTEXITCODE -eq 0) { break }
    if ((Get-Date) -ge $deadline) { throw 'PostgreSQL did not become ready' }
    Start-Sleep -Milliseconds 250
}

$hasTestDatabase = docker exec $container psql -U syzygy -d syzygy -tAc `
    "SELECT 1 FROM pg_database WHERE datname = 'syzygy_test'"
if ($hasTestDatabase -ne '1') {
    docker exec $container createdb -U syzygy syzygy_test | Out-Null
}

$env:SYZYGY_DATABASE_URL = $settings['SYZYGY_DATABASE_URL']
$env:SYZYGY_TEST_DATABASE_URL = $settings['SYZYGY_TEST_DATABASE_URL']
Write-Host 'PostgreSQL is ready on 127.0.0.1:5434. SYZYGY_DATABASE_URL and SYZYGY_TEST_DATABASE_URL are set for this session and saved in .env.'
