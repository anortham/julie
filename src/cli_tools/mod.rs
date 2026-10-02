//! CLI tool surface for Julie.
//!
//! Provides shell-first access to Julie's code intelligence tools,
//! with named wrappers for high-frequency commands and a generic
//! fallback for any tool by name.
//!
//! ## Architecture
//!
//! `run_cli_tool` is the single entry point for named and generic CLI tools.
//! It uses the machine service by default and supports local execution with
//! `--standalone`.

pub mod catalog;
pub mod commands;
pub mod generic;
pub mod input;
pub mod output;
pub mod recover_edit;
pub mod replay;
pub mod signals_output;
pub mod subcommands;

pub use input::{MAX_INPUT_BYTES, parse_request_input};
pub use subcommands::*;

use clap::Parser;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;

use crate::cli::resolve_workspace_root;
use crate::handler::JulieServerHandler;
use crate::mcp_compat::CallToolResult;
use crate::request_engine::{RequestFailure, RequestReadiness, ToolReply};

// ---------------------------------------------------------------------------
// Execution mode tracking
// ---------------------------------------------------------------------------

/// Which execution mode the CLI tool ran in. Reported on stderr for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliExecutionMode {
    /// Running through the machine service.
    Service,
    /// Running standalone with a local handler.
    Standalone,
}

impl std::fmt::Display for CliExecutionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliExecutionMode::Service => write!(f, "service"),
            CliExecutionMode::Standalone => write!(f, "standalone"),
        }
    }
}

pub(crate) fn render_execution_mode_evidence(mode: CliExecutionMode, elapsed: Duration) -> String {
    format!(
        "julie: mode={}, elapsed={:.1}s",
        mode,
        elapsed.as_secs_f64()
    )
}

pub(crate) enum CliRequestExecutor {
    Service {
        client: crate::service::client::ServiceClient,
        process_workspace: Option<PathBuf>,
        workspace_resolver: crate::request_engine::BindingResolver,
    },
    Standalone(std::sync::Arc<crate::request_engine::RequestEngine>),
}

impl CliRequestExecutor {
    pub(crate) async fn new(
        standalone: bool,
        process_workspace: Option<PathBuf>,
        registry_paths: crate::paths::RegistryPaths,
    ) -> std::result::Result<Self, RequestFailure> {
        if standalone {
            let bindings = crate::request_engine::BindingResolver::new(
                process_workspace,
                true,
                registry_paths.clone(),
            );
            let runtimes =
                std::sync::Arc::new(crate::request_engine::RuntimeFactory::new(registry_paths));
            return Ok(Self::Standalone(std::sync::Arc::new(
                crate::request_engine::RequestEngine::new(bindings, runtimes),
            )));
        }

        let client = crate::service::client::connect_or_start(
            &registry_paths,
            crate::service::client::spawn_detached_service,
        )
        .await
        .map_err(|error| {
            let message = error.to_string();
            if matches!(
                error,
                crate::service::client::ConnectError::VersionMismatch { .. }
            ) {
                RequestFailure::tool_error(message)
            } else {
                RequestFailure::internal(message)
            }
        })?;
        let workspace_resolver =
            crate::request_engine::BindingResolver::new(None, true, registry_paths);
        Ok(Self::Service {
            client,
            process_workspace,
            workspace_resolver,
        })
    }

    pub(crate) fn mode(&self) -> CliExecutionMode {
        match self {
            Self::Service { .. } => CliExecutionMode::Service,
            Self::Standalone(_) => CliExecutionMode::Standalone,
        }
    }

