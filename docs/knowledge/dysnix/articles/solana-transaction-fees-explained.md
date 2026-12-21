# Solana transaction fees (RPC Fast)

**Tags:** `Tx Landing`, `Jito`, `Arbitrage`, `RPC`

**Source:** https://rpcfast.com/blog/solana-transaction-fees-explained
**Author:** Olha Diachuk. **Published:** 2026-06-05. **Updated:** 2026-09-07. **Retrieved:** 2026-12-08.
Summary only. Fee constants below are the article’s reading of Solana docs. This pass did not re-fetch those docs (Solana MCP failed earlier).

## What the article argues

A Solana fee is a local execution bid, not a global gas price.

- Base fee: 5,000 lamports per signature, described as 50% burned and 50% to the validator.
- Priority fee: `ceil(compute_unit_price × compute_unit_limit / 1_000_000)` lamports, charged on the **requested** limit, not on CU actually consumed, 100% to the validator.
- Caps it states: 1,400,000 CU per transaction, 200,000 CU default per non-builtin instruction, 60,000,000 CU per block.
- `SetLoadedAccountsDataSizeLimit`: it says the 64 MB default adds about 16,000 CU. Class: **unverified** here (cited to an Anza blog that was not opened).
- Local fee markets: contention is on the writable accounts. It cites a 12M CU per-account ceiling during two meme launches. That ceiling was **not** checked.

`getRecentPrioritizationFees` is described as a cache of the last 150 blocks for the locked accounts. The page says a vanilla web3.js call that returns one network-wide number is the wrong input. It names Helius `getPriorityFeeEstimate` and QuickNode `qn_estimatePriorityFees` as percentile APIs. Those are not dependencies of this repo.

Its percentile table (p25–p50 low-edge, p50–p75 normal, p75–p95 urgent, p90+ plus a Jito tip for atomic multi-step) is a **business rule**. Do not hardcode it. “Simulate, then about 10% CU margin” is an illustration from a 280k → 320k anecdote, not a constant for this bot.

Priority fee versus tip: a fee orders one transaction in the leader scheduler. A tip is the bundle auction. Cross-DEX arb is the case where it says a fee alone cannot keep both legs together. Single swaps should not pay a tip. That matches the atomic two-pool route this repo already sends as a bundle, and it matches “do not tip non-bundle traffic just because a blog mentioned Jito.”

Eclipse Labs is cited for p10 simple-transfer fees sitting two orders of magnitude above p90. The blog was not opened. Class: **unverified**.

The code section is a `@solana/web3.js` v1 sketch: simulate, set CU limit, set CU price, fresh blockhash. It was **not** copied into this repo. This workspace builds transactions in Rust (`arb-tx`), not web3.js.

Beam, $0 SaaS, dedicated from $2,200/month, and TxStream “~95%, +791 µs” on Aperture (and “without simulation” on Stream) repeat other pages.

## Mapping onto SOLANA-HFT

The article formula `ceil(compute_unit_price × compute_unit_limit / 1_000_000)` is the legacy/v0 per-CU charge and the conversion this repo still uses to turn `getRecentPrioritizationFees` samples into a number. On Transaction v1 the charged priority fee is a **total in lamports** in the message config; ComputeBudget instructions are no-ops for v1 resource accounting. `arb-executor::priority_fee` converts the sampled micro-lamports-per-CU price into that v1 total. Keep computing it. Do not add a 10% margin constant or a percentile table from this article.

Jito for the atomic two-leg route stays **approved** as the existing dispatcher. Helius and QuickNode fee APIs stay **rejected** as new dependencies.
