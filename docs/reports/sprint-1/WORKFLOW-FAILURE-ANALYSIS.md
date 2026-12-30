# Sprint 1 — Workflow Failure Analysis

**Observed run:** `52796954381`  
**Head SHA:** `97082c4e368daca768e7d476b09690d42ef15bab`  
**Workflow:** `.github/workflows/devnet-smoke.yml`  
**Observed result:** failed before any job was created (`total_count=0`, `jobs=[]`).

## Findings

### CI-WF-001 — Mainnet job was nested under a job
At the end of `devnet-smoke.yml`, `mainnet-shadow-scan:` was indented as a child of `devnet-simulation-gate` rather than as a sibling under top-level `jobs:`. It is not a valid job placement. This is consistent with the workflow-level failure and zero jobs returned by the Actions Jobs API.

### CI-WF-002 — Mainnet dispatch input was not declared
The workflow dispatch inputs declared only:
- `full_scan`
- `run_simulation_smoke`

The nested job condition referenced `inputs.run_mainnet_shadow_scan`, which was not declared.

### CI-WF-003 — Scanner CLI invocation was invalid
The scanner binary accepts optional diagnostic commands `cu-probe` and `kamino-probe`; it does not accept `--command exact-quote`. The ordinary scanner path is selected by omitting the positional diagnostic command.

### CI-WF-004 — Mainnet job contained placeholder/invalid execution setup
The block attempted to download a Devnet artifact with a literal `$(github.run_id)` in the artifact name, tried to re-export inherited environment variables with a malformed shell expression, and set `shell:` to an echo command instead of a shell identifier. These issues would prevent a reliable Mainnet Shadow run even if the job were moved to the correct YAML level.

## Change applied

Commit `c7c977025f6555f6a8282a296a19906efd5b57fb` removes the malformed nested Mainnet block from `.github/workflows/devnet-smoke.yml`. The Devnet workflow is now limited to its Devnet smoke and protected Devnet simulation jobs.

Mainnet Shadow will be run separately on the existing VPS after Gateway host trust and the account's updated Gateway Terms are completed. No public fallback provider is substituted and no new paid provider is introduced.

## Verification status

- Workflow file was read back from the execution branch after editing.
- GitHub Actions rerun for the corrected workflow is pending observation.
- This change does not prove the Devnet workflow now passes; the corrected run must complete.
- No Mainnet RPC, simulation, signer, or transaction submission was used.
