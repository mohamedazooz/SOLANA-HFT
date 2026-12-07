# Code Audit — December 2026

This folder is the **current** audit deliverable set (PR #50 / `feat/deep-audit-discovery-hardening`). It describes the **implemented** system, not a future design.

| File | Content |
|------|---------|
| [dalil.md](dalil.md) | Operator guide: discovery, snapshots, profit, config |
| [RUNTIME_ARCHITECTURE.md](RUNTIME_ARCHITECTURE.md) | Module map: on-chain boundary, off-chain services, hot path |
| [DISCOVERY_AUDIT.md](DISCOVERY_AUDIT.md) | Hardcoded gates, funnel stages, blocker table |
| [HOT_PATH_AUDIT.md](HOT_PATH_AUDIT.md) | Instrumentation and blocking I/O isolation |
| [KNOWN_LIMITATIONS.md](KNOWN_LIMITATIONS.md) | Gaps and unverified paths |
| [TEST_REPORT.md](TEST_REPORT.md) | Test commands and results |

**Replaces (archived):** [`../archive/BLOCKERS-AUDIT.md`](../archive/BLOCKERS-AUDIT.md) — do not use for new work; see DISCOVERY_AUDIT for current status.