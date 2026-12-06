//! Clock sysvar payload parsing for slot/epoch context.

use arb_errors::{ArbError, ArbResult, DecodeError};
use arb_types::{ClockContext, Slot};

/// Clock sysvar payload (`solana_sdk::clock::Clock`, borsh): slot@0,
/// epoch_start_timestamp@8, epoch@16, leader_schedule_epoch@24,
/// unix_timestamp@32. Only `epoch` (offset 16) and `unix_timestamp` (offset
/// 32) are consumed; the head slot for staleness accounting comes from the
/// RPC context (current confirmed tip), never from the sysvar payload itself.
const CLOCK_SYSVAR_MIN_LEN: usize = 40;

/// Parses `unix_timestamp` and `epoch` from the raw clock sysvar bytes.
pub(crate) fn parse_clock_payload(data: &[u8], slot: Slot) -> ArbResult<ClockContext> {
    if data.len() < CLOCK_SYSVAR_MIN_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: CLOCK_SYSVAR_MIN_LEN,
            got: data.len(),
        }));
    }
    let read_i64 = |offset: usize| -> ArbResult<i64> {
        let bytes: [u8; 8] = data[offset..offset + 8].try_into().map_err(|_| {
            ArbError::Decode(DecodeError::Malformed {
                field: "clock sysvar",
                reason: "field extraction failed".into(),
            })
        })?;
        Ok(i64::from_le_bytes(bytes))
    };
    let unix_timestamp = read_i64(32)?;
    let epoch_i64 = read_i64(16)?;
    let epoch = u64::try_from(epoch_i64).map_err(|_| {
        ArbError::Decode(DecodeError::Malformed {
            field: "clock.epoch",
            reason: "negative epoch".into(),
        })
    })?;
    Ok(ClockContext {
        slot,
        epoch,
        unix_timestamp,
    })
}
