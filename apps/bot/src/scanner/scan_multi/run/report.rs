//! Route-evaluation reporting helpers: rejection-reason labels, cost-coverage
//! counts, and the discovery funnel summary.

use super::super::*;

pub(super) fn route_rejection_reason(evaluation: &Value) -> Option<String> {
    let status = evaluation.get("status").and_then(Value::as_str)?;
    if status == "awaiting_exact_quote" || status.starts_with("positive_") {
        return None;
    }
    evaluation
        .get("rejection_reason")
        .or_else(|| evaluation.get("reason"))
        .or_else(|| {
            evaluation
                .get("simulation")
                .and_then(|simulation| simulation.get("reason"))
        })
        .and_then(Value::as_str)
        .map(super::super::evaluation::safe_route_reason)
        .filter(|reason| !reason.trim().is_empty())
}

pub(super) fn positive_cost_coverage_counts(evaluations: &[Value]) -> (usize, usize) {
    let mut fully_costed = 0usize;
    let mut incomplete_costs = 0usize;
    for evaluation in evaluations {
        let status = evaluation
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("missing_status");
        if !status.starts_with("positive_") {
            continue;
        }
        if evaluation.get("costs_complete").and_then(Value::as_bool) == Some(true) {
            fully_costed = fully_costed.saturating_add(1);
        } else {
            incomplete_costs = incomplete_costs.saturating_add(1);
        }
    }
    (fully_costed, incomplete_costs)
}

/// One WebSocket shard connects to its quota-assigned primary endpoint and
/// keeps the remaining configured endpoints as failovers. Without weights,
/// every shard connects to the first URL and one provider absorbs the whole
/// subscription set (breaking concurrent-connection caps, e.g. Helius free
/// tier = 5 connections).
pub(crate) fn discovery_funnel_counts(
    status_counts: &std::collections::BTreeMap<String, usize>,
    discovered_candidates: usize,
    schedulable_routes: usize,
    in_flight_routes: usize,
    fully_costed_candidates: usize,
    positive_candidate_evaluations: usize,
) -> Value {
    let count = |status: &str| status_counts.get(status).copied().unwrap_or(0);
    let below_floor = count("positive_candidate_below_minimum_net_profit_floor");
    let requires_simulation = count("positive_candidate_requires_simulation")
        + count("positive_candidate_bounded_exact_search_not_global_proof");
    let simulation_passed = count("positive_candidate_simulation_passed");
    let simulation_failed = count("positive_candidate_simulation_failed");
    let quote_rejected = count("quote_rejected");
    let awaiting_quote = count("awaiting_exact_quote");
    let status_total = status_counts.values().copied().sum::<usize>();
    let evaluated = status_total.saturating_sub(awaiting_quote);
    let quote_completed = evaluated.saturating_sub(quote_rejected);
    let rejected = quote_rejected
        + count("no_positive_size_after_modeled_costs")
        + count("price_impact_rejected")
        + count("price_impact_unknown");
    // Routes still awaiting an exact quote are queued. Routes held by live
    // workers are reported through the in_flight count instead.
    let queued = awaiting_quote.saturating_sub(in_flight_routes);
    let accounted = evaluated
        .saturating_add(queued)
        .saturating_add(in_flight_routes);
    let deferred = schedulable_routes.saturating_sub(accounted);

    serde_json::json!({
        "awaiting_exact_quote": awaiting_quote,
        "quote_rejected": quote_rejected,
        "no_positive_size_after_modeled_costs": count("no_positive_size_after_modeled_costs"),
        "positive_below_minimum_net_profit_floor": below_floor,
        "positive_requires_simulation": requires_simulation,
        "positive_simulation_passed": simulation_passed,
        "positive_simulation_failed": simulation_failed,
        "positive_estimate_costs_incomplete": count("positive_estimate_costs_incomplete"),
        "price_impact_rejected": count("price_impact_rejected"),
        "price_impact_unknown": count("price_impact_unknown"),
        "discovered": discovered_candidates,
        "schedulable": schedulable_routes,
        // Hydration has no dedicated counter in this report.
        "hydrated": null,
        "queued": queued,
        "in_flight": in_flight_routes,
        "evaluated": evaluated,
        "quoted": quote_completed,
        "cost_complete": fully_costed_candidates,
        "positive": positive_candidate_evaluations,
        "rejected": rejected,
        "deferred": deferred,
    })
}

/// Prefer the stable rejection code emitted with quote-rejected evaluations.
/// Fall back to a short label extracted from the verbose reason.
pub(super) fn quote_rejection_reason_label(evaluation: &Value) -> String {
    evaluation
        .get("rejection_code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty() && *code != "unclassified")
        .map(str::to_owned)
        .or_else(|| {
            evaluation
                .get("reason")
                .and_then(Value::as_str)
                .and_then(stable_rejection_label)
        })
        .unwrap_or_else(|| "unclassified".to_string())
}

/// Reduce a verbose reason to a short stable label: the segment before the
/// first ':' is kept, restricted to alphanumerics, '_', '-' and spaces, and
/// capped at 48 characters.
pub(super) fn stable_rejection_label(reason: &str) -> Option<String> {
    let label = reason
        .split(':')
        .next()
        .unwrap_or("unknown")
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric()
                || *character == '_'
                || *character == '-'
                || *character == ' '
        })
        .take(48)
        .collect::<String>()
        .trim()
        .to_string();
    if label.is_empty() {
        None
    } else {
        Some(label)
    }
}
