//! Multi-DEX dispatch: one [`DexAdapter`] front-end that routes every call to
//! the protocol adapter owning the pool account's program.
//!
//! Dispatch is by the pool account's on-chain owner as recorded in the
//! snapshot view — the same property the runtime itself dispatches on — so a
//! loop can mix pools from different programs (e.g. Meteora DLMM against
//! Raydium CPMM/CLMM) with no configuration beyond the pool keys. Both quote
//! and instruction building resolve through the identical selection rule,
//! which keeps the provenance-digest parity contract intact.

use arb_errors::{ArbError, ArbResult};
use arb_types::{SnapshotView, SwapForY, TokenPair};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use std::sync::Arc;

use crate::{
    AnalyticCurveProfile, DepthBoundary, DexAdapter, DiscoveredKeys, PoolDepth, PoolMechanism,
    ProtocolQuote,
};

/// Routes [`DexAdapter`] calls to the child adapter whose program owns the
/// pool account. Child order is preserved for iteration; selection never
/// depends on it.
pub struct MultiDexRouter {
    adapters: Vec<Arc<dyn DexAdapter>>,
}

impl std::fmt::Debug for MultiDexRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let programs: Vec<String> = self
            .adapters
            .iter()
            .map(|a| a.program_id().to_string())
            .collect();
        f.debug_struct("MultiDexRouter")
            .field("programs", &programs)
            .finish()
    }
}

impl MultiDexRouter {
    /// Register child adapters. Duplicate program owners are rejected at
    /// construction: two adapters claiming the same program would make
    /// dispatch ambiguous.
    pub fn new(adapters: Vec<Arc<dyn DexAdapter>>) -> ArbResult<Self> {
        for i in 0..adapters.len() {
            for j in i + 1..adapters.len() {
                if adapters[i].program_id() == adapters[j].program_id() {
                    return Err(ArbError::Routing(format!(
                        "duplicate adapter program {}",
                        adapters[i].program_id()
                    )));
                }
            }
        }
        Ok(Self { adapters })
    }

    /// Registered child adapters in registration order.
    pub fn adapters(&self) -> &[Arc<dyn DexAdapter>] {
        &self.adapters
    }

    /// Verification status of the registered adapter owning `program_id`, or
    /// `None` if no adapter is registered for that program.
    pub fn pool_verification_status(
        &self,
        program_id: &Pubkey,
    ) -> Option<crate::AdapterVerificationStatus> {
        self.adapters
            .iter()
            .find(|a| a.program_id() == *program_id)
            .map(|a| a.verification_status())
    }

    /// Resolve the child adapter for `pool` from the pool account's owner in
    /// the view. The account must already be present: adapters never fetch,
    /// and neither does the router.
    fn select(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<&Arc<dyn DexAdapter>> {
        let owner = view
            .get(pool)
            .map(|s| s.owner)
            .ok_or_else(|| ArbError::Routing(format!("pool {pool}: account absent from view")))?;
        self.adapters
            .iter()
            .find(|a| a.program_id() == owner)
            .ok_or_else(|| {
                ArbError::Routing(format!(
                    "pool {pool}: owner program {owner} matches no registered adapter"
                ))
            })
    }
}

impl DexAdapter for MultiDexRouter {
    /// Program of the first registered child. Meaningful only as a fixture
    /// owner default; routing itself never consults it.
    fn program_id(&self) -> Pubkey {
        self.adapters
            .first()
            .map(|a| a.program_id())
            .unwrap_or_default()
    }

    fn mechanism(&self, pool: &Pubkey, view: &SnapshotView) -> PoolMechanism {
        self.select(pool, view)
            .map(|a| a.mechanism(pool, view))
            .unwrap_or(PoolMechanism::Unknown)
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        self.select(pool, view)?.pool_mints(pool, view)
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<crate::MintIdentity> {
        self.select(pool, view)?.mint_identity(pool, view, mint)
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        self.select(pool, bootstrap)?
            .discover_account_keys(pool, bootstrap, swap_for_y)
    }

    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        self.select(pool, view)?
            .quote_exact_in(pool, view, amount_in, swap_for_y)
    }

