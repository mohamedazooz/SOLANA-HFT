use super::*;

pub(super) fn run_devnet_smoke(
    rpc_urls: &[String],
    ws_urls: &[String],
    seconds: u64,
) -> Result<(), Box<dyn Error>> {
    let snapshot = fetch_snapshot_view(rpc_urls, &[CLOCK_SYSVAR_ID])?;
    let clock_account = snapshot
        .get(&CLOCK_SYSVAR_ID)
        .ok_or("Devnet getMultipleAccounts did not return the Clock sysvar")?;
    let snapshot_slot = clock_account.slot.0;

    let mut feed = SolanaWebSocketProvider::connect(ws_urls.to_vec())
        .map_err(|_| std::io::Error::other("could not connect to Devnet WebSocket"))?;
    feed.subscribe(&[CLOCK_SYSVAR_ID])?;

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let min_notifications = std::env::var("SCAN_DEVNET_SMOKE_MIN_NOTIFICATIONS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(5)
        .clamp(2, 60);
    let mut notification_count = 0usize;
    let mut observed_slots = HashSet::new();
    while Instant::now() < deadline {
        if let Some(event) = feed.next_event(Duration::from_millis(500))? {
            match event {
                FeedEvent::Account(update) if update.pubkey == CLOCK_SYSVAR_ID => {
                    notification_count += 1;
                    observed_slots.insert(update.slot);
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "devnet_clock_account_notification",
                            "timestamp_unix_ns": now_unix_ns(),
                            "slot": update.slot,
                            "notification_count": notification_count
                        })
                    );
                }

                FeedEvent::Connected { provider } => {
                    eprintln!("Devnet WebSocket connected: {provider}");
                }
                FeedEvent::Disconnected { provider, reason } => {
                    return Err(
                        format!("Devnet WebSocket disconnected ({provider}): {reason}").into(),
                    );
                }
                _ => {}
            }
        }
    }

    if !feed.is_healthy()
        || notification_count < min_notifications
        || observed_slots.len() < min_notifications
    {
        return Err(format!(
            "Devnet WebSocket smoke failed: healthy={}, notifications={} (minimum={}), distinct_slots={} (minimum={})",
            feed.is_healthy(),
            notification_count,
            min_notifications,
            observed_slots.len(),
            min_notifications
        )
        .into());
    }
    println!(
        "{}",
        serde_json::json!({
            "event": "devnet_rpc_ws_smoke_passed",
            "rpc_snapshot": "passed",
            "snapshot_slot": snapshot_slot,
            "ws_account_notifications": notification_count,
            "distinct_notification_slots": observed_slots.len(),
            "minimum_notifications_required": min_notifications,
            "transaction_submitted": false
        })
    );
    Ok(())
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
struct KaminoProbeReserve {
    key: Pubkey,
    required_accounts: [Pubkey; 5],
}

