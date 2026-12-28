use std::fs;

use tempfile::TempDir;

use crate::external_extract::operations::{run_external_analyze, run_external_scan};
use crate::external_extract::{ExternalExtractArgs, ExternalExtractCommand};

#[tokio::test]
async fn analyze_persists_scores_test_quality_and_test_linkage_separately() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path().join("repo");
    fs::create_dir_all(root.join("tests")).expect("test dir");
    fs::write(
        root.join("tests/integration.rs"),
        "pub fn production_target() -> i32 { 42 }\n\n#[cfg(test)]\nmod tests {\n    use super::production_target;\n\n    #[test]\n    fn production_target_returns_value() {\n        assert_eq!(production_target(), 42);\n    }\n}\n",
    )
    .expect("source");
    let db = temp.path().join("external.sqlite");
    let scan = ExternalExtractArgs {
        db: db.clone(),
        root: Some(root),
        strict_schema: false,
        ignore_files: Vec::new(),
        workspace_id: Some("analysis-test".to_string()),
        analyze: false,
        command: ExternalExtractCommand::Scan { force: false },
    };
    run_external_scan(&scan).await.expect("scan");

    let analyze = ExternalExtractArgs {
        db: db.clone(),
        root: None,
        strict_schema: false,
        ignore_files: Vec::new(),
        workspace_id: None,
        analyze: false,
        command: ExternalExtractCommand::Analyze,
    };
    run_external_analyze(&analyze).await.expect("analyze");

    let conn = rusqlite::Connection::open(db).expect("database");
    let production: (String, f64, String, i64) = conn
        .query_row(
            "SELECT s.name, a.reference_score, a.linked_tests, a.revision
             FROM external_analysis a JOIN symbols s
               ON s.blob_hash = a.blob_hash AND s.ordinal = a.symbol_ordinal
             WHERE s.name = 'production_target'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("production analysis");
    assert!(production.1 > 0.0);
    assert!(production.2.contains("production_target_returns_value"));
    assert!(production.3 > 0);

    let quality: String = conn
        .query_row(
            "SELECT a.test_quality
             FROM external_analysis a JOIN symbols s
               ON s.blob_hash = a.blob_hash AND s.ordinal = a.symbol_ordinal
             WHERE s.name = 'production_target_returns_value'",
            [],
            |row| row.get(0),
        )
        .expect("test quality");
    assert!(quality.contains("assertion_count"));

    let legacy_metadata: Option<String> = conn
        .query_row(
            "SELECT metadata FROM symbols s JOIN paths p ON p.blob_hash = s.blob_hash
             WHERE s.name = 'production_target_returns_value'",
            [],
            |row| row.get(0),
        )
        .expect("symbol metadata");
    assert!(
        !legacy_metadata
            .as_deref()
            .unwrap_or_default()
            .contains("test_quality")
    );

    let analysis_state: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'analysis_state'",
            [],
            |row| row.get(0),
        )
        .expect("analysis state");
    assert_eq!(analysis_state, "current");
    let analyzed_revision: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'analyzed_revision'",
            [],
            |row| row.get(0),
        )
        .expect("analyzed revision");
    assert_eq!(analyzed_revision, production.3.to_string());
}

#[tokio::test]
async fn analyze_rejects_changed_test_source_without_replacing_stale_results() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path().join("repo");
    fs::create_dir_all(root.join("tests")).expect("test dir");
    let source = root.join("tests/integration.rs");
    fs::write(
        &source,
        "pub fn production_target() -> i32 { 42 }\n\n#[test]\nfn production_target_returns_value() {\n    assert_eq!(production_target(), 42);\n}\n",
    )
    .expect("source");
    let db = temp.path().join("external.sqlite");
    let scan = ExternalExtractArgs {
        db: db.clone(),
        root: Some(root),
        strict_schema: false,
        ignore_files: Vec::new(),
        workspace_id: Some("analysis-test".to_string()),
        analyze: false,
        command: ExternalExtractCommand::Scan { force: false },
    };
    run_external_scan(&scan).await.expect("scan");
    let analyze = ExternalExtractArgs {
        db: db.clone(),
        root: None,
        strict_schema: false,
        ignore_files: Vec::new(),
        workspace_id: None,
        analyze: false,
        command: ExternalExtractCommand::Analyze,
    };
    run_external_analyze(&analyze).await.expect("analyze");

    let conn = rusqlite::Connection::open(&db).expect("database");
    let old_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM external_analysis", [], |row| {
            row.get(0)
        })
        .expect("old analysis rows");
    let old_quality: Option<String> = conn
        .query_row(
            "SELECT a.test_quality
             FROM external_analysis a JOIN symbols s
               ON s.blob_hash = a.blob_hash AND s.ordinal = a.symbol_ordinal
             WHERE s.name = 'production_target_returns_value'",
            [],
            |row| row.get(0),
        )
        .expect("old test quality");
    assert!(old_quality.is_some());
    conn.execute(
        "UPDATE meta SET value = 'stale' WHERE key = 'analysis_state'",
        [],
    )
    .expect("stale marker");
    drop(conn);
    fs::write(
        source,
        "pub fn production_target() -> i32 { 42 }\n\n#[test]\nfn production_target_returns_value() {\n    assert_eq!(production_target(), 43);\n}\n",
    )
    .expect("changed source");

    let error = run_external_analyze(&analyze)
        .await
        .expect_err("analysis must reject test source that no longer matches indexed facts");
    assert!(error.to_string().contains("changed after indexing"));

    let conn = rusqlite::Connection::open(db).expect("database");
    let new_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM external_analysis", [], |row| {
            row.get(0)
        })
        .expect("retained analysis rows");
    let state: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'analysis_state'",
            [],
            |row| row.get(0),
        )
        .expect("analysis state");
    assert_eq!(new_rows, old_rows);
    assert_eq!(state, "stale");
}
