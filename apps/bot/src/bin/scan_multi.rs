#![recursion_limit = "512"]

#[allow(dead_code)]
#[path = "../universe.rs"]
mod universe;

#[path = "../scanner/scan_multi/mod.rs"]
mod scanner;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "scan_multi", about = "Read-only multi-DEX arbitrage scanner")]
struct Args {
    /// Keep the scanner running indefinitely, re-evaluating routes on WS updates.
    /// This overrides SCAN_WATCH_SECONDS and never enables transaction submission.
    #[arg(long, conflicts_with = "watch_seconds")]
    watch: bool,

    /// Run the scanner for this many seconds before draining queued quote work.
    /// A value of zero means continuous watch mode.
    #[arg(long, value_name = "SECONDS")]
    watch_seconds: Option<u64>,

    /// Optional read-only diagnostic command.
    #[arg(value_parser = ["cu-probe", "kamino-probe"])]
    command: Option<String>,
}

fn main() {
    let args = Args::parse();

    if args.watch {
        std::env::set_var("SCAN_WATCH_SECONDS", "0");
    } else if let Some(seconds) = args.watch_seconds {
        std::env::set_var("SCAN_WATCH_SECONDS", seconds.to_string());
    }

    let result = match args.command.as_deref() {
        Some("cu-probe") => scanner::run_cu_probe(),
        Some("kamino-probe") => scanner::run_devnet_kamino_probe(),
        _ => scanner::run(),
    };
    if let Err(err) = result {
        eprintln!("multi-DEX scanner failed: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::Args;
    use clap::Parser;

    #[test]
    fn explicit_watch_mode_parses_without_changing_probe_commands() {
        let args = Args::try_parse_from(["scan_multi", "--watch"]).expect("watch args");
        assert!(args.watch);
        assert_eq!(args.command, None);

        let probe = Args::try_parse_from(["scan_multi", "cu-probe"]).expect("probe args");
        assert_eq!(probe.command.as_deref(), Some("cu-probe"));
    }

    #[test]
    fn finite_watch_window_is_explicit_and_mutually_exclusive() {
        let args =
            Args::try_parse_from(["scan_multi", "--watch-seconds", "120"]).expect("finite watch");
        assert_eq!(args.watch_seconds, Some(120));
        assert!(Args::try_parse_from(["scan_multi", "--watch", "--watch-seconds", "1"]).is_err());
    }
}
