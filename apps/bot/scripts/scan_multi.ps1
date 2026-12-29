<#
.SYNOPSIS
    Exhaustive-by-default mainnet shadow inventory scan (read-only).
.DESCRIPTION
    Builds the targeted multi-DEX inventory and then runs the bot's
    scan_multi binary in shadow/read-only mode (see safety gates below;
    this script never submits live transactions).

    Pagination is EXHAUSTIVE by default: -MaxPages defaults to 0
    (unlimited). With 0 every in-script HTTP inventory source (Meteora
    DLMM, DAMM v2, DLMM-Pro, DAMM v1, Raydium) is walked until the API
    returns an empty or short page (or reports its last page), pools are
    deduped by address/id across pages, and per-source page counts plus
    completeness are logged to the coverage manifest. The same 0 is
    passed to the bot as DISCOVERY_MAX_PAGES=0 (unlimited GPAv2 walks
    in discovery.rs).

    Passing an explicit positive -MaxPages is an operator override only:
    it caps pages PER SOURCE (and DISCOVERY_MAX_PAGES for the bot), and
    every source that hits the cap with a live/full page remaining
    prints a loud truncation warning and records truncated=true /
    complete=false in coverage. A mid-pagination fetch failure (after
    at least one page succeeded) aborts loudly instead of proceeding
    with a partial inventory; a source that fails on its first page
    keeps the existing warn-and-continue convention for optional venues.
.PARAMETER MaxPages
    0 (default) = exhaustive/unlimited everywhere. Positive = explicit
    per-source page cap (operator override; truncates with warnings).
.PARAMETER MinTvlUsd
    Deep-pool default 50000 (matches PoolScanFilters in universe.rs):
    ~25000 per side on a balanced pool absorbs a 5000-10000 borrow at
    20-40% per-side depth, the smallest size at which post-fee spreads
    routinely survive. Escape hatch: pass 0 to disable the TVL floor
    (bot-side semantics too: 0 disables) or any lower value, via this
    parameter or SCAN_MIN_POOL_TVL_USD (process env wins over the param).
.PARAMETER MinVolume24hUsd
    Deep-pool default 5000 (matches PoolScanFilters in universe.rs):
    keeps purely dormant pools out without excluding quiet-but-deep
    majors whose TVL dwarfs the floor. Escape hatch: pass 0 to disable
    the volume floor or any lower value, via this parameter or
    SCAN_MIN_VOLUME_24H_USD (process env wins over the param).
#>
param(
    [int]$MeteoraPageSize = 500,
    [int]$RaydiumPageSize = 200,
    [int]$MaxPages = 0,
    [int]$WatchSeconds = 5,
    [decimal]$MinTvlUsd = 50000,
    [decimal]$MinVolume24hUsd = 5000,
    [int]$MaxPoolFeeBps = 250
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
        '-WatchSeconds', $WatchSeconds,
        '-MinTvlUsd', $MinTvlUsd,
        '-MinVolume24hUsd', $MinVolume24hUsd,
        '-MaxPoolFeeBps', $MaxPoolFeeBps)
    & $pwsh.Source @pwshArgs
    exit $LASTEXITCODE
}

$ErrorActionPreference = 'Stop'
if ($MeteoraPageSize -lt 1 -or $RaydiumPageSize -lt 1 -or $MaxPages -lt 0 -or $WatchSeconds -lt 0) {
    throw 'Page sizes must be positive; MaxPages and WatchSeconds must be zero (unlimited) or positive.'
}
if ($MaxPages -eq 0) {
    Write-Host 'Exhaustive pagination (MaxPages=0/unlimited): every inventory source is walked until an empty/short/last page, and DISCOVERY_MAX_PAGES=0 (unlimited) is passed to the bot.'
} else {
    Write-Warning "MaxPages=$MaxPages is an explicit operator cap: in-script sources are capped per source and DISCOVERY_MAX_PAGES=$MaxPages is passed to the bot. Truncations will be warned and recorded complete=false."
}

