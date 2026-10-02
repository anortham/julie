# Julie operational review — 2026-10-02

## Scope and source state

Review of service lifecycle, HTTP/MCP safety, CLI ownership, indexing and watcher freshness, edit recovery, dependency health, distribution workflows, documentation, and test isolation. Source started at `4c801c1ee88b110cb62c46a1c24a0195b76270f8`; changes are on `fix/operational-review` in `/home/murphy/source/julie`. The existing `fix/revival-recovery` worktree was clean at the same commit. No release, push, or live service replacement is part of this review.

## Confirmed defects and changes

| Area | Reproduced problem | Change |
|---|---|---|
| CLI ownership | Default named tools and replay opened a second writer against service-owned storage | Route default execution through the service; retain explicit standalone project-local operation |
| Transport | Ambiguous HTTP failure could replay a source edit | Retry connection failures only; return correlated errors for ambiguous outcomes |
| MCP cancellation | Serial stdin forwarding prevented cancellation of a blocked edit | Keep reading while requests are in flight; dropping cancelled HTTP requests cancels server work |
| Time budgets | Startup status probes exceeded their outer budget; exempt writes inherited the read timeout | Bound probes by remaining startup budget; preserve write exemptions |
| Strict semantics | A request with required semantics silently succeeded after provider disablement | Return SEMANTICS_NOT_READY with PROVIDER_DISABLED for required semantic retrieval |
| Cancellation lifetime | Completed tool dispatch left token-waiting tasks alive; disconnect lost request accounting | Abort the watcher when dispatch ends; retain shared activity tickets through real writer completion |
| Startup cleanup | Requests could open indexes while the startup sweep deleted orphan directories | Complete cleanup before publishing discovery and accepting requests |
| Dashboard | Repository templates ran automatically; authenticated navigation lost its token; development assets escaped their root | Embed templates by default, bootstrap a restricted read cookie, and enforce canonical static-root containment |
| Watcher rename | Rename filtering and queued delete sequences left old paths indexed | Classify relevant endpoints and preserve every source deletion |
| Native watch resources | Exhausted Linux watch quotas left successfully opened workspaces without change ingestion | Fall back to filtered periodic reconciliation on startup and runtime watch-limit errors |
| Ignore rules | Edited ignore files left the matcher stale; ignore-file reads continuously requested another repair | Reload on mutations; exclude access events from ignore-rule handling |
| Search publication recovery | SQLite could commit while Tantivy failed, leaving compatible metadata and causing unchanged retries to skip repair | Invalidate existing projection metadata before facts mutation; rebuild graph from committed facts and restore metadata only after successful publication |
| Vector publication | A vector refresh could replace a newer graph with an older snapshot | Serialize complete publication transitions with the existing write mutex |
| Edit recovery | Recovery lacked a checkout store and terminal retries did not repair indexed content | Bind the store, normalize absolute journal paths, and republish recovered paths; report pending publication when no store is available |
| Test isolation | Workspace tests modified checked-in fixtures | Copy fixture workspaces into marked temporary roots |
| Documentation | README declared retirement and operations documented a removed in-process stdio architecture | Describe continued maintenance and the current service, storage, and semantic coverage |

## Extractors and dependencies

