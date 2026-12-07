#![recursion_limit = "256"]

#[allow(dead_code)]
#[path = "../src/universe.rs"]
mod universe;

#[path = "../src/scanner/scan_multi/mod.rs"]
mod scanner;

fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        Some("cu-probe") => scanner::run_cu_probe(),
        _ => scanner::run(),
    };
    if let Err(err) = result {
        eprintln!("multi-DEX scanner failed: {err:#}");
        std::process::exit(1);
    }
}
