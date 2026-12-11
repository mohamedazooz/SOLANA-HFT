# Knowledge Ingestion Protocol for Agents

1. Read `README.md`, `AGENTS.md`, `KNOWLEDGE_INDEX.md` and `00-INDEX/COVERAGE.md` before doing work.
2. Use official docs as the first source, then official program/SDK source, then independent research.
3. Keep raw source captures separate from synthesis. Do not silently rewrite captured source content into an interpretation.
4. For every new URL, record canonical URL, title, retrieval time, version/commit if available, status, and any scrape error.
5. Mark each claim with one of: `OFFICIAL_DOCUMENTED`, `SOURCE_CODE_VERIFIED`, `DERIVED_FORMULA`, `ENGINEERING_RECOMMENDATION`, `UNVERIFIED_VERSION_SENSITIVE`.
6. Never infer missing fields or assume a fee is zero.
7. For math, record units, precision, rounding direction, overflow behavior and whether fee is embedded in input/output.
8. For accounts, record exact owner program, discriminator/layout, PDA derivation source, mutability/signer flags and slot context.
9. For IDLs, preserve the original JSON unchanged and validate JSON parsing after download.
10. For code references, pin immutable commit SHA before claiming version-specific correctness.
11. Update the coverage ledger after each batch. A mapped URL is not a captured page.
12. When comparing SDK quotes, use the same immutable account snapshot and same slot; record all differences and explain them.
13. Do not claim mainnet profitability from docs, quote simulations or historical examples.
