# Hardware and deployment

**Tags:** `Hardware`, `Solana HFT`, `RPC`

Vendor text, retrieved **2026-12-08**. Nothing here was checked on a Dysnix machine.

## What they say they run

HFT article (S5):

- Bare metal, AMD EPYC Turin 9005 series or EPYC Genoa 9354, 512 GB–1.5 TB RAM, NVMe.
- Sites: Frankfurt, London, New York; facilities named OVH, Latitude, Equinix, TeraSwitch.
- Shared RPC Fast SaaS: Equinix **FR13**, Frankfurt. They claim about **0.1 ms** to validators in that building. Class: **unverified** (a same-rack RTT can be that small; we did not ping).
- OS tuning they say they apply: larger TCP buffers, IRQ affinity, eBPF filtering, Turbine peer tweaks, benchmarks every 15 minutes.
- Hybrid they recommend: an RPC node plus `--rpc-send-transaction-tpu-peer` toward a staked validator, rather than voting yourself. They say a competitive validator wants on the order of **5,000 SOL**. Class: **unverified** stake threshold. The flag name is a real Agave flag in public ops lore; this session did not re-read Agave docs (Solana MCP failed).

MEV article hardware table:

| | “Minimum viable” | “Competitive” |
| --- | --- | --- |
| CPU | 12 cores, 2.8 GHz | EPYC 9355 or 7443P, 24+ cores |
| RAM | 128 GB | 512 GB, 1 TB if also voting |
| Disk | SATA SSD | Enterprise NVMe (they name PM9A3, CM7) |
| NIC | 300 Mbit/s | 10 Gbit/s |
| Tenancy | VM “acceptable” in the minimum column | Bare metal for production MEV |

They also say Solana writes about **1 TB/day** and that ShredStream needs about **32 Mbit/s**. Both are **unverified** here. The Mizar case study separately claims about **80 TB/month** (40 in + 40 out) for that customer’s Solana node, which is a different metric (bandwidth, not ledger growth).

## What this repository deploys

`deploy/vps/` and `docs/reports/HANDOFF.md`: Ubuntu 24.04, systemd, dedicated user, shadow mode, `ENABLE_LIVE_SUBMIT=false`, no keys in git. That is a **process** layout, not a claim that the VPS is bare metal or in FR13.

Do not rewrite the unit to require Equinix, EPYC, or a 10 Gbit/s NIC. Those are capacity choices for an operator who has already passed shadow gates. They are not code dependencies.

## Kubernetes

Dysnix sells managed Kubernetes and uses it, in the Mizar story, as a control plane beside bare metal. This bot is a single binary. Kubernetes is irrelevant to quote correctness. Do not add a cluster because the vendor’s homepage lists K8s.

## Regions

A single region is a failure domain. The HFT article says to keep the trading process in one primary region and use others for failover, with health checks every 5–10 seconds and failover if slot lag exceeds 2 or RPC latency exceeds 100 ms. This repo already failovers **WebSocket endpoints** and **HTTP read providers** on disconnect and on failed snapshot bundles. It does not failover the submit URL onto a different provider than the one that simulated (`docs/03-live-data-and-websocket.md`). Keep that split. Automatic multi-region trading is future-only and needs a human, because it changes where signatures are sent.

## Observability

Both vendors and this repo want p95/p99, slot lag, and per-path success. This repo’s metrics endpoint is optional Prometheus. Grafana dashboards in the Mizar case are a hosting extra, not a crate to add.

## Validators

Running a voting validator to obtain SWQoS is a capital and operations project (stake, 24/7, client upgrades). It is outside this workspace. Do not document it as an approved step for the bot.