All seven extractor consumers now pin [julie-extractors v3.7.2](https://github.com/anortham/julie-extractors/releases/tag/v3.7.2), released 2026-09-29, commit `4dda41777a2c70980176b592c0eb1bca9b54ea4b`. The semantic engine marker matches that release’s exact extraction contract. The parser upgrade ledger records its C# fork and vendored regex changes.

Removed the unused `cargo-tarpaulin` library dependency and its vulnerable transitive tree. Compatible updates cover anyhow, crossbeam-epoch, memmap2, chacha20, and serial_test. The post-update `cargo audit --json` reports zero vulnerabilities, with one remaining unsoundness warning: [RUSTSEC-2026-0253](https://rustsec.org/advisories/RUSTSEC-2026-0253.html) in lru 0.16.4 through Tantivy. Current Tantivy still requires that lru series. The advisory’s trigger requires panic unwinding; Julie’s release profile uses `panic = "abort"`. Debug builds retain this upstream limitation. No unverified major dependency fork was added.

Julie’s release, native qualification, and Pages workflows now reference official Node 24 action releases. The external plugin distribution repository was inspected without changing its unrelated local state; its pinned reusable release workflow retains older action references.

## Operational limits

The installed live service was checked separately from this source tree. Its lexical index was ready, but the sibling native semantic sidecar binary was absent. This review does not claim that the new source was deployed there. Separately, the sibling v0.1.0 sidecar was exercised over its real NDJSON protocol with cached models and forced CPU: BGE returned 384 finite floats and Qwen returned 512 finite floats, with both reporting ready. The tested sidecar SHA-256 was `c27b95fb1e975884c11c964814b019618b959b894ab19437ff641eca648ac51d`. This is sidecar evidence, distinct from the installed Julie service. An isolated service built from this review was then exercised with a fresh runtime home and Rust checkout: automatic semantic preparation published two vectors, required mode reported ready with full coverage, a changed function became visible through the watcher path, and authenticated shutdown exited with code 0. The installed service was not restarted. Windows qualification and hosted release workflows require their own execution evidence.

This Linux host also exhausted its per-user native filesystem watch quota: a native watch on one empty temporary directory failed with errno 28 (ENOSPC). Existing Miller and code-kb processes account for most observed watches. No unrelated processes or kernel limits were changed. Filtered reconciliation runs immediately and every 30 seconds as the fallback; raw recursive polling was rejected because its default timestamps miss same-second edits and content hashing would scan ignored build trees.

Changed source hashes exclude stale vectors. Missing vectors are filled by semantic requests; there is no new eager embedding scheduler for every watcher update.

## Verification ledger

**Full qualification passed.** On frozen source `44d063bcb359548f93fefb71e74bf3cb668e06c2`, all five commands completed successfully: debug build, 2,348 dev tests, 13 ignored CLI tests, fixture rebuild, and 69 dogfood tests (88.3 seconds). Subsequent changes are verification-report and memory evidence only; this pass is reused for the final evidence commit.

The pre-freeze attempt stopped at compilation. Two subsequent frozen runs stopped early. Startup repair had a fixture race because the fallback already repaired an offline change; its fixture now joins the watcher before offline changes. The health failure was initially attributed to fixture timing, but the owner-authorized run and direct diagnostics identified the ignore-file access feedback loop. Speculative fixture waits and temporary diagnostics were removed; original assertions remain.

After the access-event fix, status sampling exposed a valid transient during projection publication. The fixture now polls until the target projection is present within five seconds and retains every original assertion. The remaining two failures were outdated documentation test expectations (extractor v2.34.3/v3.5.0 and schema 29); tests and the extraction contract now match v3.7.2 and facts schema 1.

| Invariant | Command | Scope Label | Commit SHA | Result | Timestamp (UTC) | Evidence Reused |
|---|---|---|---|---|---|---|
| Frozen branch qualification | `cargo xtask test full` | full | `de51419eb028ca533389b550d78e2114bb73b80b` | incomplete: 535 passed; health baseline fixture failed; 1811 dev tests not run | 2026-10-02T15:49:52+00:00 | no |
| Frozen branch qualification | `cargo xtask test full` | full | `aaa2b5cb0c43de7fff72f0d47c5aea96c2dd9060` | incomplete: 529 passed; startup-repair fixture race failed; 1817 dev tests not run | 2026-10-02T15:57:22+00:00 | no |
| Owner-authorized qualification | cargo xtask test full | full | 115ba15e84f4013b575672f3683f9ed00715d8b1 | incomplete: 666 passed; health failed due to access-event repair feedback; 1680 dev tests not run | 2026-10-02T18:52:25+00:00 | no |
| Owner-authorized qualification | cargo xtask test full | full | 50b22ea16d3628d31032905f6c917e7339101530 | incomplete: 717 passed; transient status fixture failed; 1630 dev tests not run | 2026-10-02T19:15:14+00:00 | no |
| Owner-authorized qualification | cargo xtask test full | full | 24575b91f37649057135e17962c9ab3a507167b6 | incomplete: 2323 passed; two stale docs assertions failed; 23 dev tests not run | 2026-10-02T19:17:11+00:00 | no |
| Final frozen qualification | cargo xtask test full | full | 44d063bcb359548f93fefb71e74bf3cb668e06c2 | PASS: 5/5 commands; 2348 dev, 13 ignored CLI, fixture rebuild, 69 dogfood | 2026-10-02T19:23:14+00:00 | reused for subsequent report/memory-only changes |

Additional verification:

- Exact RED/GREEN passed for reproduced product defects, including the ignore-file access feedback loop. Qualification fixture assertions remain intact.
- CLI input contracts: 32/32; CLI execution: 38/38; request engine: 29/29; edit recovery: 9/9; affected stale-index detection: 21/21.
- Extractor engine/version and both parser release contract tests passed.
- Final formatting, workspace/all-targets clippy, and debug build passed. Clippy reports existing warnings; this is not a warnings-as-errors claim.
- The isolated service and real native sidecar evidence described above passed; the installed service was untouched.
- The post-update dependency audit reports zero vulnerabilities and one upstream soundness warning.

Working-tree exact and live results apply to their corresponding source slices. Full qualification passed at the SHA recorded above. Local logs: /tmp/julie-operational-full-docs-fix.log (passing gate), /tmp/julie-operational-full-status-fix.log (stale documentation expectations), /tmp/julie-operational-full-access-fix.log (transient status fixture), and earlier frozen failures. Exact and live logs use /tmp/julie-*-*.log. These paths are session evidence, not shipped artifacts.
