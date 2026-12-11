# Kamino KLend Flash Loan — canonical source pointer

The initially attempted API route `/build/api-reference/borrow/actions/flash-loan/klend-flash-loan-instructions` returned HTTP 404 and is not a valid documentation capture.

Use the valid official guide already captured at `01-KAMINO/flash-loans.md` and `01-KAMINO/multiply-flash-loans.md`, the official Rust example `04-REFERENCES/Kamino-Finance-klend-libs-klend-interface-examples-flash_loan.rs`, and the pinned KLend IDL `04-REFERENCES/Kamino-Finance-klend-sdk-src-idl-klend.json`.

The IDL instruction names are `flashBorrowReserveLiquidity` and `flashRepayReserveLiquidity`. Confirm the index/order semantics against the exact IDL and program source before building the transaction.
