# Provider Rate Limits (verified free tiers)

Transcribed from official provider documentation. Re-verify before relying on
these numbers; providers change limits without notice (a `429` response always
means slow down).

The machine-readable source of these values is the typed capability registry
`arb_provider::capabilities` (`crates/arb-provider/src/capabilities.rs`); this
document is its transcription reference. Proactive request quota management
uses `arb_provider::quota::QuotaManager` (ADR 0007): per-provider/per-method
token buckets with atomic reservation, documented rates with a 20% safety
margin, and a conservative assumption policy for unknown hosts (unknown is
never unlimited). The scanner encodes these as integer weights in
`apps/bot/src/scanner/scan_multi/providers.rs` and distributes WebSocket
shards proportionally (`PROVIDER_WEIGHT_OVERRIDES` corrects stale numbers);
`WeightedRotation` is shard assignment only, not quota management.

## Verified (official source)

| Provider | Endpoint hint | Free-tier throughput | Monthly quota | Standard WS | gRPC (Yellowstone-compatible) | Source |
|---|---|---|---|---|---|---|
| Helius | host contains `helius` | 10 req/s, 1 `sendTransaction`/s, 5 `getProgramAccounts`/s (10 credits each) | 1M credits/month | 5 concurrent connections | LaserStream: devnet from Developer plan, mainnet from Business ($499/mo) | https://www.helius.dev/pricing , https://www.helius.dev/docs/billing/rate-limits |
| Alchemy | host contains `alchemy` | 300 CU/s (~15 req/s, token-bucket over 10s window) | 30M CU/month | included | paid add-on from $75/TB | https://www.alchemy.com/pricing , https://www.alchemy.com/docs/reference/throughput |
| QuickNode | host contains `quicknode` | 15 req/s (Solana call ≈ 30 credits) | 10M credits, 1-month trial (not a permanent free plan) | included | from Scale plan | https://www.quicknode.com/pricing |
| Chainstack (Solana mainnet) | host contains `chainstack` | 5 req/s on Solana mainnet (Developer plan) | 3M requests/month, every call = 1 request unit | included | paid add-on from Growth plan | https://chainstack.com/learn/compare/free-solana-rpc/ |
| Solana public endpoint | `api.mainnet-beta.solana.com` / `api.devnet.solana.com` | 100 requests per 10s per IP (≈10/s), 40 per 10s per single method, 40 concurrent connections, 100 MB per 30s | unmetered, no SLA | rate-limited | none | https://solana.com/docs/references/clusters |

## NOT VERIFIED against official sources

| Provider | Note |
|---|---|
| OnFinality | Third-party sources report response-unit metering (every Solana method ≈ 2 RU, free cap ≈ 40 RU/s ≈ 20 calls/s, daily renewal). No official free-tier limits page was verified. Coded at the conservative default weight (10). |
| Triton One | No free tier (retired free offering). |
| dRPC free | HTTPS-only per third-party comparison; unusable for the WebSocket path. |
| Shyft / Ankr / Infura / Tatum | Free tiers reported HTTPS-only for Solana; not usable for account subscriptions. |

## How the scanner divides load

- `endpoint_weights` maps each configured WebSocket URL to its documented
  requests-per-second weight (default 10 for unknown hosts).
- `WeightedRotation` (smooth weighted round-robin, integer math only) assigns
  each WebSocket shard a primary endpoint proportionally; the remaining
  configured endpoints stay in that shard's failover list.
- Without this, every shard connects to the first configured URL and the
  primary provider absorbs all connections and subscriptions, which breaks
  concurrent-connection caps (e.g. Helius free = 5 connections).
- Set `WEIGHTED_WS_SHARDING=0` to restore all-shards-on-primary behavior.
