#![recursion_limit = "256"]

#[path = "../src/scanner/scan_multi/mod.rs"]
mod scanner;

fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        Some("scan") => scanner::run(),
        _ => scanner::run_cu_probe(),
    };
    if let Err(err) = result {
        eprintln!("compute-unit probe failed: {err:#}");
        std::process::exit(1);
    }
}
