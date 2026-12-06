param(
    [int]$MeteoraPageSize = 500,
    [int]$RaydiumPageSize = 200,
    [int]$MaxPages = 10,
    [int]$WatchSeconds = 5,
    [int]$MaxExactRoutes = 0
)

$ErrorActionPreference = 'Stop'
if ($MeteoraPageSize -lt 1 -or $RaydiumPageSize -lt 1 -or $MaxPages -lt 0 -or $WatchSeconds -lt 0 -or $MaxExactRoutes -lt 0) {
    throw 'Page sizes must be positive; MaxPages, WatchSeconds and MaxExactRoutes must be zero (unlimited) or positive.'
}

function To-Rank {
    param($Value)
    try {
        if ($null -eq $Value) { return 0 }
        $d = [decimal]$Value
        if ($d -le 0) { return 0 }
        return [int64][Math]::Round([Math]::Min($d, [decimal][int64]::MaxValue))
    } catch {
        return 0
    }
}

function Invoke-JsonWithRetry {
    param(
        [Parameter(Mandatory = $true)][string]$Uri,
        [int]$TimeoutSec = 30,
        [int]$MaxAttempts = 4
    )

    for ($attempt = 1; $attempt -le $MaxAttempts; $attempt++) {
        try {
            return Invoke-RestMethod -Uri $Uri -TimeoutSec $TimeoutSec -ErrorAction Stop
        } catch {
            if ($attempt -eq $MaxAttempts) { throw }
            $delay = [Math]::Min(2 * [Math]::Pow(2, $attempt - 1), 15)
            Write-Warning "API request failed (attempt $attempt/$MaxAttempts); retrying in $delay seconds"
            Start-Sleep -Seconds ([int]$delay)
        }
    }
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
$pools = [System.Collections.Generic.List[object]]::new()
$reserves = [System.Collections.Generic.List[object]]::new()

Write-Host 'Discovering Meteora DLMM pools...'
$firstMeteora = Invoke-JsonWithRetry -Uri "https://dlmm.datapi.meteora.ag/pools?page=1&page_size=$MeteoraPageSize" -TimeoutSec 30
$meteoraReportedPages = [Math]::Max(1, [int]$firstMeteora.pages)
$meteoraPages = if ($MaxPages -gt 0) { [Math]::Min($meteoraReportedPages, $MaxPages) } else { $meteoraReportedPages }
if ($MaxPages -gt 0 -and $meteoraReportedPages -gt $MaxPages) {
    Write-Warning "Meteora inventory truncated: API reports $meteoraReportedPages pages; MaxPages=$MaxPages"
}
for ($page = 1; $page -le $meteoraPages; $page++) {
    Write-Host "Meteora page $page/$meteoraPages"
    if ($page -eq 1) {
        $response = $firstMeteora
    } else {
        $response = Invoke-JsonWithRetry -Uri "https://dlmm.datapi.meteora.ag/pools?page=$page&page_size=$MeteoraPageSize" -TimeoutSec 30
    }
    foreach ($pool in @($response.data)) {
        if ($pool.is_blacklisted -eq $true) { continue }
        if (-not $pool.address -or -not $pool.token_x.address -or -not $pool.token_y.address) { continue }
        $pools.Add([pscustomobject]@{
            key = [string]$pool.address
            mint_x = [string]$pool.token_x.address
            mint_y = [string]$pool.token_y.address
            dex = 'Meteora-DLMM'
            rank = (To-Rank $pool.tvl)
        })
    }
}

Write-Host 'Discovering Meteora DAMM v2 pools...'
$dammPageSize = [Math]::Min($MeteoraPageSize, 500)
try {
    $firstDamm = Invoke-JsonWithRetry -Uri "https://damm-v2.datapi.meteora.ag/pools?page=1&page_size=$dammPageSize" -TimeoutSec 30
    $dammReportedPages = [Math]::Max(1, [int]$firstDamm.pages)
    $dammPages = if ($MaxPages -gt 0) { [Math]::Min($dammReportedPages, [Math]::Max(1, [int][Math]::Ceiling($MaxPages / 2.0))) } else { $dammReportedPages }
    for ($page = 1; $page -le $dammPages; $page++) {
        Write-Host "Meteora DAMM v2 page $page/$dammPages"
        $response = if ($page -eq 1) { $firstDamm } else { Invoke-JsonWithRetry -Uri "https://damm-v2.datapi.meteora.ag/pools?page=$page&page_size=$dammPageSize" -TimeoutSec 30 }
        foreach ($pool in @($response.data)) {
            if ($pool.is_blacklisted -eq $true) { continue }
            if (-not $pool.address -or -not $pool.token_x.address -or -not $pool.token_y.address) { continue }
            $pools.Add([pscustomobject]@{
                key = [string]$pool.address
                mint_x = [string]$pool.token_x.address
                mint_y = [string]$pool.token_y.address
                dex = 'DAMM-V2'
                program_id = 'cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG'
                rank = (To-Rank $pool.tvl)
            })
        }
    }
} catch {
    Write-Warning "DAMM v2 inventory unavailable: $_"
}

Write-Host 'Discovering Raydium CLMM & CPMM pools (sorted by liquidity)...'
foreach ($raydiumType in @('concentrated', 'standard')) {
    $raydiumHasNextPage = $false
    for ($page = 1; ; $page++) {
        Write-Host "Raydium ($raydiumType) page $page"
        $url = "https://api-v3.raydium.io/pools/info/list?poolType=$raydiumType&poolSortField=liquidity&sortType=desc&pageSize=$RaydiumPageSize&page=$page"
        $response = Invoke-JsonWithRetry -Uri $url -TimeoutSec 30
        if (-not $response.data.data) { break }
        foreach ($pool in @($response.data.data)) {
            if (-not $pool.id -or -not $pool.programId -or -not $pool.mintA.address -or -not $pool.mintB.address) { continue }
            $pools.Add([pscustomobject]@{
                key = [string]$pool.id
                mint_x = [string]$pool.mintA.address
                mint_y = [string]$pool.mintB.address
                dex = 'Raydium'
                program_id = [string]$pool.programId
                has_dynamic_fee = [bool]$pool.hasDynamicFee
                rank = (To-Rank $pool.tvl)
            })
        }
        $raydiumHasNextPage = [bool]$response.data.hasNextPage
        if (-not $raydiumHasNextPage) { break }
        if ($MaxPages -gt 0 -and $page -ge $MaxPages) { break }
    }
}

Write-Host 'Discovering Kamino reserves across mainnet markets...'
$markets = Invoke-JsonWithRetry -Uri 'https://api.kamino.finance/v2/kamino-market?env=mainnet-beta' -TimeoutSec 30
$marketCount = 0
$seenReserveKeys = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
foreach ($marketInfo in @($markets)) {
    if (-not $marketInfo.lendingMarket) { continue }
    try {
        $url = "https://api.kamino.finance/kamino-market/$($marketInfo.lendingMarket)/reserves/metrics?env=mainnet-beta"
        $rows = Invoke-JsonWithRetry -Uri $url -TimeoutSec 8
        $added = 0
        foreach ($reserve in @($rows)) {
            if (-not $reserve.reserve -or -not $reserve.liquidityTokenMint) { continue }
            if ($seenReserveKeys.Add([string]$reserve.reserve)) {
                $reserves.Add([pscustomobject]@{
                    key = [string]$reserve.reserve
                    mint = [string]$reserve.liquidityTokenMint
                    market = [string]$marketInfo.lendingMarket
                })
                $added++
            }
        }
        $marketCount++
        if ($added -gt 0) { Write-Host "Kamino $($marketInfo.name): added $added reserves" }
    } catch {
        Write-Host "Kamino $($marketInfo.name): metrics unavailable; skipped"
    }
}
if ($reserves.Count -eq 0) { throw 'No Kamino reserve metrics were returned for mainnet markets' }
Write-Host "Kamino markets queried=$marketCount; unique reserve accounts=$($reserves.Count)"

$inventoryPath = Join-Path $env:TEMP 'solana-hft-multi-dex-inventory.json'
$inventory = [ordered]@{
    generated_at_utc = [DateTime]::UtcNow.ToString('o')
    kamino_markets_scanned = $marketCount
    pools = $pools.ToArray()
    reserves = $reserves.ToArray()
}
$json = ConvertTo-Json -InputObject $inventory -Depth 8
[System.IO.File]::WriteAllText($inventoryPath, $json, [System.Text.UTF8Encoding]::new($false))

Write-Host "Inventory ready: pools=$($pools.Count), Kamino reserves=$($reserves.Count)"
Write-Host "Inventory file: $inventoryPath"

$env:SCAN_INVENTORY_FILE = $inventoryPath
$env:SCAN_WATCH_SECONDS = [string]$WatchSeconds
$env:SCAN_MAX_EXACT_ROUTES = [string]$MaxExactRoutes
Set-Location $repoRoot
$ErrorActionPreference = 'Continue'
& cargo run --locked -p bot --bin scan_multi
exit $LASTEXITCODE