# Configurable pool-quality filters. Explicit process environment wins over
# script parameters; parameters win over the defaults above. A filter is only
# applied to a row when the venue payload actually carries that field, so a
# missing field never masquerades as a measured zero.
function Resolve-DecimalEnvFilter {
    param([string]$EnvName, [decimal]$CurrentValue)
    $raw = [Environment]::GetEnvironmentVariable($EnvName, 'Process')
    if ([string]::IsNullOrWhiteSpace($raw)) { return $CurrentValue }
    try { return [decimal]::Parse($raw.Trim(), [System.Globalization.CultureInfo]::InvariantCulture) }
    catch { throw "Environment filter $EnvName='$raw' is not a valid decimal number." }
}
$MinTvlUsd = Resolve-DecimalEnvFilter -EnvName 'SCAN_MIN_POOL_TVL_USD' -CurrentValue $MinTvlUsd
$MinVolume24hUsd = Resolve-DecimalEnvFilter -EnvName 'SCAN_MIN_VOLUME_24H_USD' -CurrentValue $MinVolume24hUsd
$MaxPoolFeeBpsRaw = [Environment]::GetEnvironmentVariable('SCAN_MAX_POOL_FEE_BPS', 'Process')
if (-not [string]::IsNullOrWhiteSpace($MaxPoolFeeBpsRaw)) {
    $parsedFeeBps = 0
    if (-not [int]::TryParse($MaxPoolFeeBpsRaw.Trim(), [ref]$parsedFeeBps)) {
        throw "Environment filter SCAN_MAX_POOL_FEE_BPS='$MaxPoolFeeBpsRaw' is not a valid integer."
    }
    $MaxPoolFeeBps = $parsedFeeBps
}
if ($MinTvlUsd -lt 0 -or $MinVolume24hUsd -lt 0 -or $MaxPoolFeeBps -lt 0) {
    throw 'Pool filters must be non-negative (zero disables that filter boundary at the low end for TVL/volume; fee cap zero admits only zero-fee pools).'
}
Write-Host "Pool filters: min_tvl_usd=$MinTvlUsd min_volume24h_usd=$MinVolume24hUsd max_pool_fee_bps=$MaxPoolFeeBps (env overrides SCAN_MIN_POOL_TVL_USD/SCAN_MIN_VOLUME_24H_USD/SCAN_MAX_POOL_FEE_BPS)"

function Try-ToDecimal {
    param($Value)
    if ($null -eq $Value) { return $null }
    try { return [decimal]$Value } catch { return $null }
}

# True when a present TVL/volume/fee field violates the configured boundary.
# Absent or unparsable fields do not reject here; exact on-chain adapter
# validation remains authoritative before any quote.
function Test-PoolFilteredOut {
    param($TvlValue, $VolumeValue, [AllowNull()]$FeeBpsValue)
    $tvl = Try-ToDecimal $TvlValue
    if ($null -ne $tvl -and $tvl -lt $MinTvlUsd) { return $true }
    $volume = Try-ToDecimal $VolumeValue
    if ($null -ne $volume -and $volume -lt $MinVolume24hUsd) { return $true }
    if ($null -ne $FeeBpsValue -and $FeeBpsValue -gt $MaxPoolFeeBps) { return $true }
    return $false
}

# Discovery-only ordering metadata (never a profit/sizing input): weight TVL
# plus up to 4x-TVl of 24h volume so active pools outrank dormant deep pools.
function Get-WeightedRank {
    param($TvlValue, $VolumeValue)
    $tvl = Try-ToDecimal $TvlValue
    if ($null -eq $tvl -or $tvl -le 0) { return 0 }
    $volume = Try-ToDecimal $VolumeValue
    if ($null -eq $volume -or $volume -lt 0) { $volume = [decimal]0 }
    $cappedVolume = [Math]::Min($volume, $tvl * 4)
    return To-Rank ($tvl + $cappedVolume)
}

