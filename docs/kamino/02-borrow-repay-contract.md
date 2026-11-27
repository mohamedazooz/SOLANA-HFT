# Borrow / Repay Contract

Target logical sequence: `flash_borrow(A) → Meteora swap 1 → Meteora swap 2 → flash_repay(A)`.

Some flash-loan implementations validate the matching borrow instruction through the instructions sysvar and require a precise index. Confirm this in current KLend source. Compute indexes only after the final instruction list is frozen.

Repayment must cover principal plus exact protocol fee and rounding in raw units. Missing or insufficient repayment must fail safely.
