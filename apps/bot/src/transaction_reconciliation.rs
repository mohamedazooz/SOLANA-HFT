//! Finalized transaction reconciliation. All monetary values remain integer raw units.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalletTokenDelta {
    pub mint: String,
    pub token_program: String,
    pub delta_raw: i128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciledTransaction {
    pub signature: String,
    pub slot: u64,
    pub block_time_ms: u64,
    /// Net loan-mint movement across all wallet-owned token accounts.
    pub loan_token_delta_raw: i128,
    /// Net wallet-owned token deltas grouped by mint and token program.
    /// This is observed balance movement, not protocol fee attribution.
    pub wallet_token_deltas: Vec<WalletTokenDelta>,
    pub meta_fee_lamports: u64,
    pub base_fee_lamports: Option<u64>,
    pub priority_fee_lamports: Option<u64>,
    pub compute_unit_limit: Option<u64>,
    pub compute_units_consumed: Option<u64>,
    pub cost_units: Option<u64>,
    pub tip_lamports: u64,
    pub ata_rent_delta_lamports: i128,
    pub realized_pnl_lamports: i64,
    pub execution_succeeded: bool,
}

fn err(message: impl Into<String>) -> String {
    message.into()
}
fn parse_u64(v: &Value, field: &str) -> Result<u64, String> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| err(format!("missing/invalid {field}")))
}
fn account_key(v: &Value) -> Option<&str> {
    v.as_str()
        .or_else(|| v.get("pubkey").and_then(Value::as_str))
}
fn token_amount(
    list: &Value,
    index: usize,
    mint: &str,
    owner: &str,
) -> Result<Option<(u64, String)>, String> {
    let Some(entries) = list.as_array() else {
        return Err("token balance metadata is not an array".into());
    };
    let mut matched: Option<(u64, String)> = None;
    for item in entries {
        if item.get("accountIndex").and_then(Value::as_u64) == Some(index as u64)
            && item.get("mint").and_then(Value::as_str) == Some(mint)
            && item.get("owner").and_then(Value::as_str) == Some(owner)
        {
            let amount = item
                .get("uiTokenAmount")
                .and_then(|x| x.get("amount"))
                .ok_or_else(|| err("token balance missing raw amount"))?;
            let raw = parse_u64(amount, "token raw amount")?;
            let program = item
                .get("programId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if program.is_empty() {
                return Err("token balance is missing its token program id".into());
            }
            if matched.is_some() {
                return Err(
                    "duplicate token balance entries for the same account/mint/owner".into(),
                );
            }
            matched = Some((raw, program));
        }
    }
    Ok(matched)
}
fn wallet_token_balances(
    list: &Value,
    wallet: &str,
    account_key_count: usize,
) -> Result<BTreeMap<usize, (String, String, u64)>, String> {
    let entries = list
        .as_array()
        .ok_or_else(|| err("token balance metadata is not an array"))?;
    let mut balances = BTreeMap::new();
    for item in entries {
        if item.get("owner").and_then(Value::as_str) != Some(wallet) {
            continue;
        }
        let index = item
            .get("accountIndex")
            .and_then(Value::as_u64)
            .ok_or_else(|| err("wallet token balance accountIndex missing/invalid"))?;
        let index = usize::try_from(index)
            .map_err(|_| err("wallet token balance accountIndex overflow"))?;
        if index >= account_key_count {
            return Err(
                "wallet token balance accountIndex exceeds transaction account keys".into(),
            );
        }
        let mint = item
            .get("mint")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| err("wallet token balance mint missing"))?
            .to_owned();
        let token_program = item
            .get("programId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| err("wallet token balance token program id missing"))?
            .to_owned();
        let amount = item
            .get("uiTokenAmount")
            .and_then(|value| value.get("amount"))
            .ok_or_else(|| err("wallet token balance raw amount missing"))?;
        let raw = parse_u64(amount, "wallet token raw amount")?;
        if balances.insert(index, (mint, token_program, raw)).is_some() {
            return Err(
                "duplicate wallet token balance entries for one transaction account".into(),
            );
        }
    }
    Ok(balances)
}

