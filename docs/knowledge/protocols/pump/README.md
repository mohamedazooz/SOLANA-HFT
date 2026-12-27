# Pump.fun (bonding curve) — IDL snapshot reference

Official Pump IDL fetched 2026-12-27 (previously comment-only in
`crates/arb-pump/src/lib.rs:7-13`):

- Repo: `pump-fun/pump-public-docs`, branch `main`
- Path: `idl/pump.json`
- Commit (HEAD of `main`, latest commit touching the file):
  `e244b35ba70864c029411e81ed1bbd4dee4d2926` (2026-11-27T23:20:10Z)
- Pinned URL:
  `https://raw.githubusercontent.com/pump-fun/pump-public-docs/e244b35ba70864c029411e81ed1bbd4dee4d2926/idl/pump.json`
- Snapshot file: `pump-idl.snapshot.json` in this directory
  (verbatim copy of the pinned fetch)
- Size: 332293 bytes; SHA-256:
  `a6c28543705f154d55215f6b12ecebdd1208bde6b68ea3b0dd30021b522a09c7`
- IDL metadata: address `6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P`,
  name `pump`, version `0.1.0`, spec `0.1.0`.

This tree follows the existing `docs/knowledge/protocols/` layout
(one directory per program, cf. `raydium/`, `meteora-dlmm/`). The
protocols index (`../README.md`) was not edited in this round
(ownership restriction).

## `buy_exact_sol_in` — 16 accounts, discriminator `[56, 252, 116, 8, 158, 223, 205, 95]`

Args: `spendable_sol_in: u64`, `min_tokens_out: u64`,
`track_volume: OptionBool`, `partial_fill: OptionBool`.

| # | IDL name | Writable | Local (`arb-pump/src/lib.rs`) |
| --- | --- | --- | --- |
| 0 | `global` | – | `global_pda()` readonly, `:1032` |
| 1 | `fee_recipient` | yes | `global.fee_recipient` writable, `:1033` |
| 2 | `mint` | – | `mint` readonly, `:1034` |
| 3 | `bonding_curve` | yes | pool writable, `:1035` |
| 4 | `associated_bonding_curve` | yes | ATA writable, `:1036` |
| 5 | `associated_user` | yes | `user_token` writable, `:1037` |
| 6 | `user` | yes, signer | `user` writable+signer, `:1038` |
| 7 | `system_program` | – | readonly, `:1039` |
| 8 | `token_program` | – | readonly, `:1053` |
| 9 | `creator_vault` | yes | writable, `:1054` |
| 10 | `event_authority` | – | readonly, `:1055` |
| 11 | `program` | – | program id readonly, `:1056` |
| 12 | `global_volume_accumulator` | – | readonly PDA `global_volume_accumulator`, `:1057-1060` |
| 13 | `user_volume_accumulator` | yes | writable PDA `user_volume_accumulator`+user, `:1061-1067` |
| 14 | `fee_config` | – | readonly `fee_config` PDA, `:1069` |
| 15 | `fee_program` | – | `pfeeUxB6…` readonly, `:1070` |

Discriminator constant `BUY_EXACT_SOL_IN_IX` at `lib.rs:63` equals the
IDL discriminator. Data: disc + `spendable_sol_in` + `min_tokens_out` +
two `OptionBool` bytes (`0,0`) at `lib.rs:1071-1077` → 26 bytes.

## `sell` — 14 accounts, discriminator `[51, 230, 133, 164, 1, 127, 131, 173]`

Args: `amount: u64`, `min_sol_output: u64`. Accounts 0–7 identical to
buy; then:

| # | IDL name | Writable | Local |
| --- | --- | --- | --- |
| 8 | `creator_vault` | yes | writable, `:1043` |
| 9 | `token_program` | – | readonly, `:1044` |
| 10 | `event_authority` | – | readonly, `:1045` |
| 11 | `program` | – | program id readonly, `:1046` |
| 12 | `fee_config` | – | readonly, `:1047` |
| 13 | `fee_program` | – | `pfeeUxB6…` readonly, `:1048` |

Discriminator constant `SELL_IX` at `lib.rs:64` equals the IDL
discriminator. Data: disc + `amount` + `min_sol_output`
(`lib.rs:1049-1051`) → 24 bytes. Note the sell order swaps
`creator_vault`/`token_program` relative to buy — local code matches
each branch separately.

## Verdict

AGREE on both instructions: account count, order, writable/signer
flags, discriminators, and argument layout all match the pinned IDL.
No production-logic change was made; tests now assert the full
ordered account vectors (previously only counts 16/14 and
discriminators were asserted at `lib.rs:1388` and `:1767`).
