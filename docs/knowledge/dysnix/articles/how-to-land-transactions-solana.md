# How to land transactions on Solana (RPC Fast)

**Tags:** `Tx Landing`, `Jito`, `RPC`, `Beam`

**Source:** https://rpcfast.com/blog/how-to-land-transactions-solana  
**Author:** Olha Diachuk. **Published:** 2026-03-15. **Updated:** 2026-11-06. **Retrieved:** 2026-12-08.  
Summary only. Product parameters below are what the page printed, not checkout prices.

## What the article argues

Drops happen before pricing if the packet never reaches the leader TPU. The path it names: RPC rebroadcast queue, QUIC to the leader, Fetch Stage, then Banking Stage. It says an RPC rebroadcast queue over 10,000 transactions drops new submits, and that unstaked QUIC traffic is shed first. It cites Solana’s retry guide for the point that RPC rebroadcast is a poor fit for time-sensitive apps, so the client should own retries.

Blockhash expiry is stated as 151 slots, about 60 seconds. A node 2–5 slots behind the tip can sign a hash the leader already rejects. Compute contention on hot writable accounts is described as non-inclusion until the hash is refreshed and the fee or route changes. It cites a 60 million CU block limit and claims SIMD-286 aims at 100 million. The GitHub link in the page is `proposals/0268-raise-cpi-nesting-limit.md`, which is a CPI nesting proposal, not a block-CU proposal. That citation does **not** support the 100M claim. Class: **mis-cited**.

SWQoS is the admission lever (stake-weighted QUIC). Priority fees and compute limits are the scheduler lever. Jito is recommended for atomic multi-step trades. The page says “guaranteed inclusion,” which this knowledge base does not accept: a submitted bundle is not inclusion.

bloXroute Trader API modes named on `sendTransaction`: Fastest, MEV Protect, Balanced, gated by a query flag the page calls `blxr_enable`. SaaS `tip_amount` minimum printed as 1,000,000 lamports. That is not the Jito bundle minimum of 1,000 lamports.

Checklist that overlaps this repo: fetch blockhashes at **confirmed** (avoids dropped forks); set `maxRetries` to 0 and poll `getSignatureStatuses`; size the compute budget tightly. Checklist this repo does not adopt: `skipPreflight: true` for HFT, shotgun send across RPC Fast + bloXroute + Jito, rebroadcast if not processed within 2 slots.

Beam section: POST to `beam.rpcfast.com`, routes Astralane, bloXroute, Nozomi, and Falcon, 5 CU per submission, ceilings 60/min (Start), 200/min (Focus), 500/min (Stream and Aperture). Aperture TxStream “~95% prediction, +791 µs” is repeated from other RPC Fast pages. Copy-trading case study claims 15 ms best and 200–300 ms typical, with Yellowstone shred parsing in Frankfurt. Class: **unverified** case study. Dedicated nodes “from $2,200/month” matches other articles and was still not opened on the dedicated product page.

## Mapping onto SOLANA-HFT

Confirmed blockhash selection matches the production commitment. Owning retries instead of RPC `maxRetries` is consistent with not treating a send as done. Neither point authorizes Beam, bloXroute, or `skipPreflight`.

No complete program was copied. The page shows parameter names around `ComputeBudget`, `sendTransaction`, `skipPreflight`, and `maxRetries`. Those are standard Solana JSON-RPC fields. Implementation stays in this repo’s executor, not in a blog snippet.
