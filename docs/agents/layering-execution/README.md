# Layering execution bundle | حزمة طبقات التنفيذ

**Folder:** `docs/agents/layering-execution/`  
**Related Cursor subagents:** [`.cursor/agents/layering/`](../../../.cursor/agents/layering/README.md)

هذا المجلد يجمع **الخطة الكاملة** (6 مراحل) و**روستر الوكلاء الأربعة** لمهمة فصل الطبقات، حوضين
(نفس المنصة / منصتين)، ودمج gRPC + WebSocket. لا تُخلط مع `docs/agents/multi-agent-plan.md`
(تخصيص crates العام) — هذه الحزمة خاصة بمرحلة التنفيذ الحالية (ديسمبر 2026).

## Contents | المحتويات

| File | العربية | English |
|------|---------|---------|
| [`ROSTER.md`](ROSTER.md) | الوكلاء الأربعة ومراحلهم | Four agents, phases, invoke names |
| [`PLAN.md`](PLAN.md) | خطة البناء 1–6 | Full layering execution plan |
| [`BUILD-GEYSER.md`](BUILD-GEYSER.md) | بناء `--features geyser` | Yellowstone pin, Windows `sh`, CI |
| [`subagents/`](subagents/) | نسخ مرجعية لملفات Cursor | Mirrors of `.cursor/agents/layering/*.md` |

## Related specs

- [ADR 0004 — multi-source write_version](../../adr/0004-multi-source-write-version-and-feed-merge.md)
- [Canary runbook](../../runbooks/canary-mainnet.md)
- [Production gates](../../roadmap/production-gates.md)

## How to invoke an agent in Cursor

Use the **`name`** from frontmatter (e.g. `layering-ingest-state`):

```text
Use the layering-ingest-state subagent to …
```

Files live under `.cursor/agents/layering/01-ingest-state.md` (numbered for ordering).