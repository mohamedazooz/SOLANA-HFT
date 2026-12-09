# Pinned `lb_clmm` BPF artifacts

Copied from `MeteoraAg/dlmm-sdk` @ `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`:

| File | Upstream path |
| --- | --- |
| `lb_clmm.so` | `artifacts/lb_clmm.so` |
| `lb_clmm_prod.so` | `commons/tests/artifacts/lb_clmm_prod.so` |

Refresh:

```powershell
$sdk = "$env:USERPROFILE\.cargo\git\checkouts\dlmm-sdk-b7e0ae9abf17c113\1532e54"
Copy-Item "$sdk\artifacts\lb_clmm.so" .\lb_clmm.so -Force
Copy-Item "$sdk\commons\tests\artifacts\lb_clmm_prod.so" .\lb_clmm_prod.so -Force
```

Used by optional on-chain program tests (`RUN_DLMM_ON_CHAIN_SIM=1`). Not executed in default CI
(file size ~2 MB each).