# Solana HFT — Connection and transport validation

**Checked:** 2026-11-30 15:51 Africa/Cairo
**Repository:** `mohamedazooz/SOLANA-HFT`
**Method:** Read-only JSON-RPC requests, WebSocket `slotSubscribe`, and Jito `getTipAccounts`. No transaction was signed, submitted, or broadcast.

> Endpoint query strings, API keys, wallet secrets, and DBI credentials are intentionally omitted. This report records observed results at the time of testing, not a continuing availability guarantee.

## HTTP JSON-RPC

The probe called `getVersion` and `getSlot(commitment=confirmed)`. It then called `getMultipleAccounts` for the Clock Sysvar, checking one returned value, non-null account data, and the RPC context slot.

| Provider | Result | Observed details |
|---|---|---|
| Alchemy | Rate limited | HTTP 429 in both probe rounds; the account snapshot method was not reached. |
| Helius | Intermittent | First probe: HTTP 200, Solana core 4.4.2, `getSlot=475783865`, 812 ms. Second probe: HTTP 429 before `getMultipleAccounts`. Treat as rate-limited at the later check. |
| Solami | Rate limited | HTTP 429 in both probe rounds; the account snapshot method was not reached. |
| Nodit | PASS | HTTP 200; Solana core 4.4.2; `getSlot=475785205`; Clock Sysvar present; one result for one requested key; account context slot 475785209; 2,900 ms. |
| Shyft | PASS | HTTP 200; Solana core 4.4.1; `getSlot=475785214`; Clock Sysvar present; one result for one requested key; account context slot 475785215; 873 ms. |

The observed 429s are provider-side rate-limit responses, not proof that the endpoints are permanently unavailable. A successful first Helius probe followed by a 429 shows why availability must be evaluated on each request.

## WebSocket PubSub

Each probe opened a WebSocket, requested `slotSubscribe`, and waited for both the subscription acknowledgement and a `slotNotification`.

| Provider | Result | Observed latency |
|---|---|---:|
| Helius | Pass — acknowledgement and slot notification received | 670–738 ms |
| PublicNode | Pass — acknowledgement and slot notification received | 341–487 ms |
| Alchemy | Connection failed from this host during the probe | Not available |
| Solami | Connection failed from this host during the probe | Not available |

The PumpPortal product-event socket present in the operator file was deliberately not tested as a Solana JSON-RPC PubSub endpoint and is excluded from the Solana WebSocket failover aliases.

## Jito

- Endpoint tested: the configured Frankfurt Block Engine host.
- Read-only method: `getTipAccounts`.
- Result: success; 8 tip accounts returned; 404 ms.
- No `sendBundle` request was made to Jito. No real bundle, signed transaction, or on-chain action was sent.
- BAM DBI `sendBundle` transport is covered by the repository's local mock-server unit test; live allowlisting, authentication, leader routing, landing, and status reconciliation remain unverified.

## Code and test status

The current patch wires the existing `ProviderRegistry` into bootstrap/recovery/new-account HTTP reads while leaving the WebSocket notification path independent. The primary HTTP provider remains the endpoint for blockhash, simulation, and submission; this avoids switching provider between simulation and send. The account response cardinality is checked before keys are mapped.

Local checks on the Windows development host:

| Check | Result |
|---|---|
| `cargo fmt --all -- --check` | Pass |
| `git diff --check` | Pass |
| `cargo test -p arb-config --locked` | Pass — 12 tests |
| `cargo test -p arb-provider --locked` | Pass — 4 tests, including same-provider Clock + account snapshot failover |
| WebSocket URL-redaction unit test | Added; awaits Linux CI because `arb-ingestion` pulls the Windows OpenSSL build prerequisite |
| Jito URL-redaction unit test | Added; awaits Linux CI because `arb-executor` pulls the Windows OpenSSL build prerequisite |
| `cargo check -p bot --locked` | Blocked before project compilation: Git for Windows Perl lacks `Locale::Maketext::Simple`, and no OpenSSL development installation is configured |
| `cargo test -p arb-executor --locked` | Blocked by the same local Perl/OpenSSL prerequisite; GitHub Actions must verify executor tests on Linux |

Provider failover now retries Clock and account hydration as one provider bundle, and the regression test confirms that a failing account read never returns Clock from the failed primary plus accounts from a backup. The local machine limitation is environmental and is not evidence that the bot binary compiles. The pull request CI is required before considering the change validated. `cargo test -p arb-ingestion --locked` hit the same missing Perl module before tests ran.

## Safety and remaining gates

- No private key was loaded or used by the probes.
- No on-chain transaction was signed, simulated, submitted, or broadcast by the endpoint test.
- HTTP provider failover is for bootstrap, recovery, and hydration only; it does not run in the WebSocket event callback.
- The provider tests do not replace a fault-injection test against the live `FailoverRpcFetcher` in the bot binary.
- Standard Solana JSON-RPC PubSub provides account context slot but not Geyser `write_version`; the local sequence remains an arrival-order tie-breaker, not an on-chain provenance field.
- Live Jito BAM DBI allowlisting and live landing/status reconciliation remain separate production gates.

