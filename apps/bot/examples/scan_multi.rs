#![recursion_limit = "256"]

#[path = "../src/scanner/scan_multi.rs"]
mod scanner;

fn main() {
    if let Err(err) = scanner::run() {
        eprintln!("multi-DEX scanner failed: {err:#}");
        std::process::exit(1);
    }
}
