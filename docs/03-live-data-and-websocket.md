# Live Account Data and WebSocket Recovery

## Discovery and bounded subscriptions

Discover candidate pools through the official Meteora DLMM Data API/indexer or
on-chain program-account discovery. Treat indexer output as a candidate list
only; verify pool and referenced accounts on-chain.

For each active route, maintain a bounded working set of:
- Meteora LbPair and directional BinArrays needed by the candidate size
- reserve X/Y token accounts
- bitmap extension when present
- mint accounts needed for Token-2022 extension parsing
- Kamino reserve and other accounts required by the flash-loan adapter
- comparison DEX pool accounts and accounts returned by adapter key discovery

Do not subscribe to every BinArray globally. Expand the set directionally when
the quote engine discovers additional required accounts.

## Live transport

The live transport is Solana JSON-RPC PubSub over WebSocket only:

- One solana_client::nonblocking::pubsub_client::PubsubClient is used per
  active provider endpoint. Its connection multiplexes the account and slot
  subscriptions; the bot does not open one TCP/WebSocket connection per account.
- Each tracked account uses accountSubscribe with base64 account data and
  confirmed commitment. Raw bytes are decoded before entering the account
  store. Protocol adapters never own RPC or WebSocket clients.
- slotSubscribe is kept on the same socket as a liveness signal. The socket
  worker also treats stream termination, subscription errors and bounded-queue
  overflow as feed failure.
- JSON-RPC account notifications carry the context slot but do not expose the
  Geyser write-version field. The local monotonic write sequence is only an
  arrival-order tie-breaker; it is not an on-chain write version.
- Use WS_URL as the primary endpoint and WS_FALLBACK_URLS as a
  comma-separated ordered list of backup WebSocket endpoints. Query strings
  are redacted from logs.

The native PubSub interface is best-effort, not a durable event log. A fresh
socket has no cursor from which missed notifications can be replayed. The
implementation therefore does not infer that reconnecting alone restored
state.

## Disconnect, failover and recovery contract

1. On socket loss, subscription failure or queue overflow, the worker flips its
   health flag immediately and emits Disconnected. The bot marks the account
   store uncertain and will not quote, compose or submit from it.
2. The worker rotates to the next configured endpoint with bounded exponential
   backoff. If it connects, it restores the retained account subscriptions and
   slotSubscribe before emitting Connected.
3. The bot fetches every retained account in one or more confirmed HTTP
   getMultipleAccounts snapshots. Missing tracked accounts make recovery fail closed.
4. The store is atomically replaced with the recovered snapshots. Only after
   that succeeds is the live-feed freshness mode re-enabled and engine
   evaluation resumed.
5. Newly discovered accounts are fetched once through HTTP, then subscribed
   before the new keys are added to the retained working set.

While a live feed is healthy, an unchanged account remains valid even when its
last write slot is older than the latest pool update: no account notification
means the account did not change on that continuously subscribed feed.
Slot-age and slot-spread rejections remain active during bootstrap/recovery;
they are relaxed only while the WebSocket session is healthy. Every detected
gap disables that mode and requires a full resnapshot.

## HTTP responsibilities

HTTP JSON-RPC remains available outside the account-update hot path for:
- initial snapshots and recovery after a feed gap
- newly discovered account hydration
- clock, latest blockhash and block height
- final transaction simulation
- transaction submission and confirmation/reconciliation

The account snapshot/recovery path uses an ordered HTTP provider registry:
Bootstrap and recovery fetch the Clock context plus account set as one provider
bundle: a provider is accepted only if both calls succeed, otherwise the entire
bundle fails over. Account values from different providers are never combined
with one another or with a Clock context selected from another provider.
`RPC_HTTP_URL` (or `SOLANA_RPC_PRIMARY`) is first, followed by
`RPC_HTTP_FALLBACK_URLS` / `SOLANA_RPC_FALLBACK_1..8`. Each individual
`getMultipleAccounts` request is served in full by one provider; results from
different providers are never merged into a synthetic snapshot. Transport
failures cool down that endpoint and fail over to the next healthy provider.
Provider IDs and logs use the host only; endpoint query credentials are redacted.

`WS_URL` / `SOLANA_WS_PRIMARY` and ordered WS fallbacks configure only the
PubSub feed. A product-specific event socket (for example a launch/PumpPortal
feed) is not a Solana JSON-RPC PubSub endpoint and must not be placed in
`WS_FALLBACK_URLS`.

The configured primary HTTP RPC remains the execution endpoint for blockhash,
simulation and submit calls. This deliberately avoids silently switching
providers between simulation and transaction submission; account-read
failover does not change the signing/submission path.

The bot no longer polls every tracked account on every engine cycle. A live
account notification updates the canonical store and wakes the engine; HTTP
account reads happen only for bootstrap, recovery and newly discovered keys.

## Correctness limits

- confirmed is the initial commitment because this strategy consumes
  multi-account state and must avoid processing reversible processed updates.
  A provider disconnect or delivery gap invalidates the whole local view.
- Slot heartbeats prove that the PubSub connection is still producing slot
  events; they do not provide per-account replay or a cryptographic proof that
  no individual notification was omitted by a provider.
- Providers can impose account-subscription and connection quotas. Keep the
  working set bounded, measure queue depth/latency and fail closed on
  backpressure.
- Do not run live submission based only on this transport implementation.
  Feed reconnect/fork soak, provider behavior verification and all other
  production gates must pass first.
