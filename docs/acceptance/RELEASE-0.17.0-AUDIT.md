# Release audit — v0.17.0 (zero-pending record)

Date: 2026-12-15. Release branch: `release/v0.17.0`, cut from `dev` after
#439. Scope: everything merged to `dev` since `v0.16.3`, which is the QNX
message passing contracts (#438), and the struct expansion fix and indexing
memory work (#439).

## Pending inventory

| Item | State | Why it is out of this release |
|---|---|---|
| Issue #328 (root snapshots need a nonempty repos manifest) | Deferred in writing | Same reason as in the v0.15.0 audit: the manifest design is not in `dev`, and #356 closes the symptom another way. This release does not change it. |
| Acceptance findings register, open items (`docs/acceptance/FINDINGS-2026-10-11.md`) | Scoped out | Documented limits, as recorded in the v0.15.0 audit. |
| Dependabot PRs #410, #432–#435, #437 | Deferred in writing | Dependency bumps. Each needs its own test pass, and none blocks the release. |
| Known flake `mcp_list_claims_adapts_to_lain_claims` | Recorded, cause not identified | Failed once on CI before v0.15.0 (see that audit). It did not fail in this release's local battery. |
| Mutation tests | **Waived by the owner**, not run | Owner direction for this work: rely on end-to-end checks. |
| `get_qnx_ipc_map` output has no size limit | Documented limit | A hostile repository produced 14.9 MB. `list_unresolved` already pages, and Parallax needs the full unresolved count. |
| Memory on very large repositories | Documented limit | Lain keeps a per-repository graph and a combined graph in memory. NuttX peaks at 1.7 GB. Merging the two is a redesign. |
| Uncommitted WIP | None | One worktree, clean. |

## Evidence

Run on 2026-12-15 on the tree committed as #439. The release branch adds
only version metadata, the changelog heading, the `demo.sh` check below and
this file.

| Check | Result |
|---|---|
| Full test battery | 4,398 passed, 0 failed, 16 ignored |
| Clippy | clean |
| QNX end-to-end tests | 15/15 |
| Acceptance suite (`scripts/acceptance/run.py`) | 37/37 claims hold |
| Parallax suite against this build | 2,499 passed |
| Graphs before and after #439 (rpi-gpio, Saleor, NuttX) | 0 differing nodes or edges |
| `scripts/demo.sh --quick` (from this branch) | all checks pass locally, 2 skipped (no model) |
| `scripts/check-release-version.py --tag v0.17.0` | OK |

`demo.sh` first failed in this PR: its tool list did not include
`get_qnx_ipc_map`, and the job is skipped on PRs to `dev`. It now checks the
tool against a two-repository QNX fixture.

Peak memory under a 4 GB cap with no swap: NuttX 2,274 to 1,733 MB, Saleor
1,086 to 786 MB, rpi-gpio 94 to 101 MB. The repository that was killed above
5 GB now peaks at 147 MB.

`FEDERATION_GRAPH_VERSION` is unchanged, so no reindex is needed.

## After publishing

- Fill `Formula/lain.rb` from `SHA256SUMS` (`scripts/fill-formula-sha256.py`).
- Move the health-badge `lain-version` default from `v0.16.3` to `v0.17.0`.
