param(
    [int]$MeteoraPageSize = 500,
    [int]$RaydiumPageSize = 200,
    [int]$MaxPages = 0,
    [int]$WatchSeconds = 5
)

# PowerShell 7 is required for bounded parallel API pagination. Relay parameters
# explicitly when invoked from Windows PowerShell 5.1.
if ($PSVersionTable.PSVersion.Major -lt 7) {
    $pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
    if (-not $pwsh) { throw 'PowerShell 7 (pwsh) is required for parallel inventory pagination.' }
    $pwshArgs = @('-NoLogo', '-NoProfile', '-File', $PSCommandPath,
        '-MeteoraPageSize', $MeteoraPageSize,
        '-RaydiumPageSize', $RaydiumPageSize,
        '-MaxPages', $MaxPages,
        '-WatchSeconds', $WatchSeconds)
    & $pwsh.Source @pwshArgs
    exit $LASTEXITCODE
}

$ErrorActionPreference = 'Stop'
if ($MeteoraPageSize -lt 1 -or $RaydiumPageSize -lt 1 -or $MaxPages -lt 0 -or $WatchSeconds -lt 0) {
    throw 'Page sizes must be positive; MaxPages and WatchSeconds must be zero (unlimited) or positive.'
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

    $lastError = $null
    for ($attempt = 1; $attempt -le $MaxAttempts; $attempt++) {
        try {
            # Avoid retaining a broken keep-alive socket between API pages.
            return Invoke-RestMethod -Uri $Uri -TimeoutSec $TimeoutSec -DisableKeepAlive -ErrorAction Stop
        } catch {
            $lastError = $_.Exception.Message
            if ($attempt -lt $MaxAttempts) {
                $delay = [Math]::Min(2 * [Math]::Pow(2, $attempt - 1), 15)
                Write-Warning "API request failed (attempt $attempt/$MaxAttempts); retrying in $delay seconds"
                Start-Sleep -Seconds ([int]$delay)
            }
        }
    }

    # Windows can abort pooled HTTPS sockets even when the public endpoint is
    # healthy. Retry once through the system curl transport before failing the
    # inventory closed. JSON parsing remains mandatory; HTML/error bodies are
    # never accepted as an inventory response.
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        $responsePath = Join-Path $env:TEMP ("solana-hft-api-{0}-{1}.json" -f $PID, [guid]::NewGuid().ToString('N'))
        try {
            Write-Warning "Invoke-RestMethod retries exhausted; attempting curl.exe fallback for $(([uri]$Uri).Host)"
            & $curl.Source --silent --show-error --location --fail --retry 3 --retry-connrefused --retry-delay 2 --max-time $TimeoutSec --output $responsePath $Uri
            $curlExitCode = $LASTEXITCODE
            if ($curlExitCode -ne 0) {
                throw "curl.exe fallback exited with code $curlExitCode"
            }
            $responseText = [System.IO.File]::ReadAllText($responsePath)
            if ([string]::IsNullOrWhiteSpace($responseText)) {
                throw 'curl.exe fallback returned an empty response'
            }
            return ConvertFrom-Json -InputObject $responseText -ErrorAction Stop
        } catch {
            throw "API request failed after $MaxAttempts Invoke-RestMethod attempts and curl.exe fallback: $($_.Exception.Message)"
        } finally {
            Remove-Item -LiteralPath $responsePath -Force -ErrorAction SilentlyContinue
        }
    }

    throw "API request failed after $MaxAttempts attempts; curl.exe is unavailable. Last error: $lastError"
}

