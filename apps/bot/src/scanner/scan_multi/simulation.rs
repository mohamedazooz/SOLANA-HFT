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

/// Fetch and verify the payer + loan/mid ATAs that a flash-arb simulation
/// needs on-chain. The CU probe skips this gate on purpose: the RPC-side
/// failure (missing account load) and its `unitsConsumed` are the thing
/// being measured, and nothing is signed either way.
pub(super) fn ensure_simulation_prerequisites(
    rpc_urls: &[String],
    payer_raw: &str,
    plan: &arb_strategy::ArbPlan,
    view: &SnapshotView,
) -> Result<(), Box<dyn Error>> {
    let payer = Pubkey::from_str(payer_raw)?;
    let loan_ata = associated_token_address(&payer, &plan.loop_def.loan_mint, view)?;
    let mid_ata = associated_token_address(&payer, &plan.leg_a_direction.output_mint, view)?;
    let user_accounts = fetch_snapshot_view(rpc_urls, &[payer, loan_ata, mid_ata])?;
    for key in [payer, loan_ata, mid_ata] {
        if user_accounts.get(&key).is_none() {
            return Err(
                format!("simulation prerequisite account is not initialized: {key}").into(),
            );
        }
    }
    Ok(())
}

pub(super) fn simulate_flash_plan(
    rpc_urls: &[String],
    payer_raw: &str,
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &arb_strategy::ArbPlan,
    costs: &ExternalCosts,
) -> Result<Value, Box<dyn Error>> {
    let payer = Pubkey::from_str(payer_raw)?;
    let loan_ata = associated_token_address(&payer, &plan.loop_def.loan_mint, view)?;
    let mid_ata = associated_token_address(&payer, &plan.leg_a_direction.output_mint, view)?;

    // Mirror the live engine's constraints exactly: same slippage floor
    // default, same on-chain net-profit floor, same budgets. A scanner
    // simulation must exercise the transaction the engine would submit.
    let mut limits = arb_strategy::tx_limits::TxExecutionLimits::scanner_defaults();
    if let Some(value) = std::env::var("SCAN_SIMULATION_SLIPPAGE_BPS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        limits.max_slippage_bps = value.clamp(0, 5_000);
    }
    if let Some(value) = std::env::var("SCAN_MIN_NET_PROFIT_RAW")
        .ok()
        .and_then(|value| value.parse::<i128>().ok())
    {
        limits.min_net_profit_raw = value;
    }
    let (min_out_a, min_out_b) = limits.closing_min_outputs(plan)?;

    let tip = if costs.tip_lamports == 0 {
        None
    } else {
        Some(TipTransfer {
            tip_account: Pubkey::from_str(&std::env::var("SCAN_JITO_TIP_ACCOUNT")?)?,
            lamports: costs.tip_lamports,
        })
    };
    let constraints = TxConstraints {
        max_priority_fee_lamports: costs.priority_fee_lamports,
        max_tip_lamports: costs.tip_lamports,
        max_message_size: 4_096,
    };
    let accounts = FlashArbAccounts {
        user: payer,
        user_loan_ata: loan_ata,
        user_mid_ata: mid_ata,
    };
    let composed = compose_flash_arb(
        flash,
        dex,
        view,
        plan,
        &accounts,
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

    let value = transport
        .simulate_v1_wire(&sealed.unsigned_wire_base64(), "confirmed", true)
        .map_err(|e| format!("simulateTransaction failed across providers: {e}"))?;
    let error = value.get("err").cloned().unwrap_or(Value::Null);
    let status = if error.is_null() { "passed" } else { "failed" };
    let logs = value["logs"]
        .as_array()
        .map(|items| items.iter().take(80).cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    Ok(serde_json::json!({
        "status": status,
        "err": error,
        "units_consumed": value.get("unitsConsumed").cloned().unwrap_or(Value::Null),
        "logs": logs,
        "transaction_submitted": false,
        "message_version": 1,
        "message_size_bytes": sealed.size_bytes
    }))
}
