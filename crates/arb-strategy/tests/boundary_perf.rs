//! Release-mode boundary enumeration & borrow-sizing performance and allocation benchmark.
//!
//! Run in release mode:
//!   cargo test --release -p arb-strategy --test boundary_perf -- --nocapture --test-threads=1

use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{
    BoundaryFill, DexAdapter, DiscoveredKeys, FlashLoanSource, FlashLoanTerms, MintIdentity,
    PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_strategy::optimizer::{optimize_loan_amount_with_tip, SizingBounds};
use arb_strategy::segments::{
    collect_breakpoints_into, collect_stack_breakpoints, interval_interior_samples, SegmentHop,
    INTERVAL_SAMPLES_PER_INTERVAL, MAX_INTERVAL_SAMPLES,
};
use arb_strategy::{evaluate_loop, ArbLoop, ExternalCosts};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, QuoteProvenance, Slot, SnapshotView, SwapForY,
    TokenPair, UnixTimestampNs, WriteVersion,
};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

struct CountingAllocator;

static COUNT_ACTIVE: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNT_ACTIVE.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure_allocs<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    COUNT_ACTIVE.store(true, Ordering::SeqCst);
    let out = f();
    COUNT_ACTIVE.store(false, Ordering::SeqCst);
    (
        out,
        ALLOC_COUNT.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
    )
}

const WSOL: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");

fn prov() -> QuoteProvenance {
    QuoteProvenance {
        slot: Slot(100),
        provider: ProviderId::new("perf"),
        account_digests: Vec::new(),
        computed_at_ns: UnixTimestampNs(1_000),
    }
}

fn empty_view() -> SnapshotView {
    let clock = ClockContext {
        slot: Slot(100),
        epoch: 1,
        unix_timestamp: 1_700_000_000,
    };
    let mut entries = HashMap::new();
    entries.insert(
        Pubkey::default(),
        AccountSnapshot {
            pubkey: Pubkey::default(),
            owner: Pubkey::default(),
            data: Arc::from([]),
            slot: Slot(100),
            write_version: WriteVersion(1),
            provider: ProviderId::new("perf"),
            received_at_ns: UnixTimestampNs(1_000),
        },
    );
    SnapshotView::new(clock, entries)
}

struct PerfFlash {
    program: Pubkey,
    mint: Pubkey,
    available: u64,
}

impl FlashLoanSource for PerfFlash {
    fn program_id(&self) -> Pubkey {
        self.program
    }
    fn flash_loan_terms(
        &self,
        _reserve: &Pubkey,
        _view: &SnapshotView,
        amount: u64,
    ) -> ArbResult<FlashLoanTerms> {
        let fee = (u128::from(amount) / 100_000).max(1) as u64;
        Ok(FlashLoanTerms {
            principal: amount,
            repay_amount: amount,
            origination_fee: fee,
            mint: self.mint,
            required_accounts: vec![],
            provenance: prov(),
        })
    }
    fn flash_fee_fraction(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<(u64, u64)> {
        Some((1, 100_000))
    }
    fn flash_fee_minimum_raw(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
        Some(1)
    }
    fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
        Some(self.available)
    }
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
        Err(ArbError::Protocol("unused".into()))
    }
    fn required_accounts(&self, _reserve: &Pubkey, _view: &SnapshotView) -> ArbResult<Vec<Pubkey>> {
        Ok(vec![])
    }
}

struct PerfDex {
    program: Pubkey,
    pool_a: Pubkey,
    _pool_b: Pubkey,
    mid: Pubkey,
    bins: Vec<(u64, u128, u128, u64)>,
    cpmm_rx: u128,
    cpmm_ry: u128,
}

