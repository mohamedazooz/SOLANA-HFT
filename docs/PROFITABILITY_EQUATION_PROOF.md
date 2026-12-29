# Profitability equation proof — SOLANA-HFT

## Scope and safety

This document proves the accounting identity used by arb_strategy::evaluate_loop for a closed cycle that borrows and repays the same loan mint. It does not claim that any live route is profitable. All proof values below are deterministic test fixtures, not market quotes.

The repository root .env was observed configured for mainnet-beta and production/live aliases. Do not load it for tests or probes. .env.solana-hft is the separate local profile configured for devnet, APP_MODE=read-only, disabled signer, disabled live submission, and disabled Jito bundles. The scanner regular dotenv loader reads .env, not .env.solana-hft; the dedicated Devnet smoke script explicitly imports .env.solana-hft and checks its safety flags. Therefore do not start the bot/scanner as a shortcut to test this equation.

## Exact identity

Let:

- L = borrowed principal in raw units of the loan mint.
- F_flash = protocol-calculated origination fee in raw loan-mint units.
- R = L + F_flash = total repayment.
- Q_i = actual net output of swap leg i, in that leg output-mint raw units.
- X = final output of the closing leg, in raw loan-mint units.
- B, P, T = base network fee, priority fee, and Jito tip, all in lamports.
- rho = n/d = raw loan-mint units per lamport, derived from a valid price source.

For a two-leg cycle:

X = quote_B(quote_A(L))
Gross = X - R
ExternalLamports = B + P + T
ExternalCostRaw = ceil(ExternalLamports * n / d)
Net = Gross - ExternalCostRaw

Therefore:

Net = X - (L + F_flash) - ceil((B + P + T) * n / d)

A route is positive only if Net > 0, all cost inputs are known, the quote snapshot is coherent, and the transaction passes simulation. Positive modeled PnL alone is not execution proof.

## Why DEX fees are not subtracted twice

evaluate_loop obtains each leg through DexAdapter::quote_exact_in. The adapter contract returns ProtocolQuote.amount_out after the DEX fee and token transfer effects represented by that quote. The strategy then computes Gross = leg_b.amount_out - total_repayment. It separately writes DEX fee, protocol fee, creator fee, and Token-2022 input/output transfer fee entries into FeeLedger for diagnostics and reconciliation only. These entries are not subtracted again.

If an adapter returns pre-fee output while claiming the standard ProtocolQuote semantics, the result is overstated. Adapter parity tests must compare the returned amount against the official protocol SDK/on-chain simulation, including dynamic fees and Token-2022 behavior.

## Kamino origination fee

The Kamino adapter mirrors the exclusive, no-referrer fee path using the reserve flash_loan_fee_sf as an SF60 fraction:

fee_fraction = flash_loan_fee_sf / 2^60
fee_unrounded = max(L * fee_fraction, 1 raw unit) for nonzero fee and amount.

The adapter rounds the fee using the protocol Fraction::round semantics (nearest, ties away from zero). total_repayment = L + F_flash. The one-raw-unit minimum matters for small loans; the fee is not always a simple floor of L * rate.

## Deterministic numeric proof

The integration fixture uses:

- Borrowed principal: 1,000,000 raw units.
- Kamino fee rate: 0.5 (flash_loan_fee_sf = 2^59).
- Kamino origination fee: 500,000 raw units.
- Total repayment: 1,500,000 raw units.
- Final output from fee-bearing swap quotes: 1,800,000 raw units. This output is already net of synthetic DEX, creator, and Token-2022 fees.
- Base fee: 5,000 lamports.
- Priority fee: 5,000 lamports.
- Jito tip: 5,000 lamports.
- Conversion: 3/7 raw loan-mint units per lamport.

Calculations:

Gross = 1,800,000 - 1,500,000 = 300,000
ExternalLamports = 5,000 + 5,000 + 5,000 = 15,000
ExternalCostRaw = ceil(15,000 * 3 / 7) = ceil(6,428.571...) = 6,429
Net = 300,000 - 6,429 = 293,571 raw units

The combined regression test checks the flash fee, DEX/token fee treatment, and all three external lamport costs in one plan.

## Existing and added regression tests

- profitable_loop_net_equals_gross_minus_costs: no flash fee and zero external costs.
- dex_fee_ledger_is_observability_only_and_never_double_subtracted: DEX/protocol/creator/Token-2022 fees appear in the ledger but are not charged twice.
- kamino_fee_is_counted_once_in_net: origination fee increases repayment exactly once.
- lamport_costs_convert_conservatively_ceil: external costs are converted with ceiling.
- unvaluable_costs_reject_never_omit: a nonzero lamport cost without a valuation is rejected.
- combined_flash_dex_token_and_lamport_costs_are_counted_once: combined numeric proof above.
- fee_math_is_exclusive_and_round_half_away and golden_flash_fee_matches_klend_exclusive_path_without_referrer: Kamino rounding/minimum-fee parity.

## Environment audit and required interpretation

Observed in root .env (unrelated values redacted):