# Raydium v3 feeRate is venue-version dependent (fraction vs bps-like integer
# in different payloads). Normalize conservatively: values <= 1 are fractions
# of 100%, larger values are already basis-point-scale numbers.
function ConvertTo-FeeBps {
    param($FeeRateValue)
    $fee = Try-ToDecimal $FeeRateValue
    if ($null -eq $fee -or $fee -lt 0) { return $null }
    if ($fee -le 1) { return [decimal]($fee * 10000) }
    return $fee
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

# Row count of one API page payload; a missing/null data array is an
# empty page (0), never a one-element page containing $null.
function Get-DataRowCount {
    param($Data)
    if ($null -eq $Data) { return 0 }
    return @($Data).Count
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

    # A parallel page failure must never degrade into a silent subset:
    # every requested page must come back exactly once.
    $requestedPages = @($Pages)
    if ($results.Count -ne $requestedPages.Count) {
        throw "Parallel page fetch incomplete: requested $($requestedPages.Count) page(s), received $($results.Count); refusing a partial inventory."
    }
    $receivedPages = @($results | ForEach-Object { [int]$_.Page })
    foreach ($requestedPage in $requestedPages) {
        if ($receivedPages -notcontains $requestedPage) {
            throw "Parallel page fetch incomplete: page $requestedPage was not returned; refusing a partial inventory."
        }
    }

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
$seenMeteoraIds = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
$meteoraDuplicatesSkipped = 0
$meteoraComplete = $false
$meteoraTruncatedByMaxPages = $false
$firstMeteora = Invoke-JsonWithRetry -Uri "https://dlmm.datapi.meteora.ag/pools?page=1&page_size=$MeteoraPageSize" -TimeoutSec 30
$meteoraReportedPages = [Math]::Max(1, [int]$firstMeteora.pages)
$meteoraPages = if ($MaxPages -gt 0) { [Math]::Min($meteoraReportedPages, $MaxPages) } else { $meteoraReportedPages }
if ($MaxPages -gt 0 -and $meteoraReportedPages -gt $MaxPages) {
    $meteoraTruncatedByMaxPages = $true
    Write-Warning "Meteora DLMM inventory truncated by MaxPages cap: API reports $meteoraReportedPages pages; MaxPages=$MaxPages (rerun without -MaxPages for exhaustive pagination)"
}
$meteoraPageResponses = [System.Collections.Generic.List[object]]::new()
$meteoraPageResponses.Add([pscustomobject]@{ Page = 1; Response = $firstMeteora })
if ($meteoraPages -gt 1) {
    Write-Host "Fetching Meteora DLMM pages 2-$meteoraPages with bounded parallelism (6 workers)..."
    $remainingPages = Invoke-ParallelJsonPages -Pages (2..$meteoraPages) -UriTemplate "https://dlmm.datapi.meteora.ag/pools?page={page}&page_size=$MeteoraPageSize" -ThrottleLimit 6
    foreach ($pageResult in $remainingPages) { $meteoraPageResponses.Add($pageResult) }
}
# Exhaustive rule (also under a cap that still has headroom): the reported
# page total is not trusted when the last fetched page is FULL, because a
# full page means the API may hold more rows than it reported (or none was
# reported). Probe sequentially until an empty/short page ends the walk.
# The probe is bounded only by the explicit MaxPages cap, when present.
while ($true) {
    $lastPageResult = $meteoraPageResponses[$meteoraPageResponses.Count - 1]
    $lastPageRows = Get-DataRowCount $lastPageResult.Response.data
    if ($lastPageRows -lt $MeteoraPageSize) { $meteoraComplete = $true; break }
    if ($MaxPages -gt 0 -and $meteoraPageResponses.Count -ge $MaxPages) {
        $meteoraTruncatedByMaxPages = $true
        Write-Warning "Meteora DLMM inventory truncated by MaxPages cap: page $($lastPageResult.Page) is full at the $MaxPages-page cap and further pages may exist (rerun without -MaxPages for exhaustive pagination)"
        break
    }
    $meteoraNextPage = [int]$lastPageResult.Page + 1
    Write-Host "Meteora DLMM page $meteoraNextPage probe (previous page full; walking until empty/short page)..."
    $meteoraProbe = Invoke-JsonWithRetry -Uri "https://dlmm.datapi.meteora.ag/pools?page=$meteoraNextPage&page_size=$MeteoraPageSize" -TimeoutSec 30
    if ((Get-DataRowCount $meteoraProbe.data) -eq 0) { $meteoraComplete = $true; break }
    $meteoraPageResponses.Add([pscustomobject]@{ Page = $meteoraNextPage; Response = $meteoraProbe })
    if ($meteoraNextPage -gt $meteoraReportedPages) { $meteoraReportedPages = $meteoraNextPage }
}
$meteoraPagesScanned = $meteoraPageResponses.Count
$meteoraPages = $meteoraPagesScanned
foreach ($pageResult in $meteoraPageResponses) {
    $response = $pageResult.Response
    foreach ($pool in @($response.data)) {
        if ($pool.is_blacklisted -eq $true) { continue }
        if (-not $pool.address -or -not $pool.token_x.address -or -not $pool.token_y.address) { continue }
        # Dedupe by pool address across pages (inventory can shift between
        # page requests, repeating a pool on a later page).
        if (-not $seenMeteoraIds.Add([string]$pool.address)) { $meteoraDuplicatesSkipped++; continue }
        $volume24h = $null
        if ($null -ne $pool.volume) { $volume24h = $pool.volume.'24h' }
        if (Test-PoolFilteredOut -TvlValue $pool.tvl -VolumeValue $volume24h -FeeBpsValue $null) { continue }
        $pools.Add([pscustomobject]@{
            key = [string]$pool.address
            mint_x = [string]$pool.token_x.address
            mint_y = [string]$pool.token_y.address
            dex = 'Meteora-DLMM'
            rank = (Get-WeightedRank -TvlValue $pool.tvl -VolumeValue $volume24h)
        })
    }
}

$meteoraComplete = $meteoraComplete -and -not $meteoraTruncatedByMaxPages
Write-Host "Meteora DLMM pagination: pages_scanned=$meteoraPagesScanned pages_reported=$meteoraReportedPages complete=$meteoraComplete truncated_by_max_pages=$meteoraTruncatedByMaxPages duplicates_skipped=$meteoraDuplicatesSkipped unique_pools=$($seenMeteoraIds.Count)"

Write-Host 'Discovering Meteora DAMM v2 pools...'
$dammPageSize = [Math]::Min($MeteoraPageSize, 500)
$dammReportedPages = 0
$dammPages = 0
$dammPagesScanned = 0
$dammAvailable = $false
$dammComplete = $false
$dammTruncatedByMaxPages = $false
$dammDuplicatesSkipped = 0
$dammPagesFetched = 0
$seenDammIds = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
try {
    $firstDamm = Invoke-JsonWithRetry -Uri "https://damm-v2.datapi.meteora.ag/pools?page=1&page_size=$dammPageSize" -TimeoutSec 30
    $dammAvailable = $true
    $dammPagesFetched = 1
    $dammReportedPages = [Math]::Max(1, [int]$firstDamm.pages)
    # Same per-source MaxPages semantics as every other source (the former
    # silent halving of the DAMM v2 cap is removed); truncation warns.
    $dammPages = if ($MaxPages -gt 0) { [Math]::Min($dammReportedPages, $MaxPages) } else { $dammReportedPages }
    if ($MaxPages -gt 0 -and $dammReportedPages -gt $MaxPages) {
        $dammTruncatedByMaxPages = $true
        Write-Warning "Meteora DAMM v2 inventory truncated by MaxPages cap: API reports $dammReportedPages pages; MaxPages=$MaxPages (rerun without -MaxPages for exhaustive pagination)"
    }
    $dammPageResponses = [System.Collections.Generic.List[object]]::new()
    $dammPageResponses.Add([pscustomobject]@{ Page = 1; Response = $firstDamm })
    if ($dammPages -gt 1) {
        Write-Host "Fetching Meteora DAMM v2 pages 2-$dammPages with bounded parallelism (4 workers)..."
        $remainingDammPages = Invoke-ParallelJsonPages -Pages (2..$dammPages) -UriTemplate "https://damm-v2.datapi.meteora.ag/pools?page={page}&page_size=$dammPageSize" -ThrottleLimit 4
        foreach ($pageResult in $remainingDammPages) { $dammPageResponses.Add($pageResult) }
    }
    $dammPagesFetched = $dammPageResponses.Count
    # Probe past the reported total while the last fetched page is full,
    # until an empty/short page ends the walk (bounded only by an
    # explicit positive MaxPages cap).
    while ($true) {
        $lastDammPage = $dammPageResponses[$dammPageResponses.Count - 1]
        if ((Get-DataRowCount $lastDammPage.Response.data) -lt $dammPageSize) { $dammComplete = $true; break }
        if ($MaxPages -gt 0 -and $dammPageResponses.Count -ge $MaxPages) {
            $dammTruncatedByMaxPages = $true
            Write-Warning "Meteora DAMM v2 inventory truncated by MaxPages cap: page $($lastDammPage.Page) is full at the $MaxPages-page cap and further pages may exist (rerun without -MaxPages for exhaustive pagination)"
            break
        }
        $dammNextPage = [int]$lastDammPage.Page + 1
        Write-Host "Meteora DAMM v2 page $dammNextPage probe (previous page full; walking until empty/short page)..."
        $dammProbe = Invoke-JsonWithRetry -Uri "https://damm-v2.datapi.meteora.ag/pools?page=$dammNextPage&page_size=$dammPageSize" -TimeoutSec 30
        if ((Get-DataRowCount $dammProbe.data) -eq 0) { $dammComplete = $true; break }
        $dammPageResponses.Add([pscustomobject]@{ Page = $dammNextPage; Response = $dammProbe })
        $dammPagesFetched = $dammPageResponses.Count
        if ($dammNextPage -gt $dammReportedPages) { $dammReportedPages = $dammNextPage }
    }
    $dammComplete = $dammComplete -and -not $dammTruncatedByMaxPages
    foreach ($pageResult in $dammPageResponses) {
        $dammPagesScanned++
        $response = $pageResult.Response
        foreach ($pool in @($response.data)) {
            if ($pool.is_blacklisted -eq $true) { continue }
            if (-not $pool.address -or -not $pool.token_x.address -or -not $pool.token_y.address) { continue }
            if (-not $seenDammIds.Add([string]$pool.address)) { $dammDuplicatesSkipped++; continue }
            $volume24h = $null
            if ($null -ne $pool.volume) { $volume24h = $pool.volume.'24h' }
            if (Test-PoolFilteredOut -TvlValue $pool.tvl -VolumeValue $volume24h -FeeBpsValue $null) { continue }
            $pools.Add([pscustomobject]@{
                key = [string]$pool.address
                mint_x = [string]$pool.token_x.address
                mint_y = [string]$pool.token_y.address
                dex = 'DAMM-V2'
                program_id = 'cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG'
                rank = (Get-WeightedRank -TvlValue $pool.tvl -VolumeValue $volume24h)
            })
        }
    }
    Write-Host "Meteora DAMM v2 pagination: pages_scanned=$dammPagesScanned pages_reported=$dammReportedPages complete=$dammComplete truncated_by_max_pages=$dammTruncatedByMaxPages duplicates_skipped=$dammDuplicatesSkipped unique_pools=$($seenDammIds.Count)"
} catch {
    # First-page failure = source unavailable (existing warn-and-continue
    # convention for this optional venue). Any failure after a page was
    # fetched is a mid-pagination failure: abort loudly (non-zero exit)
    # instead of proceeding with a partial inventory.
    if ($dammAvailable) {
        throw "Meteora DAMM v2 pagination failed mid-inventory after $dammPagesFetched fetched page(s) (pages_reported=$dammReportedPages); refusing a partial inventory: $_"
    }
    Write-Warning "DAMM v2 inventory unavailable: $_"
}

Write-Host 'Discovering Meteora DLMM-Pro pools...'
$dlmmProAvailable = $false
$dlmmProPagesScanned = 0
$dlmmProComplete = $false
$dlmmProTruncatedByMaxPages = $false
$dlmmProDuplicatesSkipped = 0
$seenDlmmProIds = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
try {
    $dlmmProPages = $MaxPages
    for ($page = 1; $dlmmProPages -eq 0 -or $page -le $dlmmProPages; $page++) {
        $url = "https://dlmm-pro.datapi.meteora.ag/pools?page=$page&page_size=$MeteoraPageSize"
        $response = Invoke-JsonWithRetry -Uri $url -TimeoutSec 30
        $dlmmProAvailable = $true
        $dlmmProPagesScanned++
        $rows = @($response.data)
        if ($rows.Count -eq 0) { $dlmmProComplete = $true; break }
        foreach ($pool in $rows) {
            if ($pool.is_blacklisted -eq $true) { continue }
            if ($pool.swap_enabled -eq $false) { continue }
            if (-not $pool.address -or -not $pool.token_x.address -or -not $pool.token_y.address) { continue }
            if (-not $seenDlmmProIds.Add([string]$pool.address)) { $dlmmProDuplicatesSkipped++; continue }
            $volume24h = $null
            if ($null -ne $pool.volume) { $volume24h = $pool.volume.'24h' }
            if (Test-PoolFilteredOut -TvlValue $pool.tvl -VolumeValue $volume24h -FeeBpsValue $null) { continue }
            $pools.Add([pscustomobject]@{
                key = [string]$pool.address
                mint_x = [string]$pool.token_x.address
                mint_y = [string]$pool.token_y.address
                dex = 'DLMM-Pro'
                program_id = 'dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n'
                rank = (Get-WeightedRank -TvlValue $pool.tvl -VolumeValue $volume24h)
            })
        }
        if ($response.pages -and $page -ge [int]$response.pages) { $dlmmProComplete = $true; break }
        if ($rows.Count -lt $MeteoraPageSize) { $dlmmProComplete = $true; break }
    }
    # Loop exit without a terminating empty/short/reported-last page can
    # only be the explicit positive MaxPages cap (last page was full).
    if (-not $dlmmProComplete -and $MaxPages -gt 0 -and $dlmmProPagesScanned -ge $MaxPages) {
        $dlmmProTruncatedByMaxPages = $true
        Write-Warning "Meteora DLMM-Pro inventory truncated by MaxPages cap: fetched $dlmmProPagesScanned full page(s) at the $MaxPages-page cap and further pages may exist (rerun without -MaxPages for exhaustive pagination)"
    }
} catch {
    if ($dlmmProPagesScanned -gt 0) {
        throw "Meteora DLMM-Pro pagination failed mid-inventory after $dlmmProPagesScanned page(s); refusing a partial inventory: $_"
    }
    Write-Warning "DLMM-Pro inventory unavailable; continuing without it: $_"
}
Write-Host "Meteora DLMM-Pro pagination: pages_scanned=$dlmmProPagesScanned complete=$dlmmProComplete truncated_by_max_pages=$dlmmProTruncatedByMaxPages duplicates_skipped=$dlmmProDuplicatesSkipped unique_pools=$($seenDlmmProIds.Count) available=$dlmmProAvailable"

Write-Host 'Discovering Meteora DAMM v1 pools (ConstantProduct only)...'
$dammV1Available = $false
$dammV1PagesScanned = 0
$dammV1Complete = $false
$dammV1TruncatedByMaxPages = $false
$dammV1DuplicatesSkipped = 0
$seenDammV1Ids = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
try {
    # DAMM v1 search API is 0-indexed; page size is fixed at 200 by contract.
    for ($page = 0; ; $page++) {
        if ($MaxPages -gt 0 -and $dammV1PagesScanned -ge $MaxPages) {
            $dammV1TruncatedByMaxPages = $true
            Write-Warning "Meteora DAMM v1 inventory truncated by MaxPages cap: fetched $dammV1PagesScanned full page(s) at the $MaxPages-page cap and further pages may exist (rerun without -MaxPages for exhaustive pagination)"
            break
        }
        $url = "https://damm-api.meteora.ag/pools/search?page=$page&size=200&sort_key=tvl&order_by=desc"
        $response = Invoke-JsonWithRetry -Uri $url -TimeoutSec 30
        $dammV1Available = $true
        $dammV1PagesScanned++
        $rows = $null
        if ($response -is [System.Array]) { $rows = @($response) }
        elseif ($response.data) { $rows = @($response.data) }
        elseif ($response.pools) { $rows = @($response.pools) }
        else { $rows = @() }
        if ($rows.Count -eq 0) { $dammV1Complete = $true; break }
        foreach ($pool in $rows) {
            # Adapter scope is ConstantProduct DAMM v1 only; stable-curve
            # pools (pool_type 'stable') are rejected at exact-quote time by
            # the adapter, so exclude them at discovery instead.
            if ($pool.pool_type -ieq 'stable') { continue }
            if (-not $pool.pool_address -or -not $pool.pool_token_mints -or $pool.pool_token_mints.Count -lt 2) { continue }
            if (-not $seenDammV1Ids.Add([string]$pool.pool_address)) { $dammV1DuplicatesSkipped++; continue }
            $tvl = $pool.pool_tvl
            $volume24h = $pool.trading_volume
            # total_fee_pct is a percentage (e.g. 0.25 means 0.25% = 25 bps).
            $feePct = Try-ToDecimal $pool.total_fee_pct
            $feeBps = $null
            if ($null -ne $feePct) { $feeBps = [decimal]($feePct * 100) }
            if (Test-PoolFilteredOut -TvlValue $tvl -VolumeValue $volume24h -FeeBpsValue $feeBps) { continue }
            $pools.Add([pscustomobject]@{
                key = [string]$pool.pool_address
                mint_x = [string]$pool.pool_token_mints[0]
                mint_y = [string]$pool.pool_token_mints[1]
                dex = 'DAMM-V1'
                program_id = 'Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB'
                rank = (Get-WeightedRank -TvlValue $tvl -VolumeValue $volume24h)
            })
        }
        if ($rows.Count -lt 200) { $dammV1Complete = $true; break }
    }
} catch {
    if ($dammV1PagesScanned -gt 0) {
        throw "Meteora DAMM v1 pagination failed mid-inventory after $dammV1PagesScanned page(s); refusing a partial inventory: $_"
    }
    Write-Warning "DAMM v1 inventory unavailable; continuing without it: $_"
}
Write-Host "Meteora DAMM v1 pagination: pages_scanned=$dammV1PagesScanned complete=$dammV1Complete truncated_by_max_pages=$dammV1TruncatedByMaxPages duplicates_skipped=$dammV1DuplicatesSkipped unique_pools=$($seenDammV1Ids.Count) available=$dammV1Available"

Write-Host 'Discovering Raydium pools (poolType=all; sorted by liquidity and by 24h volume)...'
$raydiumCoverage = [ordered]@{}
$raydiumUnsupportedProgramCounts = [ordered]@{}
$raydiumProgramDex = @{
    '675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8' = 'Raydium-AMMv4'
    '5quBtoiQqxF9Jv6KYKctB59NT3gtJD2Y65kdnB1Uev3h' = 'Raydium-Stable'
    'CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK' = 'Raydium-CLMM'
    'CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C' = 'Raydium-CPMM'
}
$token2022ProgramId = 'TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb'
# AMM v4 / Stable adapters quote classic SPL mints only (fail-closed at exact
# quote time on Token-2022 owners), so Token-2022-mint pools on those two
# programs are excluded at discovery. Other venues handle Token-2022 in
# their adapters (transfer-fee aware quoting), so they are kept here.
$classicOnlyRaydiumDexes = @('Raydium-AMMv4', 'Raydium-Stable')
$seenRaydiumIds = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
$raydiumDuplicatesSkipped = 0
foreach ($raydiumSort in @('liquidity', 'volume24h')) {
    $raydiumPagesScanned = 0
    $raydiumHasNextPage = $false
    for ($page = 1; ; $page++) {
        Write-Host "Raydium (all, sorted by $raydiumSort) page $page"
        $raydiumPagesScanned++
        $url = "https://api-v3.raydium.io/pools/info/list?poolType=all&poolSortField=$raydiumSort&sortType=desc&pageSize=$RaydiumPageSize&page=$page"
        $response = Invoke-JsonWithRetry -Uri $url -TimeoutSec 30
        if (-not $response.data.data) { break }
        foreach ($pool in @($response.data.data)) {
            if (-not $pool.id -or -not $pool.programId -or -not $pool.mintA.address -or -not $pool.mintB.address) { continue }
            # Both sort orders are fetched; dedup by pool id across passes.
            if (-not $seenRaydiumIds.Add([string]$pool.id)) { $raydiumDuplicatesSkipped++; continue }
            $dex = $raydiumProgramDex[[string]$pool.programId]
            if (-not $dex) {
                $programKey = [string]$pool.programId
                $currentCount = 0
                if ($null -ne $raydiumUnsupportedProgramCounts[$programKey]) { $currentCount = [int]$raydiumUnsupportedProgramCounts[$programKey] }
                $raydiumUnsupportedProgramCounts[$programKey] = $currentCount + 1
                continue
            }
            if ($classicOnlyRaydiumDexes -contains $dex) {
                $mintAProgram = $null
                if ($pool.mintA) { $mintAProgram = $pool.mintA.programId }
                $mintBProgram = $null
                if ($pool.mintB) { $mintBProgram = $pool.mintB.programId }
                if ($mintAProgram -eq $token2022ProgramId -or $mintBProgram -eq $token2022ProgramId) { continue }
            }
            $volume24h = $null
            if ($pool.day) { $volume24h = $pool.day.volume }
            $feeBps = ConvertTo-FeeBps $pool.feeRate
            if (Test-PoolFilteredOut -TvlValue $pool.tvl -VolumeValue $volume24h -FeeBpsValue $feeBps) { continue }
            $pools.Add([pscustomobject]@{
                key = [string]$pool.id
                mint_x = [string]$pool.mintA.address
                mint_y = [string]$pool.mintB.address
                dex = $dex
                program_id = [string]$pool.programId
                has_dynamic_fee = [bool]$pool.hasDynamicFee
                rank = (Get-WeightedRank -TvlValue $pool.tvl -VolumeValue $volume24h)
            })
        }
        $raydiumHasNextPage = [bool]$response.data.hasNextPage
        if (-not $raydiumHasNextPage) { break }
        if ($MaxPages -gt 0 -and $page -ge $MaxPages) {
            Write-Warning "Raydium inventory truncated by MaxPages cap (sort=$raydiumSort): API hasNextPage=true after page $page at the $MaxPages-page cap (rerun without -MaxPages for exhaustive pagination)"
            break
        }
    }
    # No try/catch here by design: a Raydium fetch failure after
    # Invoke-JsonWithRetry exhausts its transports throws out of the
    # script (non-zero) instead of proceeding with a partial inventory.
    $raydiumCoverage["all_$raydiumSort"] = [ordered]@{ pages_scanned = $raydiumPagesScanned; api_has_next_page = [bool]$raydiumHasNextPage; complete = (-not [bool]$raydiumHasNextPage); truncated_by_max_pages = ($MaxPages -gt 0 -and [bool]$raydiumHasNextPage) }
    Write-Host "Raydium pagination (sort=$raydiumSort): pages_scanned=$raydiumPagesScanned complete=$(-not [bool]$raydiumHasNextPage) truncated_by_max_pages=$(($MaxPages -gt 0) -and [bool]$raydiumHasNextPage) duplicates_skipped_so_far=$raydiumDuplicatesSkipped"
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
        Write-Warning "Kamino $($marketInfo.name): metrics unavailable; skipped: $_"
    }
}
if ($reserves.Count -eq 0) { throw 'No Kamino reserve metrics were returned for mainnet markets' }
Write-Host "Kamino markets queried=$marketCount; unique reserve accounts=$($reserves.Count)"

$inventoryPath = Join-Path $env:TEMP 'solana-hft-multi-dex-inventory.json'
$poolCountsByDex = [ordered]@{}
foreach ($group in @($pools | Group-Object dex)) { if ($group.Name) { $poolCountsByDex[$group.Name] = $group.Count } }
$raydiumComplete = @($raydiumCoverage.Values | Where-Object { -not $_.complete }).Count -eq 0
# Complete means the walk terminated on an empty/short/last page, not on
# the operator cap. Unavailable optional venues (DLMM-Pro/DAMM v1 first-
# page failure) do not flip the overall flag, matching their existing
# warn-and-continue convention; a cap truncation of an available source
# does. Mid-pagination failures above abort before this point.
$inventoryComplete = $meteoraComplete -and $dammComplete -and $raydiumComplete -and ((-not $dlmmProAvailable) -or $dlmmProComplete) -and ((-not $dammV1Available) -or $dammV1Complete)
$coverage = [ordered]@{
    cluster = 'mainnet-beta'
    complete = $inventoryComplete
    configured_max_pages = $MaxPages
    meteora_dlmm = [ordered]@{ pages_scanned = $meteoraPages; pages_reported = $meteoraReportedPages; complete = $meteoraComplete; truncated_by_max_pages = $meteoraTruncatedByMaxPages; duplicates_skipped = $meteoraDuplicatesSkipped }
    meteora_damm_v2 = [ordered]@{ available = $dammAvailable; pages_scanned = $dammPagesScanned; pages_reported = $dammReportedPages; complete = $dammComplete; truncated_by_max_pages = $dammTruncatedByMaxPages; duplicates_skipped = $dammDuplicatesSkipped }
    meteora_dlmm_pro = [ordered]@{ available = $dlmmProAvailable; pages_scanned = $dlmmProPagesScanned; complete = $dlmmProComplete; truncated_by_max_pages = $dlmmProTruncatedByMaxPages; duplicates_skipped = $dlmmProDuplicatesSkipped }
    meteora_damm_v1 = [ordered]@{ available = $dammV1Available; pages_scanned = $dammV1PagesScanned; complete = $dammV1Complete; truncated_by_max_pages = $dammV1TruncatedByMaxPages; duplicates_skipped = $dammV1DuplicatesSkipped }
    raydium_duplicates_skipped = $raydiumDuplicatesSkipped
    pool_filters = [ordered]@{ min_tvl_usd = [double]$MinTvlUsd; min_volume24h_usd = [double]$MinVolume24hUsd; max_pool_fee_bps = $MaxPoolFeeBps }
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
# Page-count knob handed to the bot (GPAv2/inventory pagination in
# discovery.rs): 0 = unlimited/exhaustive, exactly the script-side
# default. Set explicitly from $MaxPages so a stray inherited
# DISCOVERY_MAX_PAGES in the operator shell cannot silently cap the bot
# while the script-side inventory walks exhaustively (or vice versa). A
# positive value is the operator override and propagates as a cap; the
# bot fails closed when its GPAv2 walk hits that cap.
$env:DISCOVERY_MAX_PAGES = [string]$MaxPages
Write-Host "Bot pagination env: DISCOVERY_MAX_PAGES=$MaxPages (0=unlimited/exhaustive)"
# Pool-quality knobs handed to the bot (PoolScanFilters in universe.rs):
# propagate the script's RESOLVED values ($MinTvlUsd/$MinVolume24hUsd after
# Resolve-DecimalEnvFilter: process env > -MinTvlUsd/-MinVolume24hUsd param >
# deep defaults 50000/5000; 0 disables that floor bot-side too). This runs
# after the repo .env import above, so an explicit param (or the defaults)
# cannot silently diverge from a stale SCAN_MIN_POOL_TVL_USD /
# SCAN_MIN_VOLUME_24H_USD in .env governing the bot child; script-side
# filtering and bot-side filtering now see identical thresholds.
$env:SCAN_MIN_POOL_TVL_USD = $MinTvlUsd.ToString([System.Globalization.CultureInfo]::InvariantCulture)
$env:SCAN_MIN_VOLUME_24H_USD = $MinVolume24hUsd.ToString([System.Globalization.CultureInfo]::InvariantCulture)
Write-Host "Bot pool-filter env: SCAN_MIN_POOL_TVL_USD=$MinTvlUsd SCAN_MIN_VOLUME_24H_USD=$MinVolume24hUsd (0=disabled)"
Write-Host 'Targeted Mainnet mode: selected API inventory only; full getProgramAccounts discovery skipped; every quote still rehydrates live accounts.'
Set-Location $repoRoot
$ErrorActionPreference = 'Continue'
$cargoArgs = @('run', '--locked', '-p', 'bot', '--bin', 'scan_multi')
& cargo @cargoArgs
exit $LASTEXITCODE