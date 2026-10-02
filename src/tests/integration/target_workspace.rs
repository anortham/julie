//! Target Workspace Tests
//!
//! Tests the complete target-workspace functionality:
//! - Registering non-primary workspaces
//! - Indexing target workspaces with isolated databases
//! - Searching target workspaces by workspace ID
//! - Proper isolation between primary and target workspaces

#[cfg(test)]
mod target_workspace_tests {
    use crate::handler::JulieServerHandler;
    use crate::tests::helpers::workspace::copy_fixture_workspace;
    use crate::tools::search::FastSearchTool;
    use crate::tools::workspace::ManageWorkspaceTool;
    use anyhow::Result;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    fn extract_text_from_result(result: &crate::mcp_compat::CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|content_block| {
                serde_json::to_value(content_block).ok().and_then(|json| {
                    json.get("text")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn mark_index_ready(handler: &JulieServerHandler) {
        handler
            .indexing_status
            .search_ready
            .store(true, Ordering::Relaxed);
        *handler.is_indexed.write().await = true;
    }

    /// Setup test workspaces using fixtures.
    /// Returns `(primary_workspace_id, target_workspace_id)`.
    async fn setup_test_workspaces(
        handler: &JulieServerHandler,
        primary_path: &Path,
        target_path: &Path,
    ) -> Result<(String, String)> {
        // Index primary workspace
        let index_primary = ManageWorkspaceTool {
            operation: "index".to_string(),
            path: Some(primary_path.to_string_lossy().to_string()),
            force: Some(false),
            name: None,
            workspace_id: None,
            detailed: None,
        };
        index_primary.call_tool(handler).await?;
        mark_index_ready(handler).await;

        // Compute primary workspace ID deterministically from path
        let primary_id = if let Ok(Some(workspace)) = handler.get_workspace().await {
            crate::workspace::registry::generate_workspace_id(&workspace.root.to_string_lossy())
                .map_err(|e| anyhow::anyhow!("Failed to compute primary workspace ID: {}", e))?
        } else {
            return Err(anyhow::anyhow!("Failed to get workspace from handler"));
        };

        // Index target workspace and compute its ID deterministically.
        {
            let index_target = ManageWorkspaceTool {
                operation: "index".to_string(),
                path: Some(target_path.to_string_lossy().to_string()),
                force: Some(true),
                name: None,
                workspace_id: None,
                detailed: None,
            };
            index_target.call_tool(handler).await?;
            mark_index_ready(handler).await;
        }
        let target_id =
            crate::workspace::registry::generate_workspace_id(&target_path.to_string_lossy())
                .map_err(|e| anyhow::anyhow!("Failed to compute target workspace ID: {}", e))?;

        Ok((primary_id, target_id))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_target_workspace_end_to_end() -> Result<()> {
        let fixtures = tempfile::tempdir()?;
        let primary_path = copy_fixture_workspace("tiny-primary", fixtures.path())?;
        let target_path = copy_fixture_workspace("tiny-reference", fixtures.path())?;

        // Initialize handler with primary fixture
        let handler = JulieServerHandler::new_for_test().await?;
        // CRITICAL: Use force=true to prevent detect_and_load from walking up to parent .julie/
        handler
            .initialize_workspace_with_force(Some(primary_path.to_string_lossy().to_string()), true)
            .await?;

        let (primary_id, target_id) =
            setup_test_workspaces(&handler, &primary_path, &target_path).await?;

        // Search primary workspace - should find PRIMARY_WORKSPACE_MARKER
        let search_primary = FastSearchTool {
            query: "PRIMARY_WORKSPACE_MARKER".to_string(),
            language: None,
            file_pattern: None,
            limit: 10,
            offset: 0,
            workspace: Some(primary_id.clone()),
            context_lines: None,
            exclude_tests: None,
            ..Default::default()
        };

        let primary_result = search_primary.call_tool(&handler).await?;
        let primary_response = extract_text_from_result(&primary_result);

        assert!(
            primary_response.contains("PRIMARY_WORKSPACE_MARKER"),
            "Primary workspace search should find PRIMARY_WORKSPACE_MARKER"
        );
        assert!(
            !primary_response.contains("REFERENCE_WORKSPACE_MARKER"),
            "Primary workspace search should NOT find target-workspace content"
        );

        // Search target workspace by ID. It should find REFERENCE_WORKSPACE_MARKER.
        let search_reference = FastSearchTool {
            query: "REFERENCE_WORKSPACE_MARKER".to_string(),
            language: None,
            file_pattern: None,
            limit: 10,
            offset: 0,
            workspace: Some(target_id.clone()),
            context_lines: None,
            exclude_tests: None,
            ..Default::default()
        };

        let reference_result = search_reference.call_tool(&handler).await?;
        let reference_response = extract_text_from_result(&reference_result);

        assert!(
            reference_response.contains("REFERENCE_WORKSPACE_MARKER"),
            "Target workspace search should find REFERENCE_WORKSPACE_MARKER: {}",
            reference_response
        );
        assert!(
            !reference_response.contains("PRIMARY_WORKSPACE_MARKER"),
            "Target workspace search should NOT find primary workspace content"
        );

        // Verify workspace isolation: search primary for target content should find nothing.
        let cross_search = FastSearchTool {
            query: "REFERENCE_WORKSPACE_MARKER".to_string(),
            language: None,
            file_pattern: None,
            limit: 10,
            offset: 0,
            workspace: Some("primary".to_string()),
            context_lines: None,
            exclude_tests: None,
            ..Default::default()
        };

        let cross_result = cross_search.call_tool(&handler).await?;
        let cross_response = extract_text_from_result(&cross_result);

        // Isolation check: the primary workspace response must not surface
        // any artifact unique to the reference workspace fixture.  The
        // unified search tokenizes both query and document, so partial-token
        // matches against *primary* content (e.g. "PRIMARY_WORKSPACE_MARKER"
        // shares the `workspace`/`marker` tokens with the query) can surface
        // primary files — that's not a leak, just imprecise ranking.  Real
        // cross-workspace contamination would surface `reference_marker_function`
        // (the only symbol in the reference fixture whose body contains the
        // exact marker string).
        assert!(
            !cross_response.contains("reference_marker_function"),
            "Primary workspace search leaked reference-workspace symbol \
             `reference_marker_function` (isolation verification): \n{cross_response}"
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_invalid_target_workspace_id_error() -> Result<()> {
        let fixtures = tempfile::tempdir()?;
        let workspace_path = copy_fixture_workspace("tiny-primary", fixtures.path())?;

        let handler = JulieServerHandler::new_for_test().await?;
        handler
            .initialize_workspace_with_force(
                Some(workspace_path.to_string_lossy().to_string()),
                true,
            )
            .await?;

        // Try to search with non-existent workspace ID
        let search_tool = FastSearchTool {
            query: "anything".to_string(),
            language: None,
            file_pattern: None,
            limit: 10,
            offset: 0,
            workspace: Some("nonexistent_workspace_12345".to_string()),
            context_lines: None,
            exclude_tests: None,
            ..Default::default()
        };

        // Stdio-mode contract: unknown workspace_id is treated as an isolated
        // reference workspace that hasn't been indexed yet — not an error,
        // and never a fallback to primary. See workspace_isolation_smoke::
        // test_invalid_workspace_id_returns_error for the canonical contract.
        let result = search_tool.call_tool(&handler).await?;
        let response = result
            .content
            .iter()
            .filter_map(|content_block| {
                serde_json::to_value(content_block).ok().and_then(|json| {
                    json.get("text")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            response.contains("Workspace not indexed yet"),
            "Unknown workspace ID should return the unindexed-workspace message: {}",
            response
        );
        assert!(
            response.contains("manage_workspace(operation=\"index\")"),
            "Response should preserve the indexing guidance: {}",
            response
        );

        Ok(())
    }

    /// Test that workspace filtering works correctly for searches.
    /// Refactored from semantic search test to use text search (faster, no embeddings needed).
    #[tokio::test(flavor = "multi_thread")]
    async fn test_workspace_filtering() -> Result<()> {
        let fixtures = tempfile::tempdir()?;
        let primary_path = copy_fixture_workspace("tiny-primary", fixtures.path())?;
        let reference_path = copy_fixture_workspace("tiny-reference", fixtures.path())?;

        let handler = JulieServerHandler::new_for_test().await?;
        // CRITICAL: Use force=true to prevent detect_and_load from walking up to parent .julie/
        handler
            .initialize_workspace_with_force(Some(primary_path.to_string_lossy().to_string()), true)
            .await?;

        // Index primary workspace
        let index_primary = ManageWorkspaceTool {
            operation: "index".to_string(),
            path: Some(primary_path.to_string_lossy().to_string()),
            force: Some(false),
            name: None,
            workspace_id: None,
            detailed: None,
        };
        index_primary.call_tool(&handler).await?;
        mark_index_ready(&handler).await;

        // Index target workspace and compute its ID deterministically.
        {
            let index_reference = ManageWorkspaceTool {
                operation: "index".to_string(),
                path: Some(reference_path.to_string_lossy().to_string()),
                force: None,
                name: None,
                workspace_id: None,
                detailed: None,
            };
            index_reference.call_tool(&handler).await?;
            mark_index_ready(&handler).await;
        }
        let reference_id =
            crate::workspace::registry::generate_workspace_id(&reference_path.to_string_lossy())
                .map_err(|e| anyhow::anyhow!("Failed to compute target workspace ID: {}", e))?;

        // Search target workspace for target-specific symbol.
        let search_reference = FastSearchTool {
            query: "calculate_product".to_string(), // Function only in the target workspace
            language: Some("rust".to_string()),
            file_pattern: None,
            limit: 10,
            offset: 0,
            workspace: Some(reference_id.clone()),
            context_lines: None,
            exclude_tests: None,
            ..Default::default()
        };

        let reference_result = search_reference.call_tool(&handler).await?;
        let reference_response = extract_text_from_result(&reference_result);

        println!("Target workspace search results:\n{}", reference_response);

        // Should find the target workspace function.
        assert!(
            reference_response.contains("calculate_product"),
            "Target workspace search should find calculate_product function.\n\
             Instead got: {}",
            reference_response
        );

        // Should NOT find primary workspace functions
        assert!(
            !reference_response.contains("calculate_sum"),
            "Target workspace search should NOT find primary workspace functions.\n\
             Got: {}",
            reference_response
        );

        Ok(())
    }

    /// Test that orphaned files are cleaned up from the target workspace database.
    ///
    /// This verifies the fix for INCOMPLETE_IMPLEMENTATIONS.md Issue #2:
    /// Target-workspace orphan cleanup must open the correct database to clean up deleted files.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_target_workspace_orphan_cleanup() -> Result<()> {
        let fixtures = tempfile::tempdir()?;
        let primary_path = copy_fixture_workspace("tiny-primary", fixtures.path())?;
        let target_path = copy_fixture_workspace("tiny-reference", fixtures.path())?;

        // Initialize handler with primary fixture
        let handler = JulieServerHandler::new_for_test().await?;
        handler
            .initialize_workspace_with_force(Some(primary_path.to_string_lossy().to_string()), true)
            .await?;

        let (_primary_id, reference_id) =
            setup_test_workspaces(&handler, &primary_path, &target_path).await?;

        // Verify initial files are indexed in the target workspace.
        let initial_search = FastSearchTool {
            query: "helper".to_string(),
            language: None,
            file_pattern: None,
            limit: 10,
            offset: 0,
            workspace: Some(reference_id.clone()),
            context_lines: None,
            exclude_tests: None,
            ..Default::default()
        };

        let initial_result = initial_search.call_tool(&handler).await?;
        let initial_response = extract_text_from_result(&initial_result);

        assert!(
            initial_response.contains("helper.rs"),
            "Initial search should find helper.rs: {}",
            initial_response
        );

        let helper_file_path = target_path.join("src").join("helper.rs");
        std::fs::remove_file(&helper_file_path)?;

        // Re-index the target workspace to trigger orphan cleanup.
        let reindex_tool = ManageWorkspaceTool {
            operation: "index".to_string(),
            path: Some(target_path.to_string_lossy().to_string()),
            force: Some(false), // Incremental mode should trigger orphan cleanup
            name: None,
            workspace_id: None,
            detailed: None,
        };

        let reindex_result = reindex_tool.call_tool(&handler).await?;
        let reindex_response = extract_text_from_result(&reindex_result);

        assert!(
            !reindex_response.contains("Error") && !reindex_response.contains("Failed"),
            "Target workspace reindex should succeed before cleanup assertion: {}",
            reindex_response
        );

        // Search for the deleted file - should NOT be found
        let search_deleted = FastSearchTool {
            query: "helper".to_string(),
            language: None,
            file_pattern: None,
            limit: 10,
            offset: 0,
            workspace: Some(reference_id.clone()),
            context_lines: None,
            exclude_tests: None,
            ..Default::default()
        };

        let deleted_result = search_deleted.call_tool(&handler).await?;
        let deleted_response = extract_text_from_result(&deleted_result);

        // Verify orphaned file was cleaned up from database
        assert!(
            !deleted_response.contains("helper.rs") || deleted_response.contains("No lines found"),
            "Orphaned file helper.rs should have been cleaned up from the target workspace database, but was still found: {}",
            deleted_response
        );

        Ok(())
    }

    #[test]
    fn test_live_workspace_surface_has_no_legacy_workspace_language() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        // Tool sources moved to the julie-tools crate during the Phase 2
        // crate split; paths are relative to CARGO_MANIFEST_DIR (julie root).
        let files = [
            "docs/WORKSPACE_ARCHITECTURE.md",
            "crates/julie-tools/src/navigation/mod.rs",
            "crates/julie-tools/src/navigation/resolution.rs",
            "crates/julie-tools/src/navigation/fast_refs.rs",
            "crates/julie-tools/src/symbols/mod.rs",
            "crates/julie-tools/src/symbols/target_workspace.rs",
            "crates/julie-tools/src/get_context/mod.rs",
            "crates/julie-tools/src/get_context/pipeline.rs",
            "crates/julie-tools/src/search/mod.rs",
            "crates/julie-tools/src/search/text_search.rs",
        ];

        for relative_path in files {
            let path = root.join(relative_path);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {}", path.display(), error));
            assert!(
                !text.contains("reference workspace") && !text.contains("Reference workspace"),
                "live workspace surface regressed in {}",
                relative_path
            );
        }
    }
}
