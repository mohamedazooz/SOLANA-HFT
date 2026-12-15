[CmdletBinding()]
param(
    [int]$RouteCount = 500,
    [int]$InitialBatch = 128,
    [int]$WatchSeconds = 1800,
    [int]$OfflineQuotesPerTick = 2
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
Set-Location $repoRoot

function Get-ConfiguredValue([string]$Name) {
    $processValue = [Environment]::GetEnvironmentVariable($Name, 'Process')
    if (-not [string]::IsNullOrWhiteSpace($processValue)) {
        return $processValue.Trim()
    }
    $envFile = Join-Path $repoRoot '.env'
    if (-not (Test-Path $envFile)) { return $null }
    foreach ($line in Get-Content $envFile) {
        $trimmed = $line.Trim()
        if ($trimmed.StartsWith('#') -or -not $trimmed.Contains('=')) { continue }
        $parts = $trimmed.Split('=', 2)
        if ($parts[0].Trim() -ne $Name) { continue }
        $value = $parts[1].Trim()
        if ($value.Length -ge 2 -and
            (($value.StartsWith('"') -and $value.EndsWith('"')) -or
             ($value.StartsWith("'") -and $value.EndsWith("'")))) {
            $value = $value.Substring(1, $value.Length - 2)
        }
        return $value
    }
    return $null
}

function Assert-PrivateEndpoint([string]$Name, [string]$Value, [string]$RequiredScheme) {
    if ([string]::IsNullOrWhiteSpace($Value)) {
        throw "$Name is missing. Configure a provider-specific Devnet endpoint in process env or .env."
    }
    $uri = $null
    if (-not [Uri]::TryCreate($Value, [UriKind]::Absolute, [ref]$uri)) {
        throw "$Name is not a valid absolute URL."
    }
    if ($uri.Scheme -ne $RequiredScheme) {
        throw "$Name must use $RequiredScheme."
    }
    if ($uri.Host -eq 'api.devnet.solana.com') {
        throw "$Name points to the shared public Devnet RPC. This runner deliberately refuses public Devnet endpoints."
    }
}

$http = Get-ConfiguredValue 'DEVNET_RPC_HTTP_URL'
$ws = Get-ConfiguredValue 'DEVNET_WS_URL'
Assert-PrivateEndpoint 'DEVNET_RPC_HTTP_URL' $http 'https'
Assert-PrivateEndpoint 'DEVNET_WS_URL' $ws 'wss'

foreach ($entry in @(
    @{ Name = 'DEVNET_RPC_HTTP_FALLBACK_URLS'; Scheme = 'https' },
    @{ Name = 'DEVNET_WS_FALLBACK_URLS'; Scheme = 'wss' }
)) {
    $fallbacks = Get-ConfiguredValue $entry.Name
    if ([string]::IsNullOrWhiteSpace($fallbacks)) { continue }
    foreach ($endpoint in ($fallbacks -split '[,;]' | ForEach-Object { $_.Trim() } | Where-Object { $_ })) {
        Assert-PrivateEndpoint $entry.Name $endpoint $entry.Scheme
    }
}

if ($RouteCount -lt 1 -or $RouteCount -gt 5000) { throw 'RouteCount must be between 1 and 5000.' }
if ($InitialBatch -lt 1 -or $InitialBatch -gt $RouteCount) { throw 'InitialBatch must be between 1 and RouteCount.' }
if ($WatchSeconds -lt 60 -or $WatchSeconds -gt 7200) { throw 'WatchSeconds must be between 60 and 7200.' }
if ($OfflineQuotesPerTick -lt 1 -or $OfflineQuotesPerTick -gt 8) { throw 'OfflineQuotesPerTick must be between 1 and 8.' }

# Pass provider URLs through the environment without printing credentials.
$env:DEVNET_RPC_HTTP_URL = $http
$env:DEVNET_WS_URL = $ws
$env:SOLANA_CLUSTER = 'devnet'
$env:APP_MODE = 'shadow'
$env:CONFIG_PROFILE = 'shadow'
$env:ENABLE_LIVE_SUBMIT = 'false'
$env:SIGNER_BACKEND = 'disabled'
$env:SCAN_SIMULATE = '0'
$env:SCAN_BASE_CURRENCY = 'ANY'
$env:SCAN_MAX_ROUTE_CANDIDATES = [string]$RouteCount
$env:SCAN_MAX_EXACT_ROUTES = [string]$RouteCount
$env:SCAN_INITIAL_EXACT_ROUTES = [string]$InitialBatch
$env:SCAN_OFFLINE_EXACT_QUOTES_PER_TICK = [string]$OfflineQuotesPerTick
$env:SCAN_MAX_REEVALS_PER_TICK = '1'
$env:SCAN_WS_MAX_ACCOUNTS = '320'
$env:SCAN_WATCH_SECONDS = [string]$WatchSeconds
$env:SCAN_RESCAN_SECONDS = '3600'
if ([string]::IsNullOrWhiteSpace($env:SCAN_REPORT_FILE)) {
    $env:SCAN_REPORT_FILE = Join-Path $env:TEMP ("solana-hft-devnet-exact-{0}.json" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
}

Write-Host "Starting read-only Devnet exact scan: routes=$RouteCount, initial_batch=$InitialBatch, watch_seconds=$WatchSeconds."
Write-Host 'HTTP/WSS endpoints validated as provider-specific; endpoint credentials are not displayed.'
Write-Host 'Simulation, signing and live submission are disabled.'
cargo run --locked -p bot --bin scan_multi
exit $LASTEXITCODE