# DEAD_CODE_AND_DUPLICATION

## Method
- Workspace members (`Cargo.toml`) cross-checked against
  `docs/02-workspace-and-crate-ownership.md` — all 16 crates are referenced.
- Grep for `TODO/FIXME/unimplemented!/todo!/panic!/dbg!` across `crates` and
  `apps`: every hit is inside a `#[cfg(test)]` module or a test fixture. No
  production dead-end or debug macro.
- No `#[allow(dead_code)]` suppressing unused production code was found.

## Result
- **No dead modules.** No unreferenced abstractions.
- **No duplicate profitability math.** Single optimizer (`arb-strategy/optimizer.rs`)
  and single evaluator (`evaluation.rs`); adapters own protocol math only.
- **No duplicate transaction builders.** `arb-tx` is the only composer/sealer;
  `v0.rs` handles V0/Legacy/auto selection.
- **No contradictory config systems.** `arb-config` is the single owner; JSON
  base + ENV overrides with `CONFIG_STRICT` for unknown keys.

## Minor duplication (intentionally retained)
- Clock sysvar parse is inlined in `scanner/scan_multi/snapshot.rs:117-127` and
  `apps/bot/src/clock.rs`. Offsets are identical and correct (D5 false-positive).
  The scanner module is `#[path]`-included by three crate roots (main bin,
  `scan_multi` bin, two examples); sharing one decoder would require adding
  `mod clock;` to every includer. The duplication is 6 lines of stable sysvar
  layout and was judged not worth the cross-crate coupling.

## No deletions performed
Per AGENTS.md #2/#7 and the non-negotiable rules, nothing was deleted: the audit
found no safe, verified-dead code to remove, and deletion without Devnet/Mainnet
reference proof is explicitly forbidden.