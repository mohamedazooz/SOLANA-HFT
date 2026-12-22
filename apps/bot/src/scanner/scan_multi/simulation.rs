use super::*;

pub(super) fn associated_token_address(
    owner: &Pubkey,
    mint: &Pubkey,
    view: &SnapshotView,
) -> Result<Pubkey, Box<dyn Error>> {
    const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
    let mint_snapshot = view
        .get(mint)
        .ok_or_else(|| format!("mint {mint} missing from quote snapshot"))?;
    Ok(Pubkey::find_program_address(
        &[owner.as_ref(), mint_snapshot.owner.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0)
}

fn validate_simulation_token_account(
    snapshot: Option<&AccountSnapshot>,
    expected_ata: &Pubkey,
    wallet: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    label: &str,
) -> Result<bool, Box<dyn Error>> {
    const CLASSIC_TOKEN_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
    const TOKEN_2022_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
    if *token_program != CLASSIC_TOKEN_PROGRAM_ID && *token_program != TOKEN_2022_PROGRAM_ID {
        return Err(format!(
            "simulation prerequisite unsupported token program {token_program} for mint {mint}"
        )
        .into());
    }
    let Some(snapshot) = snapshot else {
        // A missing ATA is initialized idempotently before borrow/swap in the
        // same unsigned simulation transaction; no off-chain state is assumed.
        return Ok(true);
    };
    if snapshot.pubkey != *expected_ata || snapshot.owner != *token_program {
        return Err(format!(
            "simulation prerequisite invalid: {label} ATA {expected_ata} owner program {}, expected token program {token_program}",
            snapshot.owner
        )
        .into());
    }
    let data = snapshot.data.as_ref();
    if data.len() < 165 {
        return Err(format!(
            "simulation prerequisite invalid: {label} ATA {expected_ata} is truncated ({} bytes)",
            data.len()
        )
        .into());
    }
    let actual_mint = Pubkey::new_from_array(
        data[0..32]
            .try_into()
            .map_err(|_| "invalid token-account mint bytes")?,
    );
    let actual_authority = Pubkey::new_from_array(
        data[32..64]
            .try_into()
            .map_err(|_| "invalid token-account authority bytes")?,
    );
    if actual_mint != *mint || actual_authority != *wallet {
        return Err(format!(
            "simulation prerequisite invalid: {label} ATA {expected_ata} identity mismatch (mint {actual_mint}, authority {actual_authority})"
        )
        .into());
    }
    if data[108] != 1 {
        return Err(format!(
            "simulation prerequisite invalid: {label} ATA {expected_ata} is not initialized and unfrozen (state={})",
            data[108]
        )
        .into());
    }
    Ok(false)
}

/// Fetch and validate the payer + loan/intermediate ATAs required by the
/// composed transaction. Missing persistent ATAs use idempotent setup; a missing
/// classic SPL intermediate uses strict Create plus post-repay cleanup. The dedicated CU
/// probe intentionally skips this admission/setup to measure raw account loads.
pub(super) fn ensure_simulation_prerequisites(
    rpc_urls: &[String],
    payer_raw: &str,
    plan: &arb_strategy::ArbPlan,
    view: &SnapshotView,
) -> Result<FlashArbAccounts, Box<dyn Error>> {
    let payer = Pubkey::from_str(payer_raw)?;
    let loan_mint = plan.loop_def.loan_mint;
    let intermediate_mint = plan.leg_a_direction.output_mint;
    let loan_ata = associated_token_address(&payer, &loan_mint, view)?;
    let intermediate_ata = associated_token_address(&payer, &intermediate_mint, view)?;
    let user_accounts = fetch_snapshot_view(rpc_urls, &[payer, loan_ata, intermediate_ata])?;

    if user_accounts.get(&payer).is_none() {
        return Err(format!("simulation payer account is not initialized: {payer}").into());
    }
    let mut setup = Vec::with_capacity(2);
    let mut temporary = Vec::with_capacity(1);
    let loan_token_program = view.require(&loan_mint)?.owner;
    if validate_simulation_token_account(
        user_accounts.get(&loan_ata),
        &loan_ata,
        &payer,
        &loan_mint,
        &loan_token_program,
        "loan",
    )? {
        setup.push(arb_tx::create_associated_token_account_idempotent(
            &payer,
            &payer,
            &loan_mint,
            &loan_token_program,
        ));
    }
    let intermediate_token_program = view.require(&intermediate_mint)?.owner;
    if validate_simulation_token_account(
        user_accounts.get(&intermediate_ata),
        &intermediate_ata,
        &payer,
        &intermediate_mint,
        &intermediate_token_program,
        "intermediate",
    )? {
        let is_temporary_classic_ata =
            intermediate_token_program == spl_token::ID && intermediate_ata != loan_ata;
        let create_instruction = if is_temporary_classic_ata {
            // Strict Create prevents closing an ATA won by another tx after preflight.
            arb_tx::create_associated_token_account(
                &payer,
                &payer,
                &intermediate_mint,
                &intermediate_token_program,
            )
        } else {
            arb_tx::create_associated_token_account_idempotent(
                &payer,
                &payer,
                &intermediate_mint,
                &intermediate_token_program,
            )
        };
        setup.push(create_instruction);
        if is_temporary_classic_ata {
            temporary.push(arb_tx::TemporaryTokenAccount {
                address: intermediate_ata,
                token_program: intermediate_token_program,
            });
        }
    }
    Ok(FlashArbAccounts {
        user: payer,
        user_loan_ata: loan_ata,
        user_mid_ata: intermediate_ata,
        ata_setup_instructions: setup,
        temporary_token_accounts: temporary,
    })
}

/// Derive the payer-owned token accounts for an N-hop route: the loan ATA plus
/// one intermediate ATA per non-closing hop output mint, matching the live
/// engine's `build_multi_hop_accounts` derivation.
pub(super) fn multi_hop_token_accounts(
    payer: &Pubkey,
    route: &arb_strategy::MultiHopRoute,
    view: &SnapshotView,
) -> Result<MultiHopFlashArbAccounts, Box<dyn Error>> {
    let hop_count = route.hops.len();
    let loan_ata = associated_token_address(payer, &route.loan_mint, view)?;
    let mut intermediate_atas = Vec::with_capacity(hop_count.saturating_sub(1));
    for hop in &route.hops[..hop_count.saturating_sub(1)] {
        intermediate_atas.push(associated_token_address(
            payer,
            &hop.direction.output_mint,
            view,
        )?);
    }
    Ok(MultiHopFlashArbAccounts {
        user: *payer,
        user_loan_ata: loan_ata,
        intermediate_atas,
        ata_setup_instructions: Vec::new(),
        temporary_token_accounts: Vec::new(),
    })
}

/// Fetch and verify every account a multi-hop simulation needs: payer,
/// loan ATA, and intermediate ATAs. Missing token accounts get idempotent
/// setup instructions; present accounts must pass the same identity checks.
pub(super) fn ensure_multi_hop_simulation_prerequisites(
    rpc_urls: &[String],
    payer_raw: &str,
    route: &arb_strategy::MultiHopRoute,
    view: &SnapshotView,
) -> Result<MultiHopFlashArbAccounts, Box<dyn Error>> {
    let payer = Pubkey::from_str(payer_raw)?;
    let accounts = multi_hop_token_accounts(&payer, route, view)?;
    let mut keys = vec![payer, accounts.user_loan_ata];
    keys.extend(accounts.intermediate_atas.iter().copied());
    keys.sort_unstable();
    keys.dedup();
    let fetched = fetch_snapshot_view(rpc_urls, &keys)?;

    if fetched.get(&payer).is_none() {
        return Err(format!("simulation payer account is not initialized: {payer}").into());
    }

    let mut accounts = accounts;
    let mut setup_atas = std::collections::HashSet::new();
    let mut temporary_atas = std::collections::HashSet::new();
    let loan_token_program = view.require(&route.loan_mint)?.owner;
    if validate_simulation_token_account(
        fetched.get(&accounts.user_loan_ata),
        &accounts.user_loan_ata,
        &payer,
        &route.loan_mint,
        &loan_token_program,
        "loan",
    )? && setup_atas.insert(accounts.user_loan_ata)
    {
        accounts
            .ata_setup_instructions
            .push(arb_tx::create_associated_token_account_idempotent(
                &payer,
                &payer,
                &route.loan_mint,
                &loan_token_program,
            ));
    }

    for (index, (hop, ata)) in route
        .hops
        .iter()
        .take(route.hops.len().saturating_sub(1))
        .zip(&accounts.intermediate_atas)
        .enumerate()
    {
        let mint = hop.direction.output_mint;
        let token_program = view.require(&mint)?.owner;
        if validate_simulation_token_account(
            fetched.get(ata),
            ata,
            &payer,
            &mint,
            &token_program,
            &format!("intermediate hop {}", index + 1),
        )? && setup_atas.insert(*ata)
        {
            let is_temporary_classic_ata =
                *ata != accounts.user_loan_ata && token_program == spl_token::ID;
            let create_instruction = if is_temporary_classic_ata {
                // Strict Create prevents a raced, already-existing ATA from
                // being mistaken for an ephemeral account this tx owns.
                arb_tx::create_associated_token_account(&payer, &payer, &mint, &token_program)
            } else {
                arb_tx::create_associated_token_account_idempotent(
                    &payer,
                    &payer,
                    &mint,
                    &token_program,
                )
            };
            accounts.ata_setup_instructions.push(create_instruction);
            // Token-2022 and the loan ATA are persistent; never auto-close them.
            if is_temporary_classic_ata && temporary_atas.insert(*ata) {
                accounts
                    .temporary_token_accounts
                    .push(arb_tx::TemporaryTokenAccount {
                        address: *ata,
                        token_program,
                    });
            }
        }
    }
    Ok(accounts)
}

pub(super) fn simulation_limits(
    loan_mint: &Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<arb_strategy::tx_limits::TxExecutionLimits, Box<dyn Error>> {
    let config = arb_config::Config::load_or_default(None)?;
    let mut limits = arb_strategy::tx_limits::TxExecutionLimits::from(&config.risk);
    if let Some(value) = parse_optional_slippage_bps("SCAN_SIMULATION_SLIPPAGE_BPS")? {
        limits.max_slippage_bps = value;
    }
    limits.min_net_profit_raw =
        super::pricing::configured_minimum_profit_raw(*loan_mint, raw_per_lamport)?;
    Ok(limits)
}

fn parse_optional_slippage_bps(name: &str) -> Result<Option<u64>, Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) => {
            let parsed = value
                .parse::<u64>()
                .map_err(|error| format!("{name} must be an integer basis-point value: {error}"))?;
            if parsed >= 10_000 {
                return Err(format!("{name} must be below 10000").into());
            }
            Ok(Some(parsed))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn simulation_constraints(costs: &ExternalCosts) -> Result<TxConstraints, Box<dyn Error>> {
    Ok(TxConstraints {
        max_priority_fee_lamports: costs.priority_fee_lamports,
        max_tip_lamports: costs.tip_lamports,
        max_message_size: 4_096,
    })
}

fn simulation_tip(costs: &ExternalCosts) -> Result<Option<TipTransfer>, Box<dyn Error>> {
    if costs.tip_lamports == 0 {
        return Ok(None);
    }
    Ok(Some(TipTransfer {
        tip_account: Pubkey::from_str(&std::env::var("SCAN_JITO_TIP_ACCOUNT")?)?,
        lamports: costs.tip_lamports,
    }))
}

fn token_account_amount_raw(data: &[u8]) -> Option<u64> {
    data.get(64..72)
        .and_then(|amount| amount.try_into().ok())
        .map(u64::from_le_bytes)
}

fn simulated_token_account_amount_raw(account: &Value) -> Option<u64> {
    let data = account.get("data")?;
    let encoded = data
        .as_array()
        .and_then(|parts| parts.first())
        .and_then(Value::as_str)
        .or_else(|| data.as_str())?;
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    token_account_amount_raw(&decoded)
}

fn loan_ata_balance_before_simulation(
    rpc_urls: &[String],
    loan_ata: &Pubkey,
) -> (Option<bool>, Option<u64>) {
    match fetch_snapshot_view(rpc_urls, &[*loan_ata]) {
        Ok(snapshot) => match snapshot.get(loan_ata) {
            Some(account) => (Some(true), token_account_amount_raw(&account.data)),
            None => (Some(false), Some(0)),
        },
        Err(_) => (None, None),
    }
}

fn simulate_sealed_v1(
    rpc_urls: &[String],
    sealed: &SealedV1,
    loan_ata: &Pubkey,
    pre_account_existed: Option<bool>,
    pre_balance_raw: Option<u64>,
) -> Result<Value, Box<dyn Error>> {
    let timeout_ms = std::env::var("RPC_REQUEST_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(10_000);
    let transport = arb_provider::PooledRpcTransport::new(
        rpc_urls.to_vec(),
        arb_provider::RpcTransportPolicy {
            request_timeout: std::time::Duration::from_millis(timeout_ms),
            max_failures_before_cooldown: 1,
            cooldown: std::time::Duration::from_millis(500),
        },
    )
    .map_err(|e| format!("init pooled simulation transport: {e}"))?;

    let account_addresses = [loan_ata.to_string()];
    let (value, account_return_supported) = match transport.simulate_v1_wire_with_accounts(
        &sealed.unsigned_wire_base64(),
        "confirmed",
        true,
        &account_addresses,
    ) {
        Ok(value) => (value, true),
        Err(err) => {
            eprintln!(
                "simulateTransaction with account return failed; falling back to basic simulation: {err}"
            );
            (
                transport
                    .simulate_v1_wire(&sealed.unsigned_wire_base64(), "confirmed", true)
                    .map_err(|e| format!("simulateTransaction failed across providers: {e}"))?,
                false,
            )
        }
    };
    let error = value.get("err").cloned().unwrap_or(Value::Null);
    let status = if error.is_null() { "passed" } else { "failed" };
    let logs = value["logs"]
        .as_array()
        .map(|items| items.iter().take(80).cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let post_balance_raw = value
        .get("accounts")
        .and_then(Value::as_array)
        .and_then(|accounts| accounts.first())
        .filter(|account| !account.is_null())
        .and_then(simulated_token_account_amount_raw);
    let balance_delta_raw = pre_balance_raw
        .zip(post_balance_raw)
        .map(|(before, after)| i128::from(after) - i128::from(before));
    let balance_reconciliation_status = if !account_return_supported {
        "unavailable_provider_account_return"
    } else if pre_balance_raw.is_none() || post_balance_raw.is_none() {
        "unavailable_account_balance"
    } else {
        "observed"
    };
    Ok(serde_json::json!({
        "status": status,
        "err": error,
        "units_consumed": value.get("unitsConsumed").cloned().unwrap_or(Value::Null),
        "logs": logs,
        "transaction_submitted": false,
        "message_version": 1,
        "message_size_bytes": sealed.size_bytes,
        "loan_ata_balance_reconciliation": {
            "status": balance_reconciliation_status,
            "loan_ata": loan_ata,
            "pre_account_existed": pre_account_existed,
            "pre_balance_raw": pre_balance_raw,
            "post_balance_raw": post_balance_raw,
            "balance_delta_raw": balance_delta_raw
        }
    }))
}

pub(super) fn simulate_flash_plan(
    rpc_urls: &[String],
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &arb_strategy::ArbPlan,
    costs: &ExternalCosts,
    accounts: &FlashArbAccounts,
) -> Result<Value, Box<dyn Error>> {
    let payer = accounts.user;

    // Mirror the live engine's constraints exactly: same slippage floor
    // default, same on-chain net-profit floor, same budgets. A scanner
    // simulation must exercise the transaction the engine would submit.
    let limits = simulation_limits(&plan.loop_def.loan_mint, costs.raw_per_lamport)?;
    let (min_out_a, min_out_b) = limits.closing_min_outputs(plan)?;
    let tip = simulation_tip(costs)?;
    let constraints = simulation_constraints(costs)?;
    let composed = compose_flash_arb(
        flash,
        dex,
        view,
        plan,
        accounts,
        &constraints,
        costs.priority_fee_lamports,
        tip,
        min_out_a,
        min_out_b,
    )?;
    let budget = V1Budget {
        compute_unit_limit: limits.compute_unit_limit,
        loaded_accounts_data_size_limit: limits.loaded_accounts_data_size_limit,
        priority_fee_lamports: costs.priority_fee_lamports,
        heap_size: None,
    };
    let sealed = seal_message_v1(
        &payer,
        &composed.instructions,
        &budget,
        Hash::default(),
        &constraints,
    )?;
    let (pre_account_existed, pre_balance_raw) =
        loan_ata_balance_before_simulation(rpc_urls, &accounts.user_loan_ata);
    simulate_sealed_v1(
        rpc_urls,
        &sealed,
        &accounts.user_loan_ata,
        pre_account_existed,
        pre_balance_raw,
    )
}

/// Simulate an N-hop (N >= 3) flash-loan arbitrage plan through the exact
/// transaction the live engine's multi-hop stage composes: per-hop slippage
/// floors, closing-leg repayment floor, intermediate ATAs, V1 seal.
pub(super) fn simulate_multi_hop_plan(
    rpc_urls: &[String],
    accounts: &MultiHopFlashArbAccounts,
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &arb_strategy::MultiHopArbPlan,
    costs: &ExternalCosts,
) -> Result<Value, Box<dyn Error>> {
    let limits = simulation_limits(&plan.route.loan_mint, costs.raw_per_lamport)?;
    let min_amounts_out = limits.multi_hop_min_outputs(plan)?;
    let tip = simulation_tip(costs)?;
    let constraints = simulation_constraints(costs)?;
    let composed = compose_multi_hop_flash_arb(
        flash,
        dex,
        view,
        plan,
        accounts,
        &constraints,
        costs.priority_fee_lamports,
        tip,
        &min_amounts_out,
        Default::default(),
    )?;
    let budget = V1Budget {
        compute_unit_limit: limits.compute_unit_limit,
        loaded_accounts_data_size_limit: limits.loaded_accounts_data_size_limit,
        priority_fee_lamports: costs.priority_fee_lamports,
        heap_size: None,
    };
    let sealed = seal_message_v1(
        &accounts.user,
        &composed.instructions,
        &budget,
        Hash::default(),
        &constraints,
    )?;
    let (pre_account_existed, pre_balance_raw) =
        loan_ata_balance_before_simulation(rpc_urls, &accounts.user_loan_ata);
    simulate_sealed_v1(
        rpc_urls,
        &sealed,
        &accounts.user_loan_ata,
        pre_account_existed,
        pre_balance_raw,
    )
}

#[cfg(test)]
mod simulation_token_account_tests {
    use super::{
        simulated_token_account_amount_raw, token_account_amount_raw,
        validate_simulation_token_account,
    };
    use arb_types::{AccountSnapshot, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use solana_pubkey::Pubkey;
    use std::sync::Arc;

    fn snapshot(
        address: Pubkey,
        token_program: Pubkey,
        mint: Pubkey,
        wallet: Pubkey,
        state: u8,
        data_len: usize,
    ) -> AccountSnapshot {
        let mut data = vec![0u8; data_len];
        if data_len >= 165 {
            data[0..32].copy_from_slice(mint.as_ref());
            data[32..64].copy_from_slice(wallet.as_ref());
            data[108] = state;
        }
        AccountSnapshot {
            pubkey: address,
            owner: token_program,
            data: Arc::from(data.into_boxed_slice()),
            slot: Slot(1),
            write_version: WriteVersion(1),
            provider: ProviderId::new("simulation-token-account-test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    #[test]
    fn reads_token_account_amount_from_raw_and_simulated_base64_data() {
        let expected_amount = 9_876_543_210u64;
        let mut data = vec![0u8; 165];
        data[64..72].copy_from_slice(&expected_amount.to_le_bytes());
        assert_eq!(token_account_amount_raw(&data), Some(expected_amount));

        use base64::Engine as _;
        let account = serde_json::json!({
            "data": [
                base64::engine::general_purpose::STANDARD.encode(&data),
                "base64"
            ]
        });
        assert_eq!(
            simulated_token_account_amount_raw(&account),
            Some(expected_amount)
        );
    }

    #[test]
    fn rejects_truncated_or_malformed_simulated_token_account_data() {
        assert_eq!(token_account_amount_raw(&[0u8; 71]), None);
        assert_eq!(
            simulated_token_account_amount_raw(&serde_json::json!({
                "data": ["not-base64!", "base64"]
            })),
            None
        );
        assert_eq!(
            simulated_token_account_amount_raw(&serde_json::json!({
                "data": ["AA==", "base64"]
            })),
            None
        );
    }

    #[test]
    fn accepts_only_initialized_wallet_ata_with_expected_program_and_mint() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program = spl_token::ID;
        let ata = Pubkey::new_unique();
        let valid = snapshot(ata, token_program, mint, wallet, 1, 165);
        assert!(validate_simulation_token_account(
            Some(&valid),
            &ata,
            &wallet,
            &mint,
            &token_program,
            "intermediate hop 1",
        )
        .is_ok());
    }

    #[test]
    fn missing_or_invalid_receiving_ata_is_a_typed_diagnostic() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program = spl_token::ID;
        let ata = Pubkey::new_unique();

        let missing = validate_simulation_token_account(
            None,
            &ata,
            &wallet,
            &mint,
            &token_program,
            "intermediate hop 2",
        )
        .expect("missing ATA is created idempotently");
        assert!(missing);

        let wrong_owner = snapshot(ata, Pubkey::new_unique(), mint, wallet, 1, 165);
        assert!(validate_simulation_token_account(
            Some(&wrong_owner),
            &ata,
            &wallet,
            &mint,
            &token_program,
            "loan"
        )
        .is_err());

        let wrong_mint = snapshot(ata, token_program, Pubkey::new_unique(), wallet, 1, 165);
        assert!(validate_simulation_token_account(
            Some(&wrong_mint),
            &ata,
            &wallet,
            &mint,
            &token_program,
            "loan"
        )
        .is_err());

        let wrong_authority = snapshot(ata, token_program, mint, Pubkey::new_unique(), 1, 165);
        assert!(validate_simulation_token_account(
            Some(&wrong_authority),
            &ata,
            &wallet,
            &mint,
            &token_program,
            "loan"
        )
        .is_err());

        let frozen = snapshot(ata, token_program, mint, wallet, 2, 165);
        assert!(validate_simulation_token_account(
            Some(&frozen),
            &ata,
            &wallet,
            &mint,
            &token_program,
            "loan"
        )
        .is_err());

        let truncated = snapshot(ata, token_program, mint, wallet, 1, 100);
        assert!(validate_simulation_token_account(
            Some(&truncated),
            &ata,
            &wallet,
            &mint,
            &token_program,
            "loan"
        )
        .is_err());
    }
}
