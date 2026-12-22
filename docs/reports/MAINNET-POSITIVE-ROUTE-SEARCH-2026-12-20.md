# Mainnet two-pool positive-route search — 2026-12-20

Cluster: `mainnet-beta`. Date: 2026-12-20. Working tree: dirty `main`.
No pull was performed. No transaction was signed or submitted.

The operator asked to continue and produce a positive opportunity between any
two pools. This search did not find one.

## Why the previous best route was not an opportunity

The prior focused SOL/USDC probe selected a dust loan of `4` USDC raw units.
Gross profit was `-3` and net profit was `-304`. The second swap failed
slippage. That size is the least-bad losing size after modeled costs, not a
profitable edge.

## Search bounds

DAMM v2 was excluded from this continuation because the unfiltered probe
walks DAMM pairs first and those pairs failed closed on zero output or
price-range rejection.

Inventory used: `data/measurements/non-damm-two-pool-inventory.json`

- 94 pools: DLMM 50, CLMM 37, CPMM 7
- 39 mint-pair groups
- ranked cap of 80 pools per DEX before pair filtering

A full 1,400-pool non-DAMM pair inventory was built at
`data/measurements/non-damm-all-pairs-inventory.json` and was not walked.

## Scanner

Command: `scan_multi` with `DISCOVERY_MAX_POOLS_PER_DEX=0`,
`SCAN_WATCH_SECONDS=180`, live submit off.

- kept 94 pools, dropped 0, per-DEX limit 0
- 480 routes scheduled; `per_reserve_cycle_budget=32` set `limit_reached=true`
- quoted routes with a net: 285
- quote rejected: 381
- positive net after modeled costs: 0
- best net: `-303`
- worst net: `-63665561`
- median net: `-12140`

The WebSocket head slot froze at `483851430` after the watch window. The
process was stopped after the quoted set still contained no positive route.

An earlier scan of the same inventory kept only 23 pools because a leftover
process `DISCOVERY_MAX_POOLS_PER_DEX=8` overrode the unlimited scan setting.
That shorter scan also found 0 positive routes; best net `-5003`.

## Flash-cycle probe

`cu_probe` on the 94-pool inventory, `CUPROBE_MAX_CANDIDATES=128`.
4,622 two-pool candidates were available. 128 were probed.

Best candidate:

- CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` /
  CLMM `8sLbNZoA1cfnvMJLPfp98ZLAnFSYCFApfJKMbiXNLwxj`
- loan mint USDC, loan `512`, repayment `513`
- `gross_profit_raw=-2`, `net_profit_raw=-302`
- `execution_eligible=false`
- snapshot slot `483852618`

Simulation:

- Kamino flash borrow succeeded, `37260` CU
- first CLMM `SwapV2` succeeded, `47328` CU
- second CLMM `SwapV2` failed: SPL Token `insufficient funds` /
  custom program error `0x1`
- `units_consumed=130292`
- `transaction_submitted=false`

Every probed candidate that produced a plan had a negative net. No candidate
was execution-eligible.

## Conclusion

No positive two-pool opportunity was found in the walked set. The closest
quoted nets are about `-302` to `-303` raw units, and even those routes have
negative gross profit before costs. Sending any of them would spend fees on a
losing cycle.

## Not done

- Full 163,450-candidate inventory walk
- Full 1,400-pool non-DAMM pair walk
- DAMM, Orca, and Pump live opportunity search
- Any live flash-loan submit

Logs:

- `docs/reports/_mainnet-scan-non-damm-2026-12-20.log`
- `docs/reports/_mainnet-scan-non-damm-unlimited-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-non-damm-64-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-non-damm-128-2026-12-20.log`
