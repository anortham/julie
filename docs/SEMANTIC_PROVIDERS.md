# Semantic Embedding Providers: Operations & Architecture Guide

This guide covers the native embedding provider, its sidecar, model preparation, semantic modes, and workspace-vector recovery.

## 1. Architecture

Julie provides code intelligence across 39 user-facing language and manifest formats. Search combines Tantivy lexical retrieval, structured facts in SQLite, and semantic embeddings where a tool uses them. Semantic vectors are stored in each workspace's `facts.sqlite` and searched by a brute-force vector scan.

Julie has one native embedding provider, backed by the `julie-semantic-sidecar` executable:

```text
Julie machine service
    |
    +-- NativeEmbeddingProvider
            |
            +-- julie-semantic-sidecar serve --model <model-id>
                    |
                    +-- NDJSON over stdin/stdout
```

The machine service starts one sidecar child when embeddings are needed. Julie sends it the versioned NDJSON protocol over stdin/stdout. Julie pins [julie-semantic-sidecar v0.1.0](https://github.com/anortham/julie-semantic-sidecar/tree/v0.1.0).

| Provider fact | Current behavior |
|---|---|
| Default model | `bge-small-en-v1.5-f32` (384 dimensions) |
| Alternative model | `qwen3-0.6b-f16` (512 dimensions) |
| Model format | GGUF, kept in the user's cache |
| Transport | NDJSON over stdio |
| Sharing | One sidecar child per machine service |

The pinned sidecar release includes CPU support and platform-specific Metal or Vulkan packages. It does not include CUDA; the selected backend depends on the installed package and host.

## 2. Configuration

Julie reads these variables in the process that owns the embedding provider. For the machine service, set them before starting that service. If a service is already running, stop it before applying changed values.

| Variable | Values | Default | Purpose |
|---|---|---|---|
| `JULIE_EMBEDDING_PROVIDER` | `auto`, `native`, `none`, `off`, `disabled` | `auto` | Selects the provider or disables embeddings. `none`, `off`, and `disabled` are equivalent. |
| `JULIE_NATIVE_SIDECAR_PROGRAM` | Filesystem path | Auto-discovered | Selects a specific sidecar executable. |
| `JULIE_NATIVE_SIDECAR_MODEL` | `bge-small-en-v1.5-f32`, `qwen3-0.6b-f16` | `bge-small-en-v1.5-f32` | Selects a model from the pinned manifest. |
| `JULIE_EMBEDDING_CACHE_DIR` | Filesystem directory | User cache directory / `julie-semantic` | Sets the root for downloaded model weights. |
| `JULIE_SIDECAR_FORCE_BACKEND` | `cpu` or an accelerator included in the installed sidecar | Automatic selection | Diagnostic backend override. An unavailable accelerator may fall back to CPU. |
| `JULIE_EMBEDDING_STRICT_ACCEL` | `1`, `true`, `on` | Unset | Disables embeddings unless the provider is accelerated and not degraded. |

The default sidecar model IDs, dimensions, and file checksums are defined in the [pinned model manifest](https://github.com/anortham/julie-semantic-sidecar/blob/v0.1.0/src/manifest.rs). The sidecar's default model is BGE; Julie also passes its selected model explicitly.

`auto` attempts to initialize the native provider. If it is unavailable, semantic requests degrade to lexical behavior. `native` requires a usable sidecar. Explicitly disabling embeddings prevents provider startup. Cargo tests set `JULIE_EMBEDDING_PROVIDER=none` in `.cargo/config.toml`.

## 3. Sidecar executable discovery

An explicit `JULIE_NATIVE_SIDECAR_PROGRAM` path takes precedence over the default search. Without it, Julie checks:

1. For `julie-semantic-sidecar` beside the running Julie executable.
2. The user's cache directory at `julie-semantic/bin/`.
3. The directories in `PATH`.

Windows uses the `.exe` suffix. Julie does not search sibling source repositories or their `target/` directories. Julie release archives bundle the sidecar package beside `julie-server` for targets supported by the release workflow.

If Julie reports `NATIVE_SIDECAR_MISSING`, verify the archive contains the sidecar or set `JULIE_NATIVE_SIDECAR_PROGRAM` to its installed path. An invalid explicit path fails instead of falling through to default discovery.

Julie hashes the selected executable. Restart the service after replacing the binary so the next provider uses it.

## 4. Model preparation

Julie release archives contain the sidecar package, not model weights. With the native provider selected, Julie attempts to prepare the selected model when the sidecar reports it is missing. Model downloads are checked against the pinned manifest.

To prepare a model manually:

```bash
julie-semantic-sidecar prepare --model bge-small-en-v1.5-f32
julie-semantic-sidecar prepare --model qwen3-0.6b-f16
```

If the sidecar is not on `PATH`, run the executable from the Julie archive by its full path. `JULIE_EMBEDDING_CACHE_DIR` selects the cache root; otherwise Julie uses the platform's user cache directory under `julie-semantic`.

In `auto` mode, lexical requests can continue while provider initialization and model preparation run. In `required` mode, the request waits for provider initialization up to its deadline. If preparation fails, inspect the reported error and retry `prepare` after correcting the cache or network issue.

## 5. Semantic modes

The CLI exposes semantic modes on tool commands such as `search`:

```bash
julie-server search "authentication handler" --semantics auto --json
julie-server search "authentication handler" --semantics required --json
julie-server search "authentication handler" --semantics off --json
```

| Mode | Provider unavailable | Stored vectors unavailable or incompatible | Result |
|---|---|---|---|
| `off` | Not acquired for the request | Ignored | Lexical and relational behavior |
| `auto` | Reports degraded readiness; an explicitly disabled provider reports disabled | Degrades for tools that need workspace vectors; Julie can schedule embedding catch-up | The request continues with lexical behavior |
| `required` | Returns `SEMANTICS_NOT_READY` after provider initialization is attempted | Returns `SEMANTICS_NOT_READY` for tools that need workspace vectors | Semantic readiness is required; CLI exit code is `4` |

Not every tool needs stored workspace vectors. A tool's semantic requirement determines whether readiness checks the provider alone or also checks vector coverage. When vectors are missing, partial, or bound to another encoder, a semantic request can schedule background embedding work. A `required` request may return `SEMANTICS_NOT_READY` while that work runs; retry after it completes.

## 6. Workspace vectors and model changes

Each workspace's `facts.sqlite` stores one active encoder record and its vector rows. Julie compares the active provider identity and dimensions with that record before using stored vectors. Changing encoder identity clears the old vector rows; vectors from different models are not mixed. Semantic similarity currently scans the workspace's stored vectors.

After changing `JULIE_NATIVE_SIDECAR_MODEL`, force a workspace refresh so Julie rebuilds vectors for the selected model. The CLI status command lists workspace IDs:

```bash
julie-server workspace status --json
```

Set the provider environment in the shell that will start the service. If an old service is running, stop it first:

```bash
julie-server service stop
```

Then refresh the selected workspace through the generic tool command, substituting its ID:

```bash
julie-server tool manage_workspace --params '{"operation":"refresh","workspace_id":"<workspace-id>","force":true}' --json
```

A forced refresh re-indexes the workspace and asks the embedding runtime to catch up using the selected provider. Check readiness with a `required` semantic request after the background work completes.

## 7. Runtime behavior

Julie launches the sidecar in `serve` mode as a child process and exchanges NDJSON on stdin/stdout. The sidecar also has a separate broker mode, but Julie's integration does not use it.

The provider is initialized on demand. In `auto` mode, semantic initialization and preparation can proceed in the background while the request continues lexically. `required` waits within the request deadline. A request using `--semantics off` does not acquire the semantic provider.

## 8. Health and qualification

Use the service status command to check the machine service:

```bash
julie-server service status
```

Use workspace status for workspace IDs and stored vector counts:

```bash
julie-server workspace status --json
```

For detailed workspace health, pass the workspace ID explicitly:

```bash
julie-server tool manage_workspace --params '{"operation":"health","workspace_id":"<workspace-id>","detailed":true}' --json
```

A workspace may contain an optional `.julie/qualification.json` artifact. Julie validates it against the current workspace revision, live provider identity, sidecar executable digest, backend, device, and vector coverage. A historical record or a sample with another executable digest does not qualify the current runtime.

## 9. Troubleshooting

| Symptom | Likely cause | Action |
|---|---|---|
| `NATIVE_SIDECAR_MISSING` | The sidecar executable is not at a searched path. | Check the Julie archive or set `JULIE_NATIVE_SIDECAR_PROGRAM` to the installed binary. |
| `MODEL_NOT_PREPARED` | The selected model is absent from the cache, or preparation failed. | Run `julie-semantic-sidecar prepare --model <model-id>` with the configured cache and inspect any download error. |
| `SEMANTICS_NOT_READY` with missing or partial coverage | The workspace has not finished embedding eligible symbols. | Force-refresh the workspace through `manage_workspace` with its `workspace_id`, then retry in `required` mode. |
| `SEMANTICS_NOT_READY` with incompatible vectors | Stored vectors were created by another encoder. | Select the intended model, restart the service, and force-refresh the workspace. |
| Accelerator initialization fails or resolves to CPU | The packaged accelerator or host driver is unavailable. | Set `JULIE_SIDECAR_FORCE_BACKEND=cpu` before starting the service. |

### Verify native semantic search

Set `JULIE_EMBEDDING_PROVIDER=native` in the service environment. If the machine service is already running, stop it so the next Julie command starts a process with the updated environment. Then run:

```bash
julie-server search "repository lifecycle lock" --semantics required --json
```

### Switch models

Set `JULIE_EMBEDDING_PROVIDER=native` and `JULIE_NATIVE_SIDECAR_MODEL=qwen3-0.6b-f16` before starting the service. Find the workspace ID with `julie-server workspace status --json`, then use the forced refresh command above. The same flow applies when switching back to `bge-small-en-v1.5-f32`.
