use super::{bounded_discovery_rounds, Engine};
use arb_errors::ArbError;
use arb_errors::ArbResult;
use arb_protocol_interface::DiscoveredKeys;
use arb_strategy::ArbLoop;
use arb_types::ClockContext;
use arb_types::SnapshotView;
use arb_types::SwapForY;

impl Engine {
    /// Build a coherent [`SnapshotView`] over `keys` (plus optional keys),
    /// preferring [`AccountStore::bundle_live`] when WebSocket subscriptions
    /// are confirmed so unchanged accounts do not trip zero-skew rejection.
    pub fn bundle_keys(
        &self,
        keys: &[solana_pubkey::Pubkey],
        optional_keys: &[solana_pubkey::Pubkey],
        clock: ClockContext,
    ) -> ArbResult<SnapshotView> {
        if let Some(confirmed) = &self.confirmed_live_keys {
            let clock_id = solana_sdk::sysvar::clock::ID;
            let mut with_clock = Vec::with_capacity(keys.len() + 1);
            with_clock.push(clock_id);
            for key in keys {
                if *key != clock_id {
                    with_clock.push(*key);
                }
            }
            let guard = confirmed
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match self
                .store
                .bundle_live(&with_clock, optional_keys, &clock_id, &guard, 0)
            {
                Ok(view) => return Ok(view),
                Err(ArbError::State(arb_errors::StateError::Uncertain))
                    if !self.store.is_uncertain() => {}
                Err(err) => return Err(err),
            }
        }
        // Optional accounts must never poison a coherent required bundle:
        // a stale optional snapshot hydrated by an earlier batch (minutes
        // and hundreds of slots old) previously made every same-slot
        // bundle reject as incoherent even though the required set was
        // fetched atomically this round. Include an optional key only
        // when its stored slot lies inside the required keys' slot range,
        // so inclusion can never widen the spread. Excluded optionals are
        // simply absent from the view; adapters that truly need them
        // reject at quote time with a classified missing-account reason.
        let mut fallback_keys = keys.to_vec();
        let required_slot_range = keys
            .iter()
            .filter_map(|key| self.store.get(key).map(|snap| snap.slot.0))
            .fold(None::<(u64, u64)>, |acc, slot| {
                Some(match acc {
                    None => (slot, slot),
                    Some((min, max)) => (min.min(slot), max.max(slot)),
                })
            });
        for key in optional_keys {
            if let Some(snap) = self.store.get(key) {
                let slot_consistent = match required_slot_range {
                    Some((min, max)) => (min..=max).contains(&snap.slot.0),
                    None => false,
                };
                if slot_consistent && !fallback_keys.contains(key) {
                    fallback_keys.push(*key);
                }
            }
        }
        self.store.bundle(
            &fallback_keys,
            clock,
            self.risk.max_slot_skew,
            self.effective_max_staleness_slots(),
        )
    }

    /// Builds a coherent view for `loop_def` at `clock` by repeating discovery and fetching until the discovered key set reaches a fixpoint.
    /// Fails if the key set does not converge within the configured discovery-round bound, rather than quoting partial pool state.
    pub fn build_view(&self, loop_def: &ArbLoop, clock: ClockContext) -> ArbResult<SnapshotView> {
        let bootstrap_keys = [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ];
        let bootstrap = self.bundle_keys(&bootstrap_keys, &[], clock)?;

        let mut keys = self.discover_keys(loop_def, &bootstrap)?;
        let mut view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;

        let max_rounds = bounded_discovery_rounds(self.strategy.max_discovery_rounds);
        for _ in 0..max_rounds {
            let next_keys = self.discover_keys(loop_def, &view)?;
            if next_keys == keys {
                // Fixpoint: `view` was built from exactly this key set.
                return Ok(view);
            }
            keys = next_keys;
            view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;
        }

        Err(ArbError::Protocol(format!(
            "account discovery did not converge within {max_rounds} rounds for loop \
             (pools {}, {}); refusing to build a view from partial pool state",
            loop_def.pool_a, loop_def.pool_b
        )))
    }

