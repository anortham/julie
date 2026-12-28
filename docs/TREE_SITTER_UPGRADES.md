# Tree-Sitter Upgrade Ledger

Updated: 2026-12-27

Julie treats parser output as a data contract. A tree-sitter dependency upgrade is accepted only when every registry language still passes the production-path golden gate and the real-world parser contract.

## Sources

- `https://crates.io/api/v1/crates/<crate>` for current crates.io max versions.
- `cargo metadata --format-version 1` for locked versions and git revisions.
- `cargo tree -p julie-extractors -e normal` for the resolved parser graph (run from the `anortham/julie-extractors` checkout).
- docs.rs for `tree-sitter 0.26.11` ABI constants: `LANGUAGE_VERSION = 15`, `MIN_COMPATIBLE_LANGUAGE_VERSION = 13`.

## Upgrade Rules

1. Parser crates and golden fixtures are managed in the external [`anortham/julie-extractors`](https://github.com/anortham/julie-extractors) repo. Make upgrades there; release a new tag; then re-pin julie's git-dep.
2. After re-pinning here, run `cargo xtask test dev` for any tree-sitter core, parser crate, parser git revision, or expected-output change caused by grammar drift.
3. If a parser crate cannot be updated, record the blocker here with the failing command or dependency resolver error.
4. Git parser dependencies must be pinned by `rev` in the external `julie-extractors` repo. Floating branch dependencies are not acceptable for parser infrastructure.
5. Expected-output changes are acceptable only when they match reviewed parser behavior. Do not erase symbols, relationships, identifiers, types, or diagnostics just to make the gate pass.

## Core ABI Decision

`tree-sitter` moved from `0.25.10` to `0.26.8`, then to `0.26.11` with `julie-extractors v2.14.0`. Julie and the extractor crate use the same `0.26.11` runtime because Cargo permits only one package with `links = "tree-sitter"` in the dependency graph.

The core crate supports parser ABI versions `13..=15`, based on docs.rs constants for `MIN_COMPATIBLE_LANGUAGE_VERSION` and `LANGUAGE_VERSION`. The upgrade still required code changes because the Rust binding API changed some child-index methods to `u32`. Julie now casts child indices at call sites that walk children by index.

The initial `0.26.8` trial failed because `harper-tree-sitter-dart 0.0.5` required `tree-sitter ^0.25.6`, and Cargo forbids two packages with `links = "tree-sitter"` in one graph. Dart was moved to `tree-sitter-dart 0.2.0`, which uses the `tree-sitter-language` bridge and works with the upgraded core.

The upgraded Go grammar changed malformed-tree recovery around a missing struct brace. Julie kept the recovered `VariadicFunction` symbol by adding a de-duplicated Go source fallback for visible `func Name(...)` signatures that the AST walk misses in error recovery. The recovered symbol is marked with confidence `0.8` and no parent because the malformed parse tree cannot provide a reliable parent.

The Dart parser replacement changed class, superclass, call-expression, field, mixin, and extension node shapes. Julie now accepts `class_declaration`, reads wrapped `type` nodes for Dart type text, and extracts calls from `call_expression` targets. The real-world parser contract caught the missing `runApp` identifier in the Flutter isolate fixture.

## `julie-extractors v2.14.0`

Julie moved from `julie-extractors v2.5.3` to `v2.14.0` at release commit `dc270e2f590c2b41413a9fd6e642bd8671022979`.

- T-SQL now parses bracketed multipart names, batch separators, identity declarations, and parser-backed `MERGE` statements without diagnostics while preserving malformed-input diagnostics.
- Razor uses the public expression node kinds for nested conditionals and template syntax; clean attribute parsing no longer exposes `@rendermode` values as synthetic property symbols from error recovery.
- C# uses the owned grammar fork at `688cf95ae4c984638557dab73253bd66719bdd5c`, including C# 14 file-based app and compound-assignment syntax.
- Swift moved to `0.7.3`, R moved to `1.3.0`, and the shared Tree-sitter runtime moved to `0.26.11`.
- Julie's consumer contract test covers current C#, R, Razor, T-SQL, and Swift syntax through `extract_canonical` and requires zero parse diagnostics.

## `julie-extractors v2.15.0` → `v2.16.0`

Julie moved from `julie-extractors v2.14.0` to `v2.16.0` and now consumes all
three enrichment domains already present in the upstream contract:
`source_regions`, `structural_facts`, and `complexity_metrics`.

- [v2.15.0](https://github.com/anortham/julie-extractors/releases/tag/v2.15.0)
  expands and hardens the 194-pattern structural-fact registry across SQL,
  PHP/Symfony, Kotlin/Ktor, HTML, embedded CSS, and related web patterns.
- [v2.16.0](https://github.com/anortham/julie-extractors/releases/tag/v2.16.0)
  completes typed `http.client_request.v1` facts for major Kotlin, PHP, Elixir,
  and Rust clients with stricter import and receiver proofs.
- Julie pins tag `v2.16.0`, resolved at upstream commit `c8324f84`, while the
  shared tree-sitter runtime remains `0.26.11`.
- Schema version 29 persists `source_regions`, `structural_facts`, and
  `complexity_metrics`; `fast_search`, `patterns`, and `deep_dive` expose those
  domains without embedding grammar-specific logic in the consumer.

## `julie-extractors v3.7.2`

Julie moved from `v3.5.0` to, [tag `v3.7.2`](https://github.com/anortham/julie-extractors/releases/tag/v3.7.2), resolved at commit `4dda41777a2c70980176b592c0eb1bca9b54ea4b`.

- Releases 3.6.0 through 3.7.1 add inferred type facts, receiver and reference
  corrections, framework facts, regex branch-reset captures, and Python
  inferred return types. The upstream extraction-output ledger records the
  language-level changes and adds the corresponding contract markers.
- Release 3.7.2 itself leaves extraction rules and parser dependencies
  unchanged from 3.7.1. Its Windows path and artifact identity fixes are in the
  standalone extractor CLI.
- Since v3.5.0, the C# grammar pin moves to
  `388c0e74f41a3f074f4bbc0f62aaf4e6ca48fffe`, and `tree-sitter-regex` moves
  from crates.io to the upstream vendored fork `0.25.0-julie.1`.
- Julie's semantic index engine version must match the v3.7.2 extraction
  contract and tag. The changed engine version makes existing indexes rebuild
  under Julie's existing mismatch policy.
- Julie-side acceptance remains `cargo xtask test dev`; upstream parser goldens
  and capability coverage run in the extractor repository.

See the [upstream extraction-output ledger](https://github.com/anortham/julie-extractors/blob/v3.7.2/docs/contracts/extraction-output-changes.md).

## `julie-extractors v3.13.0`

Julie upgraded from v3.7.2 to [v3.13.0](https://github.com/anortham/julie-extractors/releases/tag/v3.13.0)
at `738bd50304b87f9d2826f49efccca063d1f08029`. The shared Tree-sitter runtime remains at 0.26.11.
The new extraction contract changes body hashes, property accessor ownership,
and identifier metadata. Existing indexes rebuild on first open.

The Razor grammar now handles adjacent unquoted Blazor bindings and render fragments.
The downstream real-world contract checks both binding references and the enclosing
method alongside the clean-parse checks. F# moves to 0.3.13. The extractor tag
now supplies vendored Erlang, PowerShell, T-SQL and VB.NET parsers.

## `julie-extractors v3.17.2`

Julie upgraded from v3.13.0 to [v3.17.2](https://github.com/anortham/julie-extractors/releases/tag/v3.17.2)
at `51c7e74a61dafe05263379e2a420522732ebc293`. The shared Tree-sitter runtime remains at 0.26.11.
The extraction contract gains five markers for SQL administration syntax, SQL
script syntax, ECMAScript dispatch, TypeScript CommonJS bindings, and Python
allocation returns. Existing indexes rebuild on first open.

- The vendored SQL grammar moves to `0.4.2-julie.6`. T-SQL, PL/pgSQL, MySQL and
  SQLite scripts without semicolons parse as statements.
- C# and QML return from git pins to crates.io `0.25.0` and `0.3.1`.
- Razor moves to `446857a23ffe6593d57a544827f4c9e36a19a16c`. It parses markup in C#
  switches, Razor case patterns and conditional templates.
- The SQLite schema 9 change in v3.14.0 applies to the standalone extractor
  artifact. Julie keeps its own facts schema 2.

See the [upstream extraction-output ledger](https://github.com/anortham/julie-extractors/blob/v3.17.2/docs/contracts/extraction-output-changes.md).

## Parser Inventory

| Parser | Previous locked | Current locked | Latest checked | Decision | Evidence |
| --- | --- | --- | --- | --- | --- |
| `tree-sitter-bash` | `0.23.3` | `0.25.1` | `0.25.1` | upgraded | Golden gate passes after upgrade. |
| `tree-sitter-c` | `0.24.2` | `0.24.2` | `0.24.2` | current | No newer crates.io release. |
| `tree-sitter-cpp` | `0.23.4` | `0.23.4` | `0.23.4` | current | No newer crates.io release. |
| `tree-sitter-c-sharp` | crates.io `0.23.5` | `0.25.0` | `0.25.0` | upgraded | Returned to crates.io in `julie-extractors v3.15.0`. |
| `tree-sitter-css` | `0.23.2` | `0.25.0` | `0.25.0` | upgraded | Golden gate passes after upgrade. |
| `tree-sitter-dart` | `harper-tree-sitter-dart 0.0.5` | `0.2.0` | `0.2.0` | replaced and upgraded | Harper crate blocked core `0.26.8`; replacement passes golden gate. |
| `tree-sitter-elixir` | `0.3.5` | `0.3.5` | `0.3.5` | current | No newer crates.io release. |
| `tree-sitter-erlang` | `0.20.0` | vendored `0.21.0-julie.1` | upstream fork | pinned | Supplied by the extractor tag. |
| `tree-sitter-fsharp` | `0.3.0` | `0.3.13` | `0.3.13` | upgraded | Pinned by the extractor manifest. |
| `tree-sitter-gdscript` | `5.0.1` | `6.1.0` | `6.1.0` | upgraded | Golden gate passes after upgrade. |
| `tree-sitter-go` | `0.23.4` | `0.25.0` | `0.25.0` | upgraded | Required malformed recovery fix, then golden gate passes. |
| `tree-sitter-html` | `0.23.2` | `0.23.2` | `0.23.2` | current | No newer crates.io release. |
| `tree-sitter-java` | `0.23.5` | `0.23.5` | `0.23.5` | current | No newer crates.io release. |
| `tree-sitter-javascript` | `0.23.1` | `0.25.0` | `0.25.0` | upgraded | Covers `javascript` and `jsx`; golden gate passes. |
| `tree-sitter-json` | `0.24.8` | `0.24.8` | `0.24.8` | current | No newer crates.io release. |
| `tree-sitter-kotlin-ng` | `1.1.0` | `1.1.0` | `1.1.0` | current | No newer crates.io release. |
| `tree-sitter-lua` | `0.2.0` | `0.5.0` | `0.5.0` | upgraded | Golden gate passes after upgrade. |
| `tree-sitter-md` | `0.5.3` | `0.5.3` | `0.5.3` | current | Manifest now records the locked current release. |
| `tree-sitter-php` | `0.24.2` | `0.24.2` | `0.24.2` | current | No newer crates.io release. |
| `tree-sitter-python` | `0.23.6` | `0.25.0` | `0.25.0` | upgraded | Golden gate passes after upgrade. |
| `tree-sitter-r` | `1.2.0` | `1.3.0` | `1.3.0` | upgraded | Current-syntax fixture parses cleanly. |
| `tree-sitter-regex` | `0.25.0` | vendored `0.25.0-julie.1` | upstream fork | replaced and pinned | Upstream vendored parser supports branch-reset captures. |
| `tree-sitter-ruby` | `0.23.1` | `0.23.1` | `0.23.1` | current | No newer crates.io release. |
| `tree-sitter-rust` | `0.24.2` | `0.24.2` | `0.24.2` | current | No newer crates.io release. |
| `tree-sitter-scala` | `0.25.1` | `0.26.0` | `0.26.0` | upgraded | Golden gate passes after upgrade. |
| `tree-sitter-sequel-tsql` | `0.4.2` | vendored `0.4.2-julie.6` | upstream fork | pinned | Supplied by the extractor tag. |
| `tree-sitter-swift` | `0.7.2` | `0.7.3` | `0.7.3` | upgraded | Current-syntax fixture parses cleanly. |
| `tree-sitter-toml-ng` | `0.7.0` | `0.7.0` | `0.7.0` | current | No newer crates.io release. |
| `tree-sitter-typescript` | `0.23.2` | `0.23.2` | `0.23.2` | current | Covers `typescript` and `tsx`; no newer crates.io release. |
| `tree-sitter-yaml` | `0.7.2` | `0.7.2` | `0.7.2` | current | Manifest now records the locked current release. |
| `tree-sitter-zig` | `1.1.2` | `1.1.2` | `1.1.2` | current | No newer crates.io release. |
| `tree-sitter-powershell` | `0.26.4` | vendored `0.26.6-julie.1` | upstream fork | pinned | Supplied by the extractor tag. |
| `tree-sitter-qmljs` | git `606a66b96a13ef30ed5c7ec7e5adc20a9a40157a` | `0.3.1` | `0.3.1` | upgraded | Returned to crates.io in `julie-extractors v3.15.0`. |
| `tree-sitter-razor` | git `fba8571f06c06aa5acca01e3d762f5a5e78dc50f` | git `446857a23ffe6593d57a544827f4c9e36a19a16c` | owned fork | upgraded and pinned | Public expression nodes and current Razor template syntax are certified. |
| `tree-sitter-vb-dotnet` | `0.1.0` | vendored `0.1.0-julie.1` | upstream fork | pinned | Supplied by the extractor tag. |

## Commands

Parser tests and golden gates run in the external [`anortham/julie-extractors`](https://github.com/anortham/julie-extractors) repo. After re-pinning the git-dep here, run the Julie-side gate:

```bash
cargo xtask test dev
```

The dev tier contains the three contract tests: `test_semantic_index_engine_version_includes_extraction_contract`, `real_world_parser_upgrade_contracts_assert_expected_outputs`, and `current_parser_release_contracts_parse_without_diagnostics`.

Add `cargo xtask test dogfood` when graph or search behavior changed. Run `cargo xtask test full` before merge.
