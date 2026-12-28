use std::fs;
use std::path::{Path, PathBuf};

use julie_facts::rows::Normalization;
use julie_facts::{Extractor, FactsStore, FactsWriter, PathChange};
use tempfile::TempDir;

use crate::external_extract::operations::{
    publish_staged_database_with_timeout, run_external_analyze, run_external_scan,
};
use crate::external_extract::{
    ExternalExtractArgs, ExternalExtractCommand, read_external_extract_info,
};

fn scan_args(db: PathBuf, root: PathBuf, force: bool) -> ExternalExtractArgs {
    ExternalExtractArgs {
        db,
        root: Some(root),
        strict_schema: false,
        ignore_files: Vec::new(),
        workspace_id: Some("external_scan_safety".to_string()),
        analyze: false,
        command: ExternalExtractCommand::Scan { force },
    }
}

fn analyze_args(db: PathBuf) -> ExternalExtractArgs {
    ExternalExtractArgs {
        db,
        root: None,
        strict_schema: false,
        ignore_files: Vec::new(),
        workspace_id: None,
        analyze: false,
        command: ExternalExtractCommand::Analyze,
    }
}

fn symbol_names(db_path: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db_path).expect("open database");
    let mut statement = conn
        .prepare("SELECT name FROM symbols ORDER BY name")
        .expect("query symbols");
    statement
        .query_map([], |row| row.get(0))
        .expect("read symbols")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect symbols")
}

struct FailedExtractor;

impl Extractor for FailedExtractor {
    fn extract(
        &self,
        _path: &str,
        _content: &str,
        _language: &str,
    ) -> julie_extractors::ExtractionResults {
        julie_extractors::ExtractionResults::empty()
    }

    fn try_extract(
        &self,
        _path: &str,
        _content: &str,
        _language: &str,
    ) -> anyhow::Result<julie_extractors::ExtractionResults> {
        anyhow::bail!("test extraction failure")
    }
}

#[test]
fn failed_extraction_rolls_back_the_path_write() {
    let mut store = FactsStore::in_memory().expect("facts store");
    let extractor = FailedExtractor;
    let result = FactsWriter::new(&mut store, &extractor, Normalization::default()).apply(&[
        PathChange::Upsert {
            path: "bad.rs".to_string(),
            bytes: b"pub fn broken() {}".to_vec(),
            language: "rust".to_string(),
        },
    ]);

    assert!(result.is_err());
    assert!(store.reader().paths().expect("paths").is_empty());
}

#[tokio::test]
async fn unchanged_scan_preserves_current_analysis() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path().join("repo");
    fs::create_dir(&root).expect("repo dir");
    fs::write(root.join("lib.rs"), "pub fn stable_analysis() {}\n").expect("source");
    let db = temp.path().join("external.sqlite");

    run_external_scan(&scan_args(db.clone(), root.clone(), false))
        .await
        .expect("first scan");
    run_external_analyze(&analyze_args(db.clone()))
        .await
        .expect("analyze");
    let before = read_external_extract_info(&db)
        .expect("info")
        .metadata
        .expect("metadata");

    let unchanged = run_external_scan(&scan_args(db.clone(), root, false))
        .await
        .expect("unchanged scan");
    assert_eq!(unchanged.symbols_extracted, 0);
    assert!(unchanged.symbols_total > 0);
    let after = read_external_extract_info(&db)
        .expect("info")
        .metadata
        .expect("metadata");

    assert_eq!(after.analysis_state, "current");
    assert_eq!(after.analyzed_revision, before.analyzed_revision);
}

