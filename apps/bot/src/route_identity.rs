//! Stable identity for multi-hop routes during per-cycle deduplication.
//!
//! A route is directional and ordered: sorting pool keys would incorrectly
//! merge routes that traverse the same pools in a different order/direction.
//! The flash reserve is included because distinct reserves for one loan mint
//! can have different fees and available liquidity.

use arb_strategy::graph::MultiHopRoute;
use arb_types::SwapForY;
use solana_pubkey::Pubkey;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RouteIdentity {
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    hops: Vec<HopIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HopIdentity {
    pool: Pubkey,
    swap_for_y: SwapForY,
    input_mint: Pubkey,
    output_mint: Pubkey,
}

impl RouteIdentity {
    pub(crate) fn from_route(route: &MultiHopRoute) -> Self {
        Self {
            flash_reserve: route.flash_reserve,
            loan_mint: route.loan_mint,
            hops: route
                .hops
                .iter()
                .map(|hop| HopIdentity {
                    pool: hop.pool,
                    swap_for_y: hop.direction.swap_for_y,
                    input_mint: hop.direction.input_mint,
                    output_mint: hop.direction.output_mint,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_strategy::graph::RouteHop;
    use arb_strategy::LegDirection;

    fn route(
        flash_reserve: Pubkey,
        loan_mint: Pubkey,
        hops: &[(Pubkey, SwapForY, Pubkey, Pubkey)],
    ) -> MultiHopRoute {
        MultiHopRoute {
            flash_reserve,
            loan_mint,
            hops: hops
                .iter()
                .map(|(pool, swap_for_y, input_mint, output_mint)| RouteHop {
                    pool: *pool,
                    direction: LegDirection {
                        swap_for_y: *swap_for_y,
                        input_mint: *input_mint,
                        output_mint: *output_mint,
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn identical_ordered_routes_have_the_same_identity() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let end = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let third = Pubkey::new_unique();
        let hops = [
            (first, SwapForY::X_TO_Y, loan, mid),
            (second, SwapForY::X_TO_Y, mid, end),
            (third, SwapForY::Y_TO_X, end, loan),
        ];

        assert_eq!(
            RouteIdentity::from_route(&route(reserve, loan, &hops)),
            RouteIdentity::from_route(&route(reserve, loan, &hops)),
        );
    }

    #[test]
    fn different_hop_order_is_not_deduplicated() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let end = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let third = Pubkey::new_unique();
        let forward = [
            (first, SwapForY::X_TO_Y, loan, mid),
            (second, SwapForY::X_TO_Y, mid, end),
            (third, SwapForY::Y_TO_X, end, loan),
        ];
        let reordered = [
            (first, SwapForY::X_TO_Y, loan, mid),
            (third, SwapForY::Y_TO_X, mid, end),
            (second, SwapForY::X_TO_Y, end, loan),
        ];

        assert_ne!(
            RouteIdentity::from_route(&route(reserve, loan, &forward)),
            RouteIdentity::from_route(&route(reserve, loan, &reordered)),
        );
    }

    #[test]
    fn different_swap_direction_is_not_deduplicated() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let end = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let third = Pubkey::new_unique();
        let normal = [
            (first, SwapForY::X_TO_Y, loan, mid),
            (second, SwapForY::X_TO_Y, mid, end),
            (third, SwapForY::Y_TO_X, end, loan),
        ];
        let reversed_direction = [
            (first, SwapForY::Y_TO_X, loan, mid),
            (second, SwapForY::X_TO_Y, mid, end),
            (third, SwapForY::Y_TO_X, end, loan),
        ];

        assert_ne!(
            RouteIdentity::from_route(&route(reserve, loan, &normal)),
            RouteIdentity::from_route(&route(reserve, loan, &reversed_direction)),
        );
    }

    #[test]
    fn different_flash_reserve_is_not_deduplicated() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let end = Pubkey::new_unique();
        let first_reserve = Pubkey::new_unique();
        let second_reserve = Pubkey::new_unique();
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let third = Pubkey::new_unique();
        let hops = [
            (first, SwapForY::X_TO_Y, loan, mid),
            (second, SwapForY::X_TO_Y, mid, end),
            (third, SwapForY::Y_TO_X, end, loan),
        ];

        assert_ne!(
            RouteIdentity::from_route(&route(first_reserve, loan, &hops)),
            RouteIdentity::from_route(&route(second_reserve, loan, &hops)),
        );
    }
}