    pub(crate) async fn execute(
        &self,
        mut request: crate::request_engine::ToolRequest,
        timeout: Option<Duration>,
    ) -> std::result::Result<ToolReply, RequestFailure> {
        match self {
            Self::Standalone(engine) => {
                let context = crate::request_engine::RequestContext::new(
                    crate::request_engine::RequestOrigin::Cli,
                    timeout,
                    tokio_util::sync::CancellationToken::new(),
                );
                engine.execute(request, context).await
            }
            Self::Service {
                client,
                process_workspace,
                workspace_resolver,
            } => {
                let current_dir = std::env::current_dir().map_err(|error| {
                    RequestFailure::internal(format!(
                        "Failed to resolve current directory: {error}"
                    ))
                })?;
                if let Some(workspace) = request.workspace.take() {
                    request.workspace = Some(normalize_workspace_selector(
                        &workspace,
                        process_workspace.as_deref(),
                        &current_dir,
                        workspace_resolver,
                    ));
                }
                match crate::request_engine::ToolCatalog::decode(
                    &request.name,
                    request.arguments.clone(),
                ) {
                    Ok(decoded) => {
                        if request.workspace.is_none()
                            && decoded
                                .workspace()
                                .is_none_or(is_primary_workspace_selector)
                        {
                            request.workspace = process_workspace.clone();
                        }
                        normalize_argument_workspace(
                            &request.name,
                            &mut request.arguments,
                            &current_dir,
                            workspace_resolver,
                        );
                    }
                    Err(failure) if request.workspace.is_none() => return Err(failure),
                    Err(_) => {}
                }

                let body = serde_json::to_vec(&request).map_err(|error| {
                    RequestFailure::internal(format!("Failed to encode tool request: {error}"))
                })?;
                let response = client
                    .post_api(&request.name, &body, timeout)
                    .await
                    .map_err(service_request_failure)?;
                if response.status().is_success() {
                    response
                        .json::<ToolReply>()
                        .await
                        .map_err(service_request_failure)
                } else {
                    let failure = response
                        .json::<RequestFailure>()
                        .await
                        .map_err(service_request_failure)?;
                    Err(failure)
                }
            }
        }
    }
}

fn normalize_workspace_selector(
    selector: &std::path::Path,
    process_workspace: Option<&std::path::Path>,
    current_dir: &std::path::Path,
    workspace_resolver: &crate::request_engine::BindingResolver,
) -> PathBuf {
    if is_primary_workspace_selector(&selector.to_string_lossy()) {
        return process_workspace
            .map(Path::to_path_buf)
            .unwrap_or_else(|| selector.to_path_buf());
    }
    if selector.is_absolute() {
        return selector.to_path_buf();
    }
    if let Ok(Some(binding)) = workspace_resolver.resolve(None, Some(selector.to_path_buf()), true)
    {
        if binding.workspace_id == selector.to_string_lossy() {
            return selector.to_path_buf();
        }
        return binding.root;
    }
    absolute_workspace_path(selector, current_dir)
}

fn normalize_argument_workspace(
    tool: &str,
    arguments: &mut serde_json::Map<String, Value>,
    current_dir: &std::path::Path,
    workspace_resolver: &crate::request_engine::BindingResolver,
) {
    let field = if tool == "manage_workspace" {
        "path"
    } else {
        "workspace"
    };
    let Some(selector) = arguments.get(field).and_then(Value::as_str) else {
        return;
    };
    if selector.trim().is_empty() {
        return;
    }
    let path = Path::new(selector);
    if path.is_absolute() || is_primary_workspace_selector(selector) {
        return;
    }
    if tool != "manage_workspace" {
        if let Ok(Some(binding)) = workspace_resolver.resolve(None, Some(path.to_path_buf()), true)
        {
            let value = if binding.workspace_id == selector {
                selector.to_owned()
            } else {
                binding.root.to_string_lossy().into_owned()
            };
            arguments.insert(field.to_owned(), Value::String(value));
        } else if is_path_like_workspace_selector(selector) {
            arguments.insert(
                field.to_owned(),
                Value::String(
                    absolute_workspace_path(path, current_dir)
                        .to_string_lossy()
                        .into_owned(),
                ),
            );
        }
        return;
    }
    arguments.insert(
        field.to_owned(),
        Value::String(
            absolute_workspace_path(path, current_dir)
                .to_string_lossy()
                .into_owned(),
        ),
    );
}

fn absolute_workspace_path(path: &Path, current_dir: &Path) -> PathBuf {
    let absolute = current_dir.join(path);
    absolute.canonicalize().unwrap_or(absolute)
}

fn is_primary_workspace_selector(selector: &str) -> bool {
    selector == "primary" || selector == "default"
}

fn is_path_like_workspace_selector(selector: &str) -> bool {
    selector.contains('/')
        || selector.contains('\\')
        || Path::new(selector).components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
}

