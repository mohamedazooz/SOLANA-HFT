//! Major-pair & venue catalog.
//!
//! Two data sources, deliberately separated:
//! - **Discovery catalog** (this module): the *pairs* and *venues* to look
//!   for. Pool addresses themselves are discovered dynamically at runtime
//!   (DEX APIs / program-account scans in the scanner), because pools are
//!   created and rotated daily — hardcoding them as the only source would
//!   silently go stale.
//! - **Seed pools** ([`SEED_POOLS`]): a small snapshot of famous, deep
//!   pools verified against public sources on 2026-12-27 so the filter /
//!   scanner have known-good starting points. Seeds are hints only: the
//!   static gate still validates the live account before any use, and a
//!   seed whose on-chain pair/venue no longer matches is rejected there.
//!
//! All mint/program addresses below were verified 2026-12-27: venue
//! program IDs from the repo's own adapter crates (`arb-raydium*`,
//! `arb-meteora-*`, `arb-damm-v2`, `arb-pump`), Orca/PumpSwap program IDs
//! and mint addresses from official docs / explorers / public token lists.
//! `Pubkey::from_str_const` additionally compile-checks every address.

use crate::types::CurveKind;
use solana_pubkey::Pubkey;

/// One catalogued major mint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MajorMint {
    /// Canonical symbol (display/diagnostics only, never used for math).
    pub symbol: &'static str,
    /// Mainnet mint address.
    pub mint: Pubkey,
    /// Decimals as published for the mint (informational).
    pub decimals: u8,
}

macro_rules! mint {
    ($symbol:literal, $addr:literal, $dec:literal) => {
        MajorMint {
            symbol: $symbol,
            mint: Pubkey::from_str_const($addr),
            decimals: $dec,
        }
    };
}

