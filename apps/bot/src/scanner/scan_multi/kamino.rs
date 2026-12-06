use super::*;

pub(super) fn select_active_kamino_reserves(
    rpc_urls: &[String],
    reserves: &[LoanReserve],
    flash: &KaminoKlendAdapter,
) -> Result<HashMap<Pubkey, LoanReserve>, Box<dyn Error>> {
    let mut best: HashMap<Pubkey, (LoanReserve, u64)> = HashMap::new();
    let mut inactive = 0usize;
    let mut decode_failed = 0usize;
    let mut missing = 0usize;
    let mut batch_failed = 0usize;

    for chunk in reserves.chunks(80) {
        let keys = chunk.iter().map(|reserve| reserve.key).collect::<Vec<_>>();
        let view = match fetch_snapshot_view(rpc_urls, &keys) {
            Ok(view) => view,
            Err(error) => {
                batch_failed += chunk.len();
                eprintln!("Kamino reserve snapshot batch skipped: {error}");
                continue;
            }
        };

        for reserve in chunk {
            let Some(snapshot) = view.get(&reserve.key) else {
                missing += 1;
                continue;
            };
            let state = match flash.decode_reserve(snapshot) {
                Ok(state) => state,
                Err(_) => {
                    decode_failed += 1;
                    continue;
                }
            };
            let available = state.available_liquidity();
            let fee_sf = state.config.fees.flash_loan_fee_sf;
            if state.status() != 0
                || state.is_emergency_mode()
                || fee_sf == u64::MAX
                || available == 0
            {
                inactive += 1;
                continue;
            }

            let replace = best
                .get(&reserve.mint)
                .map(|(_, current_available)| available > *current_available)
                .unwrap_or(true);
            if replace {
                best.insert(reserve.mint, (reserve.clone(), available));
            }
        }
    }

    eprintln!(
        "Kamino on-chain filter: active_mints={}, inactive_or_disabled={}, decode_failed={}, missing={}, rpc_batch_failed={}",
        best.len(), inactive, decode_failed, missing, batch_failed
    );
    if best.is_empty() {
        return Err(format!(
            "no flash-loanable Kamino reserves found across {} inventory entries",
            reserves.len()
        )
        .into());
    }

    Ok(best
        .into_iter()
        .map(|(mint, (reserve, _))| (mint, reserve))
        .collect())
}
