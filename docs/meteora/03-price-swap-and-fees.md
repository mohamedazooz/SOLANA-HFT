# Price, Swap and Fees

Exact-in quote must validate pool status, direction and activation; traverse bins; calculate per-bin capacity/output; apply base and variable fee logic and protocol fee share; account for pool mode/limit-order behavior; and include Token-2022 transfer semantics. Return consumed input, output, fee components, end bin, traversed bins and required accounts.

Use official `quote_exact_in` and `quote_exact_out`; do not approximate exact-out by inverting exact-in. Dynamic fees depend on current protocol state. Never hard-code fee rates from old articles.

For Token-2022, read epoch-sensitive transfer-fee config and resolve transfer-hook extra accounts. Unsupported extensions or missing accounts must reject.
