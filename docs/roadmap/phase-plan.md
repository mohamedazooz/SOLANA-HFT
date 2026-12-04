# Phase Plan

| Phase | Scope | Exit evidence |
|---|---|---|
| P0 | research, architecture, source pins | approved ADRs and version matrix |
| P1 | types, errors, math, config | arithmetic/property tests |
| P2 | provider, ingestion, state | replay/order/freshness/fork tests |
| P3 | Meteora decode and PDA | fixture and PDA parity |
| P4 | BinArray and bitmap | directional selection parity |
| P5 | DLMM exact-in/out quote | Rust/TS/on-chain parity |
| P6 | swap instruction | account/data parity and simulation |
| P7 | two-pool route | route fixtures |
| P8 | optimizer and costs | exhaustive-reference parity |
| P9 | Kamino reserve and fee | source parity |
| P10 | borrow/repay sequence | sequence validation tests |
| P11 | transaction composition | final-message simulation |
| P12 | risk and shadow executor | rejection/reconciliation tests |
| P13 | fuzz, stress, security | no unresolved critical/high findings |
| P14 | shadow soak | stability and prediction-drift thresholds |
| P15 | production review | human sign-off and rollback runbook |

| P16 | Phase E hot-path performance and runtime hardening | release benchmarks, quote parity, p50/p95/p99 telemetry, fault-injected shadow soak |
| P17 | Phase F BinArray identity/direction hardening and VPS handoff | negative-index and boundary fixtures, bitmap/SDK parity, locked VPS build gates, 24-hour shadow soak |


| P18 | Raydium CLMM TickArrayBitmapExtension discovery and boundary parity | bootstrap→PDA fetch→decode→directional bitmap traversal tests, coherent Devnet SDK V2 differential evidence, and no regressions |


P18 remains **in progress** after the first fix: Rust boundary/discovery regression tests and a real Devnet Extension decode fixture pass. Full SDK parity is still blocked by the SDK fee result discrepancy, different RPC context slots, and missing Rust diagnostics for execution price, price impact and next initialized tick.
