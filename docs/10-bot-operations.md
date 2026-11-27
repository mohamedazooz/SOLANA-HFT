# Bot Operations Runbook

`apps/bot` is the only binary in the workspace. It wires the library crates to
real transports: one blocking JSON-RPC endpoint for account fetches, clock,
blockhash, simulation and (only when policy allows) submission. The binary
contains no protocol math, no risk policy, and no strategy logic.

## Build and run

```bash
cargo build --release -p bot
RUST_LOG=info ./target/release/bot --config config.json --poll-ms 400
```

Flags:

| Flag | Default | Meaning |
|---|---|---|
| `--config <PATH>` | built-in safe defaults | JSON configuration file |
| `--poll-ms <MS>` | `400` | sleep between engine cycles |
| `--once` | off | run exactly one cycle and exit |
| `--max-cycles <N>` | unbounded | stop after N cycles |
| `--max-consecutive-failures <N>` | `10` | engage the kill switch after N consecutive failing cycles |

`RUST_LOG` controls tracing (`info` default; `debug` adds per-cycle
"no profitable size" lines). `RUST_LOG=bot=debug,info` keeps dependencies
quiet.

## Configuration

Full schema in `crates/arb-config` (`serde(deny_unknown_fields)`, so typos are
rejected). Minimum viable read-only config:

```json
{
  "cluster": "mainnet-beta",
  "app_mode": "read-only",
  "rpc_http_url": "https://<your-rpc-endpoint>",
  "wallet_pubkey": "<wallet-base58>",
  "risk": {
    "max_notional_raw": 100000,
    "max_compute_unit_price": 100000,
    "max_slippage_bps": 50
  },
  "strategy": {
    "loan_mint_raw_per_lamport": [1, 1000],
    "loops": [
      {
        "flash_reserve": "<kamino-reserve-base58>",
        "loan_mint": "<mint-base58>",
        "pool_a": "<meteora-lb-pair-base58>",
        "pool_b": "<meteora-lb-pair-base58>"
      }
    ]
  }
}
```

Environment overrides (`RPC_HTTP_URL`, `APP_MODE`, `SOLANA_CLUSTER`,
`ENABLE_LIVE_SUBMIT`, `KEYPAIR_PATH`, `WALLET_PUBKEY`, ...) take precedence
over the file; see `.env.example`.

`wallet_pubkey` is required for `read-only` and `shadow` modes because
simulation exercises real token accounts. In `canary`/`production` the wallet
must equal the loaded keypair's pubkey; a mismatch is a config error.

## Cycle anatomy

Each cycle:
1. Fetch the clock sysvar (head slot, epoch) — before accounts, so account
   context slots are never older than the staleness head.
2. Fetch every tracked account at `confirmed`; apply into the account store
   with a monotonic per-round write version.
3. Per loop: bootstrap bundle → adapter key discovery → fetch any newly
   discovered required/optional accounts.
4. Derive the wallet's loan/mid associated token accounts (canonical ATA
   seeds under each mint's owning token program).
5. Fetch blockhash and block height once per cycle.
6. `engine.run_once`: coherent view → bounded sizing → risk gate →
   composition → sealing → simulation-first execution.

The tracked key set grows monotonically and never shrinks; discovery costs
disappear after the first successful cycle.

## Error classification

- **Soft errors** (transport failures, missing accounts, unprofitable
  rejections, risk rejections): logged, counted; N consecutive failing cycles
  engage the kill switch and the process exits `1`.
- **Fatal errors** (state uncertainty, fork regression): engage the kill
  switch and exit immediately. The store must be rebuilt; the process never
  self-heals from state-integrity failures.
- **Kill switch**: once engaged, no further cycles run and no transaction is
  ever composed or submitted.

## Modes (docs/09 ladder)

- `read-only`: feeds and quotes only; the executor path still simulates but
  never has signing material.
- `shadow`: adds full plan accounting; still zero submissions.
- `canary`: live submission with a loaded file keypair; require
  `ENABLE_LIVE_SUBMIT=true` and explicit caps in the config.
- `production`: gated by `docs/roadmap/production-gates.md`; do not enable
  before every gate passes.

Signer isolation: the keypair is loaded only when the landing policy is
`LiveSubmit`. In every other mode the process provably holds no signing
material.

## RPC endpoint notes

- Use a dedicated, rate-limited endpoint; the default public
  `api.mainnet-beta.com` throttles aggressively and will produce soft errors.
- URLs may embed provider API keys as query parameters; the bot never logs
  them (query strings are redacted at startup).
- Simulation uses `replace_recent_blockhash` with stub signatures; the sealed
  message is never modified. Submission uses `skip_preflight` and only happens
  after in-process simulation and the deterministic risk gate pass.

## Known scope limits (honest)

- Ingestion is polling-based JSON-RPC. The yellowstone-gRPC and WebSocket
  paths documented in docs/03 are specified but not wired into the binary.
- Submission targets the RPC send path only; Jito bundle / TPU submission is
  not implemented.
- One DEX adapter (Meteora DLMM) and one flash-loan source (Kamino kLend) are
  wired; additional adapters extend the same traits.
