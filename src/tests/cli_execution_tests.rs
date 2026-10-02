//! Tests for the CLI execution core (A2).
//!
//! Validates:
//! - Standalone handler bootstrap (workspace creation, indexing)
//! - Error handling (missing workspace, unindexed workspace)
//! - `CliToolCommand` trait implementations
//! - Helper functions (serialize_call_tool_result, etc.)

use std::path::PathBuf;

use crate::cli_tools::subcommands::*;
use crate::cli_tools::{
    CliExecutionMode, CliToolCommand, bootstrap_standalone_handler, render_execution_mode_evidence,
    run_cli_tool,
};
use clap::Parser;

// ---------------------------------------------------------------------------
// CliExecutionMode display
// ---------------------------------------------------------------------------

#[test]
fn test_execution_mode_display_standalone() {
    assert_eq!(CliExecutionMode::Standalone.to_string(), "standalone");
}

#[test]
fn test_cli_execution_core_emits_mode_evidence_to_stderr_contract() {
    let rendered = render_execution_mode_evidence(
        CliExecutionMode::Standalone,
        std::time::Duration::from_millis(1234),
    );

    assert_eq!(rendered, "julie: mode=standalone, elapsed=1.2s");
}

#[test]
fn test_testing_guide_defines_standalone_dogfood_contract() {
    let guide_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/TESTING_GUIDE.md");
    let guide = std::fs::read_to_string(&guide_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", guide_path.display()));

    assert!(
        guide.contains("Standalone CLI Dogfood Contract"),
        "testing guide must define a standalone dogfood contract section"
    );
    assert!(
        guide.contains("local handler"),
        "testing guide must state standalone uses a local handler"
    );
    assert!(
        guide.contains("does not prove daemon transport"),
        "testing guide must state standalone does not prove daemon transport"
    );
    assert!(
        guide.contains("session routing"),
        "testing guide must state standalone does not prove session routing"
    );
    assert!(
        guide.contains("restart behavior"),
        "testing guide must state standalone does not prove restart behavior"
    );
}

// ---------------------------------------------------------------------------
// CliToolCommand implementations: tool_name mapping
// ---------------------------------------------------------------------------

#[test]
fn test_search_args_tool_name() {
    let args = SearchArgs {
        query: "test".into(),
        limit: 10,
        offset: 0,
        return_format: "compact".to_string(),
        language: None,
        file_pattern: None,
        context_lines: None,
        exclude_tests: false,
        regions: None,
        target: None,
    };
    assert_eq!(args.tool_name(), "fast_search");
}

#[test]
fn test_refs_args_tool_name() {
    let args = RefsArgs {
        symbol: "Foo".into(),
        include_definition: true,
        workspace: None,
        kind: None,
        limit: 10,
        offset: 0,
    };
    assert_eq!(args.tool_name(), "fast_refs");
}

#[test]
fn test_symbols_args_tool_name() {
    let args = SymbolsArgs {
        file_path: "src/main.rs".into(),
        mode: "structure".into(),
        target: None,
        limit: 50,
        offset: 0,
        max_depth: 1,
        body_offset: 0,
        body_limit: None,
        source_hash: None,
    };
    assert_eq!(args.tool_name(), "get_symbols");
}

#[test]
fn test_context_args_tool_name() {
    let args = ContextArgs {
        query: "test".into(),
        budget: None,
        max_hops: None,
        entry_symbols: None,
        prefer_tests: false,
    };
    assert_eq!(args.tool_name(), "get_context");
}

#[test]
fn test_call_path_args_tool_name() {
    let args = CallPathArgs {
        from: "handle_request".into(),
        to: "write_response".into(),
        max_hops: 6,
        workspace: None,
        from_file_path: None,
        to_file_path: None,
    };
    assert_eq!(args.tool_name(), "call_path");
}

#[test]
fn test_blast_radius_args_tool_name() {
    let args = BlastRadiusArgs {
        rev: None,
        files: None,
        offset: 0,
        symbols: None,
        report_format: None,
        git: false,
    };
    assert_eq!(args.tool_name(), "blast_radius");
}

#[test]
fn test_workspace_args_tool_name() {
    let args = WorkspaceArgs {
        operation: "index".into(),
        path: None,
        workspace_id: None,
        force: false,
        foreground: false,
        edit_id: None,
        action: None,
    };
    assert_eq!(args.tool_name(), "manage_workspace");
}

#[test]
fn test_generic_tool_args_tool_name() {
    let args = GenericToolArgs::from_params("deep_dive", "{}");
    assert_eq!(args.tool_name(), "deep_dive");
}

// ---------------------------------------------------------------------------
// CliToolCommand implementations: to_tool_args serialization
// ---------------------------------------------------------------------------

#[test]
fn test_search_to_tool_args_minimal() {
    let args = SearchArgs {
        query: "hello".into(),
        limit: 10,
        offset: 0,
        return_format: "compact".to_string(),
        language: None,
        file_pattern: None,
        context_lines: None,
        exclude_tests: false,
        regions: None,
        target: None,
    };
    let json = args.to_tool_args().unwrap();
    assert_eq!(json["query"], "hello");
    // After T8, search_target is no longer in the tool args.
    assert!(json.get("search_target").is_none());
    assert_eq!(json["limit"], 10);
    assert!(json.get("language").is_none());
    assert!(json.get("file_pattern").is_none());
    assert!(json.get("context_lines").is_none());
    assert!(json.get("exclude_tests").is_none());
}

#[test]
fn test_search_to_tool_args_full() {
    let args = SearchArgs {
        query: "parse".into(),
        limit: 20,
        offset: 0,
        return_format: "compact".to_string(),
        language: Some("rust".into()),
        file_pattern: Some("src/**/*.rs".into()),
        context_lines: Some(3),
        exclude_tests: true,
        regions: Some("comment,docstring".into()),
        target: None,
    };
    let json = args.to_tool_args().unwrap();
    assert_eq!(json["query"], "parse");
    // After T8, search_target is no longer in the tool args.
    assert!(json.get("search_target").is_none());
    assert_eq!(json["limit"], 20);
    assert_eq!(json["language"], "rust");
    assert_eq!(json["file_pattern"], "src/**/*.rs");
    assert_eq!(json["context_lines"], 3);
    assert_eq!(json["exclude_tests"], true);
    assert_eq!(json["regions"], "comment,docstring");
}

#[test]
fn test_refs_to_tool_args_with_filters() {
    let args = RefsArgs {
        symbol: "Command".into(),
        include_definition: true,
        workspace: None,
        kind: Some("call".into()),
        limit: 25,
        offset: 0,
    };
    let json = args.to_tool_args().unwrap();
    assert_eq!(json["symbol"], "Command");
    assert_eq!(json["reference_kind"], "call");
    assert!(json.get("file_path").is_none());
    assert!(json.get("file_pattern").is_none());
    assert_eq!(json["limit"], 25);
}

#[test]
fn test_symbols_to_tool_args_with_target() {
    let args = SymbolsArgs {
        file_path: "src/handler.rs".into(),
        mode: "minimal".into(),
        target: Some("new".into()),
        limit: 5,
        offset: 0,
        max_depth: 2,
        body_offset: 0,
        body_limit: None,
        source_hash: None,
    };
    let json = args.to_tool_args().unwrap();
    assert_eq!(json["file_path"], "src/handler.rs");
    assert_eq!(json["mode"], "minimal");
    assert_eq!(json["target"], "new");
    assert_eq!(json["limit"], 5);
    assert_eq!(json["max_depth"], 2);
}

#[test]
fn test_context_to_tool_args_full() {
    let args = ContextArgs {
        query: "search scoring".into(),
        budget: Some(4000),
        max_hops: Some(2),
        entry_symbols: Some(vec!["FastSearchTool".into(), "Command".into()]),
        prefer_tests: true,
    };
    let json = args.to_tool_args().unwrap();
    assert_eq!(json["query"], "search scoring");
    assert_eq!(json["max_tokens"], 4000);
    assert_eq!(json["max_hops"], 2);
    let symbols = json["entry_symbols"].as_array().unwrap();
    assert_eq!(symbols.len(), 2);
    assert_eq!(symbols[0], "FastSearchTool");
    assert_eq!(json["prefer_tests"], true);
}

#[test]
fn test_call_path_to_tool_args_full() {
    let args = CallPathArgs {
        from: "handle_request".into(),
        to: "write_response".into(),
        max_hops: 8,
        workspace: Some("primary".into()),
        from_file_path: Some("src/server.rs".into()),
        to_file_path: Some("src/response.rs".into()),
    };

    let json = args.to_tool_args().unwrap();
    assert_eq!(json["from"], "handle_request");
    assert_eq!(json["to"], "write_response");
    assert_eq!(json["max_hops"], 8);
    assert_eq!(json["workspace"], "primary");
    assert_eq!(json["from_file_path"], "src/server.rs");
    assert_eq!(json["to_file_path"], "src/response.rs");
}

#[test]
fn test_blast_radius_to_tool_args_with_files() {
    // Note: --rev is now resolved via `git diff`, so we only test
    // the non-rev path here. Rev resolution is tested separately.
    let args = BlastRadiusArgs {
        rev: None,
        files: Some(vec!["src/cli.rs".into()]),
        offset: 0,
        symbols: Some(vec!["sym_1234abcd".into()]),
        report_format: Some("readable".into()),
        git: false,
    };
    let json = args.to_tool_args().unwrap();
    assert!(
        json.get("rev").is_none(),
        "--rev should not appear in tool args"
    );
    let files = json["file_paths"].as_array().unwrap();
    assert_eq!(files[0], "src/cli.rs");
    let symbols = json["symbol_ids"].as_array().unwrap();
    assert_eq!(symbols[0], "sym_1234abcd");
    assert_eq!(json["format"], "readable");
}

#[test]
fn test_blast_radius_to_tool_args_rev_resolves_to_files() {
    // --rev HEAD~1 should resolve via git diff to file paths.
    // This test runs in the julie repo so HEAD~1 should have changes.
    let args = BlastRadiusArgs {
        rev: Some("HEAD~1".into()),
        files: None,
        offset: 0,
        symbols: None,
        report_format: None,
        git: false,
    };
    let json = args.to_tool_args().unwrap();
    // The rev should be resolved to file_paths, not passed as "rev"
    assert!(
        json.get("rev").is_none(),
        "--rev should be resolved to file_paths"
    );
    let files = json["file_paths"].as_array().unwrap();
    assert!(!files.is_empty(), "HEAD~1 should have changed files");
}

#[test]
fn test_blast_radius_to_tool_args_rev_invalid() {
    let args = BlastRadiusArgs {
        rev: Some("nonexistent_rev_abc123xyz".into()),
        files: None,
        offset: 0,
        symbols: None,
        report_format: None,
        git: false,
    };
    let result = args.to_tool_args();
    assert!(result.is_err(), "Invalid rev should produce an error");
}

#[test]
fn test_blast_radius_symbols_validation_catches_names() {
    // Passing human-readable names like "FastSearchTool" should produce
    // a clear error before either daemon or standalone execution so both
    // modes share the same wrapper contract.
    let args = BlastRadiusArgs {
        rev: None,
        files: None,
        offset: 0,
        symbols: Some(vec!["FastSearchTool".into()]),
        report_format: None,
        git: false,
    };
    let result = args.to_tool_args();
    let err = result.expect_err("human-readable symbol names should be rejected");
    assert!(
        err.to_string()
            .contains("expects internal symbol IDs, not human-readable names"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_workspace_to_tool_args_with_force() {
    let args = WorkspaceArgs {
        operation: "index".into(),
        path: Some("/code/project".into()),
        workspace_id: None,
        force: true,
        foreground: false,
        edit_id: None,
        action: None,
    };
    let json = args.to_tool_args().unwrap();
    assert_eq!(json["operation"], "index");
    assert_eq!(json["path"], "/code/project");
    assert_eq!(json["force"], true);
    assert!(json.get("name").is_none());
}

#[test]
fn test_workspace_refresh_preserves_explicit_workspace_id() {
    let args = WorkspaceArgs::try_parse_from([
        "workspace",
        "refresh",
        "--workspace-id",
        "project_abcdef12",
    ])
    .expect("workspace refresh should accept an explicit workspace ID");

    let json = args.to_tool_args().unwrap();
    assert_eq!(json["operation"], "refresh");
    assert_eq!(json["workspace_id"], "project_abcdef12");
}

#[test]
fn test_generic_to_tool_args_valid_json() {
    let args = GenericToolArgs::from_params("fast_search", r#"{"query":"test","limit":5}"#);
    let json = args.to_tool_args().unwrap();
    assert_eq!(json["query"], "test");
    assert_eq!(json["limit"], 5);
}

#[test]
fn test_generic_to_tool_args_invalid_json() {
    let args = GenericToolArgs::from_params("fast_search", "not valid json");
    let result = args.to_tool_args();
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("Invalid JSON in --params"));
}

#[test]
fn test_generic_to_tool_args_non_object() {
    let args = GenericToolArgs::from_params("fast_search", r#"["array", "not", "object"]"#);
    let result = args.to_tool_args();
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("must be a JSON object"));
}

// ---------------------------------------------------------------------------
// Standalone handler bootstrap: missing workspace
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_bootstrap_standalone_handler_missing_workspace() {
    let nonexistent = PathBuf::from("/tmp/julie_test_nonexistent_workspace_12345");
    let result = bootstrap_standalone_handler(&nonexistent).await;
    let err = result
        .err()
        .expect("Expected error for nonexistent workspace");
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("does not exist"),
        "Expected 'does not exist' in error, got: {}",
        err_msg
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial(home_env)]
async fn test_bootstrap_standalone_handler_rejects_home_workspace_before_writing_julie_dir() {
    let temp_home = tempfile::Builder::new()
        .prefix("julie_cli_home_guard_")
        .tempdir()
        .unwrap();
    let old_home = std::env::var_os("HOME");
    unsafe {
        std::env::set_var("HOME", temp_home.path());
    }

    let result = bootstrap_standalone_handler(temp_home.path()).await;

    if let Some(old_home) = old_home {
        unsafe {
            std::env::set_var("HOME", old_home);
        }
    } else {
        unsafe {
            std::env::remove_var("HOME");
        }
    }

    let err = result
        .err()
        .expect("Expected error for home workspace root");
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("sensitive system path"),
        "Expected sensitive-root error, got: {err_msg}"
    );
    assert!(
        !temp_home.path().join(".julie").exists(),
        "standalone bootstrap must reject home roots before creating .julie"
    );
}

// ---------------------------------------------------------------------------
// Standalone handler bootstrap: real workspace init
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_bootstrap_standalone_handler_indexes_workspace() {
    let temp = tempfile::Builder::new()
        .prefix("julie_cli_test_")
        .tempdir()
        .unwrap();

    // Create a minimal source file so indexing has something to find
    let src_dir = temp.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        src_dir.join("main.rs"),
        "fn main() { println!(\"hello\"); }\n",
    )
    .unwrap();

    let workspace_root = temp.path().to_path_buf();
    let handler = match bootstrap_standalone_handler(&workspace_root).await {
        Ok(h) => h,
        Err(e) => panic!("Standalone bootstrap failed: {}", e),
    };

    let is_indexed = *handler.is_indexed.read().await;
    assert!(is_indexed, "Workspace should be indexed after bootstrap");
}

#[tokio::test]
async fn test_run_cli_tool_standalone_definition_search_uses_bootstrapped_index() {
    let temp = tempfile::Builder::new()
        .prefix("julie_cli_definition_search_")
        .tempdir()
        .unwrap();

    let src_dir = temp.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        src_dir.join("main.rs"),
        "pub fn cli_probe_marker() -> usize { 42 }\n",
    )
    .unwrap();

    let args = SearchArgs {
        query: "cli_probe_marker".into(),
        limit: 10,
        offset: 0,
        return_format: "compact".to_string(),
        language: Some("rust".into()),
        file_pattern: None,
        context_lines: None,
        exclude_tests: false,
        regions: None,
        target: None,
    };

    let output = run_cli_tool(&args, Some(temp.path().to_path_buf()), true)
        .await
        .expect("standalone definition search should run");

    assert_eq!(output.mode, CliExecutionMode::Standalone);
    assert!(
        !output.is_error,
        "tool result should not be flagged as error"
    );

    let text = output.result["content"][0]["text"]
        .as_str()
        .expect("search output should contain text");
    assert!(
        !text.contains("Workspace not indexed yet"),
        "standalone bootstrap should open the search readiness gate: {}",
        text
    );
    assert!(
        text.contains("cli_probe_marker"),
        "definition search should find the indexed function: {}",
        text
    );
}

// ---------------------------------------------------------------------------
// run_cli_tool: standalone with missing workspace
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_run_cli_tool_standalone_missing_workspace() {
    let temp = tempfile::TempDir::new().unwrap();
    let missing_workspace = temp.path().join("missing-workspace");
    let args = SearchArgs {
        query: "test".into(),
        limit: 10,
        offset: 0,
        return_format: "compact".to_string(),
        language: None,
        file_pattern: None,
        context_lines: None,
        exclude_tests: false,
        regions: None,
        target: None,
    };

    let result = run_cli_tool(
        &args,
        Some(missing_workspace),
        true, // standalone
    )
    .await;

    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("does not exist"),
        "Expected workspace-not-found error, got: {}",
        err_msg
    );
}

