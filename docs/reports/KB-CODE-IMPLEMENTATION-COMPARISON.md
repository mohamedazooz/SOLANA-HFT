# SOLANA-HFT — Knowledge Base / Code Comparison

**Scope:** standard Meteora DLMM and Kamino KLend only. DLMM Pro is explicitly
out of scope. The knowledge repository is a read-only research source; all
implementation changes in this PR target SOLANA-HFT.

## Repositories inspected

- Knowledge base: `mohamedazooz/solana-info`, main
  `25b92558a0ec1f2c4ea1a4ed826d2b69115f075c`.
- Implementation: `mohamedazooz/SOLANA-HFT`, main
  `f58fc1aab66f0f3141a0d0af42b14c2490900575`.
- The KB contains 115 Markdown files; relevant areas include Kamino,
  Meteora, arbitrage/HFT, and references. DLMM Pro materials were excluded
  from implementation scope.

## Implemented findings

### FEE-01 — Unknown Kamino flash fee was treated as zero

`FlashLoanSource::flash_fee_fraction` uses `None` when the fee cannot be
derived from the current reserve view. An explicitly known zero fee is
represented as `Some((0, denominator))`.

Changes:
- Marginal spread filtering now returns `Unknown` for unavailable fees.
- Segment-analytic and closed-form optimizer hints are omitted when the fee
  is unavailable; no implicit zero-fee fallback remains.
- Regression tests distinguish unknown fee from known zero fee.

### DLMM-01 — Standard DLMM depth omitted supported limit orders

The pinned Meteora SDK exposes `BinExtension::get_max_amount_out_with_limit_orders`
and the pair's `is_support_limit_order()` capability flag. The official exact
quote path already uses these semantics, but HFT depth, boundary and account
traversal helpers previously counted only market-maker inventory.

Changes:
- All three sizing/traversal walks now use the pinned SDK helper and the
  pair capability flag.
- Fixtures cover bid/ask direction, enabled/disabled function type, depth
  boundaries, and BinArray traversal.

### QUOTE-01 — Quote API mislabeled gross input as effective input

`ProtocolQuote::consumed_input` is the gross debit. It cannot generically
represent net pool input because fee-side behavior depends on the adapter and
pool mode. The pass-through method is renamed to `gross_input_debit()`,
with the contract documented and its unit test updated.

## Explicitly not changed

- No DLMM Pro adapter, dependency, quote path, or execution path.
- No changes to `solana-info`.
- No live-trading configuration, transaction submission, or mainnet execution.
- No dependency pin upgrades.

## Residual risks / follow-up

- `klend-interface` pin differs from the KB manifest; inspected flash-loan
  instruction and Reserve layout files matched, but dependency reconciliation
  should be done with a full lockfile build.
- The optimizer evaluates its bounded generated candidate set; it does not
  prove a global optimum across every possible `u64` loan amount. Add a
  small-domain exhaustive oracle and benchmark candidate miss rates.
- TransferHook remains deliberately fail-closed pending complete extra-account
  discovery, quote, instruction, and simulation parity.
- Kamino referrer-account support remains unimplemented.
- Source-level SDK matching is not proof of deployed program binary identity.
- Mainnet profitability and live execution are not claimed.

## Validation

The PR must be considered unvalidated until GitHub Actions completes. No local
Cargo build/test result is claimed in this report.
