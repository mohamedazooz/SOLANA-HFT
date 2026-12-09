# Dysnix MEV project roadmap (Dysnix)

**Tags:** `MEV`, `RPC`, `Hardware`

**Source:** https://dysnix.com/blog/dysnix-roadmap-mev-projects  
**Author:** Daniel Yavorovych (CTO). **Published:** 2023-07-10. **Updated:** 2026-09-15. **Retrieved:** 2026-12-08.  
Summary only. The update date did not refresh the technical examples.

## What the article argues

This is a services roadmap for an unnamed client, not a Solana bot design. Steps: requirements, server build, hardware selection, Kubernetes (k3s) plus optional Istio, RabbitMQ, Redis, Prometheus, and Loki, node deployment, consulting, then a self-hosted transaction simulator, then support.

The simulator is described as a fork of a chain client, deployed for **Ethereum, BNB Chain, and Polygon**, and timed at **1–2 ms**. The page says simulation should use “the current mempool.” Solana does not have a public mempool. That sentence does not transfer to this repo. The RPC Fast B2B simulator URL is named and was not fetched (`robots.txt` disallows `/b2b-transaction-simulator`).

RPC Fast is recommended as the RPC for “the shortest possible response time.” That is a sales line. Class: **marketing**. The 1–2 ms figure is **unverified** and is a different claim from the Kolibrio “under 1 ms” nav item already logged as unread.

The closing byline spells the company “Dynsix” once. Treat that as a typo on the page.

## Mapping onto SOLANA-HFT

Do not add Kubernetes, RabbitMQ, Redis, or a forked validator as execution infrastructure because this roadmap lists them. This bot simulates the sealed transaction through the existing quote and executor path. A vendor simulator is not a quote engine.

No Solana instruction layout, no DLMM math, and no code blocks were on the page. Nothing here changes Kamino, Jito, or WebSocket policy.

Arbitrage cross-link: the related-article rail points at https://dysnix.com/blog/solana-arbitrage-bot-setup, which is already summarized as S7 in [SOLANA_ARBITRAGE.md](../SOLANA_ARBITRAGE.md).