fn service_request_failure(error: reqwest::Error) -> RequestFailure {
    if error.is_timeout() {
        RequestFailure::new(
            "DEADLINE_EXCEEDED",
            error.to_string(),
            true,
            serde_json::json!({}),
        )
    } else {
        RequestFailure::internal(error.to_string())
    }
}

// ---------------------------------------------------------------------------
// CLI tool output
// ---------------------------------------------------------------------------

/// Result of a CLI tool execution, carrying the mode used and the raw
/// tool result for formatting by A4.
#[derive(Debug)]
pub struct CliToolOutput {
    /// Which mode was used for execution.
    pub mode: CliExecutionMode,
    /// The workspace root that was resolved.
    pub workspace_root: PathBuf,
    /// The raw result from the tool call, serialized as JSON.
    pub result: Value,
    /// Whether the tool indicated an error (isError field in CallToolResult).
    pub is_error: bool,
    /// Readiness evidence returned by the request engine.
    pub readiness: RequestReadiness,
}

impl CliToolOutput {
    pub fn into_tool_reply(self, tool_name: impl Into<String>) -> ToolReply {
        ToolReply::from_result(tool_name, None, self.result, self.readiness)
    }
}

// ---------------------------------------------------------------------------
// CliToolCommand trait
// ---------------------------------------------------------------------------

/// Trait that each CLI tool command implements to bridge CLI args into
/// tool execution.
#[async_trait]
pub trait CliToolCommand: Send + Sync {
    /// The MCP tool name (e.g. "fast_search", "fast_refs", "get_symbols").
    fn tool_name(&self) -> &'static str;

    /// Normalized argument map ready for ToolRequest.
    fn to_tool_args_map(
        &self,
    ) -> Result<serde_json::Map<String, Value>, crate::request_engine::RequestFailure>;

    /// Returns (&'static str, Map<String, Value>) directly.
    fn to_request(
        &self,
    ) -> Result<(&'static str, serde_json::Map<String, Value>), crate::request_engine::RequestFailure>
    {
        Ok((self.tool_name(), self.to_tool_args_map()?))
    }

    /// Convert CLI args to JSON tool parameters.
    fn to_tool_args(&self) -> Result<Value> {
        let map = self
            .to_tool_args_map()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Value::Object(map))
    }