impl DexAdapter for PerfDex {
    fn program_id(&self) -> Pubkey {
        self.program
    }
    fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
        Ok(TokenPair::new(WSOL, self.mid))
    }
    fn mint_identity(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        Ok(MintIdentity {
            token_program: Pubkey::default(),
            decimals: 9,
        })
    }
    fn mechanism(&self, pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        if *pool == self.pool_a {
            PoolMechanism::SingleBinLadder
        } else {
            PoolMechanism::ConstantProduct
        }
    }
    fn depth_profile(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        if *pool == self.pool_a {
            let &(cap, num, den, fee_bps) = self.bins.first()?;
            let rate_num = num.saturating_mul(10_000 - u128::from(fee_bps));
            let rate_den = den.saturating_mul(10_000);
            Some(PoolDepth {
                absorbable_input: u128::from(cap),
                marginal_rate: (rate_num, rate_den),
                first_step_depth: cap,
                step_bps: 10,
            })
        } else {
            let (rin, rout) = if swap_for_y.0 {
                (self.cpmm_rx, self.cpmm_ry)
            } else {
                (self.cpmm_ry, self.cpmm_rx)
            };
            Some(PoolDepth {
                absorbable_input: rin,
                marginal_rate: (rout * 9_990, rin * 10_000),
                first_step_depth: 1,
                step_bps: 1,
            })
        }
    }
    fn swap_boundary_capacities(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128; 4],
    ) -> usize {
        self.swap_boundary_capacities_into(pool, view, swap_for_y, out)
            .written
    }
    fn swap_boundary_capacities_into(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        if *pool != self.pool_a {
            return BoundaryFill::default();
        }
        let mut cumulative = 0u128;
        let mut written = 0usize;
        let mut truncated = false;
        for &(cap, _, _, _) in &self.bins {
            cumulative += u128::from(cap);
            if written == out.len() {
                truncated = true;
                break;
            }
            out[written] = cumulative;
            written += 1;
        }
        BoundaryFill {
            written,
            truncated,
            unsupported: false,
        }
    }
    fn discover_account_keys(
        &self,
        _pool: &Pubkey,
        _bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        Ok(DiscoveredKeys {
            required: vec![],
            optional: vec![],
        })
    }
    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        let out = if *pool == self.pool_a {
            let mut rem = u128::from(amount_in);
            let mut total = 0u128;
            for &(cap, num, den, fee_bps) in &self.bins {
                if rem == 0 {
                    break;
                }
                let take = rem.min(u128::from(cap));
                rem -= take;
                let net = take * (10_000 - u128::from(fee_bps)) / 10_000;
                total += net * num / den;
            }
            if rem > 0 {
                return Err(ArbError::Protocol("exceeds bin depth".into()));
            }
            u64::try_from(total).unwrap_or(u64::MAX)
        } else {
            let (rin, rout) = if swap_for_y.0 {
                (self.cpmm_rx, self.cpmm_ry)
            } else {
                (self.cpmm_ry, self.cpmm_rx)
            };
            let net = u128::from(amount_in) * 9_990 / 10_000;
            u64::try_from(rout * net / (rin + net)).unwrap_or(u64::MAX)
        };
        Ok(ProtocolQuote {
            amount_out: out,
            consumed_input: amount_in,
            fee: 0,
            fee_mint: WSOL,
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: WSOL,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![*pool],
            provenance: prov(),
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
        Err(ArbError::Protocol("unused".into()))
    }
}

