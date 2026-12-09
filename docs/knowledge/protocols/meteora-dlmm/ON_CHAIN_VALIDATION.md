# On-chain validation (`lb_clmm`)

Quote parity in this repo is covered by `commons` + adapter tests on saved account
bytes ([`VALIDATION_TEST_VECTORS.md`](VALIDATION_TEST_VECTORS.md)). **Execution**
parity uses the pinned BPF artifact from the same SDK revision.

## Artifact pin

| Item | Value |
| --- | --- |
| SDK rev | `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` |
| Program id | `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo` |
| Local copy (optional) | `crates/arb-meteora-dlmm/tests/fixtures/artifacts/` — see README there |

`.so` files are **not** committed (size); copy from the Cargo git checkout or run
`cargo fetch -p arb-meteora-dlmm` first.

## Upstream program-test (recommended)

Meteora’s `commons` integration tests load fixture bytes into `solana-program-test`
and execute real `Swap` / `SwapExactOut` instructions:

```powershell
crates/arb-meteora-dlmm/tests/fixtures/scripts/run_commons_swap_integration.ps1
```

Requires building the full `dlmm-sdk` workspace (OpenSSL / Linux CI friendly). On
Windows, prefer WSL or GitHub Actions `dlmm-quote-tests` plus a manual Linux run of
the script.

Evidence class after a green run: **`VERIFIED_ON_CHAIN`** for the SDK fixture pool at
the artifact version bundled with `1532e54` — not necessarily current mainnet pool
liquidity.

## Mainnet RPC `simulateTransaction`

Not automated in CI. Requires a signed or partially signed transaction, fresh
blockhash, and operator RPC. The bot path uses `arb-executor` simulation before
submit; DLMM-specific simulate belongs in a future harness that builds `Swap2` from
`MeteoraDlmmAdapter::build_swap_instruction` against a **live** snapshot.

Pool `EtAdVRLFH…` on mainnet (slot `479042184` capture) later returned **out of
liquidity** for the SDK Y→X 100k case — use drift tooling before simulating that pool.

## Drift check

```bash
python crates/arb-meteora-dlmm/tests/fixtures/scripts/diff_vector_drift.py
```

Exit `0` = `lb_pair.bin` hash matches `same_slot_etad`; `2` = drift.

## Refresh live bytes

```bash
python crates/arb-meteora-dlmm/tests/fixtures/scripts/fetch_live_pool_vector.py
```

Uses `RPC_HTTP_URL` when set. On success, updates `live_mainnet/slot-<n>/` and runs
`list_swap_bin_arrays` for bin coverage.

## OPEN items

See [`OPEN_QUESTIONS.md`](OPEN_QUESTIONS.md) items 1–2 for simulation on **current**
mainnet vs pinned artifact.