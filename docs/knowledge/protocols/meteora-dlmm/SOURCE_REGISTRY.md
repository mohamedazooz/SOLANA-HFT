# Source registry

Retrieval date for web pages: **2026-12-08**. SDK text is the git checkout
already used by this workspace, not a fresh clone.

## Protocol sources

| Id | Location | Status | Reliability | Used for |
| --- | --- | --- | --- | --- |
| S1 | `commons` @ `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` in the Cargo git cache `dlmm-sdk-b7e0ae9abf17c113/1532e54` | Present locally. Matches the workspace pin. | Official SDK. Not the closed on-chain program. | Price, fees, quote loop, PDAs, Token-2022 fee helpers, IDL program id |
| S2 | https://docs.meteora.ag/llms.txt | Fetched 2026-12-08 (65.9 KB index) | Official docs index | Page map. Separates DLMM, DLMM Pro, DAMM v2 |
| S3 | https://docs.meteora.ag/core-products/dlmm/formulas.md | Fetched in full 2026-12-08 | Official DLMM math narrative | Units, base/variable fee, protocol split, limit-order split, composition fee, rewards |
| S4 | https://docs.meteora.ag/developer-guides/dlmm/program/accounts.md | Search snippet 2026-12-08; full page not stored | Official, partial read | `StaticParameters` / `VariableParameters` field roles |
| S5 | https://docs.meteora.ag/core-products/dlmm-pro/fees.md | Search snippet only | Official for **DLMM Pro**, not `lb_clmm` | Conflict check only |
| S6 | https://github.com/MeteoraAg/dlmm-sdk | Remote named by the Cargo git dependency | Official repo. Tree at HEAD was not re-cloned; pin `1532e54` was read | SDK identity |
| S7 | On-chain `lb_clmm` Rust source | Not in the SDK checkout. The pinned tree ships the BPF artifact `artifacts/lb_clmm.so` (SHA-256 `2BBC929A…`), and `crates/arb-meteora-dlmm/tests/fixtures/artifacts/lb_clmm.so` is byte-identical | Binary available; source unavailable | Run `ON_CHAIN_VALIDATION.md`; not executed yet |
| S8 | https://github.com/MeteoraAg/docs tree `developer-guides/dlmm` | Cited by `docs/meteora/00-index.md`. Not re-fetched | Possibly stale relative to Mintlify | Do not prefer over S2/S3 |

## Solana and Token-2022

| Id | Location | Status | Reliability | Used for |
| --- | --- | --- | --- | --- |
| S9 | https://solana.com/docs/rpc/websocket and https://solana.com/docs/rpc/websocket/accountsubscribe | Retrieved via Solana documentation search 2026-12-08 | Official Solana docs | `accountSubscribe` shape, default commitment `finalized` |
| S10 | Token-2022 transfer-fee math inside S1 `commons/src/token_2022.rs` | Read | Official SDK helper over SPL Token-2022 extension types | Epoch fee inclusion/exclusion |

## Ingestion vendors (pricing, not protocol)

| Id | Location | Status | Reliability | Used for |
| --- | --- | --- | --- | --- |
| S11 | https://www.helius.dev/pricing | Fetched 2026-12-08 | Vendor page. Plan numbers change | Helius plan credits, RPS, gRPC tier, shred add-on |
| S12 | https://www.helius.dev/docs/billing/credits and https://www.helius.dev/docs/faqs/websockets | Search snippets 2026-12-08 | Vendor docs | WebSocket credit metering and connection caps |
| S13 | https://www.quicknode.com/blog/best-solana-rpc-providers-2026 (30 Apr 2026) | Search extract | Third-party blog, includes QuickNode and Triton figures | Comparison only. Not a Helius or Triton contract |

## Code and documentation maps (this KB)

| Path | Role |
| --- | --- |
| `SDK_SOURCE_INDEX.md` | Pinned `commons` file and symbol map |
| `REPO_CODE_INDEX.md` | SOLANA-HFT DLMM-related source paths |
| `OFFICIAL_DOCS_PAGES.md` | `docs.meteora.ag` lb_clmm page index from `llms.txt` |
| `archives/` | Offline code blocks + snapshots; see `archives/MANIFEST.md` |

## Repository research already present (not overwritten)

| Path | Role |
| --- | --- |
| `docs/meteora/00-index.md` through `07-test-matrix.md` | Study notes. Shorter than this KB |
| `docs/DYNAMIC_FEES.md` | Fee narrative. One mode name corrected to match S1 |
| `docs/DLMM_QUOTE_ENGINE.md`, `docs/17-amm-models-and-fee-accounting.md`, `docs/04-arbitrage-math-and-sizing.md`, `docs/21-meteora-bin-array-engineering.md` | Project contracts |
| `docs/research/source-register.md` | Cross-protocol URL list |
| `crates/arb-meteora-dlmm` | Adapter. Quotes call S1; does not reimplement bin math |

## Conflicts

1. `docs/DYNAMIC_FEES.md` previously named `CollectFeeMode::BothToken`. S1 has only `InputOnly = 0` and `OnlyY = 1` (`commons/src/conversions/collect_fee_mode.rs`).
2. S5 (DLMM Pro) uses tick distance and a sqrt-price fee walk. S1/S3 use bin id and `bin_step` inside `(volatility_accumulator * bin_step)^2`.
3. S3 states standard pools use protocol share 1,000 bps and launch pools 2,000 bps. S1 reads `parameters.protocol_share` from the account. `ILM_PROTOCOL_SHARE = 2000` is a constant, not a substitute for the account field.
4. S8 GitHub MDX links were not revalidated against S2.
