param(
    [int]$WatchSeconds = 20,
    [int]$MinSlotUpdates = 2,
    [int]$MinAccountUpdates = 1
)
$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
$envFile = Join-Path $repoRoot '.env.solana-hft'
if (-not (Test-Path $envFile)) { throw 'Missing .env.solana-hft.' }
foreach ($line in Get-Content $envFile) {
    $trimmed = $line.Trim()
    if (-not $trimmed -or $trimmed.StartsWith('#')) { continue }
    $parts = $trimmed -split '=', 2
    if ($parts.Count -eq 2) {
        [Environment]::SetEnvironmentVariable($parts[0].Trim(), $parts[1].Trim().Trim('"').Trim("'"), 'Process')
    }
}
if ($env:APP_MODE -ne 'read-only' -or $env:SOLANA_CLUSTER -ne 'devnet') { throw 'Refusing smoke: APP_MODE=read-only and SOLANA_CLUSTER=devnet are required.' }
if ($env:SIGNER_BACKEND -ne 'disabled' -or $env:ENABLE_LIVE_SUBMIT -ne 'false' -or $env:JITO_BUNDLE_ENABLED -ne 'false') { throw 'Refusing smoke: signer, live submit, and Jito bundles must remain disabled.' }
if (-not $env:DEVNET_RPC_HTTP_URL -or -not $env:DEVNET_WS_URL) { throw 'DEVNET_RPC_HTTP_URL and DEVNET_WS_URL are required.' }
$body = '{"jsonrpc":"2.0","id":1,"method":"getHealth"}'
$health = Invoke-RestMethod -Uri $env:DEVNET_RPC_HTTP_URL -Method Post -ContentType 'application/json' -Body $body -TimeoutSec 15
if ($health.result -ne 'ok') { throw 'Devnet HTTP getHealth did not return ok.' }
$slotBody = '{"jsonrpc":"2.0","id":2,"method":"getSlot","params":[{"commitment":"confirmed"}]}'
$slot = Invoke-RestMethod -Uri $env:DEVNET_RPC_HTTP_URL -Method Post -ContentType 'application/json' -Body $slotBody -TimeoutSec 15
Write-Host "DEVNET_HTTP_HEALTH=$($health.result) CONFIRMED_SLOT=$($slot.result)"
$env:DEVNET_SMOKE_SECONDS = [string]$WatchSeconds
$env:DEVNET_SMOKE_MIN_SLOT_UPDATES = [string]$MinSlotUpdates
$env:DEVNET_SMOKE_MIN_ACCOUNT_UPDATES = [string]$MinAccountUpdates
Set-Location $repoRoot
$ErrorActionPreference = 'Continue'
Write-Host 'Running signer-disabled Devnet WebSocket smoke (no transaction submission).'
& cargo run --locked -p bot --example devnet_ws_smoke
$exitCode = $LASTEXITCODE
if ($null -eq $exitCode) { $exitCode = 1 }
exit $exitCode