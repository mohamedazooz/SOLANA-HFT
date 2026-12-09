//! Converts a `scan_multi` report into a bot config skeleton whose
//! `strategy.loops` list is filled from the discovered candidate routes.
//!
//! The scanner discovers every two-pool route across Meteora DLMM, Raydium
//! CLMM/CPMM and DAMM-v2-compatible pools with a flash-loanable Kamino
//! reserve. This tool filters, deduplicates and caps that route set, then
//! emits the `ArbLoopSpec` entries the engine evaluates each cycle.
//!
//! Usage:
//! ```text
//! cargo run --locked -p bot --bin generate_loops -- \
//!     <scan-report.json> <output-config.json> [--max 200]
//! ```

use serde::Deserialize;
use solana_pubkey::Pubkey;
use std::collections::BTreeSet;
use std::path::PathBuf;

const DEFAULT_MAX_LOOPS: usize = usize::MAX;

#[derive(Deserialize)]
struct ScanReport {
    #[serde(default)]
    cluster: String,
    #[serde(default)]
    candidate_routes: Vec<ReportRoute>,
}

#[derive(Deserialize)]
struct ReportRoute {
    flash_reserve: SerdePubkey,
    loan_mint: SerdePubkey,
    pool_a: SerdePubkey,
    pool_b: SerdePubkey,
}

