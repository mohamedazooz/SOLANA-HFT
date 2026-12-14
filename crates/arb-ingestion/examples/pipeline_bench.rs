//! Single-threaded bounded-channel microbenchmark for the ingestion hot path.
//!
//! Run on the target host with:
//! `cargo run --release -p arb-ingestion --example pipeline_bench -- 1000 256`
//!
//! Args: number of batches, updates per batch. This measures publish+drain
//! channel cost only; it is not an end-to-end WebSocket/provider benchmark.

use arb_ingestion::{AccountUpdate, IngestionPipeline};
use arb_types::{ProviderId, UnixTimestampNs};
use solana_pubkey::Pubkey;
use std::env;
use std::sync::Arc;
use std::time::Instant;

fn percentile(sorted: &[u128], percentile: usize) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) * percentile).div_ceil(100);
    sorted[index.min(sorted.len() - 1)]
}

fn update(sequence: u64) -> AccountUpdate {
    let mut key_bytes = [0u8; 32];
    key_bytes[..8].copy_from_slice(&sequence.to_le_bytes());
    AccountUpdate {
        pubkey: Pubkey::new_from_array(key_bytes),
        owner: Pubkey::default(),
        data: Arc::from(vec![0x5au8; 128]),
        slot: sequence / 256 + 1,
        write_version: sequence,
        provider: ProviderId::new("pipeline-bench"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let batches = args
        .first()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1_000)
        .max(1);
    let batch_size = args
        .get(1)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(256)
        .max(1);

    let pipeline = IngestionPipeline::new(batch_size);
    let mut batch_latency_ns = Vec::with_capacity(batches);
    let mut sequence = 1u64;
    let mut processed = 0u64;
    let overall = Instant::now();

    for _ in 0..batches {
        let updates: Vec<AccountUpdate> = (0..batch_size)
            .map(|_| {
                let current = sequence;
                sequence = sequence.saturating_add(1);
                update(current)
            })
            .collect();

        let started = Instant::now();
        for account_update in updates {
            pipeline
                .publish(account_update)
                .expect("bounded channel unexpectedly rejected a fitting batch");
        }
        let drained = pipeline.drain();
        assert_eq!(
            drained.len(),
            batch_size,
            "pipeline lost an update during publish+drain"
        );
        processed = processed.saturating_add(drained.len() as u64);
        batch_latency_ns.push(started.elapsed().as_nanos());
    }

    let elapsed = overall.elapsed();
    batch_latency_ns.sort_unstable();
    let throughput = processed as f64 / elapsed.as_secs_f64().max(f64::MIN_POSITIVE);

    println!("benchmark=arb-ingestion-publish-drain");
    println!("mode=single-threaded-channel-microbenchmark");
    println!("batches={batches}");
    println!("batch_size={batch_size}");
    println!("updates={processed}");
    println!("elapsed_ms={:.3}", elapsed.as_secs_f64() * 1_000.0);
    println!("updates_per_second={throughput:.0}");
    println!("batch_latency_p50_ns={}", percentile(&batch_latency_ns, 50));
    println!("batch_latency_p95_ns={}", percentile(&batch_latency_ns, 95));
    println!("batch_latency_p99_ns={}", percentile(&batch_latency_ns, 99));
}