/// Wrapped SOL.
pub const WSOL: MajorMint = mint!("SOL", "So11111111111111111111111111111111111111112", 9);
/// USD Coin.
pub const USDC: MajorMint = mint!("USDC", "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v", 6);
/// Tether USD.
pub const USDT: MajorMint = mint!("USDT", "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB", 6);
/// PayPal USD (Token-2022; note: permanent-delegate active on-chain, so
/// the static gate rejects it by design — see crate README).
pub const PYUSD: MajorMint = mint!("PYUSD", "2b1kV6DkPAnxd5ixfnxCpjxmKwqjjaYmCZfHsFu24GXo", 6);
/// First Digital USD.
pub const FDUSD: MajorMint = mint!("FDUSD", "9zNQRsGLjNKwCUU5Gq5LR8beUCPzQMVMqKAi3SSZh54u", 6);
/// Wormhole wrapped ETH.
pub const WETH: MajorMint = mint!("WETH", "7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs", 8);
/// Coinbase wrapped BTC.
pub const CBBTC: MajorMint = mint!("cbBTC", "cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij", 8);
/// Wormhole wrapped BTC.
pub const WBTC: MajorMint = mint!("WBTC", "3NZ9JMVBmGAqocybic2c7LQCJScmgsAZ6vQqTDzcqmJh", 8);
/// Jito liquid-staked SOL.
pub const JITOSOL: MajorMint = mint!("JitoSOL", "J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn", 9);
/// Marinade liquid-staked SOL.
pub const MSOL: MajorMint = mint!("mSOL", "mSoLzYCxHdYgdzU16g5QSh3i5K3z3KZK7ytfqcJm7So", 9);
/// BlazeStake liquid-staked SOL.
pub const BSOL: MajorMint = mint!("bSOL", "bSo13r4TkiE4KumL71LsHTPpL2euBYLFx6h9HP3piy1", 9);
/// Lido liquid-staked SOL.
pub const STSOL: MajorMint = mint!("stSOL", "7dHbWXmci3dT8UFYWYZweBLXgycu7Y3iL6trKn1Y7ARj", 9);
/// Sanctum Infinity (index LST).
pub const INF: MajorMint = mint!("INF", "5oVNBeEEQvYi1cX3ir8Dx5n1P7pdxydbGF2X4TxVusJm", 9);
/// Jupiter.
pub const JUP: MajorMint = mint!("JUP", "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN", 6);
/// Raydium.
pub const RAY: MajorMint = mint!("RAY", "4k3Dyjzvzp8eMZWUXbBCjEvwSkkk59S5iCNLY3QrkX6R", 6);
/// Orca.
pub const ORCA: MajorMint = mint!("ORCA", "orcaEKTdK7LKz57vaAYr9QeNsVEPfiu6QeMU1kektZE", 6);
/// Pyth Network.
pub const PYTH: MajorMint = mint!("PYTH", "HZ1JovNiVvGrGNiiYvEozEVgZ58xaU3RKwX8eACQBCt3", 6);
/// Jito governance token.
pub const JTO: MajorMint = mint!("JTO", "jtojtomepa8beP8AuQc6eXt5FriJwfFMwQx2v2f9mCL", 9);
/// Drift.
pub const DRIFT: MajorMint = mint!("DRIFT", "DriFtupJYLTosbwoN8koMbEYSx54aFAVLddWsbksjwg7", 6);
/// Marinade native stake token.
pub const MNDE: MajorMint = mint!("MNDE", "MNDEFzGvMt87ueuHvVU9VcTqsAP5b3fTGPsHuuPA5ey", 9);
/// Tensor.
pub const TNSR: MajorMint = mint!("TNSR", "TNSRxcUxoT9xBG3de7PiJyTDYu7kskLqcpddxnEJAS6", 9);
/// Bonk.
pub const BONK: MajorMint = mint!("BONK", "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263", 5);
/// dogwifhat.
pub const WIF: MajorMint = mint!("WIF", "EKpQGSJtjMFqKZ9KQanSqYXRcF8fBopzLHYxdM65zcjm", 6);
/// Popcat.
pub const POPCAT: MajorMint = mint!("POPCAT", "7GCihgDB8fe6KNjn2MYtkzZcRjQy3t9GHdC8uHYmW2hr", 9);
/// Fartcoin.
pub const FARTCOIN: MajorMint = mint!(
    "FARTCOIN",
    "9BB6NFEcjBCtnNLFko2FqVQBq8HHM13kCyYcdQbgpump",
    6
);
/// Pudgy Penguins.
pub const PENGU: MajorMint = mint!("PENGU", "2zMMhcVQEXDtdE6vsFS7S7D5oUodfJHE8vd1gnBouauv", 6);
/// Zcash (Solana issuance; classic SPL token program).
/// Verified live 2026-12-29 via on-chain MPL metadata (name "Zcash",
/// symbol "ZEC") for a mint paired with SOL/USDC/USDT in the discovery
/// inventory.
pub const ZEC: MajorMint = mint!("ZEC", "A7bdiYdS5GjqGFtxf17ppRHtDKPkkRqbKtR27dxvQXaS", 8);
/// Anthropic tokenized-equity xStock-style issuance (Token-2022).
/// Verified live 2026-12-29 via on-chain MPL metadata (name
/// "Anthropic - Backpack Securities", symbol "ANT").
pub const ANT: MajorMint = mint!("ANT", "ANTBTZQ1EUuTxUs3tfeampxdqTWPHmwyJmcWj4xoAyNe", 6);
/// NVIDIA xStock (Token-2022).
/// Verified live 2026-12-29 via on-chain MPL metadata (name
/// "NVIDIA xStock", symbol "NVDAx").
pub const NVDAX: MajorMint = mint!("NVDAx", "Xsc9qvGR1efVDFGLrVsmkzv3qi45LTBjeUKSPmx9qEh", 8);
/// Pump.fun token PUMP (Token-2022).
/// Verified live 2026-12-29 via on-chain MPL metadata (name "Pump",
/// symbol "PUMP").
pub const PUMP: MajorMint = mint!("PUMP", "pumpCmXqMfrsAkQ5r49WcJnRayYRqmXz6ae8H7H9Dfn", 6);

/// All catalogued major mints (deduplicated; order is documentation order).
pub const MAJOR_MINTS: &[MajorMint] = &[
    WSOL, USDC, USDT, PYUSD, FDUSD, WETH, CBBTC, WBTC, JITOSOL, MSOL, BSOL, STSOL, INF, JUP, RAY,
    ORCA, PYTH, JTO, DRIFT, MNDE, TNSR, BONK, WIF, POPCAT, FARTCOIN, PENGU, ZEC, ANT, NVDAX, PUMP,
];

/// Every major mint address, for allowlist construction.
pub fn major_mint_pubkeys() -> Vec<Pubkey> {
    MAJOR_MINTS.iter().map(|m| m.mint).collect()
}

