//! Pins tests: program-ID byte arrays decode to the pinned base58 strings,
//! and the mainnet Jito tip accounts match the canonical list.

use arb_config::pins;
use arb_config::JitoConfig;
use solana_pubkey::Pubkey;
use std::str::FromStr;

#[test]
fn pinned_program_ids_match_base58() {
    let cases = [
        (pins::DLMM_PROGRAM_ID, pins::dlmm_program_id()),
        (pins::KLEND_PROGRAM_ID, pins::klend_program_id()),
        (pins::DAMM_PROGRAM_ID, pins::damm_program_id()),
        (
            pins::RAYDIUM_CPMM_PROGRAM_ID,
            pins::raydium_cpmm_program_id(),
        ),
        (
            pins::RAYDIUM_CLMM_PROGRAM_ID,
            pins::raydium_clmm_program_id(),
        ),
        (pins::TOKEN_PROGRAM_ID, pins::token_program_id()),
        (pins::TOKEN_2022_PROGRAM_ID, pins::token_2022_program_id()),
        (pins::MEMO_PROGRAM_ID, pins::memo_program_id()),
        (pins::DAMM_V1_PROGRAM_ID, pins::damm_v1_program_id()),
        (
            pins::DYNAMIC_VAULT_PROGRAM_ID,
            pins::dynamic_vault_program_id(),
        ),
        (pins::DLMM_PRO_PROGRAM_ID, pins::dlmm_pro_program_id()),
        (
            pins::RAYDIUM_AMM_V4_PROGRAM_ID,
            pins::raydium_amm_v4_program_id(),
        ),
        (
            pins::RAYDIUM_STABLE_PROGRAM_ID,
            pins::raydium_stable_program_id(),
        ),
        (pins::PUMP_PROGRAM_ID, pins::pump_program_id()),
    ];
    for (s, pk) in cases {
        assert_eq!(pk, Pubkey::from_str(s).unwrap(), "mismatch for {s}");
    }
}

#[test]
fn mainnet_tip_accounts_match_base58() {
    let expected = [
        "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
        "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
        "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
        "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
        "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
        "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
        "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
        "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
    ];
    let got = JitoConfig::mainnet_tip_accounts();
    assert_eq!(got.len(), expected.len());
    for (g, s) in got.iter().zip(expected) {
        assert_eq!(g, &Pubkey::from_str(s).unwrap(), "mismatch for {s}");
    }
}
