<#
.SYNOPSIS
Start the PostgreSQL container that the PostgreSQL adapter's tests use.

.DESCRIPTION
Runs PostgreSQL 17 in the "syzygy-postgres" container on loopback port 5434
and keeps its data in the "syzygy-postgres-data" volume. The container never
starts by itself. Stop it with "docker stop syzygy-postgres". The
first run generates a password and saves the connection URL for the tests in
the repository's git-ignored .env file. The password reaches Docker through
the process environment and is never printed or passed as an argument.
Afterwards SYZYGY_TEST_DATABASE_URL is set for the current PowerShell session.
The app keeps its chats in plain files and does not use this database.
#>

$ErrorActionPreference = 'Stop'
$container = 'syzygy-postgres'
$name = 'SYZYGY_TEST_DATABASE_URL'
$envFile = Join-Path (Split-Path $PSScriptRoot -Parent) '.env'

$url = $null
if (Test-Path $envFile) {
    foreach ($line in Get-Content $envFile) {
        if ($line -match "^\s*$name=(.*)$") { $url = $Matches[1].Trim() }
    }
}
if (-not $url) {
    $bytes = [byte[]]::new(24)
    [System.Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
    $secret = [Convert]::ToHexString($bytes).ToLowerInvariant()
    $url = "postgresql://syzygy:$secret@127.0.0.1:5434/syzygy_test"
    Add-Content -Path $envFile -Value "$name=$url"
}

if ((docker ps -a --format '{{.Names}}') -contains $container) {
    docker start $container | Out-Null
} else {
    $env:POSTGRES_PASSWORD = ([Uri]$url).UserInfo.Split(':', 2)[1]
    try {
        docker run -d --name $container --restart no `
            -p 127.0.0.1:5434:5432 `
            -e POSTGRES_USER=syzygy -e POSTGRES_DB=syzygy_test -e POSTGRES_PASSWORD `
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
    docker exec $container pg_isready -q -h 127.0.0.1 -U syzygy -d syzygy_test 2>$null
    if ($LASTEXITCODE -eq 0) { break }
    if ((Get-Date) -ge $deadline) { throw 'PostgreSQL did not become ready' }
    Start-Sleep -Milliseconds 250
}

$env:SYZYGY_TEST_DATABASE_URL = $url
Write-Host "PostgreSQL is ready on 127.0.0.1:5434. $name is set for this session and saved in .env."