/// `true` if `mint` is a catalogued major.
pub fn is_major_mint(mint: &Pubkey) -> bool {
    MAJOR_MINTS.iter().any(|m| &m.mint == mint)
}

/// Catalog entry for `mint`, if major.
pub fn major_mint_entry(mint: &Pubkey) -> Option<&'static MajorMint> {
    MAJOR_MINTS.iter().find(|m| &m.mint == mint)
}

/// A catalogued major pair (unordered mint pair + relationship class).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MajorPair {
    /// First mint.
    pub a: Pubkey,
    /// Second mint.
    pub b: Pubkey,
    /// `true` for stable-vs-stable pairs (tight peg; StableSwap-shaped).
    pub stable_stable: bool,
}

macro_rules! pair {
    ($a:expr, $b:expr) => {
        MajorPair {
            a: $a.mint,
            b: $b.mint,
            stable_stable: false,
        }
    };
    ($a:expr, $b:expr, stable_stable) => {
        MajorPair {
            a: $a.mint,
            b: $b.mint,
            stable_stable: true,
        }
    };
}

/// All catalogued major pairs. Every pair is searched on every venue in
/// [`ALL_VENUES`] by dynamic discovery; seeds below cover only the
/// deepest known pools.
pub const MAJOR_PAIRS: &[MajorPair] = &[
    // Stable-vs-stable (tight pegs)
    pair!(USDC, USDT, stable_stable),
    pair!(USDC, PYUSD, stable_stable),
    pair!(USDC, FDUSD, stable_stable),
    pair!(USDT, PYUSD, stable_stable),
    pair!(USDT, FDUSD, stable_stable),
    pair!(PYUSD, FDUSD, stable_stable),
    // SOL vs stables
    pair!(WSOL, USDC),
    pair!(WSOL, USDT),
    pair!(WSOL, PYUSD),
    pair!(WSOL, FDUSD),
    // SOL vs liquid-staked SOL (near-peg LST spreads)
    pair!(WSOL, JITOSOL),
    pair!(WSOL, MSOL),
    pair!(WSOL, BSOL),
    pair!(WSOL, STSOL),
    pair!(WSOL, INF),
    // LST vs USDC
    pair!(JITOSOL, USDC),
    pair!(MSOL, USDC),
    // SOL vs wrapped majors
    pair!(WSOL, WETH),
    pair!(WSOL, CBBTC),
    pair!(WSOL, WBTC),
    // Wrapped majors vs USDC
    pair!(WETH, USDC),
    pair!(CBBTC, USDC),
    pair!(WBTC, USDC),
    // SOL vs blue-chip protocol tokens
    pair!(WSOL, JUP),
    pair!(WSOL, RAY),
    pair!(WSOL, ORCA),
    pair!(WSOL, PYTH),
    pair!(WSOL, JTO),
    pair!(WSOL, DRIFT),
    pair!(WSOL, MNDE),
    pair!(WSOL, TNSR),
    // Protocol tokens vs USDC
    pair!(JUP, USDC),
    pair!(RAY, USDC),
    pair!(ORCA, USDC),
    pair!(PYTH, USDC),
    // Priority pairs (operator-specified 2026-12-29; mint addresses
    // verified live via on-chain metadata — see mint consts above).
    pair!(WSOL, ZEC),
    pair!(ANT, USDC),
    pair!(WSOL, NVDAX),
    pair!(WSOL, PUMP),
    // SOL vs majors memes
    pair!(WSOL, BONK),
    pair!(WSOL, WIF),
    pair!(WSOL, POPCAT),
    pair!(WSOL, FARTCOIN),
    pair!(WSOL, PENGU),
];

/// The catalogued pair for `(a, b)` in either order, if any.
pub fn major_pair(a: &Pubkey, b: &Pubkey) -> Option<&'static MajorPair> {
    MAJOR_PAIRS
        .iter()
        .find(|p| (&p.a == a && &p.b == b) || (&p.a == b && &p.b == a))
}

/// `true` if `(a, b)` is a catalogued major pair (order-independent).
pub fn is_major_pair(a: &Pubkey, b: &Pubkey) -> bool {
    major_pair(a, b).is_some()
}

/// All catalogued pairs involving `mint`.
pub fn pairs_for_mint<'a>(mint: &'a Pubkey) -> impl Iterator<Item = &'static MajorPair> + 'a {
    MAJOR_PAIRS
        .iter()
        .filter(move |p| &p.a == mint || &p.b == mint)
}