/// Computes actual wallet-wide token changes. An account present on only one
/// side is treated as a create/close with a zero balance on the missing side.
/// Balances are aggregated by mint and token program, never by UI amount.
fn reconcile_wallet_token_deltas(
    pre_tokens: &Value,
    post_tokens: &Value,
    wallet: &str,
    account_key_count: usize,
) -> Result<Vec<WalletTokenDelta>, String> {
    let before = wallet_token_balances(pre_tokens, wallet, account_key_count)?;
    let after = wallet_token_balances(post_tokens, wallet, account_key_count)?;
    let indexes: BTreeSet<usize> = before.keys().chain(after.keys()).copied().collect();
    let mut totals = BTreeMap::<(String, String), i128>::new();
    for index in indexes {
        let before_entry = before.get(&index);
        let after_entry = after.get(&index);
        if let (Some(before_entry), Some(after_entry)) = (before_entry, after_entry) {
            if before_entry.0 != after_entry.0 || before_entry.1 != after_entry.1 {
                return Err(
                    "wallet token account mint/program changed across transaction metadata".into(),
                );
            }
        }
        let (mint, token_program) = after_entry
            .or(before_entry)
            .map(|entry| (entry.0.clone(), entry.1.clone()))
            .ok_or("wallet token balance union contained an empty account")?;
        let before_raw = before_entry.map(|entry| entry.2).unwrap_or(0);
        let after_raw = after_entry.map(|entry| entry.2).unwrap_or(0);
        let total = totals.entry((mint, token_program)).or_insert(0);
        *total = total
            .checked_add(signed_delta(after_raw, before_raw))
            .ok_or("wallet token delta aggregation overflow")?;
    }
    Ok(totals
        .into_iter()
        .filter_map(|((mint, token_program), delta_raw)| {
            (delta_raw != 0).then_some(WalletTokenDelta {
                mint,
                token_program,
                delta_raw,
            })
        })
        .collect())
}

fn signed_delta(after: u64, before: u64) -> i128 {
    i128::from(after) - i128::from(before)
}

const WSOL_MINT_STR: &str = "So11111111111111111111111111111111111111112";

