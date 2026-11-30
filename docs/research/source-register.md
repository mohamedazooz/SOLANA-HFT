# Source Register

Revalidate current revisions before implementation.

## Meteora
- DLMM formulas (bin price Q64.64, constant-sum bin liquidity, base + variable dynamic fee with MAX_FEE_RATE 10%, rounding rules): https://docs.meteora.ag/core-products/dlmm/formulas
- DLMM developer guide: https://github.com/MeteoraAg/docs/tree/main/developer-guides/dlmm
- Rust library integration: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- SDK repository: https://github.com/MeteoraAg/dlmm-sdk
- Accounts: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/accounts.mdx
- Instructions: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/instructions.mdx
- TypeScript reference: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/typescript-sdk/reference.mdx

## Kamino
- KLend program: https://github.com/Kamino-Finance/klend
- Flash loans (single-transaction borrow/repay, borrow_instruction_index semantics): https://kamino.com/docs/build/tutorials/borrow/flash-loans

## Solana JSON-RPC WebSocket
- WebSocket PubSub protocol, request/notification format and subscription methods: https://solana.com/docs/rpc/websocket
- accountSubscribe parameters, base64 encoding and context-slot notification structure: https://solana.com/docs/rpc/websocket/accountsubscribe
- Agave v2.1 PubsubClient implementation (one client supports multiple event subscriptions): https://github.com/anza-xyz/agave/blob/v2.1.0/pubsub-client/src/nonblocking/pubsub_client.rs
- Solana provider selection and recovery guidance: https://solana.com/docs/rpc/providers

## Jito
- Jito (bundles, low-latency transaction send, tip market): https://docs.jito.wtf/lowlatencytxnsend

## Source hierarchy
1. Deployed program behavior and official source, where public.
2. Official IDL/SDK at pinned commit.
3. Official docs and changelog.
4. Independent implementations/research.
5. Forums and social posts are leads only.

## Pin record
Protocol / cluster / program ID / SDK repository / commit SHA / IDL hash / Rust crate version / Solana SDK version / Anchor version / capture slot / reviewer / date.

## Research cautions
Meteora Rust commons documents account decoding, PDA/bin-array helpers,
exact-in/exact-out quotes, Token-2022 helpers and tests. Public DLMM guide
notes the on-chain program source is not publicly open-sourced there. SDK
behavior evolves; never build against unpinned main.

Solana JSON-RPC account subscriptions are not a replayable event log. A
reconnect restores subscriptions, not missed history; the application must
reconcile the tracked account set using confirmed HTTP RPC before trading
resumes.