- SOLANA_CLUSTER=mainnet-beta, APP_MODE=production, ARB_MODE=live.
- MIN_NET_PROFIT_RAW=1 is parsed into the general Config risk floor. SCAN_MIN_NET_PROFIT_RAW=0 is read by scan_multi/simulation.rs only when constructing the simulated transaction closing-output floor; it does not itself set the scanner evaluation profit threshold.
- SCAN_BASE_FEE_LAMPORTS=5000, SCAN_PRIORITY_FEE_LAMPORTS=0, SCAN_JITO_TIP_LAMPORTS=0.
- JITO_BUNDLE_ENABLED=false; scanner tip cost is explicitly zero in that profile.
- MAX_PRIORITY_FEE_LAMPORTS=5000000, MAX_TIP_LAMPORTS=2000000 are risk caps, not actual expected fees.
- MIN_NET_PROFIT_LAMPORTS is a WSOL-lamport floor. The example discovery value is `1`. It is not interchangeable with raw units of an arbitrary loan mint.
- MAX_TRADE_SIZE_SOL=10, MAX_TRADE_SIZE_USD=500, MAX_FLASH_BORROW_USD=500 are limits, not proof of profit.

The root .env is live-capable. Do not use it for the proof run. The .env.solana-hft profile is Devnet/read-only and signer-disabled, but the scanner regular loader does not select that file automatically. The Devnet smoke PowerShell script explicitly loads it and validates safety flags. The general Config parser accepts LOAN_MINT_RAW_PER_LAMPORT and bootstrap passes it to the live engine. The scanner now reads that ratio directly only when LOAN_MINT_RAW_PER_LAMPORT_MINT is also set to the exact candidate loan mint. The scanner also uses the Kamino reserve-price conversion when the WSOL reserve is present in the same quote snapshot. A still-admissible stale Kamino price (age > 60s, up to the 120s hard ceiling) earns a conservative +500 bps uplift instead of becoming unavailable (see the valuation section below). When Kamino valuation errors, or no WSOL Kamino reserve is present, the scanner may fall back to sanity-banded DEX bridge / cross-pool anchor valuations with distinct source labels (also below). If every candidate is rejected or unavailable, valuation fails closed. Missing valuation remains incomplete and cannot be treated as zero. The scanner regular loader still reads .env; the Devnet test wrapper must import .env.solana-hft before starting it.

## Validation status

The first test attempt was blocked because openssl-sys could not locate development headers/libraries on this Windows MSVC host. This was resolved for test builds by enabling the Windows-only vendored OpenSSL feature in the bot test dependency and reusing its local build for the other package tests. Current passing test counts and the separate Devnet read-only probe outcome are recorded below.

A read-only Devnet scanner run was attempted with the dedicated profile loaded explicitly. No signer was enabled, no transaction was simulated or submitted, and no mainnet action was run.

## Scanner WSOL and configured valuation fix

The scanner resolves raw loan-mint units per lamport in this order:

1. **WSOL loan mint:** exact identity 1/1; an unrelated ENV ratio is not parsed or applied.
2. **Explicit non-WSOL ratio:** LOAN_MINT_RAW_PER_LAMPORT is accepted only with LOAN_MINT_RAW_PER_LAMPORT_MINT matching the exact loan mint. A single unbound ratio cannot be reused across multiple SPL mints.
3. **Kamino reserve-price oracle:** the scanner discovers the WSOL reserve from the active reserve set, or the complete reserve inventory if it is not flash-loanable. It includes that reserve in the quote snapshot and decodes it alongside the candidate loan reserve. raw_units_per_lamport computes the conversion from those reserve prices.
4. **DEX WSOL bridge / cross-pool anchor fallback (distinct labels):** the former single umbrella producer label `route-wsol-bridge-fallback` is retired (historical artifacts only). Producers now emit one label per branch and mechanism:
   - Kamino-error branch (a WSOL reserve is present but Kamino valuation failed): infer = `route-wsol-bridge-infer-fallback`, probe = `route-wsol-bridge-probe-fallback`, anchor = `cross-pool-wsol-anchor-fallback`.
   - No-reserve branch (no WSOL Kamino reserve): infer = `route-wsol-bridge-infer`, probe = `route-wsol-bridge-probe`, anchor = `cross-pool-wsol-anchor`; if none of these can value the loan mint, the source is `route-wsol-bridge-unavailable` and costs remain incomplete.

   Selection order and mechanism semantics: **infer** = marginal/depth-rate inference from the route pools (the more expensive, i.e. larger loan-raw-units-per-lamport, of the two leg-derived valuations); **probe** = a 1 SOL (`1_000_000_000` lamports) exact-quote probe on a route pool that trades the loan mint against WSOL (inverting a loan-to-WSOL quote when the reverse probe is unavailable); **anchor** = cross-pool WSOL anchor: scan every pool already present in the snapshot for a loan-mint/WSOL pair, probe exact quotes in both directions, and keep the most conservative (largest loan-raw-per-lamport) rate. Only snapshot-present pools are used; no extra RPC.
