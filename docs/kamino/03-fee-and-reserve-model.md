# Fee and Reserve Model

Never hard-code a flash-loan fee percentage from an old article. Decode current reserve config and reproduce the pinned KLend integer calculation and rounding. Verify available liquidity, borrow limits, mint/program compatibility and fee receiver.

Return principal, fee, total repayment, reserve pubkey, state slot, config hash and calculation trace. Unknown or stale inputs mean reject.
