#!/usr/bin/env python3
"""Compare live Devnet quotes from Raydium SDK V2 and the SOLANA-HFT Rust adapter."""
import json
import sys
from pathlib import Path
from decimal import Decimal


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
    # Clock is intentionally sampled independently by the SDK and Rust
    # harnesses; it is time-varying and must not be treated as pool-state drift.
    matched_quotes = 0
    amount_out_matches = 0
    fee_matches = 0
    remaining_accounts_matches = 0
    tick_sequence_matches = 0
    dynamic_fee_matches = 0
    skipped_quotes = 0
    sdk_fee_wrapper_zero_quotes = 0
    execution_price_quotes = 0
    price_impact_quotes = 0
    next_initialized_tick_quotes = 0
    pool_summaries = []
    # The Clock sysvar is sampled independently by each harness and changes
    # every slot; it is not pool state, so it must not be treated as drift.
    time_varying_accounts = {"SysvarC1ock11111111111111111111111111111111"}

    for pool_id, sdk_pool in sdk_pools.items():
        rust_pool = rust_pools.get(pool_id)
        if rust_pool is None:
            failures.append(f"{pool_id}: Rust harness did not return this pool")
            continue
        for field in ("tickSpacing", "tickCurrent", "sqrtPriceX64"):
            if sdk_pool.get(field) != rust_pool.get(field):
                failures.append(
                    f"{pool_id}: {field} differs SDK={sdk_pool.get(field)} Rust={rust_pool.get(field)}"
                )
        if sdk_pool.get("poolDataDigest") != rust_pool.get("poolDataDigest"):
            failures.append(
                f"{pool_id}: pool account changed between SDK and Rust snapshots "
                f"(SDK slot={sdk_pool.get('slot')}, Rust slot={rust_pool.get('slot')})"
            )
            continue

        sdk_extension = sdk_pool.get("extensionPda")
        sdk_extension_present = sdk_pool.get("accountDigests", {}).get(sdk_extension) is not None
        rust_extension_accounts = {
            quote.get("extensionAccount")
            for quote in rust_pool.get("quotes", [])
            if quote.get("extensionAccount")
        }
        if sdk_extension_present and rust_extension_accounts and rust_extension_accounts != {sdk_extension}:
            failures.append(f"{pool_id}: Rust extension fixed account does not match SDK PDA")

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

        if sdk_pool.get("slot") != rust_pool.get("slot"):
            failures.append("shared snapshot slot differs for " + pool_id)
            continue
        if sdk_pool.get("sharedSnapshot", {}).get("slot") != sdk_pool.get("slot"):
            failures.append("SDK shared snapshot metadata slot mismatch for " + pool_id)
            continue
        sdk_quotes = index_quotes(sdk_pool)
        rust_quotes = index_quotes(rust_pool)
        pool_matches = 0
        dynamic = sdk_pool.get("dynamicFeeInfo")
        is_dynamic = bool(dynamic and int(dynamic.get("dynamicFeeControl", 0)) > 0)

        for key, sdk_quote in sdk_quotes.items():
            if int(sdk_quote.get("feeRaw", "0")) > 0 and sdk_quote.get("sdkFormattedFeeRaw") == "0":
                sdk_fee_wrapper_zero_quotes += 1
            if sdk_quote.get("executionPriceQ64") is not None:
                execution_price_quotes += 1
            if sdk_quote.get("priceImpactBps") is not None:
                price_impact_quotes += 1
            if sdk_quote.get("nextInitializedTick") is not None:
                next_initialized_tick_quotes += 1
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
            amount_out_matches += 1

            quote_ok = True
            if fee_diff > 1:
                failures.append(
                    f"{pool_id} {key}: fee differs SDK={sdk_fee} Rust={rust_fee} diff={fee_diff}"
                )
                quote_ok = False
            else:
                fee_matches += 1

            sdk_remaining = sdk_quote.get("remainingAccounts", [])
            rust_remaining = rust_quote.get("remainingAccounts", [])
            # SDK V2 deliberately appends extra TickArrays for swap execution.
            # Rust may quote with the exact subset it traversed; require that
            # subset to appear in SDK's walk order, not an identical list size.
            def is_ordered_subsequence(needles, haystack):
                it = iter(haystack)
                return all(any(candidate == needle for candidate in it) for needle in needles)

            if not is_ordered_subsequence(rust_remaining, sdk_remaining):
                failures.append(
                    f"{pool_id} {key}: Rust TickArrays are not an ordered subset of SDK accounts "
                    f"SDK={sdk_remaining} Rust={rust_remaining}"
                )
                quote_ok = False
            else:
                remaining_accounts_matches += 1

            sdk_sequence = [entry.get("address") for entry in sdk_quote.get("tickArraySequence", [])]
            rust_sequence = [entry.get("address") for entry in rust_quote.get("tickArraySequence", [])]
            if not is_ordered_subsequence(rust_sequence, sdk_sequence):
                failures.append(
                    f"{pool_id} {key}: Rust TickArray sequence is not an ordered subset of SDK "
                    f"SDK={sdk_sequence} Rust={rust_sequence}"
                )
                quote_ok = False
            else:
                tick_sequence_matches += 1

            sdk_exec = sdk_quote.get("executionPriceQ64")
            rust_exec = rust_quote.get("executionPriceQ64")
            if sdk_exec is not None and rust_exec is not None and abs(int(sdk_exec) - int(rust_exec)) > 1:
                failures.append("executionPriceQ64 differs for " + pool_id + " " + str(key))
                quote_ok = False
            sdk_impact = sdk_quote.get("priceImpactBps")
            rust_impact = rust_quote.get("priceImpactBps")
            if sdk_impact is not None and rust_impact is not None and abs(int(Decimal(str(sdk_impact))) - int(rust_impact)) > 3:
                failures.append("priceImpactBps differs for " + pool_id + " " + str(key))
                quote_ok = False
            sdk_next = sdk_quote.get("nextInitializedTick")
            rust_next = rust_quote.get("nextInitializedTick")
            if sdk_next != rust_next and (sdk_next is not None or rust_next is not None):
                failures.append("next initialized tick differs for " + pool_id + " " + str(key))
                quote_ok = False

            if quote_ok:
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
        "amountOutMatches": amount_out_matches,
        "feeMatches": fee_matches,
        "sdkFeeWrapperZeroQuotes": sdk_fee_wrapper_zero_quotes,
        "feeExtractionMethod": "PoolUtils.computeAmountOut().fee (raw BN)",
        "executionPriceQuotesAvailable": execution_price_quotes,
        "priceImpactQuotesAvailable": price_impact_quotes,
        "nextInitializedTickQuotesAvailable": next_initialized_tick_quotes,
        "sharedSlotMatches": all(p.get("sdkSlot") == p.get("rustSlot") for p in pool_summaries),
        "remainingAccountsMatches": remaining_accounts_matches,
        "tickArraySequenceMatches": tick_sequence_matches,
        "dynamicFeeMatchedQuotes": dynamic_fee_matches,
        "skippedQuotes": skipped_quotes,
        "pools": pool_summaries,
        "failures": failures,
    }
    print(json.dumps(summary, indent=2))
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