#[test]
fn boundary_enumeration_zero_alloc_and_throughput_benchmark() {
    let view = empty_view();
    let mid = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let costs = ExternalCosts {
        network_fee_lamports: 30,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };

    for (label, bin_count) in [("small-3", 3usize), ("medium-16", 16), ("large-40", 40)] {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let bins: Vec<(u64, u128, u128, u64)> = (0..bin_count)
            .map(|i| (100, if i < bin_count - 2 { 120 } else { 85 }, 100, 10))
            .collect();
        let dex = PerfDex {
            program: Pubkey::new_unique(),
            pool_a,
            _pool_b: pool_b,
            mid,
            bins,
            cpmm_rx: 100_000_000,
            cpmm_ry: 100_000_000,
        };
        let flash = PerfFlash {
            program: Pubkey::new_unique(),
            mint: WSOL,
            available: 100_000,
        };
        let hops = [
            SegmentHop {
                pool: pool_a,
                swap_for_y: SwapForY::X_TO_Y,
            },
            SegmentHop {
                pool: pool_b,
                swap_for_y: SwapForY::Y_TO_X,
            },
        ];

        // 1) Measure stack-based collect_stack_breakpoints allocations (must be 0!)
        let (stack, stack_allocs, stack_bytes) =
            measure_allocs(|| collect_stack_breakpoints(&dex, &view, &hops, 1, 100_000));
        assert_eq!(
            stack_allocs, 0,
            "{label}: collect_stack_breakpoints must make 0 heap allocations (bytes={stack_bytes})"
        );
        assert_eq!(stack.len, bin_count.min(16));

        // 2) Measure reusable Vec collect_breakpoints_into steady-state allocations (must be 0!)
        let mut reusable = Vec::with_capacity(128);
        let _ = collect_breakpoints_into(&dex, &view, &hops, 1, 100_000, &mut reusable);
        let (coll, reuse_allocs, reuse_bytes) = measure_allocs(|| {
            collect_breakpoints_into(&dex, &view, &hops, 1, 100_000, &mut reusable)
        });
        assert_eq!(
            reuse_allocs, 0,
            "{label}: steady-state collect_breakpoints_into must make 0 heap allocations (bytes={reuse_bytes})"
        );
        assert_eq!(reusable.len(), bin_count);
        assert!(!coll.truncated);

        // 3) Before/After boundary enumeration latency & throughput (1_000 iters)
        let mut before_latencies_ns = Vec::with_capacity(1_000);
        let before_start = Instant::now();
        for _ in 0..1_000 {
            let t0 = Instant::now();
            let _ = collect_stack_breakpoints(&dex, &view, &hops, 1, 100_000);
            before_latencies_ns.push(t0.elapsed().as_nanos());
        }
        let before_total = before_start.elapsed();
        before_latencies_ns.sort_unstable();
        let before_rps = 1_000.0 / before_total.as_secs_f64();

        let mut enum_latencies_ns = Vec::with_capacity(1_000);
        let enum_start = Instant::now();
        for _ in 0..1_000 {
            let t0 = Instant::now();
            let _ = collect_breakpoints_into(&dex, &view, &hops, 1, 100_000, &mut reusable);
            enum_latencies_ns.push(t0.elapsed().as_nanos());
        }
        let enum_total = enum_start.elapsed();
        enum_latencies_ns.sort_unstable();
        let enum_p50 = enum_latencies_ns[500];
        let enum_p95 = enum_latencies_ns[950];
        let enum_p99 = enum_latencies_ns[990];
        let enum_rps = 1_000.0 / enum_total.as_secs_f64();

        // 4) Measure candidate generation, quote evaluation, and full optimization separately
        let loop_def = ArbLoop {
            flash_reserve: reserve,
            loan_mint: WSOL,
            pool_a,
            pool_b,
        };
        let hi = (bin_count as u64) * 100;
        let bounds = SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: hi,
        };

        // 4a) Candidate generation (interval_interior_samples)
        let (_, cand_allocs, cand_bytes) = measure_allocs(|| {
            interval_interior_samples(
                1,
                hi,
                &reusable,
                INTERVAL_SAMPLES_PER_INTERVAL,
                MAX_INTERVAL_SAMPLES,
            )
        });
        let mut cand_lat_ns = Vec::with_capacity(500);
        for _ in 0..500 {
            let t0 = Instant::now();
            let _ = interval_interior_samples(
                1,
                hi,
                &reusable,
                INTERVAL_SAMPLES_PER_INTERVAL,
                MAX_INTERVAL_SAMPLES,
            );
            cand_lat_ns.push(t0.elapsed().as_nanos());
        }
        cand_lat_ns.sort_unstable();

        // 4b) Single quote evaluation (evaluate_loop)
        let (q_res, quote_allocs, quote_bytes) =
            measure_allocs(|| evaluate_loop(&loop_def, &flash, &dex, &view, hi / 2, &costs));
        assert!(q_res.is_ok());
        let mut quote_lat_ns = Vec::with_capacity(500);
        for _ in 0..500 {
            let t0 = Instant::now();
            let _ = evaluate_loop(&loop_def, &flash, &dex, &view, hi / 2, &costs);
            quote_lat_ns.push(t0.elapsed().as_nanos());
        }
        quote_lat_ns.sort_unstable();

        // 4c) Full optimization (optimize_loan_amount_with_tip)
        let (rep_alloc, full_allocs, full_bytes) = measure_allocs(|| {
            optimize_loan_amount_with_tip(
                &loop_def, &flash, &dex, &view, bounds, 256, 10_000, 10_000, &costs, None,
            )
            .expect("optimize")
        });
        assert!(rep_alloc.boundaries_complete);
        let mut opt_latencies_us = Vec::with_capacity(200);
        let opt_start = Instant::now();
        for _ in 0..200 {
            let t0 = Instant::now();
            let report = optimize_loan_amount_with_tip(
                &loop_def, &flash, &dex, &view, bounds, 256, 10_000, 10_000, &costs, None,
            )
            .expect("optimize");
            assert!(report.boundaries_complete);
            opt_latencies_us.push(t0.elapsed().as_micros());
        }
        let opt_total = opt_start.elapsed();
        opt_latencies_us.sort_unstable();
        let opt_p50 = opt_latencies_us[100];
        let opt_p95 = opt_latencies_us[190];
        let opt_p99 = opt_latencies_us[198];
        let opt_rps = 200.0 / opt_total.as_secs_f64();

        eprintln!(
            "[{label}] allocs(boundary_reuse={reuse_allocs}/{reuse_bytes}B, cand_gen={cand_allocs}/{cand_bytes}B, quote_eval={quote_allocs}/{quote_bytes}B, full_opt={full_allocs}/{full_bytes}B)"
        );
        eprintln!(
            "[{label}] stages_ns: stack_enum(P50={}, P95={}, P99={}, rps={before_rps:.0}) | boundary(P50={enum_p50}, P95={enum_p95}, P99={enum_p99}, rps={enum_rps:.0}) | cand_gen(P50={}, P95={}, P99={}) | quote_eval(P50={}, P95={}, P99={}) | full_opt_us(P50={opt_p50}, P95={opt_p95}, P99={opt_p99}, rps={opt_rps:.1})",
            before_latencies_ns[500],
            before_latencies_ns[950],
            before_latencies_ns[990],
            cand_lat_ns[250],
            cand_lat_ns[475],
            cand_lat_ns[495],
            quote_lat_ns[250],
            quote_lat_ns[475],
            quote_lat_ns[495],
        );
    }
}
