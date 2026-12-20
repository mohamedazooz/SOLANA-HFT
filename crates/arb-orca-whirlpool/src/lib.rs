//! Orca Whirlpool segment source.
//!
//! This is not a Raydium `ClmmState` and it does not reuse Raydium tick math.
//! The workspace has no pinned `orca-so/whirlpools` revision with a
//! differential quote test (the published Rust SDK 8 line also pulls a
//! different Solana major than this adapter line). Until that pin exists,
//! every quote and swap build fails closed.

use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, DiscoveredKeys, MintIdentity, ProtocolQuote};
use arb_types::{SnapshotView, SwapForY, TokenPair};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

/// Deployed Whirlpool program. Recorded so a future pin cannot silently
/// target a different program. Quoting stays disabled.
pub const WHIRLPOOL_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc");

const INCOMPLETE: &str = "orca whirlpool adapter is incomplete: no pinned whirlpools program/SDK revision is differential-tested in this workspace; refusing to quote";

/// Fail-closed Whirlpool adapter. `quote_enabled` stays false.
#[derive(Debug, Clone, Copy)]
pub struct OrcaWhirlpoolAdapter {
    program_id: Pubkey,
    quote_enabled: bool,
}

impl OrcaWhirlpoolAdapter {
    pub fn incomplete() -> Self {
        Self {
            program_id: WHIRLPOOL_PROGRAM_ID,
            quote_enabled: false,
        }
    }

    fn refuse(&self) -> ArbResult<()> {
        if self.quote_enabled {
            return Err(ArbError::Protocol(
                "orca whirlpool quote flag was enabled without a differential-tested swap implementation"
                    .into(),
            ));
        }
        Err(ArbError::Protocol(INCOMPLETE.into()))
    }
}

impl DexAdapter for OrcaWhirlpoolAdapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
        self.refuse()?;
        Err(ArbError::Protocol(INCOMPLETE.into()))
    }

    fn mint_identity(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        self.refuse()?;
        Err(ArbError::Protocol(INCOMPLETE.into()))
    }

    fn discover_account_keys(
        &self,
        _pool: &Pubkey,
        _bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        self.refuse()?;
        Err(ArbError::Protocol(INCOMPLETE.into()))
    }

    fn quote_exact_in(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _amount_in: u64,
        _swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        self.refuse()?;
        Err(ArbError::Protocol(INCOMPLETE.into()))
    }

    fn swap_boundary_capacities(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
        out: &mut [u128; 4],
    ) -> usize {
        out.fill(0);
        0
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
        self.refuse()?;
        Err(ArbError::Protocol(INCOMPLETE.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, Slot, SnapshotView};
    use std::collections::HashMap;

    fn view() -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::new(),
        )
    }

    #[test]
    fn incomplete_adapter_refuses_to_quote_and_reports_no_breakpoints() {
        let adapter = OrcaWhirlpoolAdapter::incomplete();
        assert!(!adapter.quote_enabled);
        assert_eq!(adapter.program_id(), WHIRLPOOL_PROGRAM_ID);
        let err = adapter
            .quote_exact_in(&Pubkey::new_unique(), &view(), 1, SwapForY::X_TO_Y)
            .expect_err("must refuse");
        assert!(err.to_string().contains("incomplete"), "{err}");
        let mut capacities = [9u128; 4];
        assert_eq!(
            adapter.swap_boundary_capacities(
                &Pubkey::new_unique(),
                &view(),
                SwapForY::X_TO_Y,
                &mut capacities
            ),
            0
        );
        assert_eq!(capacities, [0; 4]);
    }
}