#[derive(Deserialize)]
struct SerdePubkey(#[serde(with = "pubkey_bytes")] Pubkey);

mod pubkey_bytes {
    use super::Pubkey;
    use serde::{Deserialize, Deserializer, Serializer};

    #[allow(dead_code)]
    pub fn serialize<S: Serializer>(key: &Pubkey, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&key.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Pubkey, D::Error> {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        Pubkey::try_from(bytes.as_slice()).map_err(serde::de::Error::custom)
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct LoopKey {
    loan_mint: Pubkey,
    pool_a: Pubkey,
    pool_b: Pubkey,
    flash_reserve: Pubkey,
}

fn loops_from_report(report: &ScanReport, max_loops: usize) -> (Vec<serde_json::Value>, usize) {
    let mut seen = BTreeSet::new();
    let mut loops = Vec::new();
    for route in &report.candidate_routes {
        // The route is directed: A->B and B->A are distinct arbitrage
        // directions that can differ in profitability, so deduplication
        // keys on the exact scanned tuple instead of a sorted pair.
        let key = LoopKey {
            loan_mint: route.loan_mint.0,
            pool_a: route.pool_a.0,
            pool_b: route.pool_b.0,
            flash_reserve: route.flash_reserve.0,
        };
        if !seen.insert(key) {
            continue;
        }
        let (pool_a_str, pool_b_str) = (route.pool_a.0.to_string(), route.pool_b.0.to_string());
        loops.push(serde_json::json!({
            "flash_reserve": route.flash_reserve.0.to_string(),
            "loan_mint": route.loan_mint.0.to_string(),
            "pool_a": pool_a_str,
            "pool_b": pool_b_str,
        }));
        if loops.len() >= max_loops {
            break;
        }
    }
    (loops, report.candidate_routes.len())
}

fn config_skeleton(loops: &[serde_json::Value]) -> serde_json::Value {
    serde_json::json!({
        "strategy": {
            "loops": loops,
        }
    })
}

fn parse_args() -> Result<(PathBuf, PathBuf, usize), String> {
    let mut args = std::env::args().skip(1);
    let report_path = args
        .next()
        .ok_or("usage: generate_loops <report.json> <config.json> [--max N]")?;
    let output_path = args
        .next()
        .ok_or("usage: generate_loops <report.json> <config.json> [--max N]")?;
    let mut max_loops = DEFAULT_MAX_LOOPS;
    let mut rest = args;
    while let Some(flag) = rest.next() {
        if flag == "--max" {
            let value = rest.next().ok_or("--max requires a value")?;
            max_loops = value
                .parse()
                .map_err(|_| format!("--max: invalid usize {value}"))?;
        } else {
            return Err(format!("unknown argument {flag}"));
        }
    }
    Ok((report_path.into(), output_path.into(), max_loops))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (report_path, output_path, max_loops) = parse_args()?;
    let raw = std::fs::read_to_string(&report_path)?;
    let report: ScanReport = serde_json::from_str(&raw)?;
    let (loops, total) = loops_from_report(&report, max_loops);
    let skeleton = config_skeleton(&loops);
    std::fs::write(&output_path, serde_json::to_vec_pretty(&skeleton)?)?;
    eprintln!(
        "generate_loops: cluster={} routes={} unique_loops={} written={} (cap {max_loops})",
        report.cluster,
        total,
        loops.len(),
        output_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_json(flash: &[u8], mint: &[u8], a: &[u8], b: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "flash_reserve": flash,
            "loan_mint": mint,
            "intermediate_mint": mint,
            "pool_a": a,
            "pool_b": b,
        })
    }

    fn parse_report(value: serde_json::Value) -> ScanReport {
        serde_json::from_value(value).expect("report parses")
    }

    #[test]
    fn keeps_both_directions_and_caps_output() {
        let a = Pubkey::new_from_array([1u8; 32]);
        let b = Pubkey::new_from_array([2u8; 32]);
        let c = Pubkey::new_from_array([3u8; 32]);
        let reserve = Pubkey::new_from_array([4u8; 32]);
        let mint = Pubkey::new_from_array([5u8; 32]);
        let bytes = |k: &Pubkey| k.as_ref().to_vec();

        let report = parse_report(serde_json::json!({
            "cluster": "devnet",
            "candidate_routes": [
                route_json(&bytes(&reserve), &bytes(&mint), &bytes(&a), &bytes(&b)),
                route_json(&bytes(&reserve), &bytes(&mint), &bytes(&b), &bytes(&a)),
                route_json(&bytes(&reserve), &bytes(&mint), &bytes(&a), &bytes(&c)),
            ],
        }));

        let (loops, total) = loops_from_report(&report, 10);
        assert_eq!(total, 3);
        assert_eq!(
            loops.len(),
            3,
            "a->b, b->a and a->c are three distinct directed loops"
        );
        assert_eq!(loops[0]["pool_a"], serde_json::json!(a.to_string()));
        assert_eq!(loops[0]["pool_b"], serde_json::json!(b.to_string()));
        assert_eq!(loops[1]["pool_a"], serde_json::json!(b.to_string()));
        assert_eq!(loops[1]["pool_b"], serde_json::json!(a.to_string()));
        assert_eq!(loops[2]["pool_a"], serde_json::json!(a.to_string()));
        assert_eq!(loops[2]["pool_b"], serde_json::json!(c.to_string()));

        let (capped, _) = loops_from_report(&report, 1);
        assert_eq!(capped.len(), 1);
    }

    #[test]
    fn drops_only_exact_duplicate_directed_routes() {
        let a = Pubkey::new_from_array([1u8; 32]);
        let b = Pubkey::new_from_array([2u8; 32]);
        let reserve = Pubkey::new_from_array([4u8; 32]);
        let mint = Pubkey::new_from_array([5u8; 32]);
        let bytes = |k: &Pubkey| k.as_ref().to_vec();

        let report = parse_report(serde_json::json!({
            "cluster": "devnet",
            "candidate_routes": [
                route_json(&bytes(&reserve), &bytes(&mint), &bytes(&a), &bytes(&b)),
                route_json(&bytes(&reserve), &bytes(&mint), &bytes(&a), &bytes(&b)),
            ],
        }));

        let (loops, total) = loops_from_report(&report, 10);
        assert_eq!(total, 2);
        assert_eq!(
            loops.len(),
            1,
            "an exact duplicate directed tuple collapses"
        );
    }

    #[test]
    fn skeleton_is_a_valid_config_shape() {
        let skeleton = config_skeleton(&[serde_json::json!({
            "flash_reserve": Pubkey::new_from_array([1u8; 32]).to_string(),
            "loan_mint": Pubkey::new_from_array([2u8; 32]).to_string(),
            "pool_a": Pubkey::new_from_array([3u8; 32]).to_string(),
            "pool_b": Pubkey::new_from_array([4u8; 32]).to_string(),
        })]);
        let cfg: arb_config::Config =
            serde_json::from_value(skeleton).expect("skeleton deserializes into Config");
        assert_eq!(cfg.strategy.loops.len(), 1);
        assert_eq!(
            cfg.app_mode,
            arb_config::AppMode::Shadow,
            "a generated loop skeleton must be fail-closed (shadow mode)"
        );
        assert!(
            !cfg.enable_live_submit,
            "a generated loop skeleton must never enable live submission"
        );
        assert_eq!(
            cfg.signer_backend,
            arb_config::SignerBackend::Disabled,
            "a skeleton still has no signing material"
        );
        cfg.validate()
            .expect("shadow default with a disabled signer validates without an rpc url");
        let offline = arb_config::Config {
            app_mode: arb_config::AppMode::ReadOnly,
            enable_live_submit: false,
            ..cfg
        };
        offline
            .validate()
            .expect("loop skeleton still passes the non-live gates");
    }
}