    fn depth_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        self.select(pool, view)
            .ok()
            .and_then(|a| a.depth_profile(pool, view, swap_for_y))
    }

    fn depth_boundaries(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        self.select(pool, view)
            .ok()
            .and_then(|a| a.depth_boundaries(pool, view, swap_for_y))
    }

    fn swap_boundary_capacities(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128; 4],
    ) -> usize {
        match self.select(pool, view) {
            Ok(adapter) => adapter.swap_boundary_capacities(pool, view, swap_for_y, out),
            Err(_) => {
                out.fill(0);
                0
            }
        }
    }

    fn swap_boundary_capacities_into(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> crate::BoundaryFill {
        match self.select(pool, view) {
            Ok(adapter) => adapter.swap_boundary_capacities_into(pool, view, swap_for_y, out),
            Err(_) => {
                out.fill(0);
                crate::BoundaryFill::unsupported_only()
            }
        }
    }

    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        self.select(pool, view)
            .ok()
            .and_then(|adapter| adapter.analytic_curve_profile(pool, view, swap_for_y))
    }

    fn analytic_curve_profile_rejection_reason(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<String> {
        match self.select(pool, view) {
            Ok(adapter) => adapter.analytic_curve_profile_rejection_reason(pool, view, swap_for_y),
            Err(err) => Some(err.to_string()),
        }
    }

    fn build_swap_instruction(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        quote: &ProtocolQuote,
        min_amount_out: u64,
        user: &Pubkey,
        user_token_in: &Pubkey,
        user_token_out: &Pubkey,
    ) -> ArbResult<Instruction> {
        self.select(pool, view)?.build_swap_instruction(
            pool,
            view,
            quote,
            min_amount_out,
            user,
            user_token_in,
            user_token_out,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{
        AccountSnapshot, ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion,
    };
    use std::collections::HashMap;

    struct StubAdapter {
        program: Pubkey,
        verification_status: crate::AdapterVerificationStatus,
    }

    impl StubAdapter {
        fn unverified(program: Pubkey) -> Self {
            Self {
                program,
                verification_status: crate::AdapterVerificationStatus::Unverified,
            }
        }
    }

    impl DexAdapter for StubAdapter {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn verification_status(&self) -> crate::AdapterVerificationStatus {
            self.verification_status
        }

        fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
            let _ = view
                .get(pool)
                .ok_or_else(|| ArbError::Routing("absent".into()))?;
            Ok(TokenPair::new(self.program, Pubkey::new_unique()))
        }

        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Ok(DiscoveredKeys {
                required: vec![self.program],
                optional: Vec::new(),
            })
        }

        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Ok(ProtocolQuote {
                amount_out: amount_in,
                consumed_input: amount_in,
                fee: 0,
                fee_mint: Pubkey::default(),
                protocol_fee: 0,
                creator_fee: 0,
                creator_fee_mint: Pubkey::default(),
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: None,
                spot_price_x64: None,
                price_impact_bps: Some(0),
                next_initialized_tick: None,
                swap_for_y,
                end_bin: None,
                traversed_aux_accounts: Vec::new(),
                required_accounts: Vec::new(),
                provenance: arb_types::QuoteProvenance::from_snapshots(
                    &ClockContext {
                        slot: Slot(1),
                        epoch: 0,
                        unix_timestamp: 0,
                    },
                    UnixTimestampNs(0),
                    &[],
                ),
            })
        }

        fn build_swap_instruction(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> ArbResult<Instruction> {
            Ok(Instruction::new_with_bytes(self.program, &[1], vec![]))
        }
    }

    fn snapshot(pool: Pubkey, owner: Pubkey) -> (Pubkey, AccountSnapshot) {
        (
            pool,
            AccountSnapshot {
                pubkey: pool,
                owner,
                data: Arc::from(&[7u8; 16][..]),
                slot: Slot(1),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            },
        )
    }

    fn view_of(entries: Vec<(Pubkey, AccountSnapshot)>) -> SnapshotView {
        let clock = ClockContext {
            slot: Slot(1),
            epoch: 0,
            unix_timestamp: 0,
        };
        SnapshotView::new(clock, HashMap::from_iter(entries))
    }

    #[test]
    fn dispatches_by_pool_owner() {
        let a = Arc::new(StubAdapter::unverified(Pubkey::new_from_array([1u8; 32])));
        let b = Arc::new(StubAdapter::unverified(Pubkey::new_from_array([2u8; 32])));
        let programs = (a.program_id(), b.program_id());
        let router = MultiDexRouter::new(vec![a, b]).expect("no duplicates");

        let pool = Pubkey::new_from_array([9u8; 32]);
        let view = view_of(vec![snapshot(pool, programs.1)]);
        let mints = router.pool_mints(&pool, &view).expect("routed to b");
        assert_eq!(mints.x, programs.1);

        let keys = router
            .discover_account_keys(&pool, &view, SwapForY::X_TO_Y)
            .expect("routed");
        assert_eq!(keys.required, vec![programs.1]);

        let quote = router
            .quote_exact_in(&pool, &view, 100, SwapForY::X_TO_Y)
            .expect("routed");
        assert_eq!(quote.amount_out, 100);

        let ix = router
            .build_swap_instruction(&pool, &view, &quote, 0, &pool, &pool, &pool)
            .expect("routed");
        assert_eq!(ix.program_id, programs.1);
        assert!(router
            .depth_boundaries(&pool, &view, SwapForY::X_TO_Y)
            .is_none());
    }

    #[test]
    fn rejects_unregistered_owner_and_absent_pool() {
        let a = Arc::new(StubAdapter::unverified(Pubkey::new_from_array([1u8; 32])));
        let router = MultiDexRouter::new(vec![a]).expect("ok");

        let pool = Pubkey::new_from_array([9u8; 32]);
        let stranger = Pubkey::new_from_array([3u8; 32]);
        let view = view_of(vec![snapshot(pool, stranger)]);
        let err = router.pool_mints(&pool, &view).unwrap_err();
        assert!(err.to_string().contains("matches no registered adapter"));

        let empty = view_of(vec![]);
        let err = router.pool_mints(&pool, &empty).unwrap_err();
        assert!(err.to_string().contains("absent from view"));
    }

    #[test]
    fn rejects_duplicate_programs() {
        let program = Pubkey::new_from_array([1u8; 32]);
        let err = MultiDexRouter::new(vec![
            Arc::new(StubAdapter::unverified(program)),
            Arc::new(StubAdapter::unverified(program)),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("duplicate adapter program"));
    }

    #[test]
    fn pool_verification_status_looks_up_by_program_id() {
        let prog_unverified = Pubkey::new_from_array([10u8; 32]);
        let prog_ref = Pubkey::new_from_array([11u8; 32]);
        let prog_live = Pubkey::new_from_array([12u8; 32]);
        let prog_unknown = Pubkey::new_from_array([99u8; 32]);
        let router = MultiDexRouter::new(vec![
            Arc::new(StubAdapter::unverified(prog_unverified)),
            Arc::new(StubAdapter {
                program: prog_ref,
                verification_status: crate::AdapterVerificationStatus::ReferenceTested,
            }),
            Arc::new(StubAdapter {
                program: prog_live,
                verification_status: crate::AdapterVerificationStatus::LiveApproved,
            }),
        ])
        .expect("router");

        assert_eq!(
            router.pool_verification_status(&prog_unverified),
            Some(crate::AdapterVerificationStatus::Unverified)
        );
        assert_eq!(
            router.pool_verification_status(&prog_ref),
            Some(crate::AdapterVerificationStatus::ReferenceTested)
        );
        assert_eq!(
            router.pool_verification_status(&prog_live),
            Some(crate::AdapterVerificationStatus::LiveApproved)
        );
        assert!(router
            .pool_verification_status(&prog_live)
            .expect("live")
            .is_live_eligible());
        assert!(!router
            .pool_verification_status(&prog_ref)
            .expect("ref")
            .is_live_eligible());
        assert_eq!(router.pool_verification_status(&prog_unknown), None);
    }
}