fn workspace_args(operation: &str, path: Option<&std::path::Path>) -> WorkspaceArgs {
    WorkspaceArgs {
        operation: operation.into(),
        path: path.map(|p| p.to_string_lossy().to_string()),
        workspace_id: None,
        force: false,
        foreground: false,
        edit_id: None,
        action: None,
    }
}

fn cli_probe_workspace(prefix: &str) -> tempfile::TempDir {
    let temp = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    std::fs::write(temp.path().join(".git"), "gitdir: nowhere\n").unwrap();
    std::fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
    temp
}

#[tokio::test]
async fn test_run_cli_tool_standalone_workspace_status_reports_the_checkout() {
    let temp = cli_probe_workspace("julie_cli_workspace_status_");
    let root = temp.path().canonicalize().unwrap();

    let output = run_cli_tool(
        &workspace_args("status", Some(&root)),
        Some(root.clone()),
        true,
    )
    .await
    .expect("workspace status should run from the standalone CLI");

    assert!(!output.is_error);
    let checkouts = &output.result["structuredContent"]["checkouts"];
    assert_eq!(checkouts.as_array().map(Vec::len), Some(1), "{checkouts}");
    assert_eq!(checkouts[0]["root"], root.to_string_lossy().as_ref());
    assert_eq!(checkouts[0]["symbol_count"], 1);
    assert_eq!(checkouts[0]["tantivy"], "present");
}

