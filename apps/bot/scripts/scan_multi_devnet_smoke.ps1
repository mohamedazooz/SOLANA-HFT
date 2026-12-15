$ErrorActionPreference = "Stop"
$env:SOLANA_CLUSTER = "devnet"
$env:SCAN_DEVNET_SMOKE_ONLY = "1"
$env:SCAN_DEVNET_SMOKE_SECONDS = "20"

$cargoArgs = @("run", "--locked", "-p", "bot", "--bin", "scan_multi")

& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    throw "Devnet RPC/WebSocket smoke test failed with exit code $LASTEXITCODE"
}
