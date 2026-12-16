#![recursion_limit = "512"]

#[allow(dead_code)]
#[path = "../universe.rs"]
mod universe;

#[path = "../scanner/scan_multi/mod.rs"]
mod scanner;

fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        Some("cu-probe") => scanner::run_cu_probe(),
        Some("kamino-probe") => scanner::run_devnet_kamino_probe(),
        _ => scanner::run(),
    };
    if let Err(err) = result {
        eprintln!("multi-DEX scanner failed: {err:#}");
        std::process::exit(1);
    }
}
