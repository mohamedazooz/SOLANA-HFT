# Atomic Transaction Construction

Target logical sequence:
`ComputeBudget (if selected) → Kamino flash borrow → Meteora swap 1 → Meteora swap 2 → Kamino flash repay`.

The exact instruction identifiers, account metas, borrow/repay pairing and instruction-index rules must be verified against the pinned Kamino KLend source/IDL. Do not infer them from examples.

Build both Meteora instructions from exact quotes and required bin arrays. Set strict minimum outputs. Ensure leg 2 consumes the actual leg 1 output. Freeze the instruction list before computing any flash-loan instruction index.

Before signing:
- validate borrow/repay pairing and index semantics
- validate account metas, signer and writable flags
- resolve and validate ALTs
- check serialized size, account count, loaded data and CU
- validate token accounts/mints/programs
- simulate the final compiled message
- pass risk gates.

A Solana transaction commits its state changes atomically or rolls them back; failed transactions can still incur fees. Separate transactions or bundles are not equivalent to one atomic transaction.