/// DEX venue. Program IDs are the adapters' pinned mainnet IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Venue {
    /// Raydium CPMM (`CPMMoo8…`).
    RaydiumCpmm,
    /// Raydium CLMM (`CAMMCzo…`).
    RaydiumClmm,
    /// Raydium Stable (`5quBtoi…`).
    RaydiumStable,
    /// Raydium AMM v4 (`675kPX9…`).
    RaydiumAmmV4,
    /// Orca Whirlpool (`whirLbMi…`).
    OrcaWhirlpool,
    /// Classic Meteora DLMM `lb_clmm` (`LBUZKhR…`).
    MeteoraDlmm,
    /// Meteora DAMM v1 (`Eo7WjKq…`).
    MeteoraDammV1,
    /// Meteora DAMM v2 / cp-amm (`cpamdpZ…`).
    MeteoraDammV2,
    /// Meteora DLMM Pro (`dPro1D5…`).
    MeteoraDlmmPro,
    /// PumpSwap AMM (`pAMMBay…`; official pump.fun program, verified
    /// against pump-public-docs — note the bonding-curve program
    /// `6EF8rrecth…` is a different program).
    PumpSwap,
}

impl Venue {
    /// All venues (dynamic discovery searches every pair on all of them).
    pub const ALL: [Venue; 10] = [
        Venue::RaydiumCpmm,
        Venue::RaydiumClmm,
        Venue::RaydiumStable,
        Venue::RaydiumAmmV4,
        Venue::OrcaWhirlpool,
        Venue::MeteoraDlmm,
        Venue::MeteoraDammV1,
        Venue::MeteoraDammV2,
        Venue::MeteoraDlmmPro,
        Venue::PumpSwap,
    ];

    /// Mainnet program id (pinned adapter constants / official docs).
    pub const fn program_id(self) -> Pubkey {
        match self {
            Self::RaydiumCpmm => {
                Pubkey::from_str_const("CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C")
            }
            Self::RaydiumClmm => {
                Pubkey::from_str_const("CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK")
            }
            Self::RaydiumStable => {
                Pubkey::from_str_const("5quBtoiQqxF9Jv6KYKctB59NT3gtJD2Y65kdnB1Uev3h")
            }
            Self::RaydiumAmmV4 => {
                Pubkey::from_str_const("675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8")
            }
            Self::OrcaWhirlpool => {
                Pubkey::from_str_const("whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc")
            }
            Self::MeteoraDlmm => {
                Pubkey::from_str_const("LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo")
            }
            Self::MeteoraDammV1 => {
                Pubkey::from_str_const("Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB")
            }
            Self::MeteoraDammV2 => {
                Pubkey::from_str_const("cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG")
            }
            Self::MeteoraDlmmPro => {
                Pubkey::from_str_const("dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n")
            }
            Self::PumpSwap => Pubkey::from_str_const("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA"),
        }
    }

    /// Curve family the hot gate should assume for this venue.
    pub const fn curve(self) -> CurveKind {
        match self {
            Self::RaydiumCpmm | Self::PumpSwap => CurveKind::ConstantProduct,
            Self::RaydiumClmm | Self::OrcaWhirlpool => CurveKind::Clmm,
            Self::RaydiumStable => CurveKind::StableSwap,
            Self::RaydiumAmmV4 => CurveKind::AmmV4,
            Self::MeteoraDlmm => CurveKind::Dlmm,
            Self::MeteoraDammV1 => CurveKind::DammV1,
            Self::MeteoraDammV2 => CurveKind::DammV2,
            Self::MeteoraDlmmPro => CurveKind::DlmmPro,
        }
    }

    /// Venue owning `program_id`, if catalogued.
    pub fn from_program_id(program_id: &Pubkey) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|v| &v.program_id() == program_id)
    }

    /// Stable snake_case venue name (scanner/discovery vocabulary).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RaydiumCpmm => "raydium-cpmm",
            Self::RaydiumClmm => "raydium-clmm",
            Self::RaydiumStable => "raydium-stable",
            Self::RaydiumAmmV4 => "raydium-amm-v4",
            Self::OrcaWhirlpool => "orca-whirlpool",
            Self::MeteoraDlmm => "meteora-dlmm",
            Self::MeteoraDammV1 => "meteora-damm-v1",
            Self::MeteoraDammV2 => "meteora-damm-v2",
            Self::MeteoraDlmmPro => "meteora-dlmm-pro",
            Self::PumpSwap => "pumpswap",
        }
    }
}