    /// Discover the full working set (required + optional accounts) for one
    /// loop from a bootstrapped view. Public so transport layers can grow
    /// their subscription/fetch key set before running a cycle.
    pub fn discover_keys(
        &self,
        loop_def: &ArbLoop,
        bootstrap: &SnapshotView,
    ) -> ArbResult<DiscoveredKeys> {
        let mut keys = self.discover_keys_once(loop_def, bootstrap)?;
        let max_rounds = bounded_discovery_rounds(self.strategy.max_discovery_rounds);

        // Expand the bootstrap view with every dependency already present in
        // AccountStore, then re-run protocol discovery. This is essential for
        // adapters whose first pass returns a bitmap/extension account as
        // optional: once hydrated, that account reveals the directional
        // TickArrays required by the exact quote.
        for _ in 0..max_rounds {
            let mut available_required = vec![
                loop_def.flash_reserve,
                loop_def.loan_mint,
                loop_def.pool_a,
                loop_def.pool_b,
            ];
            available_required.extend(
                keys.required
                    .iter()
                    .filter(|key| self.store.get(key).is_some())
                    .copied(),
            );
            available_required.sort_unstable();
            available_required.dedup();
            // Present optional accounts are offered as optional (slot-
            // consistency filtered inside `bundle_keys`), so a stale
            // optional snapshot from an earlier hydration batch cannot
            // make the required bundle incoherent; fresh optionals still
            // expand discovery exactly as before.
            let available_optional: Vec<solana_pubkey::Pubkey> = keys
                .optional
                .iter()
                .filter(|key| self.store.get(key).is_some())
                .copied()
                .collect();
            let view = match self.bundle_keys(
                &available_required,
                &available_optional,
                bootstrap.clock,
            ) {
                Ok(view) => view,
                // Enrichment is best-effort: present-in-store keys may span
                // hydration batches at very different slots (initial
                // snapshot vs per-loop rebuild waves), which is incoherent
                // as a bundle but says nothing about the bootstrap-derived
                // key set. Return that set; HTTP fetch rounds unify the
                // slots and a later discovery call can enrich then.
                // Genuine missing/uncertain errors still propagate.
                Err(err @ ArbError::Snapshot(arb_types::SnapshotRejection::Incoherent { .. })) => {
                    tracing::debug!(
                        error = %err,
                        "discovery enrichment bundle incoherent; continuing with bootstrap-derived keys"
                    );
                    return Ok(keys);
                }
                Err(err) => return Err(err),
            };
            let next_keys = self.discover_keys_once(loop_def, &view)?;
            if next_keys == keys {
                return Ok(keys);
            }
            keys = next_keys;
        }

        Err(ArbError::Protocol(format!(
            "account discovery did not converge within {max_rounds} rounds for loop (pools {}, {}); refusing to quote partial dependencies",
            loop_def.pool_a, loop_def.pool_b
        )))
    }