#[allow(dead_code)]
pub fn run_devnet_kamino_probe() -> Result<(), Box<dyn Error>> {
    load_dotenv()?;
    let cluster = std::env::var("SOLANA_CLUSTER").unwrap_or_else(|_| "devnet".to_string());
    if cluster != "devnet" {
        return Err(
            format!("Kamino probe is read-only and Devnet-only; SOLANA_CLUSTER={cluster}").into(),
        );
    }

    let rpc_urls = env_urls_or_default(
        "DEVNET_RPC_HTTP_URL",
        &["DEVNET_RPC_HTTP_FALLBACK_URLS"],
        "https://api.devnet.solana.com",
    );
    let (_, _, slot_skew) = execution_quote_depth();
    let minimum_fee_sf = configured_minimum_kamino_flash_fee_sf()?;
    let flash =
        KaminoKlendAdapter::devnet(slot_skew).with_minimum_flash_loan_fee_sf(minimum_fee_sf)?;

    let discovery_started_at = Instant::now();
    let reserve_rows = discovery::fetch_program_accounts(
        &rpc_urls,
        KaminoKlendAdapter::devnet_program_id(),
        Reserve::SPL_DISCRIMINATOR_SLICE,
        8 + std::mem::size_of::<Reserve>(),
        "Kamino devnet Reserve probe",
    )?;
    println!(
        "{}",
        serde_json::json!({
            "event": "kamino_devnet_probe_discovery",
            "reserve_accounts_found": reserve_rows.len(),
            "program_id": KaminoKlendAdapter::devnet_program_id(),
            "sdk": "klend-interface-0.12.0",
            "minimum_flash_loan_fee_sf": minimum_fee_sf,
            "transaction_submitted": false
        })
    );
    if reserve_rows.is_empty() {
        return Err("Kamino Devnet getProgramAccounts returned no Reserve accounts".into());
    }

    let mut eligible = Vec::new();
    let mut decode_failed = 0usize;
    let mut legacy_token_program_fields = 0usize;
    let mut decode_failure_reasons: HashMap<String, usize> = HashMap::new();
    let mut decode_failure_layouts: HashMap<String, usize> = HashMap::new();
    let mut decode_failure_samples = Vec::new();
    let mut inactive_or_disabled = 0usize;
    let mut missing_reserves = 0usize;

    for reserve_chunk in reserve_rows.chunks(80) {
        let reserve_keys = reserve_chunk
            .iter()
            .map(|(key, _)| *key)
            .collect::<Vec<_>>();
        let bootstrap = fetch_snapshot_view(&rpc_urls, &reserve_keys)?;
        bootstrap.coherent(0)?;

        for (key, _) in reserve_chunk {
            let Some(snapshot) = bootstrap.get(key) else {
                missing_reserves += 1;
                continue;
            };
            let state = match flash.decode_reserve(snapshot) {
                Ok(state) => state,
                Err(error) => {
                    decode_failed += 1;
                    *decode_failure_reasons.entry(error.to_string()).or_default() += 1;
                    if let Ok(raw_reserve) = klend_interface::state::from_account_data::<
                        klend_interface::state::Reserve,
                    >(&snapshot.data)
                    {
                        let initialized_fields = [
                            raw_reserve.lending_market != Pubkey::default(),
                            raw_reserve.liquidity.mint_pubkey != Pubkey::default(),
                            raw_reserve.liquidity.supply_vault != Pubkey::default(),
                            raw_reserve.liquidity.fee_vault != Pubkey::default(),
                        ];
                        let layout = format!(
                            "version={};status={};stale={};token_program_zero={};market_set={};mint_set={};supply_vault_set={};fee_vault_set={};available_liquidity={}",
                            raw_reserve.version,
                            raw_reserve.config.status,
                            raw_reserve.last_update.stale,
                            raw_reserve.liquidity.token_program == Pubkey::default(),
                            initialized_fields[0],
                            initialized_fields[1],
                            initialized_fields[2],
                            initialized_fields[3],
                            raw_reserve.liquidity.total_available_amount,
                        );
                        *decode_failure_layouts.entry(layout.clone()).or_default() += 1;
                        if decode_failure_samples.len() < 5 {
                            decode_failure_samples.push(serde_json::json!({
                                "reserve": key,
                                "layout": layout,
                                "mint": raw_reserve.liquidity.mint_pubkey,
                                "token_program": raw_reserve.liquidity.token_program,
                            }));
                        }
                    }
                    continue;
                }
            };
            if state.liquidity.token_program == Pubkey::default() {
                legacy_token_program_fields += 1;
            }
            if state.status() != 0
                || state.is_emergency_mode()
                || state.config.fees.flash_loan_fee_sf == u64::MAX
                || state.available_liquidity() < 2
            {
                inactive_or_disabled += 1;
                continue;
            }

            let required = flash.required_accounts(key, &bootstrap)?;
            let Some(required_accounts) = <[Pubkey; 5]>::try_from(required.as_slice()).ok() else {
                return Err(format!(
                    "Kamino reserve {key} returned {} required accounts; expected 5",
                    required.len()
                )
                .into());
            };
            eligible.push(KaminoProbeReserve {
                key: *key,
                required_accounts,
            });
        }
    }

    let mut quoted = 0usize;
    let mut fee_mismatches = 0usize;
    let mut instruction_mismatches = 0usize;
    let mut quote_rejections = 0usize;
    let mut quote_rejection_reasons: HashMap<String, usize> = HashMap::new();

    // Five required accounts per Reserve, plus Clock: 16 reserves per
    // request group stays comfortably below getMultipleAccounts' 100-key cap.
    for reserve_group in eligible.chunks(16) {
        let requested_keys = reserve_group
            .iter()
            .flat_map(|reserve| reserve.required_accounts)
            .collect::<Vec<_>>();
        let view = fetch_snapshot_view(&rpc_urls, &requested_keys)?;
        view.coherent(0)?;

        for reserve in reserve_group {
            let result = (|| -> Result<(), Box<dyn Error>> {
                let snapshot = view.get(&reserve.key).ok_or_else(|| {
                    format!("reserve {} missing from final snapshot", reserve.key)
                })?;
                let state = flash.decode_reserve(snapshot)?;
                let available = state.available_liquidity();
                if state.status() != 0
                    || state.is_emergency_mode()
                    || state.config.fees.flash_loan_fee_sf == u64::MAX
                    || available < 2
                {
                    return Err(format!(
                        "reserve {} changed to inactive/disabled/insufficient state during probe",
                        reserve.key
                    )
                    .into());
                }

                for required_key in reserve.required_accounts {
                    if view.get(&required_key).is_none() {
                        return Err(format!(
                            "reserve {} required account {} is missing",
                            reserve.key, required_key
                        )
                        .into());
                    }
                }

                let amount = available.min(1_000_000);
                let terms = flash.flash_loan_terms(&reserve.key, &view, amount)?;
                let effective_fee_sf = state.config.fees.flash_loan_fee_sf.max(minimum_fee_sf);
                let independent_fee = arb_math::kamino_flash_loan_fee(amount, effective_fee_sf)?;
                let fee_matches = terms.origination_fee == independent_fee;

                let user = Pubkey::new_unique();
                let (borrow_ix, repay_ix) = flash.build_flash_instructions(
                    &reserve.key,
                    &view,
                    &terms,
                    &user,
                    &Pubkey::new_unique(),
                    &Pubkey::new_unique(),
                    0,
                )?;
                let encoded_amount = |data: &[u8]| -> Option<u64> {
                    let bytes = data.get(8..16)?;
                    let array: [u8; 8] = bytes.try_into().ok()?;
                    Some(u64::from_le_bytes(array))
                };
                let instruction_args_match = encoded_amount(&borrow_ix.data) == Some(amount)
                    && encoded_amount(&repay_ix.data) == Some(amount)
                    && borrow_ix.accounts.get(5).map(|meta| meta.pubkey)
                        == Some(state.liquidity.supply_vault)
                    && repay_ix.accounts.get(5).map(|meta| meta.pubkey)
                        == Some(state.liquidity.supply_vault)
                    && borrow_ix.accounts.get(7).map(|meta| meta.pubkey)
                        == Some(state.liquidity.fee_vault)
                    && repay_ix.accounts.get(7).map(|meta| meta.pubkey)
                        == Some(state.liquidity.fee_vault);

                println!(
                    "{}",
                    serde_json::json!({
                        "event": "kamino_devnet_reserve_verified",
                        "reserve": reserve.key,
                        "mint": state.liquidity.mint_pubkey,
                        "slot": view.clock.slot.0,
                        "available_liquidity_raw": available,
                        "reserve_flash_loan_fee_sf": state.config.fees.flash_loan_fee_sf,
                        "effective_flash_loan_fee_sf": effective_fee_sf,
                        "sample_principal_raw": amount,
                        "adapter_fee_raw": terms.origination_fee,
                        "independent_fee_raw": independent_fee,
                        "total_repayment_raw": terms.total_repayment()?,
                        "fee_calculation_matches": fee_matches,
                        "sdk_borrow_amount_matches_principal": encoded_amount(&borrow_ix.data) == Some(amount),
                        "sdk_repay_amount_matches_principal": encoded_amount(&repay_ix.data) == Some(amount),
                        "sdk_uses_reserve_supply_and_fee_vaults": instruction_args_match,
                        "transaction_submitted": false
                    })
                );

                if !fee_matches {
                    fee_mismatches += 1;
                }
                if !instruction_args_match {
                    instruction_mismatches += 1;
                }
                quoted += 1;
                Ok(())
            })();

            if let Err(error) = result {
                quote_rejections += 1;
                *quote_rejection_reasons
                    .entry(error.to_string())
                    .or_default() += 1;
                eprintln!(
                    "Kamino Devnet reserve {} probe rejected: {error}",
                    reserve.key
                );
            }
        }
    }

    println!(
        "{}",
        serde_json::json!({
            "event": "kamino_devnet_probe_summary",
            "reserve_accounts_found": reserve_rows.len(),
            "eligible_reserves": eligible.len(),
            "quoted_reserves": quoted,
            "decode_failed": decode_failed,
            "legacy_token_program_fields_inferred_from_mint_owner": legacy_token_program_fields,
            "decode_failure_reasons": decode_failure_reasons,
            "decode_failure_layouts": decode_failure_layouts,
            "decode_failure_samples": decode_failure_samples,
            "inactive_disabled_or_low_liquidity": inactive_or_disabled,
            "missing_reserves": missing_reserves,
            "quote_rejections": quote_rejections,
            "quote_rejection_reasons": quote_rejection_reasons,
            "fee_mismatches": fee_mismatches,
            "instruction_mismatches": instruction_mismatches,
            "elapsed_ms": discovery_started_at.elapsed().as_millis(),
            "transaction_signed": false,
            "transaction_submitted": false
        })
    );

    if quoted == 0 {
        return Err(
            "Kamino Devnet probe found no Reserve that passed full account/vault validation".into(),
        );
    }
    if fee_mismatches > 0 || instruction_mismatches > 0 {
        return Err(format!(
            "Kamino Devnet probe found fee mismatches={fee_mismatches} or instruction mismatches={instruction_mismatches}"
        )
        .into());
    }
    Ok(())
}
