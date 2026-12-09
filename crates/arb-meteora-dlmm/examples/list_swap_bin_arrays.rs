//! Print bin-array pubkeys `get_bin_array_pubkeys_for_swap` would load (Y→X default).

use anyhow::Context;
use commons::dlmm::accounts::LbPair;
use commons::pod_read_unaligned_skip_disc;
use commons::quote::get_bin_array_pubkeys_for_swap;
use solana_pubkey::Pubkey;
use std::env;
use std::str::FromStr;

fn main() -> anyhow::Result<()> {
    let lb_pair_path = env::args()
        .nth(1)
        .context("usage: list_swap_bin_arrays <lb_pair.bin> <pool_pubkey> [swap_for_y] [count]")?;
    let pool = Pubkey::from_str(&env::args().nth(2).context("pool pubkey")?)?;
    let swap_for_y = env::args()
        .nth(3)
        .map(|s| s == "true" || s == "1")
        .unwrap_or(false);
    let count: u8 = env::args().nth(4).and_then(|s| s.parse().ok()).unwrap_or(4);
    let data = std::fs::read(lb_pair_path).context("read lb_pair bytes")?;
    let lb_pair = pod_read_unaligned_skip_disc::<LbPair>(&data)?;
    let keys = get_bin_array_pubkeys_for_swap(pool, &lb_pair, None, swap_for_y, count)?;
    for key in keys {
        println!("{key}");
    }
    Ok(())
}
