# TODO

Operational fixes and extractor updates continue. The historical reports below
refer to v7.15.3 and need reproduction against the current machine service before
being treated as current defects.

## Bugs (found by Eros CT acceptance run, 2026-07-02, at v7.15.3 HEAD a12aad88) — historical reports

- [x] **Historical embedding-host TMPDIR failure** -- the embedding-host broker and
  its rendezvous test were removed. The current service starts the native sidecar
  directly over stdio; this report does not describe the current architecture.
- [ ] **`test_all_dashboard_pages_return_200` is cohort-dependent** -- passes alone and in the full
  suite, but deterministically fails (GET / returns 500, metrics.rs:15) when run in a specific
  ~120-test cohort, with default env. Some test in that cohort poisons shared state. Repro cohort:
  the `--exact` filter list is in the Eros CT artifact
  (`~/.eros/workspaces/workspace_528d4264a7e9bdc41915c0f2/ct-build/ct_project_9251b26698b3a909c6f61dcc/TestResults/run-b85f171b*.cargo.log`,
  invocation at log line 2205).
- [x] **Workspace fixtures were modified while testing** -- target-workspace and
  isolation tests now copy their fixture trees into marked temporary roots.
  Their focused tests pass without modifying tracked fixture sources. Dogfood
  snapshots intentionally remain under ignored `fixtures/databases/`; CI watchers
  should exclude `.julie/`, `target/`, and generated fixture databases.

## Enhancements

- [ ] **Self-improvement skill** -- Julie could identify symbols with high centrality but poor searchability: functions whose names and docs don't overlap with the concepts they implement.

## Future Ideas

- [x] **Extractor structural facts query** -- `patterns` queries the typed, upstream-maintained structural registry without accepting raw grammar-specific tree-sitter expressions.
- [x] **AST-based complexity metrics** -- Persist upstream `complexity_metrics` and show per-symbol counts in `deep_dive`; hotspot ranking remains a separate product feature.
- [ ] **Function body hashing for duplication detection** -- `body_hash` is already stored per symbol but currently used only for change detection. Repurpose for near-duplicate function detection across a codebase (normalize whitespace/identifiers before hashing for fuzzier matching). Low priority.
