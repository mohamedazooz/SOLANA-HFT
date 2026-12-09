# Jito and execution

**Tags:** `Jito`, `Tx Landing`, `MEV`, `Beam`

## What Jito’s own send docs say (2026-12-08)

Source: https://docs.jito.wtf/lowlatencytxnsend/

- `sendBundle` takes up to **5** fully signed transactions, base64 preferred. Base58 is documented as deprecated and slow.
- Transactions run **in order** and **atomically in one slot**. They do not cross a slot boundary. If one fails, none commit.
- A tip is required: any instruction that transfers SOL to one of the tip accounts from `getTipAccounts`. Docs say to pick a tip account at random. **Minimum tip is 1,000 lamports.** The docs also say that minimum may not win the auction when demand is high, and that a priority fee can be set alongside the tip.
- For `sendBundle`, the page says only the Jito tip matters for the bundle auction (priority fees are discussed on the parallel `sendTransaction` proxy path). Read that as Jito’s auction rule, not as “priority fees are useless on Solana.”
- A successful response returns a `bundle_id` when the engine **receives** the bundle. That is not a landing guarantee. Status is `getBundleStatuses`.
- Default engine limit: **1 request per second per IP per region**. Excess is HTTP 429. Higher limits need a ticket. An auth key is not required for the default limit.
- `sendTransaction` on the block engine can proxy to validators. `bundleOnly=true` sends that one transaction as a bundle so a failure does not land (revert protection). Same 1,000-lamport tip rule.

Class: **verified** against that page on 2026-12-08. Region hostnames and the eight tip account addresses were not copied here on purpose. Fetch `getTipAccounts` at runtime. Do not hardcode tip pubkeys in this repo.

## What this repository already does

`docs/JITO_EXECUTION.md` and `crates/arb-executor`:

- `MAX_JITO_BUNDLE_TXS = 5`.
- Non-zero tips below `MIN_BUNDLE_TIP_LAMPORTS = 1_000` are rejected in `arb-tx`.
- Wire size selects Block Engine (≤ 1,232 bytes) or the configured Jito DBI endpoint (v1 above 1,232 and ≤ 4,096). Missing DBI config fails before I/O.
- `getTipAccounts`, `getBundleStatuses`, `getInflightBundleStatuses`.
- Signature is journaled **before** HTTP send.
- `received` is not realized profit.

That matches the Jito rules above. It does not implement multi-region fan-out, Astralane, Lil-JIT, or RPC Fast Beam.

## Vendor advice, classified

| Advice | Class | Disposition |
| --- | --- | --- |
| Dynamic tips from recent landed tips, not a constant | Partially verified (Jito says the minimum may be too small). This repo already has landing-aware fee behavior in the ops layer | Keep measuring. Do not adopt a vendor tip API as a required dependency |
| Fan-out to every Block Engine region on every send | Unverified benefit. Jito’s default limit is per IP **per region**, so parallel regions are a real lever, and also a way to multiply load | Future-only. Needs an explicit config and a rate-limit design. Not approved |
| Tips of 0.001–0.01 SOL in calm markets and >0.1 SOL in congestion (HFT article) | Marketing ranges. Far above the 1,000-lamport minimum | Do not hardcode |
| “You only pay the tip when the bundle succeeds” | Partially verified for atomic bundle failure (failed bundle does not commit). A landed-then-reverted story is not how bundles work: if the bundle fails, nothing commits, so the tip transfer does not land either. If the bundle lands, the tip is paid | Aligns with all-or-nothing. Do not describe tips as optional after inclusion. S18 also says a reverted bundle still pays the tip. That sentence conflicts with this row and with S22. Keep the atomic reading until Jito’s send docs are re-read |
| Send 50–100 ms before the slot boundary | Unverified timing rule | Do not encode as a constant |
| Helius Sender minimum tip 0.001 SOL, or a smaller SWQoS-only tip (MEV article, attributed to Helius docs) | Not re-fetched from Helius Sender docs this session | Unverified. Helius pricing search did show Sender and `sendBundle` limits that differ by plan. Do not mix Helius Sender rules into the Jito dispatcher |

## BAM / DBI

This repo routes oversized v1 transactions to `JITO_DBI_URL` with `x-jito-auth`. Dysnix pages we read discuss Block Engine, ShredStream, and Beam. They do not document this DBI size split. Keep the repo’s dispatcher behavior. Do not replace it with Beam to “match Dysnix.”

## ShredStream as an execution feed

Jito ShredStream is a **read** path (early shreds), not the bundle submit API. See [SHREDS_AND_LOW_LATENCY.md](SHREDS_AND_LOW_LATENCY.md). It stays future-only for ingestion.