    /// Validate that the command can run in standalone mode.
    fn validate_standalone(&self) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Execution core
// ---------------------------------------------------------------------------

/// Execute a CLI tool command through the machine service or standalone engine.
pub async fn run_cli_tool(
    command: &dyn CliToolCommand,
    cli_workspace: Option<PathBuf>,
    standalone: bool,
) -> Result<CliToolOutput, RequestFailure> {
    if standalone {
        command
            .validate_standalone()
            .map_err(|e| RequestFailure::invalid_arguments(e.to_string()))?;
    }

    let start = Instant::now();
    let workspace_root = resolve_workspace_root(cli_workspace.clone());

    if !workspace_root.exists() {
        return Err(RequestFailure::workspace_missing(format!(
            "Workspace path does not exist: {}",
            workspace_root.display()
        )));
    }
    if !workspace_root.is_dir() {
        return Err(RequestFailure::invalid_arguments(format!(
            "Workspace path is not a directory: {}",
            workspace_root.display()
        )));
    }

    eprintln!("julie: workspace {}", workspace_root.display());

    let (tool_name, arguments) = command.to_request()?;

    let registry_paths = crate::paths::RegistryPaths::default();
    let executor =
        CliRequestExecutor::new(standalone, Some(workspace_root.clone()), registry_paths).await?;

    let tool_request = crate::request_engine::ToolRequest {
        name: tool_name.to_string(),
        arguments,
        workspace: cli_workspace.map(|_| workspace_root.clone()),
        semantics: crate::cli::Cli::try_parse()
            .ok()
            .and_then(|c| c.tool_flags.semantics)
            .unwrap_or(crate::request_engine::SemanticMode::Auto),
    };

    let reply = executor.execute(tool_request, None).await?;

    let is_error = reply.is_error();
    let mode = executor.mode();

    let elapsed = start.elapsed();
    eprintln!("{}", render_execution_mode_evidence(mode, elapsed));

    Ok(CliToolOutput {
        mode,
        workspace_root,
        result: reply.result,
        is_error,
        readiness: reply.readiness,
    })
}

// ---------------------------------------------------------------------------
// Standalone mode handler bootstrap
// ---------------------------------------------------------------------------

/// Bootstrap a standalone handler with an indexed workspace.
pub async fn bootstrap_standalone_handler(
    workspace_root: &std::path::Path,
) -> Result<JulieServerHandler> {
    if !workspace_root.exists() {
        anyhow::bail!(
            "Workspace path does not exist: {}\n\
             Specify a valid workspace with --workspace <path> or run from a project directory.",
            workspace_root.display()
        );
    }
    crate::workspace::root_safety::reject_sensitive_workspace_root(workspace_root)?;

    let handler = JulieServerHandler::new(workspace_root.to_path_buf())
        .await
        .context("Failed to create standalone handler")?;

    let julie_dir = workspace_root.join(".julie");
    if !julie_dir.exists() {
        eprintln!(
            "julie: workspace not indexed at {}\n\
             Indexing now (first run may take a moment)...",
            workspace_root.display()
        );
    }

    handler
        .initialize_workspace_with_force(None, false)
        .await
        .context("Failed to initialize workspace")?;

    let has_workspace = handler.workspace.read().await.is_some();
    if has_workspace {
        let index_tool = crate::tools::workspace::commands::ManageWorkspaceTool {
            operation: "index".to_string(),
            path: Some(workspace_root.to_string_lossy().to_string()),
            force: Some(false),
            name: None,
            workspace_id: None,
            detailed: None,
        };
        index_tool
            .call_tool_with_options(&handler, true)
            .await
            .context("Failed to index standalone workspace")?;
    } else {
        anyhow::bail!(
            "Workspace not indexed: {}\n\
             Run `julie-server workspace index --workspace <path>` and try again.\n\
             If the workspace has no source files, there is nothing to index.",
            workspace_root.display()
        );
    }

    Ok(handler)
}

// ---------------------------------------------------------------------------
// Signals report (standalone-only, not an MCP tool)
// ---------------------------------------------------------------------------

/// Generate an early warning signals report for CLI output.
pub async fn run_signals_report(
    args: &subcommands::SignalsArgs,
    cli_workspace: Option<PathBuf>,
) -> Result<crate::analysis::EarlyWarningReport> {
    let start = std::time::Instant::now();
    let workspace_root = resolve_workspace_root(cli_workspace);
    eprintln!("Mode: standalone | Workspace: {:?}", workspace_root);

    let handler = bootstrap_standalone_handler(&workspace_root).await?;
    let workspace_id = handler
        .current_workspace_id()
        .ok_or_else(|| anyhow::anyhow!("No workspace initialized"))?;

    let snapshot = handler.primary_workspace_snapshot().await?.store.current();

    let options = crate::analysis::EarlyWarningReportOptions {
        workspace_id,
        file_pattern: args.file_pattern.clone(),
        fresh: args.fresh,
        limit_per_section: args.limit,
    };

    let configs = crate::search::language_config::LanguageConfigs::load_embedded();
    let report = crate::analysis::generate_early_warning_report(&snapshot, &configs, options)?;

    eprintln!("Elapsed: {:.2?}", start.elapsed());
    Ok(report)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Serialize a `CallToolResult` into a JSON `Value` and extract the isError flag.
pub fn serialize_call_tool_result(result: CallToolResult) -> Result<(Value, bool)> {
    let is_error = result.is_error.unwrap_or(false);
    let value = serde_json::to_value(&result).context("Failed to serialize tool result")?;
    Ok((value, is_error))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_execution_mode_display() {
        assert_eq!(CliExecutionMode::Standalone.to_string(), "standalone");
    }

    #[test]
    fn test_serialize_call_tool_result_success() {
        use crate::mcp_compat::Content;
        let result = CallToolResult::success(vec![Content::text("hello world")]);
        let (value, is_error) = serialize_call_tool_result(result).unwrap();
        assert!(!is_error);
        assert!(value.get("content").is_some());
    }

    #[test]
    fn test_serialize_call_tool_result_error() {
        use crate::mcp_compat::Content;
        let result = CallToolResult::error(vec![Content::text("something went wrong")]);
        let (_, is_error) = serialize_call_tool_result(result).unwrap();
        assert!(is_error);
    }
}