/// Validates finalized transaction identity, derives spendable loan-token delta,
/// attributes fee/tip and proves the fee-payer lamport delta is fully explained
/// by fee + configured Jito tip + wallet-owned token-account rent movements.
pub fn reconcile_finalized_transaction(
    tx: &Value,
    expected_signature: &str,
    wallet: &str,
    loan_ata: &str,
    loan_mint: &str,
    raw_per_lamport: (u64, u64),
    tip_accounts: &[String],
) -> Result<ReconciledTransaction, String> {
    let result = tx.get("result").filter(|v| !v.is_null()).unwrap_or(tx);
    let meta = result
        .get("meta")
        .ok_or_else(|| err("getTransaction meta is null/missing"))?;
    let execution_succeeded = meta.get("err").is_some_and(Value::is_null);
    if meta.get("err").is_none() {
        return Err("finalized transaction meta.err missing".into());
    }
    let signatures = result
        .get("transaction")
        .and_then(|t| t.get("signatures"))
        .and_then(Value::as_array)
        .ok_or_else(|| err("transaction signatures missing"))?;
    if !signatures
        .iter()
        .any(|s| s.as_str() == Some(expected_signature))
    {
        return Err("finalized transaction signature does not match submitted signature".into());
    }
    let message = result
        .get("transaction")
        .and_then(|t| t.get("message"))
        .ok_or_else(|| err("transaction message missing"))?;
    let keys = message
        .get("accountKeys")
        .and_then(Value::as_array)
        .ok_or_else(|| err("message accountKeys missing"))?;
    let mut key_strings: Vec<&str> = keys
        .iter()
        .map(|v| account_key(v).ok_or_else(|| err("invalid account key")))
        .collect::<Result<_, _>>()?;
    if let Some(loaded) = meta.get("loadedAddresses").and_then(Value::as_object) {
        for bucket in ["writable", "readonly"] {
            if let Some(arr) = loaded.get(bucket).and_then(Value::as_array) {
                for entry in arr {
                    key_strings.push(
                        entry
                            .as_str()
                            .ok_or_else(|| err("invalid loadedAddresses entry"))?,
                    );
                }
            }
        }
    }
    let wallet_index = key_strings
        .iter()
        .position(|k| *k == wallet)
        .ok_or_else(|| err("wallet is not a transaction account"))?;
    if wallet_index != 0 {
        return Err("wallet is not the fee payer at account index zero".into());
    }
    let pre_balances = meta
        .get("preBalances")
        .and_then(Value::as_array)
        .ok_or_else(|| err("preBalances missing"))?;
    let post_balances = meta
        .get("postBalances")
        .and_then(Value::as_array)
        .ok_or_else(|| err("postBalances missing"))?;
    if pre_balances.len() != key_strings.len() || post_balances.len() != key_strings.len() {
        return Err(
            "pre/post lamport balance arrays do not match transaction account-key count".into(),
        );
    }
    let pre_wallet = parse_u64(
        pre_balances
            .get(wallet_index)
            .ok_or("wallet preBalance index missing")?,
        "wallet preBalance",
    )?;
    let post_wallet = parse_u64(
        post_balances
            .get(wallet_index)
            .ok_or("wallet postBalance index missing")?,
        "wallet postBalance",
    )?;
    let fee = parse_u64(meta.get("fee").ok_or("meta.fee missing")?, "meta.fee")?;
    let transaction_config = message.get("transactionConfig");
    // Transaction v1 reports the total priority fee in the message config;
    // meta.fee is the charged base + priority total.
    let priority_fee_lamports = transaction_config
        .and_then(|config| config.get("priorityFee"))
        .map(|value| {
            if value.is_null() {
                Ok(0)
            } else {
                parse_u64(value, "message.transactionConfig.priorityFee")
            }
        })
        .transpose()?;
    let base_fee_lamports = priority_fee_lamports
        .map(|priority| {
            fee.checked_sub(priority)
                .ok_or_else(|| err("priority fee exceeds charged meta.fee"))
        })
        .transpose()?;
    let compute_unit_limit = transaction_config
        .and_then(|config| config.get("computeUnitLimit"))
        .filter(|value| !value.is_null())
        .map(|value| parse_u64(value, "message.transactionConfig.computeUnitLimit"))
        .transpose()?;
    let compute_units_consumed = meta
        .get("computeUnitsConsumed")
        .filter(|value| !value.is_null())
        .map(|value| parse_u64(value, "meta.computeUnitsConsumed"))
        .transpose()?;
    let cost_units = meta
        .get("costUnits")
        .filter(|value| !value.is_null())
        .map(|value| parse_u64(value, "meta.costUnits"))
        .transpose()?;
    if !execution_succeeded {
        if pre_balances.len() != post_balances.len() {
            return Err("failed transaction balance arrays have different lengths".into());
        }
        for index in 0..pre_balances.len() {
            if index == wallet_index {
                continue;
            }
            let before = parse_u64(&pre_balances[index], "preBalance")?;
            let after = parse_u64(&post_balances[index], "postBalance")?;
            if before != after {
                return Err("failed transaction changed a non-fee-payer lamport balance".into());
            }
        }
        if signed_delta(post_wallet, pre_wallet) != -i128::from(fee) {
            return Err("failed transaction fee-payer delta does not equal meta.fee".into());
        }
        let slot = parse_u64(
            result.get("slot").ok_or("transaction slot missing")?,
            "slot",
        )?;
        let block_time = parse_u64(
            result
                .get("blockTime")
                .ok_or("transaction blockTime missing")?,
            "blockTime",
        )?;
        let block_time_ms = block_time.checked_mul(1_000).ok_or("blockTime overflow")?;
        let fee_i64 = i64::try_from(fee).map_err(|_| "transaction fee exceeds i64")?;
        return Ok(ReconciledTransaction {
            signature: expected_signature.to_string(),
            slot,
            block_time_ms,
            loan_token_delta_raw: 0,
            wallet_token_deltas: Vec::new(),
            meta_fee_lamports: fee,
            base_fee_lamports,
            priority_fee_lamports,
            compute_unit_limit,
            compute_units_consumed,
            cost_units,
            tip_lamports: 0,
            ata_rent_delta_lamports: 0,
            realized_pnl_lamports: -fee_i64,
            execution_succeeded: false,
        });
    }
    let loan_index = key_strings
        .iter()
        .position(|k| *k == loan_ata)
        .ok_or_else(|| err("loan ATA is not a transaction account"))?;
    let pre_tokens = meta
        .get("preTokenBalances")
        .ok_or("preTokenBalances missing")?;
    let post_tokens = meta
        .get("postTokenBalances")
        .ok_or("postTokenBalances missing")?;
    let before = token_amount(pre_tokens, loan_index, loan_mint, wallet)?;
    let after = token_amount(post_tokens, loan_index, loan_mint, wallet)?
        .ok_or("post transaction loan ATA token balance missing")?;
    if let Some((_, program)) = &before {
        if program != &after.1 {
            return Err("loan ATA token program changed during transaction".into());
        }
    }
    let wallet_token_deltas =
        reconcile_wallet_token_deltas(pre_tokens, post_tokens, wallet, key_strings.len())?;
    let loan_mint_deltas: Vec<i128> = wallet_token_deltas
        .iter()
        .filter(|delta| delta.mint == loan_mint)
        .map(|delta| delta.delta_raw)
        .collect();
    if loan_mint_deltas.len() > 1 {
        return Err(
            "loan mint is associated with multiple token programs in wallet balances".into(),
        );
    }
    let token_delta = loan_mint_deltas.first().copied().unwrap_or(0);

    // Account for every wallet-owned token account's lamport delta (e.g. ATA rent).
    let mut token_account_indexes = BTreeSet::new();
    for list in [pre_tokens, post_tokens] {
        let entries = list.as_array().ok_or("token balance list malformed")?;
        for item in entries {
            if item.get("owner").and_then(Value::as_str) == Some(wallet) {
                if let Some(index) = item.get("accountIndex").and_then(Value::as_u64) {
                    token_account_indexes.insert(
                        usize::try_from(index).map_err(|_| "token account index overflow")?,
                    );
                }
            }
        }
    }
    if !token_account_indexes.contains(&loan_index) {
        return Err("loan ATA absent from wallet-owned token account set".into());
    }
    let mut token_account_lamport_delta = 0i128;
    for index in token_account_indexes {
        let pre = parse_u64(
            pre_balances
                .get(index)
                .ok_or("token account preBalance index missing")?,
            "token account preBalance",
        )?;
        let post = parse_u64(
            post_balances
                .get(index)
                .ok_or("token account postBalance index missing")?,
            "token account postBalance",
        )?;
        token_account_lamport_delta = token_account_lamport_delta
            .checked_add(signed_delta(post, pre))
            .ok_or("token account lamport delta overflow")?;
    }
    if loan_mint == WSOL_MINT_STR {
        // WSOL token balances are backed 1:1 by lamports inside the WSOL ATA, so
        // exclude the loan token delta when reconciling wallet-owned ATA rent.
        token_account_lamport_delta = token_account_lamport_delta
            .checked_sub(token_delta)
            .ok_or("wsol token account lamport delta adjustment overflow")?;
    }

    let mut tip_lamports = 0u64;
    let mut tip_by_index = std::collections::BTreeMap::<usize, u64>::new();
    let tip_set: BTreeSet<&str> = tip_accounts.iter().map(String::as_str).collect();
    let mut instructions: Vec<&Value> = Vec::new();
    if let Some(top) = message.get("instructions").and_then(Value::as_array) {
        instructions.extend(top.iter());
    }
    if let Some(inner) = meta.get("innerInstructions").and_then(Value::as_array) {
        for group in inner {
            if let Some(items) = group.get("instructions").and_then(Value::as_array) {
                instructions.extend(items.iter());
            }
        }
    }
    for ix in instructions {
        let parsed = ix.get("parsed");
        let is_system = ix.get("program").and_then(Value::as_str) == Some("system")
            || ix.get("programId").and_then(Value::as_str)
                == Some("11111111111111111111111111111111");
        if !is_system
            || parsed.and_then(|p| p.get("type")).and_then(Value::as_str) != Some("transfer")
        {
            continue;
        }
        let info = parsed
            .and_then(|p| p.get("info"))
            .ok_or("parsed system transfer missing info")?;
        if info.get("source").and_then(Value::as_str) == Some(wallet) {
            let destination = info
                .get("destination")
                .and_then(Value::as_str)
                .ok_or("system transfer destination missing")?;
            if !tip_set.contains(destination) {
                continue;
            }
            let amount = parse_u64(
                info.get("lamports")
                    .ok_or("system transfer lamports missing")?,
                "tip lamports",
            )?;
            tip_lamports = tip_lamports.checked_add(amount).ok_or("tip sum overflow")?;
            let destination_index = key_strings
                .iter()
                .position(|key| *key == destination)
                .ok_or("configured tip destination missing from transaction account keys")?;
            let current = tip_by_index.get(&destination_index).copied().unwrap_or(0);
            tip_by_index.insert(
                destination_index,
                current
                    .checked_add(amount)
                    .ok_or("per-account tip sum overflow")?,
            );
        }
    }
    for (index, expected_tip) in &tip_by_index {
        let before = parse_u64(
            pre_balances
                .get(*index)
                .ok_or("tip account preBalance index missing")?,
            "tip preBalance",
        )?;
        let after = parse_u64(
            post_balances
                .get(*index)
                .ok_or("tip account postBalance index missing")?,
            "tip postBalance",
        )?;
        if signed_delta(after, before) != i128::from(*expected_tip) {
            return Err(
                "Jito tip account balance delta does not match parsed transfer instruction".into(),
            );
        }
    }
    let wallet_delta = signed_delta(post_wallet, pre_wallet);
    let explained = wallet_delta
        .checked_add(i128::from(fee))
        .and_then(|v| v.checked_add(i128::from(tip_lamports)))
        .and_then(|v| v.checked_add(token_account_lamport_delta))
        .ok_or("wallet lamport reconciliation overflow")?;
    if explained != 0 {
        return Err(format!(
            "unexplained wallet lamport movement: residual {explained} lamports"
        ));
    }
    let (num, den) = raw_per_lamport;
    if num == 0 || den == 0 {
        return Err("invalid raw_per_lamport valuation".into());
    }
    let numerator = token_delta
        .unsigned_abs()
        .checked_mul(u128::from(den))
        .ok_or("PnL valuation overflow")?;
    let divisor = u128::from(num);
    // Round profits down and losses away from zero so rounding can never
    // overstate profit or understate a realized loss.
    let magnitude = if token_delta < 0 {
        numerator
            .checked_add(divisor - 1)
            .ok_or("negative PnL ceiling overflow")?
            / divisor
    } else {
        numerator / divisor
    };
    let magnitude = i64::try_from(magnitude).map_err(|_| "realized PnL exceeds i64")?;
    let token_pnl = if token_delta < 0 {
        magnitude
            .checked_neg()
            .ok_or("realized PnL magnitude neg overflow")?
    } else {
        magnitude
    };
    let realized = i128::from(token_pnl)
        .checked_sub(i128::from(fee))
        .and_then(|v| v.checked_sub(i128::from(tip_lamports)))
        .ok_or("net realized PnL overflow")?;
    let realized = i64::try_from(realized).map_err(|_| "net realized PnL exceeds i64")?;
    let slot = parse_u64(
        result.get("slot").ok_or("transaction slot missing")?,
        "slot",
    )?;
    let block_time = parse_u64(
        result
            .get("blockTime")
            .ok_or("transaction blockTime missing")?,
        "blockTime",
    )?;
    let block_time_ms = block_time.checked_mul(1_000).ok_or("blockTime overflow")?;
    Ok(ReconciledTransaction {
        signature: expected_signature.to_string(),
        slot,
        block_time_ms,
        loan_token_delta_raw: token_delta,
        wallet_token_deltas,
        meta_fee_lamports: fee,
        base_fee_lamports,
        priority_fee_lamports,
        compute_unit_limit,
        compute_units_consumed,
        cost_units,
        tip_lamports,
        ata_rent_delta_lamports: token_account_lamport_delta,
        realized_pnl_lamports: realized,
        execution_succeeded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn aggregates_wallet_token_deltas_across_atas_and_account_lifecycle() {
        let tx = json!({
            "slot": 5,
            "blockTime": 6,
            "meta": {
                "err": null,
                "fee": 5_000,
                "preBalances": [100_000, 2_039_280, 2_039_280, 2_039_280, 2_039_280, 0],
                "postBalances": [95_000, 2_039_280, 2_039_280, 2_039_280, 0, 2_039_280],
                "preTokenBalances": [
                    {"accountIndex": 1, "mint": "loan-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "100"}},
                    {"accountIndex": 2, "mint": "loan-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "40"}},
                    {"accountIndex": 3, "mint": "mid-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "500"}},
                    {"accountIndex": 4, "mint": "dust-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "30"}}
                ],
                "postTokenBalances": [
                    {"accountIndex": 1, "mint": "loan-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "150"}},
                    {"accountIndex": 2, "mint": "loan-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "60"}},
                    {"accountIndex": 3, "mint": "mid-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "450"}},
                    {"accountIndex": 5, "mint": "dust-mint", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "10"}}
                ],
                "innerInstructions": []
            },
            "transaction": {
                "signatures": ["wallet-delta-sig"],
                "message": {
                    "accountKeys": ["wallet", "loan-ata", "loan-ata-2", "mid-ata", "closed-dust-ata", "created-dust-ata"],
                    "instructions": []
                }
            }
        });

        let result = reconcile_finalized_transaction(
            &tx,
            "wallet-delta-sig",
            "wallet",
            "loan-ata",
            "loan-mint",
            (1, 1),
            &[],
        )
        .unwrap();

        // Loan mint includes both wallet ATAs (+50 +20), not only loan-ata.
        assert_eq!(result.loan_token_delta_raw, 70);
        assert_eq!(result.ata_rent_delta_lamports, 0);
        assert_eq!(
            result.wallet_token_deltas,
            vec![
                WalletTokenDelta {
                    mint: "dust-mint".into(),
                    token_program: "token".into(),
                    delta_raw: -20
                },
                WalletTokenDelta {
                    mint: "loan-mint".into(),
                    token_program: "token".into(),
                    delta_raw: 70
                },
                WalletTokenDelta {
                    mint: "mid-mint".into(),
                    token_program: "token".into(),
                    delta_raw: -50
                },
            ]
        );
    }

    #[test]
    fn rejects_duplicate_wallet_token_balance_for_an_account_index() {
        let balances = json!([
            {"accountIndex": 1, "mint": "mint-a", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "1"}},
            {"accountIndex": 1, "mint": "mint-a", "owner": "wallet", "programId": "token", "uiTokenAmount": {"amount": "1"}}
        ]);
        assert!(wallet_token_balances(&balances, "wallet", 2)
            .unwrap_err()
            .contains("duplicate wallet token balance"));
    }

    #[test]
    fn reconciles_exact_token_delta_fee_tip_and_ata_rent() {
        let sig = "sig1";
        let tx = json!({"slot":9,"blockTime":100,"meta":{"err":null,"fee":5000,"preBalances":[10000000,0,0,0],"postBalances":[7953720,2039280,1000,1000],"preTokenBalances":[],"postTokenBalances":[{"accountIndex":1,"mint":"mint","owner":"wallet","programId":"TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA","uiTokenAmount":{"amount":"150","decimals":6}},{"accountIndex":2,"mint":"mid","owner":"wallet","programId":"TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA","uiTokenAmount":{"amount":"1","decimals":6}}],"innerInstructions":[]},"transaction":{"signatures":[sig],"message":{"accountKeys":["wallet","loan-ata","mid-ata","tip"],"instructions":[{"program":"system","parsed":{"type":"transfer","info":{"source":"wallet","destination":"tip","lamports":1000}}}]}}});
        let result = reconcile_finalized_transaction(
            &tx,
            sig,
            "wallet",
            "loan-ata",
            "mint",
            (1, 1),
            &["tip".into()],
        )
        .unwrap();
        assert_eq!(result.loan_token_delta_raw, 150);
        assert_eq!(result.realized_pnl_lamports, 150 - 5_000 - 1_000);
        assert!(result.execution_succeeded);
    }

    #[test]
    fn parses_v1_base_priority_and_compute_metadata_when_present() {
        let tx = json!({
            "slot": 3,
            "blockTime": 4,
            "meta": {
                "err": {"InstructionError": [0, "Custom"]},
                "fee": 17_000,
                "preBalances": [100_000],
                "postBalances": [83_000],
                "computeUnitsConsumed": 123_400,
                "costUnits": 125_400
            },
            "transaction": {
                "signatures": ["v1-fee-audit"],
                "message": {
                    "accountKeys": ["wallet"],
                    "transactionConfig": {
                        "priorityFee": 12_000,
                        "computeUnitLimit": 450_000
                    },
                    "instructions": []
                }
            }
        });
        let result = reconcile_finalized_transaction(
            &tx,
            "v1-fee-audit",
            "wallet",
            "unused-ata",
            "unused-mint",
            (1, 1),
            &[],
        )
        .unwrap();
        assert_eq!(result.meta_fee_lamports, 17_000);
        assert_eq!(result.base_fee_lamports, Some(5_000));
        assert_eq!(result.priority_fee_lamports, Some(12_000));
        assert_eq!(result.compute_unit_limit, Some(450_000));
        assert_eq!(result.compute_units_consumed, Some(123_400));
        assert_eq!(result.cost_units, Some(125_400));
    }

    #[test]
    fn negative_token_pnl_rounds_away_from_zero() {
        let tx = json!({"slot":1,"blockTime":1,"meta":{"err":null,"fee":0,"preBalances":[100,0],"postBalances":[100,0],"preTokenBalances":[{"accountIndex":1,"mint":"m","owner":"w","programId":"p","uiTokenAmount":{"amount":"2"}}],"postTokenBalances":[{"accountIndex":1,"mint":"m","owner":"w","programId":"p","uiTokenAmount":{"amount":"1"}}],"innerInstructions":[]},"transaction":{"signatures":["s"],"message":{"accountKeys":["w","a"],"instructions":[]}}});
        let result = reconcile_finalized_transaction(&tx, "s", "w", "a", "m", (3, 2), &[]).unwrap();
        assert_eq!(result.realized_pnl_lamports, -1);
    }
    #[test]
    fn failed_finalized_transaction_books_network_fee_only() {
        let tx = json!({"slot":2,"blockTime":3,"meta":{"err":{"InstructionError":[0,"Custom"]},"fee":7000,"preBalances":[100000,5000],"postBalances":[93000,5000]},"transaction":{"signatures":["failed-sig"],"message":{"accountKeys":["wallet","program"]}}});
        let result = reconcile_finalized_transaction(
            &tx,
            "failed-sig",
            "wallet",
            "unused-ata",
            "unused-mint",
            (1, 1),
            &[],
        )
        .unwrap();
        assert_eq!(result.realized_pnl_lamports, -7000);
        assert!(!result.execution_succeeded);
        assert_eq!(result.tip_lamports, 0);
        assert_eq!(result.base_fee_lamports, None);
        assert_eq!(result.priority_fee_lamports, None);
        assert_eq!(result.compute_unit_limit, None);
        assert_eq!(result.compute_units_consumed, None);
    }

    #[test]
    fn reconciles_token2022_transfer_fee_zero_tip_multisig_and_priority_in_meta_fee() {
        // Multi-signer (2 * 5000 = 10_000) + priority fee (2_000) = meta.fee 12_000, zero tip,
        // and Token-2022 net balance delta after withheld transfer fee.
        let sig = "sig-t22";
        let tx = json!({
            "slot": 42,
            "blockTime": 200,
            "meta": {
                "err": null,
                "fee": 12000,
                "preBalances": [100000, 2039280],
                "postBalances": [88000, 2039280],
                "preTokenBalances": [{
                    "accountIndex": 1,
                    "mint": "mint-t22",
                    "owner": "wallet",
                    "programId": "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
                    "uiTokenAmount": {"amount": "10000", "decimals": 6}
                }],
                "postTokenBalances": [{
                    "accountIndex": 1,
                    "mint": "mint-t22",
                    "owner": "wallet",
                    "programId": "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
                    "uiTokenAmount": {"amount": "14950", "decimals": 6}
                }],
                "innerInstructions": []
            },
            "transaction": {
                "signatures": [sig, "co-signer-sig"],
                "message": {
                    "accountKeys": ["wallet", "loan-ata"],
                    "instructions": []
                }
            }
        });
        let result = reconcile_finalized_transaction(
            &tx,
            sig,
            "wallet",
            "loan-ata",
            "mint-t22",
            (1, 2),
            &["tip".into()],
        )
        .unwrap();
        // Net token delta is 4950 raw * (2 / 1) = 9900 lamports - 12000 meta.fee = -2100.
        assert_eq!(result.loan_token_delta_raw, 4_950);
        assert_eq!(result.meta_fee_lamports, 12_000);
        assert_eq!(result.tip_lamports, 0);
        assert_eq!(result.realized_pnl_lamports, 9_900 - 12_000);
    }
    #[test]
    fn refuses_unexplained_wallet_movement() {
        let tx = json!({"slot":1,"blockTime":1,"meta":{"err":null,"fee":5,"preBalances":[100,0],"postBalances":[90,10],"preTokenBalances":[],"postTokenBalances":[{"accountIndex":1,"mint":"m","owner":"w","programId":"p","uiTokenAmount":{"amount":"1"}}],"innerInstructions":[]},"transaction":{"signatures":["s"],"message":{"accountKeys":["w","a"],"instructions":[]}}});
        assert!(reconcile_finalized_transaction(&tx, "s", "w", "a", "m", (1, 1), &[]).is_err());
    }

    #[test]
    fn reconciles_v0_transaction_with_loaded_addresses() {
        let sig = "sig-v0";
        let tx = json!({
            "slot": 77,
            "blockTime": 1_700_000_000u64,
            "meta": {
                "err": null,
                "fee": 5_000,
                "preBalances": [100_000, 2_000_000, 0],
                "postBalances": [95_000, 2_000_000, 0],
                "loadedAddresses": {
                    "writable": ["loan-ata"],
                    "readonly": ["pool-readonly"]
                },
                "preTokenBalances": [{
                    "accountIndex": 1,
                    "mint": "mint-a",
                    "owner": "wallet",
                    "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                    "uiTokenAmount": {"amount": "1000", "decimals": 6}
                }],
                "postTokenBalances": [{
                    "accountIndex": 1,
                    "mint": "mint-a",
                    "owner": "wallet",
                    "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                    "uiTokenAmount": {"amount": "12000", "decimals": 6}
                }],
                "innerInstructions": []
            },
            "transaction": {
                "signatures": [sig],
                "message": {
                    "accountKeys": ["wallet"],
                    "instructions": []
                }
            }
        });
        let rec =
            reconcile_finalized_transaction(&tx, sig, "wallet", "loan-ata", "mint-a", (1, 1), &[])
                .expect("v0 loadedAddresses reconciliation");
        assert_eq!(rec.loan_token_delta_raw, 11_000);
        assert_eq!(rec.realized_pnl_lamports, 6_000);
    }

    #[test]
    fn reconciles_wsol_flash_loan_profit_without_lamport_double_count() {
        let sig = "sig-wsol-profit";
        let tx = json!({
            "slot": 530_093_245u64,
            "blockTime": 1_796_557_751u64,
            "meta": {
                "err": null,
                "fee": 705_000u64,
                "preBalances": [4_998_486_050u64, 2_039_280u64],
                "postBalances": [4_997_781_050u64, 5_703_215u64],
                "preTokenBalances": [{
                    "accountIndex": 1,
                    "mint": WSOL_MINT_STR,
                    "owner": "wallet",
                    "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                    "uiTokenAmount": {"amount": "0", "decimals": 9}
                }],
                "postTokenBalances": [{
                    "accountIndex": 1,
                    "mint": WSOL_MINT_STR,
                    "owner": "wallet",
                    "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                    "uiTokenAmount": {"amount": "3663935", "decimals": 9}
                }],
                "innerInstructions": []
            },
            "transaction": {
                "signatures": [sig],
                "message": {"accountKeys": ["wallet", "wsol-ata"], "instructions": []}
            }
        });
        let rec = reconcile_finalized_transaction(
            &tx,
            sig,
            "wallet",
            "wsol-ata",
            WSOL_MINT_STR,
            (1, 1),
            &[],
        )
        .expect("wsol profit reconciliation must succeed");
        assert_eq!(rec.loan_token_delta_raw, 3_663_935);
        assert_eq!(rec.ata_rent_delta_lamports, 0);
        assert_eq!(rec.realized_pnl_lamports, 2_958_935);
    }
}
