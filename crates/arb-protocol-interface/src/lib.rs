//! Protocol-agnostic DEX adapter surface.
//!
//! Contract (docs/06 + AGENTS.md):
//! - Adapters never open RPC/WebSocket connections; every account they need must
//!   already be present in the [`SnapshotView`] supplied by the ingestion layer.
//! - Every quote carries full provenance (slot, provider, account digests).
//! - Adapters reject explicitly when any required account or state is missing;
//!   they never substitute defaults for missing data.
//! - Instructions are built only from state that was quoted, never re-fetched.

use arb_errors::{ArbError, ArbResult};
use arb_types::{QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

/// A protocol-native exact-in quote with complete accounting of what it consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolQuote {
    /// Output token units the swapper receives (transfer-fee excluded).
    pub amount_out: u64,
    /// Input token units actually consumed, including protocol-native fees that
    /// are charged on input. Equal to `amount_in` for fee-on-output pools.
    pub consumed_input: u64,
    /// Total LP fee charged, in input-mint units (input-fee) or output-mint
    /// units (output-fee), matching the protocol's own accounting.
    pub fee: u64,
    /// Share of `fee` routed to the protocol treasury, same denomination as `fee`.
    pub protocol_fee: u64,
    /// Direction the quote was computed for; required to rebuild the exact
    /// account set of the matching swap instruction.
    pub swap_for_y: SwapForY,
    /// Pool-internal bin id the swap lands on, when the protocol exposes one.
    pub end_bin: Option<i32>,
    /// Auxiliary accounts the quote actually traversed (bin arrays, tick arrays).
    pub traversed_aux_accounts: Vec<Pubkey>,
    /// Every account that must be readable (and, where required, writable) for
    /// the matching swap instruction to reproduce this quote.
    pub required_accounts: Vec<Pubkey>,
    /// Slot/provider/digest provenance of the state this quote was computed from.
    pub provenance: QuoteProvenance,
}

impl ProtocolQuote {
    /// Amount that reaches the pool in protocol-native units, i.e. input after
    /// any input-side fees. For DLMM with fee-on-input this equals
    /// `amount_out`-side semantics of the on-chain program.
    pub fn effective_input(&self) -> u64 {
        self.consumed_input
    }
}

/// Fail reasons that are intrinsic to adapter/pool compatibility, surfaced as
/// typed rejections so the router can blacklist a pool deterministically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterRejection {
    /// Pool state cannot be decoded or is structurally incompatible.
    PoolState(String),
    /// A required account is absent from the snapshot view.
    MissingAccount(String),
    /// The pool/mint configuration is supported for quoting but not for
    /// instruction building under current policy (e.g. transfer hooks).
    Unsupported(String),
}

impl From<AdapterRejection> for ArbError {
    fn from(r: AdapterRejection) -> Self {
        match r {
            AdapterRejection::PoolState(m) => ArbError::Protocol(format!("pool state: {m}")),
            AdapterRejection::MissingAccount(m) => ArbError::Protocol(format!("missing: {m}")),
            AdapterRejection::Unsupported(m) => ArbError::Protocol(format!("unsupported: {m}")),
        }
    }
}

/// One DEX integration. Implemented by protocol crates (`arb-meteora-dlmm`,
/// future `arb-raydium-cpmm`, ...); consumed by the routing/optimizer layer.
pub trait DexAdapter: Send + Sync {
    /// On-chain program this adapter builds instructions for.
    fn program_id(&self) -> Pubkey;

    /// Canonical (x, y) mints of `pool`, decoded from the snapshot view.
    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair>;

    /// Quote an exact-in swap of `amount_in` raw input-mint units.
    /// `swap_for_y = X_TO_Y` means sell X, buy Y.
    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote>;

    /// Build the swap instruction reproducing `quote` on-chain.
    /// `min_amount_out` is the slippage bound; `user*` are the trader's token
    /// accounts. Must succeed whenever `quote_exact_in` succeeded with the
    /// same view, and must reject (never silently degrade) otherwise.
    #[allow(clippy::too_many_arguments)]
    fn build_swap_instruction(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        quote: &ProtocolQuote,
        min_amount_out: u64,
        user: &Pubkey,
        user_token_in: &Pubkey,
        user_token_out: &Pubkey,
    ) -> ArbResult<Instruction>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn view() -> SnapshotView {
        let p = Pubkey::new_unique();
        let snap = AccountSnapshot {
            pubkey: p,
            owner: Pubkey::new_unique(),
            data: Arc::from(&[0u8, 1, 2, 3][..]),
            slot: Slot(7),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        };
        SnapshotView::new(
            ClockContext {
                slot: Slot(7),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::from([(p, snap)]),
        )
    }

    struct RejectingAdapter;

    impl DexAdapter for RejectingAdapter {
        fn program_id(&self) -> Pubkey {
            Pubkey::new_unique()
        }

        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Err(AdapterRejection::PoolState("not decodable".into()).into())
        }

        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Err(AdapterRejection::MissingAccount("bin_array".into()).into())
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
            Err(AdapterRejection::Unsupported("transfer hook".into()).into())
        }
    }

    #[test]
    fn rejections_are_explicit_and_typed() {
        let a = RejectingAdapter;
        let v = view();
        let pool = Pubkey::new_unique();

        assert!(a.program_id() != pool);
        assert!(a.pool_mints(&pool, &v).is_err());

        let q_err = a.quote_exact_in(&pool, &v, 100, SwapForY::X_TO_Y).unwrap_err();
        assert!(q_err.to_string().contains("missing: bin_array"), "{q_err}");

        let i_err = a
            .build_swap_instruction(
                &pool,
                &v,
                &ProtocolQuote {
                    amount_out: 1,
                    consumed_input: 1,
                    fee: 0,
                    protocol_fee: 0,
                    swap_for_y: SwapForY::X_TO_Y,
                    end_bin: None,
                    traversed_aux_accounts: vec![],
                    required_accounts: vec![],
                    provenance: QuoteProvenance::from_snapshots(&v.clock, UnixTimestampNs(0), []),
                },
                1,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
            )
            .unwrap_err();
        assert!(i_err.to_string().contains("unsupported: transfer hook"), "{i_err}");
    }

    #[test]
    fn effective_input_passes_through() {
        let q = ProtocolQuote {
            amount_out: 90,
            consumed_input: 100,
            fee: 10,
            protocol_fee: 1,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: Some(42),
            traversed_aux_accounts: vec![Pubkey::new_unique()],
            required_accounts: vec![],
            provenance: QuoteProvenance::from_snapshots(&view().clock, UnixTimestampNs(1), []),
        };
        assert_eq!(q.effective_input(), 100);
        assert_eq!(q.end_bin, Some(42));
    }
}
