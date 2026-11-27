# DLMM Protocol Model

Meteora DLMM (`lb_clmm`) organizes liquidity into discrete bins. Each bin has a price derived from bin ID and bin step, and its own liquidity/accounting. Swaps traverse bins in the requested direction; this is not CPMM math.

Important concepts: `LbPair`, `Bin`, `BinArray`, `BinArrayBitmapExtension`, oracle/fee state, optional limit-order liquidity, reserve token accounts and mint extensions. Verify exact layouts against the pinned SDK/IDL revision.
