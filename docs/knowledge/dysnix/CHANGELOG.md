# Changelog

**Tags:** `Index`

## 2026-12-08

- Created this knowledge tree from public Dysnix and RPC Fast pages, Jito’s low-latency send docs, and Helius pricing snippets.
- Recorded sitemap counts, robots rules, processed versus unread URLs, and Context.dev tool limits (`web-map` and `web-crawl` unauthorized on the keyless session).
- Mapped claims onto the WebSocket-only ingestion path. gRPC, ShredStream, TxStream, and Beam are future-only.
- Recorded RPC Fast price conflicts across pages fetched the same day. No single paid price is treated as current.
- Did not change Rust, configuration, or live-submit flags.
- Tagged every file in this folder and added the document catalog to `RESEARCH_INDEX.md`. No research file was moved; none lived outside this folder. No stub was added.

## 2026-12-08 continuation

- Scraped twelve previously unread Solana articles with Context.dev `web-scrape` (`responseMode=full`, markdown, main content only). Wrote `articles/<slug>.md` for each. Did not copy article bodies or code samples into the tree.
- Left eight `_sitemap_tmp/digests/` files untouched so a parallel crawl is not repeated.
- Folded the new claims into `SOLANA_ARBITRAGE.md`, `RECOMMENDATIONS_FOR_SOLANA_HFT.md`, `SOURCE_REGISTRY.md` (S18–S29), `OUTDATED_AND_UNVERIFIED_CLAIMS.md`, and this index.
- Added `.cursor/skills/meteora-dlmm-knowledge/SKILL.md`. The DLMM rule and `meteora-dlmm-engineering` were already present.
- Did not change Rust, configuration, or live-submit flags. No commit.

## 2026-12-08 architecture folder

- Linked [SOLANA_HFT_ARCHITECTURE.md](SOLANA_HFT_ARCHITECTURE.md) at `docs/architecture/` (system overview, on-chain boundaries, crate layout, evolution).
- Corrected the gRPC sentence: the default bot build still does not connect; `--features geyser` can. Production account ingestion stays WebSocket. No paid feed was approved.
- Did not change Rust, configuration, or live-submit flags. No commit.

## 2026-12-08 experience write-up

- Added [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md) and [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md). They synthesize S5–S29 and the workspace member list. They do not scrape new URLs and they do not copy DLMM formulas.
- Pointed [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md), [SOLANA_HFT_ARCHITECTURE.md](SOLANA_HFT_ARCHITECTURE.md), [README.md](README.md), and [RESEARCH_INDEX.md](RESEARCH_INDEX.md) at those two files.
- Recorded that `docs/02-workspace-and-crate-ownership.md` still names crates that are not in `Cargo.toml` members. The playbook follows `Cargo.toml`.
- Article files remain 12. Eight digest scratches and the unread Solana URLs in [WEBSITE_INVENTORY.md](WEBSITE_INVENTORY.md) were not promoted in this pass.
- Did not change Rust, configuration, or live-submit flags. No commit.

## 2026-12-08 essential coverage complete

- Arb MVP knowledge is complete for this pass. Full sitemap crawl of the remaining Dysnix / RPC Fast marketing and duplicate posts is **deferred** (user: finish essentials only).
- Start-here path in [README.md](README.md): [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md), [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md), and `docs/architecture/` (`SYSTEM_OVERVIEW`, `ONCHAIN_OFFCHAIN_BOUNDARIES`, `CRATE_AND_MODULE_LAYOUT`, `RECOMMENDED_EVOLUTION`).
- [RESEARCH_INDEX.md](RESEARCH_INDEX.md) and [OPEN_QUESTIONS.md](OPEN_QUESTIONS.md) record the deferred categories. Article count kept: 12. No new scrape. No Rust changes. No commit.