#[tokio::test]
async fn failed_staged_database_publication_keeps_original_database() {
    let temp = TempDir::new().expect("temp dir");
    let original_root = temp.path().join("original");
    let replacement_root = temp.path().join("replacement");
    fs::create_dir(&original_root).expect("original root");
    fs::create_dir(&replacement_root).expect("replacement root");
    fs::write(
        original_root.join("lib.rs"),
        "pub fn preserved_after_failed_publish() {}\n",
    )
    .expect("original source");
    fs::write(
        replacement_root.join("lib.rs"),
        "pub fn replacement_source() {}\n",
    )
    .expect("replacement source");
    let db = temp.path().join("external.sqlite");

    run_external_scan(&scan_args(db.clone(), original_root, false))
        .await
        .expect("initial scan");
    let staged = temp.path().join("staged.sqlite");
    run_external_scan(&scan_args(staged.clone(), replacement_root, false))
        .await
        .expect("staged scan");
    let lock = rusqlite::Connection::open(&db).expect("open destination lock");
    lock.execute_batch("BEGIN IMMEDIATE")
        .expect("lock destination");

    let result =
        publish_staged_database_with_timeout(&staged, &db, std::time::Duration::from_millis(100));
    lock.execute_batch("ROLLBACK").expect("release destination");

    assert!(result.is_err(), "locked publication must fail");
    let names = symbol_names(&db);
    assert!(
        names
            .iter()
            .any(|name| name == "preserved_after_failed_publish"),
        "failed forced rebuild must retain prior database rows, got {names:?}"
    );
}

#[tokio::test]
async fn forced_scan_rejects_an_unrelated_database_without_modifying_it() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path().join("repo");
    fs::create_dir(&root).expect("repo dir");
    fs::write(root.join("lib.rs"), "pub fn replacement_source() {}\n").expect("source");
    let db = temp.path().join("external.sqlite");
    let conn = rusqlite::Connection::open(&db).expect("database");
    conn.execute_batch(
        "CREATE TABLE unrelated (value TEXT NOT NULL);
         INSERT INTO unrelated VALUES ('preserve');",
    )
    .expect("unrelated contents");
    drop(conn);

    let result = run_external_scan(&scan_args(db.clone(), root, true)).await;

    assert!(result.is_err(), "unrelated database must be rejected");
    let conn = rusqlite::Connection::open(&db).expect("database remains readable");
    let value: String = conn
        .query_row("SELECT value FROM unrelated", [], |row| row.get(0))
        .expect("unrelated contents remain");
    assert_eq!(value, "preserve");
}

#[tokio::test]
async fn forced_scan_rejects_a_newer_facts_schema_without_modifying_it() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path().join("repo");
    fs::create_dir(&root).expect("repo dir");
    fs::write(root.join("lib.rs"), "pub fn preserved_schema() {}\n").expect("source");
    let db = temp.path().join("external.sqlite");
    run_external_scan(&scan_args(db.clone(), root.clone(), false))
        .await
        .expect("initial scan");
    let conn = rusqlite::Connection::open(&db).expect("database");
    conn.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
        [format!(
            "{}",
            julie_facts::version::FACTS_SCHEMA_VERSION + 1
        )],
    )
    .expect("newer schema marker");
    drop(conn);

    let result = run_external_scan(&scan_args(db.clone(), root, true)).await;

    assert!(result.is_err(), "newer schema must be rejected");
    let conn = rusqlite::Connection::open(&db).expect("database remains readable");
    let schema: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .expect("schema marker remains");
    assert_eq!(
        schema,
        (julie_facts::version::FACTS_SCHEMA_VERSION + 1).to_string()
    );
}

#[tokio::test]
async fn incremental_scan_preserves_symbols_after_an_empty_extraction() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir(&root).unwrap();
    let file = root.join("example.py");
    fs::write(&file, "def keep_me():\n    return 1\n").unwrap();
    let args = scan_args(dir.path().join("external.sqlite"), root, false);
    let original = run_external_scan(&args).await.unwrap();
    fs::write(&file, "").unwrap();
    let error = run_external_scan(&args).await.unwrap_err();
    assert!(error.to_string().contains("would remove existing symbols"));
    let info = read_external_extract_info(&args.db).unwrap();
    assert_eq!(info.latest_revision, original.revision);
    assert_eq!(info.counts.symbols, original.symbols_total);
    assert!(info.counts.symbols > 0);
}

#[tokio::test]
async fn scan_indexes_other_files_beside_a_shell_file_the_extractor_cannot_detect() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("bashrc"), "alias ll='ls -l'\n").unwrap();
    fs::write(root.join("example.py"), "def keep_me():\n    return 1\n").unwrap();

    for force in [false, true] {
        let db = dir.path().join(format!("external-{force}.sqlite"));
        run_external_scan(&scan_args(db.clone(), root.clone(), force))
            .await
            .unwrap();
        assert_eq!(symbol_names(&db), ["keep_me"]);
    }
}