/// All venues to search for a pair (every catalogued pair × every venue).
pub const fn venues_for_pair(_pair: &MajorPair) -> [Venue; 10] {
    Venue::ALL
}

/// A verified famous-pool seed (hint only — live validation still applies).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedPool {
    /// Pool account address (verified 2026-12-27, see module docs).
    pub pool: Pubkey,
    /// Owning venue.
    pub venue: Venue,
    /// First mint of the pair (as listed by the venue/source).
    pub mint_a: Pubkey,
    /// Second mint of the pair.
    pub mint_b: Pubkey,
}

macro_rules! seed {
    ($pool:literal, $venue:expr, $a:expr, $b:expr) => {
        SeedPool {
            pool: Pubkey::from_str_const($pool),
            venue: $venue,
            mint_a: $a.mint,
            mint_b: $b.mint,
        }
    };
}

/// Famous deep pools verified 2026-12-27 (GeckoTerminal/DexPaprika pool
/// pages, Orca public API, Hummingbot gateway config). Dynamic discovery
/// remains authoritative — seeds only bootstrap the scanner/filter.
pub const SEED_POOLS: &[SeedPool] = &[
    seed!(
        "3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv",
        Venue::RaydiumClmm,
        WSOL,
        USDC
    ),
    seed!(
        "Czfq3xZZDmsdGdUyrNLtRhGc47cXcZtLG4crryfu44zE",
        Venue::OrcaWhirlpool,
        WSOL,
        USDC
    ),
    seed!(
        "HxA6SKW5qA4o12fjVgTpXdq2YnZ5Zv1s7SB4FFomsyLM",
        Venue::OrcaWhirlpool,
        CBBTC,
        USDC
    ),
    seed!(
        "B5EwJVDuAauzUEEdwvbuXzbFFgEYnUqqS37TUM1c4PQA",
        Venue::OrcaWhirlpool,
        WSOL,
        WBTC
    ),
    seed!(
        "3nMFwZXwY1s1M5s8vYAHqd4wGs4iSxXE4LRoUMMYqEgF",
        Venue::RaydiumClmm,
        WSOL,
        USDT
    ),
    seed!(
        "BZtgQEyS6eXUXicYPHecYQ7PybqodXQMvkjUbP4R8mUU",
        Venue::RaydiumClmm,
        USDC,
        USDT
    ),
    seed!(
        "2uoKbPEidR7KAMYtY4x7xdkHXWqYib5k4CutJauSL3Mc",
        Venue::RaydiumClmm,
        WSOL,
        JITOSOL
    ),
    seed!(
        "2AXXcN6oN9bBT5owwmTH53C7QHUXvhLeu718Kqt8rvY2",
        Venue::RaydiumClmm,
        WSOL,
        RAY
    ),
    seed!(
        "61R1ndXxvsWXXkWSyNkCxnzwd3zUNB8Q2ibmkiLPC8ht",
        Venue::RaydiumClmm,
        RAY,
        USDC
    ),
    seed!(
        "AVs9TA4nWDzfPJE9gGVNJMVhcQy3v9PGazuz33BfG2RA",
        Venue::RaydiumAmmV4,
        RAY,
        WSOL
    ),
];