#[tokio::test]
async fn test_run_cli_tool_standalone_workspace_rebuild_reindexes_the_path() {
    let temp = cli_probe_workspace("julie_cli_workspace_rebuild_");
    let root = temp.path().canonicalize().unwrap();

    let output = run_cli_tool(
        &workspace_args("rebuild", Some(&root)),
        Some(root.clone()),
        true,
    )
    .await
    .expect("workspace rebuild should run from the standalone CLI");

    assert!(!output.is_error);
    let text = output.result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!("Rebuilt {}\n", root.display())),
        "{text}"
    );
    assert!(text.contains("Workspace indexing complete"), "{text}");
}

#[test]
fn test_workspace_dashboard_is_not_available_from_one_shot_cli_wrapper() {
    let args = WorkspaceArgs {
        operation: "dashboard".into(),
        path: None,
        workspace_id: None,
        force: false,
        foreground: false,
        edit_id: None,
        action: None,
    };

    let err = args
        .validate_standalone()
        .expect_err("workspace dashboard should refuse one-shot standalone mode");
    let msg = err.to_string();
    assert!(
        msg.contains("julie-server dashboard") && msg.contains("manage_workspace"),
        "Expected guidance for dashboard entry points, got: {msg}"
    );
}

#[test]
fn test_generic_manage_workspace_dashboard_is_not_available_from_one_shot_cli() {
    let args = GenericToolArgs::from_params("manage_workspace", r#"{"operation":"dashboard"}"#);

    let err = args
        .validate_standalone()
        .expect_err("generic manage_workspace dashboard should refuse one-shot standalone mode");
    let msg = err.to_string();
    assert!(
        msg.contains("julie-server dashboard") && msg.contains("manage_workspace"),
        "Expected guidance for dashboard entry points, got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Serialization round-trip
// ---------------------------------------------------------------------------

#[test]
fn test_serialize_call_tool_result_preserves_content() {
    use crate::cli_tools::serialize_call_tool_result;
    use crate::mcp_compat::{CallToolResult, Content};

    let result = CallToolResult::success(vec![Content::text("search results here")]);

    let (value, is_error) = serialize_call_tool_result(result).unwrap();
    assert!(!is_error);

    let content = value["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);

    // Content items have a "type" field and either "text" or other fields
    let first = &content[0];
    assert!(
        first.get("text").is_some(),
        "Expected text field in content item: {:?}",
        first
    );
}

#[test]
fn test_serialize_call_tool_result_error_flag() {
    use crate::cli_tools::serialize_call_tool_result;
    use crate::mcp_compat::{CallToolResult, Content};

    let result = CallToolResult::error(vec![Content::text("error details")]);

    let (_, is_error) = serialize_call_tool_result(result).unwrap();
    assert!(is_error);
}

// ---------------------------------------------------------------------------
// Refs: removed file_path/file_pattern flags
// ---------------------------------------------------------------------------

#[test]
fn test_refs_to_tool_args_no_file_filters() {
    let args = RefsArgs {
        symbol: "Command".into(),
        include_definition: true,
        workspace: None,
        kind: None,
        limit: 10,
        offset: 0,
    };
    let json = args.to_tool_args().unwrap();
    assert!(
        json.get("file_path").is_none(),
        "file_path should not be in refs tool args"
    );
    assert!(
        json.get("file_pattern").is_none(),
        "file_pattern should not be in refs tool args"
    );
}
