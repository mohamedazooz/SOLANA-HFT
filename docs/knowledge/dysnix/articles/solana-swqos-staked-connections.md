# Solana SWQoS and staked connections (RPC Fast)

**Tags:** `Tx Landing`, `RPC`, `Beam`, `Jito`

**Source:** https://rpcfast.com/blog/solana-swqos-staked-connections  
**Author:** Olha Diachuk. **Published:** 2026-07-07. **Updated:** 2026-09-07. **Retrieved:** 2026-12-08.  
Summary only.

## What the article argues

SWQoS lets a leader prefer packets that arrive through a staked validator. The page’s correction: an RPC process is not itself staked. Stake stays on a block-producing validator. The RPC gets “virtual” stake only if that validator peers it in. Both sides must be configured. Flags named: validator `--staked-nodes-overrides`, RPC `--rpc-send-transaction-tpu-peer`.

It cites Solana’s SWQoS guide for the claim that stake-weighted priority covers **80%** of leader TPU capacity. That 80% figure was already logged as not re-read from Solana docs (MCP failed). This page links the docs. The docs page was **not** opened in this pass, so the figure stays **not re-verified**.

Three different levers:

| Failure | Lever |
| --- | --- |
| Packet never reaches the leader | SWQoS / direct TPU |
| Leader sees it and a hot account outbids it | Priority fee `ceil(compute_unit_price × compute_unit_limit / 1_000_000)` lamports |
| Several instructions must land together | Jito bundle |
| Blockhash expires | Fresh hash from a low-lag RPC |

Beam is described as a router, not as SWQoS itself: SWQoS validators, Jito, Astralane, bloXroute, Nozomi, Falcon. Modes: `FASTEST`, and `MEV_PROTECT` on Astralane and bloXroute. bloXroute is given 3 tip accounts. Falcon is given 5 tip accounts and fastest-only. Those counts are vendor product text, not Jito’s eight tip accounts.

Repeated product lines: Beam on every plan including $0 Start, 60 to 500 transactions per minute, 5 credits per submit, 50 ms vs 457 ms, dedicated from $2,200/month. TxStream “without simulation” is placed on the **Stream** plan here. The WebSocket article places that on **Velocity**. See [solana-websocket-subscriptions.md](solana-websocket-subscriptions.md).

Send loop it wants: simulate, CU limit with a small margin over the simulation (not the 1.4M default), local fee, provider tip if using Beam, sign, send, measure landing within 1/2/3 slots, expired-hash rate, and cost per landed transaction.

## Mapping onto SOLANA-HFT

The split between admission (path), scheduler (priority fee), and atomicity (bundle) is a useful vocabulary. This repo already sizes CU from simulation and prices priority fees from `getRecentPrioritizationFees`. It does not peer a staked validator and does not call Beam.

SWQoS and Beam stay **future-only**. Do not add validator flags or a Beam URL from this page. The 200 ms “earlier arrival” example is an illustration, not a measurement.

No program source was copied. The page names Solana CLI flags and ComputeBudget instruction names.