/// Seed pools for a pair (either mint order).
pub fn seed_pools_for_pair<'a>(
    a: &'a Pubkey,
    b: &'a Pubkey,
) -> impl Iterator<Item = &'static SeedPool> + 'a {
    SEED_POOLS
        .iter()
        .filter(move |s| (&s.mint_a == a && &s.mint_b == b) || (&s.mint_a == b && &s.mint_b == a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_deduplicated_and_complete() {
        let mut mints: Vec<Pubkey> = MAJOR_MINTS.iter().map(|m| m.mint).collect();
        let total = mints.len();
        mints.sort();
        mints.dedup();
        assert_eq!(mints.len(), total, "MAJOR_MINTS must be deduplicated");
        assert!(total >= 20, "catalog should cover all majors, got {total}");
        for entry in MAJOR_MINTS {
            assert!(is_major_mint(&entry.mint), "{} missing", entry.symbol);
            assert_eq!(major_mint_entry(&entry.mint), Some(entry));
        }
        // Core anchors
        for core in [&WSOL, &USDC, &USDT] {
            assert!(is_major_mint(&core.mint));
        }
    }

    #[test]
    fn every_pair_uses_catalogued_mints() {
        for pair in MAJOR_PAIRS {
            assert!(is_major_mint(&pair.a), "pair mint A not catalogued");
            assert!(is_major_mint(&pair.b), "pair mint B not catalogued");
            assert_ne!(pair.a, pair.b);
            // Round-trip lookup both orders.
            assert!(is_major_pair(&pair.a, &pair.b));
            assert!(is_major_pair(&pair.b, &pair.a));
        }
        assert!(MAJOR_PAIRS.len() >= 30, "expected broad pair coverage");
        // Tight stables flagged.
        let p = major_pair(&USDC.mint, &USDT.mint).expect("USDC/USDT");
        assert!(p.stable_stable);
    }

    #[test]
    fn operator_priority_pairs_are_catalogued() {
        // The eight operator-prioritized pairs (mint-address canonical).
        // ZEC/ANT/NVDAx/PUMP addresses verified live via on-chain MPL
        // metadata on 2026-12-29 (see mint const docs).
        for (a, b, label) in [
            (WSOL, USDC, "SOL/USDC"),
            (WSOL, USDT, "SOL/USDT"),
            (WSOL, JUP, "JUP/SOL"),
            (WSOL, WBTC, "WBTC/SOL"),
            (WSOL, ZEC, "ZEC/SOL"),
            (ANT, USDC, "ANT/USDC"),
            (WSOL, NVDAX, "NVDAx/SOL"),
            (WSOL, PUMP, "WSOL/PUMP"),
        ] {
            assert!(is_major_pair(&a.mint, &b.mint), "{label} not catalogued");
            assert!(is_major_mint(&a.mint), "{} mint missing", a.symbol);
            assert!(is_major_mint(&b.mint), "{} mint missing", b.symbol);
        }
        // Decimals locked to the live-verified mint metadata.
        assert_eq!(ZEC.decimals, 8);
        assert_eq!(ANT.decimals, 6);
        assert_eq!(NVDAX.decimals, 8);
        assert_eq!(PUMP.decimals, 6);
    }

    #[test]
    fn venues_have_distinct_program_ids_and_curves() {
        let mut ids: Vec<Pubkey> = Venue::ALL.iter().map(|v| v.program_id()).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total, "venue program ids must be distinct");
        assert_eq!(total, 10);
        for venue in Venue::ALL {
            assert_eq!(Venue::from_program_id(&venue.program_id()), Some(venue));
            assert_ne!(venue.program_id(), Pubkey::default());
        }
        assert_eq!(Venue::MeteoraDlmm.curve(), CurveKind::Dlmm);
        assert_eq!(Venue::MeteoraDlmmPro.curve(), CurveKind::DlmmPro);
        assert_eq!(Venue::RaydiumAmmV4.curve(), CurveKind::AmmV4);
        assert_eq!(Venue::MeteoraDammV1.curve(), CurveKind::DammV1);
        assert_eq!(Venue::MeteoraDammV2.curve(), CurveKind::DammV2);
        assert_eq!(Venue::PumpSwap.curve(), CurveKind::ConstantProduct);
        assert_eq!(Venue::OrcaWhirlpool.curve(), CurveKind::Clmm);
        assert_eq!(Venue::RaydiumStable.curve(), CurveKind::StableSwap);
    }

    #[test]
    fn seed_pools_match_catalogued_pairs_and_venues() {
        for seed in SEED_POOLS {
            assert!(
                is_major_pair(&seed.mint_a, &seed.mint_b),
                "seed pair not catalogued"
            );
            assert_ne!(seed.pool, Pubkey::default());
            assert!(seed_pools_for_pair(&seed.mint_a, &seed.mint_b).count() >= 1);
        }
        // SOL/USDC has both Raydium CLMM and Orca seeds.
        let seeds: Vec<&SeedPool> = seed_pools_for_pair(&WSOL.mint, &USDC.mint).collect();
        assert!(seeds.iter().any(|s| s.venue == Venue::RaydiumClmm));
        assert!(seeds.iter().any(|s| s.venue == Venue::OrcaWhirlpool));
        assert!(pairs_for_mint(&WSOL.mint).count() >= 10);
    }
}
