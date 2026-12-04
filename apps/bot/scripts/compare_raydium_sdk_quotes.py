#!/usr/bin/env python3
"""Compare live Devnet quotes from Raydium SDK V2 and the SOLANA-HFT Rust adapter."""
import json
import sys
from pathlib import Path


def load(path: str) -> dict:
    with Path(path).open("r", encoding="utf-8") as stream:
        return json.load(stream)


def index_quotes(pool: dict) -> dict:
    return {
        (quote["direction"], quote["amountInRaw"]): quote
        for quote in pool.get("quotes", [])
    }


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: compare_raydium_sdk_quotes.py sdk.json rust.json", file=sys.stderr)
        return 2

    sdk = load(sys.argv[1])
    rust = load(sys.argv[2])
    sdk_pools = {pool["poolId"]: pool for pool in sdk.get("pools", [])}
    rust_pools = {pool["poolId"]: pool for pool in rust.get("pools", [])}
    failures = []
    matched_quotes = 0
    dynamic_fee_matches = 0
    skipped_quotes = 0
    pool_summaries = []
    # The Clock sysvar is sampled independently by each harness and changes
    # every slot; it is not pool state, so it must not be treated as drift.
    time_varying_accounts = {"SysvarC1ock11111111111111111111111111111111"}

    for pool_id, sdk_pool in sdk_pools.items():
        rust_pool = rust_pools.get(pool_id)
        if rust_pool is None:
            failures.append(f"{pool_id}: Rust harness did not return this pool")
            continue
        if sdk_pool.get("poolDataDigest") != rust_pool.get("poolDataDigest"):
            failures.append(
                f"{pool_id}: pool account changed between SDK and Rust snapshots "
                f"(SDK slot={sdk_pool.get('slot')}, Rust slot={rust_pool.get('slot')})"
            )
            continue

        sdk_digests = sdk_pool.get("accountDigests", {})
        rust_digests = rust_pool.get("accountDigests", {})
        common = (set(sdk_digests) & set(rust_digests)) - time_varying_accounts
        mismatched = [key for key in common if sdk_digests[key] != rust_digests[key]]
        if mismatched:
            failures.append(
                f"{pool_id}: {len(mismatched)} shared pool/tick-array account(s) changed "
                f"between SDK and Rust snapshots: {', '.join(sorted(mismatched)[:5])}"
            )
            continue

        sdk_quotes = index_quotes(sdk_pool)
        rust_quotes = index_quotes(rust_pool)
        pool_matches = 0
        dynamic = sdk_pool.get("dynamicFeeInfo")
        is_dynamic = bool(dynamic and int(dynamic.get("dynamicFeeControl", 0)) > 0)

        for key, sdk_quote in sdk_quotes.items():
            if sdk_quote.get("error") or sdk_quote.get("allTrade") is False:
                skipped_quotes += 1
                continue
            sdk_out = int(sdk_quote.get("amountOutRaw", "0"))
            if sdk_out <= 0:
                skipped_quotes += 1
                continue

            rust_quote = rust_quotes.get(key)
            if rust_quote is None or rust_quote.get("error"):
                failures.append(f"{pool_id} {key}: Rust quote missing/failed")
                continue
            rust_out = int(rust_quote["amountOutRaw"])
            sdk_fee = int(sdk_quote["feeRaw"])
            rust_fee = int(rust_quote["feeRaw"])
            out_diff = abs(sdk_out - rust_out)
            fee_diff = abs(sdk_fee - rust_fee)
            if out_diff > 1:
                failures.append(
                    f"{pool_id} {key}: amountOut differs SDK={sdk_out} Rust={rust_out} diff={out_diff}"
                )
                continue
            if fee_diff > 1:
                failures.append(
                    f"{pool_id} {key}: fee differs SDK={sdk_fee} Rust={rust_fee} diff={fee_diff}"
                )
                continue

            matched_quotes += 1
            pool_matches += 1
            if is_dynamic:
                dynamic_fee_matches += 1

        pool_summaries.append({
            "poolId": pool_id,
            "sdkSlot": sdk_pool.get("slot"),
            "rustSlot": rust_pool.get("slot"),
            "sharedAccountDigests": len(common),
            "matchedQuotes": pool_matches,
            "dynamicFeePool": is_dynamic,
            "sdkStateChangedDuringMeasurement": sdk_pool.get(
                "accountStateChangedDuringMeasurement", False
            ),
            "changedSdkAccounts": sdk_pool.get("changedAccountKeys", []),
        })

    if matched_quotes == 0:
        failures.append("no non-zero SDK quotes were eligible for differential comparison")
    if dynamic_fee_matches == 0:
        failures.append("no quote from a Dynamic Fee-enabled pool was compared")

    summary = {
        "result": "passed" if not failures else "failed",
        "sdkVersion": sdk.get("sdkVersion"),
        "matchedQuotes": matched_quotes,
        "dynamicFeeMatchedQuotes": dynamic_fee_matches,
        "skippedQuotes": skipped_quotes,
        "pools": pool_summaries,
        "failures": failures,
    }
    print(json.dumps(summary, indent=2))
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
