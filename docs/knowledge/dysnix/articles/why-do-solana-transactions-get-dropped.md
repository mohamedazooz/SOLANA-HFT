# Why Solana transactions get dropped (RPC Fast)

**Tags:** `Tx Landing`, `Jito`, `RPC`

**Source:** https://rpcfast.com/blog/why-do-solana-transactions-get-dropped  
**Author:** Maksym Bogdan. **Published:** 2026-06-03. **Updated:** 2026-10-29. **Retrieved:** 2026-12-08.  
Summary only.

## What the article argues

Four drop causes, in the order the author wants operators to check:

1. Stale blockhash (most common for bots). A hash lasts about 150 blocks, roughly 60–90 seconds at ~400 ms slots. A node 3–5 slots behind the tip spends that budget before send, and a minority-fork hash disappears when the cluster converges. Symptom: blockhash not found, or a silent drop.
2. Compute limit wrong. Symptom: exceeded CUs. Fix: size from simulation, not a blanket maximum.
3. Packet never reaches the leader (QUIC / TPU forwards / UDP loss / minority fork). Symptom: no error. The page points at SWQoS, a direct TPU path, or Beam.
4. Priority fee below the **local** fee market for the accounts written, not a network-wide gas price. Query `getRecentPrioritizationFees` for those accounts; the page suggests p50 normally and p75–p90 when the account is hot. Base fee stated as 5,000 lamports per signature. It says SIMD-0096 (mid-2025) sends 100% of the priority fee to the validator. That SIMD was **not** re-read here. Class: **partially verified** only as a widely published fee-routing change; do not treat the date as checked.

It says Solana has no mempool: Gulf Stream forwards to the scheduled leader, and fee markets are per written account. A quiet pool does not inherit a memecoin pool’s fee spike.

Jito bundles are recommended only when partial execution is a loss: two-leg arb, liquidation plus oracle, JIT add/remove, or ordering. They are called wasteful for DCA, rebalance, and any single swap that can be retried next slot. Competitive tip share 50–70% of profit is repeated and still **unverified**.

Retry pattern it endorses: new blockhash every attempt, fee only escalates after a failure, re-simulate, bounded attempts. Blind resend of the same hash is described as self-inflicted load.

Network-failure rates “20% to 45.5%, average roughly 39%” in congested 2025 periods are cited to a Substack post that was **not** opened. “100% uptime for 17+ months as of September 2025” is a QuickNode guide citation, also not opened. Class: **unverified**.

Beam numbers (50 ms vs 457 ms, Astralane / bloXroute / Nozomi / Falcon, 5 CU, 60–500 tx/min by plan, Beam on the $0 tier) match the landing playbook. They are product claims, not a new experiment. Dedicated “from $2,200/mo” again.

Simulation error names on the page (insufficient funds, Raydium/Jupiter `0x1771` as slippage, exceeded CU meter, `AccountNotFound`) are diagnostic hints from the vendor. They are not an error catalog for this repo’s adapters. A Meteora DLMM failure still rejects inside the adapter; do not map `0x1771` onto DLMM.

## Mapping onto SOLANA-HFT

This repo already takes priority fees from `getRecentPrioritizationFees` and compute limits from simulation, and it does not hardcode a market tip. That part is **approved** as already done.

Checking blockhash freshness before blaming the fee matches confirmed-commitment ingestion. It does not justify a new RPC vendor.

Bundles for atomic two-leg arb match the current Jito dispatcher. Using bundles for non-atomic work is already outside this bot’s scope.

The 0.00002–0.00005 SOL “usually enough” fee band is a **business-rule claim**. Do not hardcode it.

No code blocks were in the scraped body.
