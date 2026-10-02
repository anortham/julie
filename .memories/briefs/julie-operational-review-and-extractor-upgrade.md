---
id: julie-operational-review-and-extractor-upgrade
title: Julie operational review and extractor upgrade
status: active
created: 2026-10-02T14:00:22.613Z
updated: 2026-10-02T16:04:37.036Z
tags: []
---

Operational audit fixes and latest julie-extractors v3.7.2 pins are implemented on fix/operational-review. All reproduced product regressions pass exact RED/GREEN; CLI32/38, request-engine29, recovery9, and stale-index21 scopes pass. Real isolated service/native CPU inference, strict ready/full vectors, watcher freshness and shutdown pass; final fmt/clippy/build pass. No live service deployment/push/release. Full qualification remains incomplete: frozen runs de51419e and aaa2b5cb stopped at fixture races; both are now fixed without weakening assertions. The explicit bounded retry is exhausted under AGENTS.md118. Further full qualification awaits an owner decision; do not mark review qualified or brief complete until full gate passes. Preserve sibling worktrees/plugin changes.