5. **Sanity band, then fail closed:** each bridge/anchor candidate is held to a 300 bps (3%, inclusive) sanity band against the best available reference: the pre-uplift Kamino ratio when one was computed, otherwise the anchor (loaded lazily as the reference when there is no Kamino reference). The anchor itself is banded against the Kamino reference when present. With no reference at all, a candidate is adopted unverified. If every candidate is rejected as off-band or unavailable, valuation fails closed: the Kamino-error branch returns an error, and the no-reserve branch emits `route-wsol-bridge-unavailable` with incomplete costs. In the Kamino-error branch a successful fallback also emits `valuation_fallback_reason` (`kamino-price-stale-or-unavailable-route-wsol-bridge-used` or `kamino-price-stale-or-unavailable-cross-pool-wsol-anchor-used`).

MAX_PRICE_AGE_MS is converted to whole seconds for the reserve timestamp. A zero or sub-second age bound is rejected because the reserve timestamp has only second precision; it must not accidentally disable freshness checks. The WSOL reserve is included in the WebSocket route dependency set, so a WSOL reserve price update dirties and reevaluates affected routes.

Stale-price uplift: when either Kamino price is older than 60s (but still within the 120s hard ceiling enforced upstream; older prices are rejected before the uplift), the ratio is multiplied by `(10_000 + 500) / 10_000` so modeled network cost can only grow. The exact uplifted value is formed in u128 and gcd-reduced; when the reduced terms still exceed u64, `reduce_fraction_ceiling` compresses them to a u64 pair that is `>=` the exact uplifted ratio instead of failing on overflow (covered by the `u64::MAX`-scale compression test). The uplift still returns `None` — and valuation therefore fails closed via the branches above — only when no u64 pair can represent a value `>=` the exact uplifted ratio (integer part `>= u64::MAX`) or a ratio term is zero.

Each evaluation now emits network_cost_valuation_source (wsol-identity, configured-env, kamino-reserve, route-wsol-bridge-infer-fallback, route-wsol-bridge-probe-fallback, cross-pool-wsol-anchor-fallback, route-wsol-bridge-infer, route-wsol-bridge-probe, cross-pool-wsol-anchor, route-wsol-bridge-unavailable, or wsol-price-reserve-unavailable) and the selected wsol_price_reserve when present. The report also emits the audit fields `raw_per_lamport_num` / `raw_per_lamport_den` (the valuation ratio actually used; the 1/1 identity for WSOL loans, null when no valuation exists) and `cost_in_loan_raw` (the ceiled lamport-to-raw conversion actually subtracted; `"0"` for a zero cost, null when a nonzero cost could not be valued), so the identity `net_profit_raw == gross_profit_raw - cost_in_loan_raw` is reconstructable from the report alone. Likewise, `exact_candidate_search` reports `candidate_budget` and `effective_candidate_budget` as the bounded budget actually used (`bounded.evaluation_budget`, clamped by arb-strategy — e.g. the 48-evaluation fallback cap) and `configured_candidate_budget` as the raw configured value (e.g. 2048); `candidate_budget` never claims the unclamped configured value.

### Validation

- cargo test --locked --offline -p bot --bin scan_multi: 27 passed, 0 failed.
- cargo test --offline -p arb-kamino-klend with the locally built OpenSSL install: 12 passed, 0 failed. This includes the golden Kamino price-ratio and stale-price regression.
- cargo test --offline -p arb-strategy --test composition with the locally built OpenSSL install: 28 passed, 0 failed. This includes combined_flash_dex_token_and_lamport_costs_are_counted_once.
- cargo fmt --all -- --check and git diff --check: passed.
- Windows tests use a Windows-only dev dependency enabling openssl-vendored for Solana secp256r1 verification. The MSVC linker reports missing OpenSSL PDB debug files (LNK4099), but the test executables link and run successfully. No global OpenSSL installation or system PATH was changed.

### Windows test-host follow-up (2026-12-15)

The OpenSSL workaround described in the earlier validation record is superseded
on the analytical sizing branch. The workspace now vendors the compatible
`solana-secp256r1-program` 2.2.4 host verifier using RustCrypto `p256`, removes
the OpenSSL Windows feature/dev-dependencies, and resolves the Solana SDK test
graph without `openssl-sys`. The replacement verifier tests passed 4/4;
`cargo clippy --offline --workspace --all-targets -- -D warnings` also passed
after the branch-local changes. This is not yet a main-branch or CI result.

### Devnet read-only probe

The read-only Devnet inventory discovery returned 12,683 Meteora DLMM accounts, 4,437 Raydium CLMM accounts, 15,592 Raydium CPMM accounts, and 353 Kamino reserve accounts. The first scan then failed while fetching token-account amounts, with a generic RPC request-send error; it did not reach candidate quotes or WSOL valuation. A second attempt added the public Devnet RPC as a process-only fallback but made no further progress and was stopped. This is an RPC/inventory-fetch blocker, not evidence that the conversion is wrong or that any route is profitable.

No .env, .env.solana-hft, or .env.example values were changed. No signer was enabled, no transaction was simulated or submitted, and no mainnet action was run.
