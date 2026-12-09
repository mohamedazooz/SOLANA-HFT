# Run Meteora upstream on-chain swap integration (pinned dlmm-sdk checkout).
$ErrorActionPreference = "Stop"
$Rev = "1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1"
$Checkout = Join-Path $env:USERPROFILE ".cargo\git\checkouts\dlmm-sdk-b7e0ae9abf17c113\1532e54"
if (-not (Test-Path $Checkout)) {
    Write-Error "SDK checkout missing at $Checkout — run: cargo fetch -p arb-meteora-dlmm"
}
Push-Location $Checkout
try {
    cargo test -p commons --test integration test_swap -- --nocapture
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo test -p commons --test integration test_swap_exact_out -- --nocapture
    exit $LASTEXITCODE
}
finally {
    Pop-Location
}