    fn discover_keys_once(
        &self,
        loop_def: &ArbLoop,
        bootstrap: &SnapshotView,
    ) -> ArbResult<DiscoveredKeys> {
        let mut merged = DiscoveredKeys {
            required: self
                .flash
                .required_accounts(&loop_def.flash_reserve, bootstrap)?,
            optional: Vec::new(),
        };

        let pair_a = self.dex.pool_mints(&loop_def.pool_a, bootstrap)?;
        let swap_for_y_a = if pair_a.x == loop_def.loan_mint {
            SwapForY::X_TO_Y
        } else if pair_a.y == loop_def.loan_mint {
            SwapForY::Y_TO_X
        } else {
            return Err(ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            )));
        };
        let mid_mint = pair_a.other(&loop_def.loan_mint).ok_or_else(|| {
            ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            ))
        })?;

        for (pool, _input_mint, swap_for_y) in [
            (&loop_def.pool_a, &loop_def.loan_mint, swap_for_y_a),
            (&loop_def.pool_b, &mid_mint, {
                let pair_b = self.dex.pool_mints(&loop_def.pool_b, bootstrap)?;
                if pair_b.x == mid_mint {
                    SwapForY::X_TO_Y
                } else if pair_b.y == mid_mint {
                    SwapForY::Y_TO_X
                } else {
                    return Err(ArbError::Routing(format!(
                        "pool {}: mid mint {} is not a pool side",
                        loop_def.pool_b, mid_mint
                    )));
                }
            }),
        ] {
            let discovered = self
                .dex
                .discover_account_keys(pool, bootstrap, swap_for_y)?;
            merged.required.extend(discovered.required);
            merged.optional.extend(discovered.optional);
        }
        merged.required.sort_unstable();
        merged.required.dedup();
        merged.optional.sort_unstable();
        merged.optional.dedup();
        Ok(merged)
    }

    pub(super) fn bundle_with_optionals(
        &self,
        keys: &DiscoveredKeys,
        bootstrap: &SnapshotView,
        clock: ClockContext,
    ) -> ArbResult<SnapshotView> {
        let _ = bootstrap;
        self.bundle_keys(&keys.required, &keys.optional, clock)
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::super::*;
    use super::*;
    use crate::{SimulationReport, Simulator};
    use arb_config::AppMode;
    use arb_ingestion::AccountUpdate;
    use arb_protocol_interface::{FlashLoanTerms, ProtocolQuote};
    use arb_strategy::risk::KillSwitch;
    use arb_types::{ProviderId, Slot, TokenPair, UnixTimestampNs};
    use solana_instruction::Instruction;
    use solana_pubkey::Pubkey;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SLOT: u64 = 200;

    /// A DEX whose discovered key set depends on what the current view already
    /// holds, so successive discovery rounds grow the set deterministically.
    /// `diverge` makes every call surface a brand-new (already-fetched) key so
    /// the set never reaches a fixpoint.
    struct ScriptedDex {
        program: Pubkey,
        loan: Pubkey,
        mid: Pubkey,
        trigger: Pubkey,
        extra: Pubkey,
        diverge: bool,
        filler: Vec<Pubkey>,
        calls: Arc<AtomicUsize>,
    }

    impl DexAdapter for ScriptedDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Ok(TokenPair {
                x: self.loan,
                y: self.mid,
            })
        }

        fn mint_identity(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<arb_protocol_interface::MintIdentity> {
            Ok(arb_protocol_interface::MintIdentity {
                token_program: Pubkey::default(),
                decimals: 9,
            })
        }

        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.diverge {
                let n = self.calls.load(Ordering::SeqCst);
                let mut required = vec![self.trigger];
                required.extend(self.filler.iter().take(n).copied());
                return Ok(DiscoveredKeys {
                    required,
                    optional: Vec::new(),
                });
            }
            let mut required = vec![self.trigger];
            if bootstrap.get(&self.trigger).is_some() {
                required.push(self.extra);
            }
            Ok(DiscoveredKeys {
                required,
                optional: Vec::new(),
            })
        }

        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            unimplemented!("discovery tests never quote")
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
            unimplemented!("discovery tests never build")
        }
    }

    struct MockFlash {
        program: Pubkey,
        reserve: Pubkey,
    }

    impl FlashLoanSource for MockFlash {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn flash_loan_terms(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            unimplemented!("discovery tests never price")
        }

        #[allow(clippy::too_many_arguments)]
        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &FlashLoanTerms,
            _user: &Pubkey,
            _user_destination_liquidity: &Pubkey,
            _repay_source_liquidity: &Pubkey,
            _borrow_instruction_index: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            unimplemented!("discovery tests never build")
        }

        fn required_accounts(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![self.reserve])
        }
    }

    struct NoopSim;
    impl Simulator for NoopSim {
        fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
            unimplemented!("discovery tests never simulate")
        }
    }

    fn put(store: &AccountStore, key: Pubkey, slot: u64) {
        store
            .apply(AccountUpdate {
                pubkey: key,
                owner: Pubkey::new_unique(),
                data: std::sync::Arc::from(&[0u8; 8][..]),
                slot,
                write_version: 1,
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            })
            .expect("apply");
    }

    fn engine(
        dex: Arc<dyn DexAdapter>,
        flash: Arc<dyn FlashLoanSource>,
        store: Arc<AccountStore>,
        max_slot_skew: u64,
        max_staleness_slots: u64,
    ) -> Engine {
        let risk = RiskConfig {
            max_slot_skew,
            max_staleness_slots,
            ..RiskConfig::default()
        };
        let executor = Executor::new(
            crate::ExecutionPolicy {
                app_mode: AppMode::Shadow,
                enable_live_submit: false,
                cluster_is_mainnet_beta: false,
            },
            Box::new(NoopSim),
            None,
            KillSwitch::new(),
        );
        Engine::new(
            dex,
            flash,
            store,
            risk,
            StrategyConfig::default(),
            executor,
            Vec::new(),
        )
    }

    fn loop_def(reserve: Pubkey, loan: Pubkey, a: Pubkey, b: Pubkey) -> ArbLoop {
        ArbLoop {
            flash_reserve: reserve,
            loan_mint: loan,
            pool_a: a,
            pool_b: b,
        }
    }

    fn clock() -> ClockContext {
        ClockContext {
            slot: Slot(SLOT),
            epoch: 42,
            unix_timestamp: 1_800_000_000,
        }
    }

    #[test]
    fn multiple_discovery_rounds_converge_and_include_revealed_account() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();
        let extra = Pubkey::new_unique();
        let calls = Arc::new(AtomicUsize::new(0));

        let store = AccountStore::new();
        for k in [reserve, loan, a, b, trigger, extra] {
            put(&store, k, SLOT);
        }
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra,
            diverge: false,
            filler: Vec::new(),
            calls: Arc::clone(&calls),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let view = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .expect("converges");
        // `extra` only becomes discoverable after `trigger` is in the view, so
        // its presence proves more than one discovery round ran.
        assert!(view.get(&trigger).is_some());
        assert!(
            view.get(&extra).is_some(),
            "second-round account must be present"
        );
        // 2 pools * (initial + 2 loop rounds + 1 fixpoint check) = 8 calls.
        assert!(calls.load(Ordering::SeqCst) >= 6, "multiple rounds ran");
    }

    #[test]
    fn missing_required_account_rejects() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let missing = Pubkey::new_unique(); // never put in the store

        let store = AccountStore::new();
        for k in [reserve, loan, a, b] {
            put(&store, k, SLOT);
        }
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger: missing, // required key absent from the store
            extra: Pubkey::new_unique(),
            diverge: false,
            filler: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn missing_optional_account_is_tolerated() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();
        let optional = Pubkey::new_unique(); // optional, absent from the store

        let store = AccountStore::new();
        for k in [reserve, loan, a, b, trigger] {
            put(&store, k, SLOT);
        }
        // A dex that reports `optional` as an optional key.
        struct OptDex {
            program: Pubkey,
            loan: Pubkey,
            mid: Pubkey,
            trigger: Pubkey,
            optional: Pubkey,
        }
        impl DexAdapter for OptDex {
            fn program_id(&self) -> Pubkey {
                self.program
            }
            fn pool_mints(&self, _p: &Pubkey, _v: &SnapshotView) -> ArbResult<TokenPair> {
                Ok(TokenPair {
                    x: self.loan,
                    y: self.mid,
                })
            }
            fn mint_identity(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                _mint: &Pubkey,
            ) -> ArbResult<arb_protocol_interface::MintIdentity> {
                Ok(arb_protocol_interface::MintIdentity {
                    token_program: Pubkey::default(),
                    decimals: 9,
                })
            }
            fn discover_account_keys(
                &self,
                _p: &Pubkey,
                _b: &SnapshotView,
                _s: SwapForY,
            ) -> ArbResult<DiscoveredKeys> {
                Ok(DiscoveredKeys {
                    required: vec![self.trigger],
                    optional: vec![self.optional],
                })
            }
            fn quote_exact_in(
                &self,
                _p: &Pubkey,
                _v: &SnapshotView,
                _a: u64,
                _s: SwapForY,
            ) -> ArbResult<ProtocolQuote> {
                unimplemented!()
            }
            fn build_swap_instruction(
                &self,
                _p: &Pubkey,
                _v: &SnapshotView,
                _q: &ProtocolQuote,
                _m: u64,
                _u: &Pubkey,
                _i: &Pubkey,
                _o: &Pubkey,
            ) -> ArbResult<Instruction> {
                unimplemented!()
            }
        }
        let dex = Arc::new(OptDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            optional,
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let view = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .expect("optional absence is tolerated");
        assert!(view.get(&trigger).is_some());
        assert!(view.get(&optional).is_none());
    }

    #[test]
    fn non_converging_discovery_is_rejected() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();
        let filler: Vec<Pubkey> = (0..64).map(|_| Pubkey::new_unique()).collect();

        let store = AccountStore::new();
        for k in [reserve, loan, a, b, trigger] {
            put(&store, k, SLOT);
        }
        for k in &filler {
            put(&store, *k, SLOT);
        }
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra: Pubkey::new_unique(),
            diverge: true,
            filler,
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(
            err.to_string().contains("did not converge"),
            "expected non-convergence rejection, got {err}"
        );
    }

    #[test]
    fn stale_snapshot_is_rejected() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();

        let store = AccountStore::new();
        // One bootstrap account is far older than the head slot.
        put(&store, reserve, SLOT);
        put(&store, loan, SLOT);
        put(&store, a, SLOT - 100);
        put(&store, b, SLOT);
        put(&store, trigger, SLOT);
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra: Pubkey::new_unique(),
            diverge: false,
            filler: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        // max_staleness_slots = 10, age = 100 -> stale.
        let eng = engine(dex, flash, Arc::new(store), 100, 10);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(err.to_string().contains("stale"), "{err}");
    }

    #[test]
    fn slot_inconsistency_is_rejected() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();

        let store = AccountStore::new();
        // Slots spread across the bundle exceed max_slot_skew.
        put(&store, reserve, SLOT);
        put(&store, loan, SLOT);
        put(&store, a, SLOT - 50);
        put(&store, b, SLOT);
        put(&store, trigger, SLOT);
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra: Pubkey::new_unique(),
            diverge: false,
            filler: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        // Staleness large enough not to trip, skew = 2 < spread 50 -> incoherent.
        let eng = engine(dex, flash, Arc::new(store), 2, 1_000);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(err.to_string().contains("incoherent"), "{err}");
    }
}