function Invoke-ParallelJsonPages {
    param(
        [Parameter(Mandatory = $true)][int[]]$Pages,
        [Parameter(Mandatory = $true)][string]$UriTemplate,
        [int]$ThrottleLimit = 6
    )

    $results = @($Pages | ForEach-Object -Parallel {
        $page = [int]$_
        $template = $using:UriTemplate
        $uri = $template.Replace('{page}', [string]$page)
        $response = $null
        $lastError = $null
        for ($attempt = 1; $attempt -le 4; $attempt++) {
            try {
                $response = Invoke-RestMethod -Uri $uri -TimeoutSec 30 -DisableKeepAlive -ErrorAction Stop
                break
            } catch {
                $lastError = $_.Exception.Message
                if ($attempt -lt 4) {
                    Start-Sleep -Seconds ([int][Math]::Min(2 * [Math]::Pow(2, $attempt - 1), 15))
                }
            }
        }
        if ($null -eq $response) {
            $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
            if ($curl) {
                $responsePath = Join-Path $env:TEMP ("solana-hft-page-{0}-{1}-{2}.json" -f $PID, $page, [guid]::NewGuid().ToString('N'))
                try {
                    & $curl.Source --silent --show-error --location --fail --retry 3 --retry-connrefused --retry-delay 2 --max-time 30 --output $responsePath $uri
                    $curlExitCode = $LASTEXITCODE
                    if ($curlExitCode -ne 0) { throw "curl.exe exited with code $curlExitCode" }
                    $responseText = [System.IO.File]::ReadAllText($responsePath)
                    if ([string]::IsNullOrWhiteSpace($responseText)) { throw 'curl.exe returned an empty response' }
                    $response = ConvertFrom-Json -InputObject $responseText -ErrorAction Stop
                } catch {
                    throw "Page $page failed after Invoke-RestMethod retries and curl.exe fallback: $($_.Exception.Message)"
                } finally {
                    Remove-Item -LiteralPath $responsePath -Force -ErrorAction SilentlyContinue
                }
            }
        }
        if ($null -eq $response) { throw "Page $page failed after retries and available transports: $lastError" }
        [pscustomobject]@{ Page = $page; Response = $response }
    } -ThrottleLimit $ThrottleLimit)

    return @($results | Sort-Object Page)
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path

# The standalone scan_multi binary intentionally does not load dotenv itself.
# Import scanner/runtime settings into this child process only. Explicit process
# variables win; wallet/signing keys and unrelated service secrets are never
# imported. RPC URLs may still contain the provider credentials required for reads.
$dotenvPath = Join-Path $repoRoot '.env'
$dotenvLoaded = 0
$dotenvSecretsSkipped = 0
$blockedEnvKeyPattern = '(?i)(PRIVATE|SECRET|SEED|MNEMONIC|KEYPAIR|^TELEGRAM_|^WALLET_|^JWT_|^SENTINEL_WS_SECRET$|^DBI_)'
if (Test-Path -LiteralPath $dotenvPath) {
    $lineNumber = 0
    foreach ($line in [System.IO.File]::ReadAllLines($dotenvPath)) {
        $lineNumber++
        $entry = $line.Trim().TrimStart([char]0xFEFF)
        if ([string]::IsNullOrWhiteSpace($entry) -or $entry.StartsWith('#')) { continue }
        if ($entry.StartsWith('export ')) { $entry = $entry.Substring(7).TrimStart() }
        $equalsAt = $entry.IndexOf('=')
        if ($equalsAt -le 0) {
            throw "Invalid .env assignment in repo .env at line $lineNumber; refusing an incomplete scanner configuration."
        }
        $name = $entry.Substring(0, $equalsAt).Trim()
        if ($name -notmatch '^[A-Za-z_][A-Za-z0-9_]*$') {
            throw "Invalid .env variable name in repo .env at line $lineNumber; refusing an incomplete scanner configuration."
        }
        if ($name -match $blockedEnvKeyPattern) {
            $dotenvSecretsSkipped++
            continue
        }
        if ($null -ne [Environment]::GetEnvironmentVariable($name, 'Process')) { continue }

        $value = $entry.Substring($equalsAt + 1).Trim()
        if ($value.Length -ge 2 -and
            (($value.StartsWith('"') -and $value.EndsWith('"')) -or
             ($value.StartsWith("'") -and $value.EndsWith("'")))) {
            $value = $value.Substring(1, $value.Length - 2)
        } elseif ($value.Contains(' #')) {
            $value = $value.Substring(0, $value.IndexOf(' #')).TrimEnd()
        }
        [Environment]::SetEnvironmentVariable($name, $value, 'Process')
        $dotenvLoaded++
    }
}

if ($env:SOLANA_CLUSTER -ne 'mainnet-beta') {
    throw 'Mainnet inventory scan requires SOLANA_CLUSTER=mainnet-beta in the effective process environment.'
}
if ($env:APP_MODE -notin @('shadow', 'read-only') -or
    $env:ENABLE_LIVE_SUBMIT -ne 'false' -or
    $env:SIGNER_BACKEND -ne 'disabled') {
    throw 'scan_multi.ps1 is read-only only: require APP_MODE=shadow/read-only, ENABLE_LIVE_SUBMIT=false, SIGNER_BACKEND=disabled.'
}
Write-Host "Loaded repo .env variables: $dotenvLoaded; sensitive/unneeded variables skipped: $dotenvSecretsSkipped (values redacted); cluster=mainnet-beta; mode=$($env:APP_MODE); live_submit=false; signer=disabled."

$pools = [System.Collections.Generic.List[object]]::new()
$reserves = [System.Collections.Generic.List[object]]::new()

Write-Host 'Discovering Meteora DLMM pools...'
$firstMeteora = Invoke-JsonWithRetry -Uri "https://dlmm.datapi.meteora.ag/pools?page=1&page_size=$MeteoraPageSize" -TimeoutSec 30
$meteoraReportedPages = [Math]::Max(1, [int]$firstMeteora.pages)
$meteoraPages = if ($MaxPages -gt 0) { [Math]::Min($meteoraReportedPages, $MaxPages) } else { $meteoraReportedPages }
if ($MaxPages -gt 0 -and $meteoraReportedPages -gt $MaxPages) {
    Write-Warning "Meteora inventory truncated: API reports $meteoraReportedPages pages; MaxPages=$MaxPages"
}
$meteoraPageResponses = [System.Collections.Generic.List[object]]::new()
$meteoraPageResponses.Add([pscustomobject]@{ Page = 1; Response = $firstMeteora })
if ($meteoraPages -gt 1) {
    Write-Host "Fetching Meteora DLMM pages 2-$meteoraPages with bounded parallelism (6 workers)..."
    $remainingPages = Invoke-ParallelJsonPages -Pages (2..$meteoraPages) -UriTemplate "https://dlmm.datapi.meteora.ag/pools?page={page}&page_size=$MeteoraPageSize" -ThrottleLimit 6
    foreach ($pageResult in $remainingPages) { $meteoraPageResponses.Add($pageResult) }
}
$meteoraPagesScanned = 0
foreach ($pageResult in $meteoraPageResponses) {
    $meteoraPagesScanned++
    $response = $pageResult.Response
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
$dammReportedPages = 0
$dammPages = 0
$dammPagesScanned = 0
$dammAvailable = $false
try {
    $firstDamm = Invoke-JsonWithRetry -Uri "https://damm-v2.datapi.meteora.ag/pools?page=1&page_size=$dammPageSize" -TimeoutSec 30
    $dammAvailable = $true
    $dammReportedPages = [Math]::Max(1, [int]$firstDamm.pages)
    $dammPages = if ($MaxPages -gt 0) { [Math]::Min($dammReportedPages, [Math]::Max(1, [int][Math]::Ceiling($MaxPages / 2.0))) } else { $dammReportedPages }
    $dammPageResponses = [System.Collections.Generic.List[object]]::new()
    $dammPageResponses.Add([pscustomobject]@{ Page = 1; Response = $firstDamm })
    if ($dammPages -gt 1) {
        Write-Host "Fetching Meteora DAMM v2 pages 2-$dammPages with bounded parallelism (4 workers)..."
        $remainingDammPages = Invoke-ParallelJsonPages -Pages (2..$dammPages) -UriTemplate "https://damm-v2.datapi.meteora.ag/pools?page={page}&page_size=$dammPageSize" -ThrottleLimit 4
        foreach ($pageResult in $remainingDammPages) { $dammPageResponses.Add($pageResult) }
    }
    foreach ($pageResult in $dammPageResponses) {
        $dammPagesScanned++
        $response = $pageResult.Response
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
$raydiumCoverage = [ordered]@{}
$raydiumUnsupportedProgramCounts = [ordered]@{}
foreach ($raydiumType in @('concentrated', 'standard')) {
    $raydiumPagesScanned = 0
    $raydiumHasNextPage = $false
    for ($page = 1; ; $page++) {
        Write-Host "Raydium ($raydiumType) page $page"
        $raydiumPagesScanned++
        $url = "https://api-v3.raydium.io/pools/info/list?poolType=$raydiumType&poolSortField=liquidity&sortType=desc&pageSize=$RaydiumPageSize&page=$page"
        $response = Invoke-JsonWithRetry -Uri $url -TimeoutSec 30
        if (-not $response.data.data) { break }
        foreach ($pool in @($response.data.data)) {
            if (-not $pool.id -or -not $pool.programId -or -not $pool.mintA.address -or -not $pool.mintB.address) { continue }
            $expectedProgramId = if ($raydiumType -eq 'concentrated') { 'CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK' } else { 'CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C' }
            if ([string]$pool.programId -ne $expectedProgramId) {
                $programKey = [string]$pool.programId
                $currentCount = 0
                if ($null -ne $raydiumUnsupportedProgramCounts[$programKey]) { $currentCount = [int]$raydiumUnsupportedProgramCounts[$programKey] }
                $raydiumUnsupportedProgramCounts[$programKey] = $currentCount + 1
                continue
            }
            $pools.Add([pscustomobject]@{
                key = [string]$pool.id
                mint_x = [string]$pool.mintA.address
                mint_y = [string]$pool.mintB.address
                dex = if ($raydiumType -eq 'concentrated') { 'Raydium-CLMM' } else { 'Raydium-CPMM' }
                program_id = [string]$pool.programId
                has_dynamic_fee = [bool]$pool.hasDynamicFee
                rank = (To-Rank $pool.tvl)
            })
        }
        $raydiumHasNextPage = [bool]$response.data.hasNextPage
        if (-not $raydiumHasNextPage) { break }
        if ($MaxPages -gt 0 -and $page -ge $MaxPages) { break }
    }
    $raydiumCoverage[$raydiumType] = [ordered]@{ pages_scanned = $raydiumPagesScanned; api_has_next_page = [bool]$raydiumHasNextPage; complete = (-not [bool]$raydiumHasNextPage) }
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
$poolCountsByDex = [ordered]@{}
foreach ($group in @($pools | Group-Object dex)) { if ($group.Name) { $poolCountsByDex[$group.Name] = $group.Count } }
$raydiumComplete = @($raydiumCoverage.Values | Where-Object { -not $_.complete }).Count -eq 0
$inventoryComplete = ($meteoraPages -ge $meteoraReportedPages) -and $dammAvailable -and ($dammPagesScanned -ge $dammReportedPages) -and $raydiumComplete
$coverage = [ordered]@{
    cluster = 'mainnet-beta'
    complete = $inventoryComplete
    configured_max_pages = $MaxPages
    meteora_dlmm = [ordered]@{ pages_scanned = $meteoraPages; pages_reported = $meteoraReportedPages; complete = ($meteoraPages -ge $meteoraReportedPages) }
    meteora_damm_v2 = [ordered]@{ available = $dammAvailable; pages_scanned = $dammPagesScanned; pages_reported = $dammReportedPages; complete = ($dammAvailable -and $dammPagesScanned -ge $dammReportedPages) }
    raydium = $raydiumCoverage
    raydium_unsupported_program_pools_skipped = $raydiumUnsupportedProgramCounts
    pools_collected = $pools.Count
    pools_by_dex = $poolCountsByDex
}
$inventory = [ordered]@{
    coverage = $coverage
    generated_at_utc = [DateTime]::UtcNow.ToString('o')
    kamino_markets_scanned = $marketCount
    pools = $pools.ToArray()
    reserves = $reserves.ToArray()
}
$json = ConvertTo-Json -InputObject $inventory -Depth 8
[System.IO.File]::WriteAllText($inventoryPath, $json, [System.Text.UTF8Encoding]::new($false))

Write-Host "Inventory ready: pools=$($pools.Count), Kamino reserves=$($reserves.Count); pagination_complete=$inventoryComplete"
Write-Host ("Coverage: " + (ConvertTo-Json -InputObject $coverage -Depth 8 -Compress))
Write-Host "Inventory file: $inventoryPath"

$env:SCAN_INVENTORY_FILE = $inventoryPath
$env:SCAN_INVENTORY_MODE = 'targeted'
$env:SCAN_WATCH_SECONDS = [string]$WatchSeconds
Write-Host 'Targeted Mainnet mode: selected API inventory only; full getProgramAccounts discovery skipped; every quote still rehydrates live accounts.'
Set-Location $repoRoot
$ErrorActionPreference = 'Continue'
$cargoArgs = @('run', '--locked', '-p', 'bot', '--bin', 'scan_multi')
& cargo @cargoArgs
exit $LASTEXITCODE