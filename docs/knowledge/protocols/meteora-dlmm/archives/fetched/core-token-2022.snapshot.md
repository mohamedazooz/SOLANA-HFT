# Snapshot: core-token-2022

- **Source:** https://docs.meteora.ag/core-products/dlmm/token-2022-support.md
- **Fetched:** 2026-12-08

---

> ## Documentation Index
> Fetch the complete documentation index at: https://docs.meteora.ag/llms.txt
> Use this file to discover all available pages before exploring further.

# DLMM Token 2022 Support

> See how DLMM supports SPL Token 2022 assets, permissionless extensions, token badge review, and launch considerations for advanced token designs.

DLMM supports SPL Token 2022 assets so teams can create pools for tokens with newer Solana token features. This helps token creators use richer token designs while still accessing Meteora's concentrated liquidity, dynamic fees, pool function modes, and aggregator-ready pool infrastructure.

Token 2022 support is split into two paths:

> [card] Permissionless Support
>
> If your mint only uses supported safe extensions, you can create and use a DLMM pool without additional approval from Meteora.

> [card] Token Badge Support
>
> If your mint uses more sensitive extensions, your team must apply for a token badge. Meteora reviews the request and initializes the badge so the token can be used in DLMM.

## Permissionless Extensions

If your Token 2022 mint uses only the following supported extensions, it can be used permissionlessly in DLMM:

* `TransferFeeConfig`
* `MetadataPointer`
* `TokenMetadata`
* `TransferHook`, only when both the hook program and hook authority are revoked

DLMM also handles `MemoTransfer` as an account-level extension for token accounts.

> [!NOTE]
>
> `MemoTransfer` is not a mint extension. It is applied to individual token accounts rather than the token mint itself.

## Token Badge Extensions

Some Token 2022 extensions can affect transfers, account states, authority behavior, or user expectations. If your token uses one of these extensions, your team must apply for a **token badge** before the token can be used in DLMM.

This application is a public requirement. Every token team with a mint outside the permissionless allowlist applies the same way. The request tells Meteora which mint and extensions to review. It does not announce a launch.

Complete the [Token 2022 Whitelist Request Form](https://forms.gle/59n3zDiGS2C6qMfd7) with the token mint address, the extensions you need, a short project description, and contact details. After you submit the form, open a ticket in the [Meteora Discord](https://discord.gg/meteora) so the team can review the request.

> [!WARNING]
>
> Do not include the token launch date or time in the form or in the Discord ticket. The form does not ask for launch timing. Launch timing is not used in the review, and it is not shared. Including it can give someone outside your team advance notice of a confidential launch.

At the program level, a valid token badge allows a Token 2022 mint to pass DLMM mint validation even if it uses extensions that are not on the permissionless allowlist. This review path is intended for extensions that can affect transfers, account state, authorities, pausing, hooks, confidentiality, non-transferability, scaled UI amounts, or other behavior that can materially affect swaps, deposits, withdrawals, and integrations.

> [!WARNING]
>
> Token 2022 mints with a freeze authority require additional review. DLMM does not permissionlessly accept mints that can freeze accounts.

> [!WARNING]
>
> DLMM rejects the native Token 2022 mint to avoid fragmented SOL liquidity. Use the standard wrapped SOL mint for SOL liquidity.

## What This Means For Pool Creators

Token 2022 support gives token teams more flexibility, but each extension changes the user and integration surface of a pool. Before launching a DLMM pool, confirm that wallets, aggregators, trading bots, and analytics tools used by your community can properly display and transfer your token.

> [accordion] I use standard metadata or transfer fees
>
> Your mint may be eligible for permissionless DLMM support, as long as it only uses permissionless extensions and does not include unsupported authority controls.

> [accordion] I use transfer hooks
>
> Transfer hooks are supported permissionlessly only when both the hook program and hook authority are revoked. If the hook can still execute custom transfer logic, request token badge review.

> [accordion] I use advanced or authority-based extensions
>
> Request a token badge before creating the pool. This gives Meteora a review point for extensions that can affect swaps, LP deposits, withdrawals, or downstream integrations.

## Why Token 2022 Support Matters

> [card] More Launch Flexibility
>
> Teams can launch assets with Token 2022 features while still using DLMM's liquidity shapes, dynamic fees, and launch pool infrastructure.

> [card] Better Token UX
>
> Metadata extensions help wallets and interfaces display richer token information.

> [card] Fee-Aware Tokens
>
> Transfer-fee tokens can be supported, enabling assets with built-in transfer economics to access DLMM liquidity.

> [card] Controlled Risk
>
> The token badge path lets Meteora review extensions that could materially affect pool behavior or user safety.


This documentation is built and hosted on [Mintlify](https://mintlify.com), a developer documentation platform.