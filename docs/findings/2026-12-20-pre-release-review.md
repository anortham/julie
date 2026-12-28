# Julie pre-release review, December 20, 2026

Reviewed the Linux checkout at `c3630d24` and the local changes described below. Julie remains at 8.0.1. No deployment, release, or change to the installed service is part of this review.

## Upgrade impact

All seven consumers pin [julie-extractors v3.13.0](https://github.com/anortham/julie-extractors/releases/tag/v3.13.0) at `738bd50304b87f9d2826f49efccca063d1f08029`. The parser ledger covers the changes since v3.7.2. The build uses the upstream extraction contract verbatim. A new nullable column preserves identifier metadata such as argument and import information. A separate reader keeps those JSON values out of routine graph loads.

- Service and standalone indexes rebuild on first open. Allow time and disk space for reindexing.
- External extract hosts should back up caller-owned databases and run a full `extract scan --force` for facts schema 2. The external report contract remains 3.
- The parser regression covers two adjacent unquoted Blazor bindings, their references and a render fragment. The same fixture must parse without diagnostics.

## Review findings

| Area | User impact and resolution |
| --- | --- |
| External rebuilds | A failed forced scan could discard the previous database. Build separately and publish through SQLite so a failed replacement leaves the original available. |
| External concurrency | A second writer could enter while the documented database lock was held. All CLI mutations now wait for that lock. Inspection remains available. |
| External updates | Incremental scan could erase known symbols when extraction returned nothing. A connection-local guard rejects those replacements inside the write transaction. Explicit deletion and forced rebuilding remain available. |
| External reports | Inspection could initialize an empty file. Counts included obsolete blobs, and the last analysis marker stood in for the latest revision. Read one snapshot, count live facts and track revisions in the path transaction. |
| External analysis | The command recorded the symbol count as a successful analysis. Persist graph scores, test linkage and quality evidence before marking the revision current. |
| Edit preview | A 6,000-line change exhausted a process under a 96 MiB limit. Limit the exact line comparison table to 16 MiB, then match lines in order. Large previews can show extra changes when repeated lines have multiple alignments. Preview final-newline changes explicitly. |
| Service control | Stop and restart could report success after rejected shutdown. Check HTTP status and wait for the service record to change, with a bounded timeout. |
| Stdio | Malformed tool parameters could panic while adding session metadata. A malformed request now receives an error and the next request can succeed. |
| Watcher | Cancellation prevented the last batch from draining. Finish receiving notifications first, then drain when the writer lock is available and request a rescan when busy. |
| Watcher recovery | Rescans previously submitted every discovered file for indexing. Skip files when the disk hash, stored facts and graph rows agree. Files without symbols remain eligible for repair. The scan still reads file contents. |
| Navigation | The published call-path description promised override dispatch. The graph follows calls and instantiations. Correct the advertised behavior and retain the non-call regression. |

## Dependency review

The initial Cargo audit reported 12 vulnerabilities. The updated lockfile includes patched SQLite bindings, rmcp, serde_json, url and Zstandard dependencies. The follow-up reported zero vulnerabilities and four warnings. Three concern the maintenance status of Chrono, chrono-tz and chrono-tz-build. Tantivy 0.26.1 requires lru 0.16.x, which has a panic-safety warning. Switching date libraries and replacing the search backend are separate decisions. Recheck compatible upstream releases before publication.

## Opportunities

- Evaluate argument counts, argument types and import metadata as evidence for ambiguous reference resolution. Measure false positives and recall across languages before changing ranking.
- Add a real host-compatibility test for the external database schema. Preserve contract version 3 until a coordinated host change is approved.
- Validate the release binaries and the native sidecar separately on Windows and macOS. A Linux source check does not exercise executable replacement or packaged model discovery on those systems.

## Verification

- The extractor pin regression failed on v3.7.2 and passed on v3.13.0. The old identifier schema failed the new reader test. The upgraded schema passed.
- Modern MCP tests now explicitly select discovery. The SDK default uses legacy initialization. Both modern result-type regressions passed with their original wire assertions, and legacy initialization without modern metadata passed.
- A standalone debug search in a temporary workspace located the Rust implementation of `read_external_extract_info`. Inspection of the external SQLite database confirmed argument counts, both Razor binding references, and a test-to-function link.
- A separate CLI exercise verified a forced upgrade from an older schema marker, strict rejection, no-op scans, rollback after empty extraction, reanalysis, and deletion. A competing process with the database lock held prevented a write until it released the lock.
- A temporary machine service returned the expected search result, restarted with a new process ID and removed its discovery record on stop. The installed service was left alone.
- Three watcher shutdown tests passed. Two reconciliation tests confirmed that unchanged files are skipped and that stale graph and search data are repaired.
- `cargo fmt --all -- --check` and `git diff --check` passed.
- The final debug build passed all three extractor contract checks. All 34 external extraction tests and 16 watcher freshness tests passed in focused runs.

## Linux qualification passed

The first full run stopped at the facts writer boundary test. The external workflow now updates revision metadata through a transaction callback. The shared writer has no knowledge of external metadata keys. The original boundary assertion passed unchanged.

The allowed retry stopped in the development tier. Eight request tests timed out under concurrent load. Two documentation indexing tests were terminated after 120 seconds. All ten had passed on the first run. That retry ended before the search-quality tier.

- Reproduced a deadlock when the watcher had already begun waiting for a lock held by the caller stopping it. The wait now observes shutdown and marks a rescan pending. The new regression passed, and both stalled documentation tests passed in under six seconds each.
- All eight request tests passed together with two test threads. This result does not establish the cause of the timeouts.
- The request fixture discarded the future from Tokio's `Command::status`, leaving isolated services running after teardown. A regression retained the temporary home and confirmed the service record survived fixture destruction. Using a synchronous stop in `ProcessFixture::drop` fixed the failure. No test services remained after verification.
- With owner approval, `NEXTEST_TEST_THREADS=2 cargo xtask test full` passed all five commands in 354.9 seconds on Linux. All 2,371 workspace tests, 13 CLI tests and 69 search-quality and fixture tests passed. The fixture builder detected the old schema 1 snapshot and rebuilt it for schema 2. This run covered the code at `5a9ec46d` plus the fixture cleanup and regression in this follow-up.
