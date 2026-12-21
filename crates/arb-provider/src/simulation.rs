//! Shared `simulateTransaction` response decoding (route unification).
//!
//! The executor's `Simulator` and the scanner's rich simulation report both
//! decode the same RPC response shape. This module is the single decoder so
//! both consumers agree on `err`, `unitsConsumed`, `logs`, and returned
//! accounts. Transport ownership stays in `arb-provider` (AGENTS.md #4).

use serde_json::Value;

/// Decoded `simulateTransaction` result.
#[derive(Debug, Clone)]
pub struct SimulatedTransaction {
    /// Simulation error; `Value::Null` when the transaction passed.
    pub err: Value,
    pub units_consumed: Option<u64>,
    pub logs: Vec<String>,
    /// Post-simulation accounts requested through the `accounts` config;
    /// `None` when the provider did not return them.
    pub accounts: Option<Vec<Value>>,
}

/// Decodes a `simulateTransaction` result object. Missing fields degrade to
/// `None`/empty rather than failing: each consumer applies its own
/// fail-closed policy (for example, requiring `unitsConsumed`).
pub fn decode_simulation_result(value: &Value) -> SimulatedTransaction {
    SimulatedTransaction {
        err: value.get("err").cloned().unwrap_or(Value::Null),
        units_consumed: value.get("unitsConsumed").and_then(Value::as_u64),
        logs: value
            .get("logs")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|entry| entry.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        accounts: value.get("accounts").and_then(Value::as_array).cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn passed_simulation_decodes_units_logs_and_null_err() {
        let value = json!({
            "err": null,
            "unitsConsumed": 12345,
            "logs": ["Program log: ok", "Program log: done"]
        });
        let simulated = decode_simulation_result(&value);
        assert!(simulated.err.is_null());
        assert_eq!(simulated.units_consumed, Some(12345));
        assert_eq!(simulated.logs, vec!["Program log: ok", "Program log: done"]);
        assert!(simulated.accounts.is_none());
    }

    #[test]
    fn failed_simulation_decodes_err_logs_and_accounts() {
        let value = json!({
            "err": {"InstructionError": [0, "Custom"]},
            "unitsConsumed": 5000,
            "logs": ["Program log: failed"],
            "accounts": [null, {"lamports": 1}]
        });
        let simulated = decode_simulation_result(&value);
        assert!(!simulated.err.is_null());
        assert_eq!(simulated.units_consumed, Some(5000));
        assert_eq!(simulated.logs, vec!["Program log: failed"]);
        let accounts = simulated.accounts.expect("accounts returned");
        assert_eq!(accounts.len(), 2);
        assert!(accounts[0].is_null());
    }

    #[test]
    fn missing_fields_degrade_without_failing() {
        let simulated = decode_simulation_result(&json!({}));
        assert!(simulated.err.is_null());
        assert_eq!(simulated.units_consumed, None);
        assert!(simulated.logs.is_empty());
        assert!(simulated.accounts.is_none());
    }

    #[test]
    fn non_string_log_entries_are_skipped() {
        let value = json!({"logs": ["ok", 42, null]});
        let simulated = decode_simulation_result(&value);
        assert_eq!(simulated.logs, vec!["ok"]);
    }
}
