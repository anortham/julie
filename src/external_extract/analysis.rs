use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use julie_facts::FactsStore;
use julie_index::analysis::test_quality::{analyze_test_body, assess_test_quality};
use julie_index::graph::{Graph, SymbolId};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

use super::metadata::mark_external_extract_analysis_current_on;

#[derive(Serialize)]
struct LinkedTest {
    name: String,
    path: String,
    quality: Value,
}

struct AnalysisRow {
    path: String,
    blob_hash: String,
    symbol_ordinal: u32,
    reference_score: f64,
    test_quality: Option<String>,
    linked_tests: String,
}

pub(super) fn analyze(store: &FactsStore) -> Result<()> {
    let root = store
        .conn()
        .query_row(
            "SELECT value FROM meta WHERE key = 'root_path'",
            [],
            |row| row.get::<_, String>(0),
        )
        .context("external extract root path is missing")?;
    let root = PathBuf::from(root);
    let graph = Graph::load(&store.reader(), None)?;
    let quality = test_quality(&graph, &root)?;
    let linkage = test_linkage(&graph, &quality);
    let rows = graph
        .paths()
        .iter()
        .flat_map(|path| {
            graph
                .symbols_in_path(path)
                .iter()
                .map(move |id| (*id, path))
        })
        .map(|(id, path)| -> Result<AnalysisRow> {
            let symbol = graph.symbol(id);
            Ok(AnalysisRow {
                path: path.clone(),
                blob_hash: symbol.blob_hash.clone(),
                symbol_ordinal: symbol.ordinal,
                reference_score: graph.reference_score(id),
                test_quality: quality.get(&id).map(serde_json::to_string).transpose()?,
                linked_tests: match linkage.get(&id) {
                    Some(tests) => serde_json::to_string(tests)?,
                    None => "[]".to_string(),
                },
            })
        })
        .collect::<Result<Vec<_>>>()?;
    publish_analysis(store, &rows)
}

fn test_quality(graph: &Graph, root: &Path) -> Result<HashMap<SymbolId, Value>> {
    let needs_source = graph.paths().iter().any(|path| {
        graph.symbols_in_path(path).iter().any(|id| {
            let symbol = graph.symbol(*id);
            is_test_symbol(symbol.metadata.as_ref()) && symbol.body_span.is_some()
        })
    });
    let root = needs_source
        .then(|| fs::canonicalize(root).context("external extract root is unavailable"))
        .transpose()?;
    let mut result = HashMap::new();
    for path in graph.paths() {
        let test_symbols = graph
            .symbols_in_path(path)
            .iter()
            .copied()
            .filter(|id| is_test_symbol(graph.symbol(*id).metadata.as_ref()))
            .collect::<Vec<_>>();
        if test_symbols.is_empty() {
            continue;
        }
        let source = if test_symbols
            .iter()
            .any(|id| graph.symbol(*id).body_span.is_some())
        {
            let root = root
                .as_deref()
                .context("external extract root was not resolved")?;
            let source_path = root.join(path);
            let canonical = fs::canonicalize(&source_path)
                .with_context(|| format!("could not resolve indexed test source {path}"))?;
            if !canonical.starts_with(&root) {
                bail!("indexed test source {path} resolves outside its workspace");
            }
            let bytes = fs::read(&canonical)
                .with_context(|| format!("could not read indexed test source {path}"))?;
            let expected_hash = &graph.symbol(test_symbols[0]).blob_hash;
            let found_hash = blake3::hash(&bytes).to_hex().to_string();
            if &found_hash != expected_hash {
                bail!(
                    "test source {path} changed after indexing (expected {expected_hash}, found {found_hash})"
                );
            }
            Some(bytes)
        } else {
            None
        };
        for id in test_symbols {
            let symbol = graph.symbol(id);
            let role = symbol
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("test_role"))
                .and_then(Value::as_str)
                .unwrap_or("test_case");
            let Some(span) = symbol.body_span else {
                continue;
            };
            let body = {
                let bytes = source
                    .as_deref()
                    .context("indexed test source was not loaded")?;
                let start = usize::try_from(span.start_byte).with_context(|| {
                    format!("invalid test body start offset for {}", symbol.name)
                })?;
                let end = usize::try_from(span.end_byte)
                    .with_context(|| format!("invalid test body end offset for {}", symbol.name))?;
                if start > end || end > bytes.len() {
                    bail!(
                        "invalid test body span for {} in {} ({}..{} of {})",
                        symbol.name,
                        path,
                        start,
                        end,
                        bytes.len()
                    );
                }
                String::from_utf8_lossy(&bytes[start..end])
            };
            let assessment = if matches!(
                role,
                "fixture_setup" | "fixture_teardown" | "test_container"
            ) {
                assess_test_quality(Some(role), Some(&body), 0, false, 0, false)
            } else {
                analyze_test_body(&body)
            };
            result.insert(id, serde_json::to_value(assessment)?);
        }
    }
    Ok(result)
}

fn is_test_symbol(metadata: Option<&HashMap<String, Value>>) -> bool {
    metadata.is_some_and(|metadata| {
        metadata
            .get("is_test")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || matches!(
                metadata.get("test_role").and_then(Value::as_str),
                Some("test_case" | "parameterized_test")
            )
    })
}

fn test_linkage(
    graph: &Graph,
    quality: &HashMap<SymbolId, Value>,
) -> HashMap<SymbolId, Vec<LinkedTest>> {
    let mut result = HashMap::<SymbolId, Vec<LinkedTest>>::new();
    for path in graph.paths() {
        for test_id in graph.symbols_in_path(path) {
            if !is_test_symbol(graph.symbol(*test_id).metadata.as_ref()) {
                continue;
            }
            let test = graph.symbol(*test_id);
            for target in graph.callees(*test_id) {
                if is_test_symbol(graph.symbol(target).metadata.as_ref()) {
                    continue;
                }
                result.entry(target).or_default().push(LinkedTest {
                    name: test.name.clone(),
                    path: test.path.clone(),
                    quality: quality.get(test_id).cloned().unwrap_or(Value::Null),
                });
            }
        }
    }
    for tests in result.values_mut() {
        tests.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.name.cmp(&b.name)));
        tests.dedup_by(|a, b| a.path == b.path && a.name == b.name);
    }
    result
}

fn publish_analysis(store: &FactsStore, rows: &[AnalysisRow]) -> Result<()> {
    let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS external_analysis (
            path TEXT NOT NULL,
            blob_hash TEXT NOT NULL,
            symbol_ordinal INTEGER NOT NULL,
            reference_score REAL NOT NULL,
            test_quality TEXT,
            linked_tests TEXT NOT NULL,
            revision INTEGER NOT NULL,
            PRIMARY KEY (path, symbol_ordinal)
        );
        CREATE INDEX IF NOT EXISTS external_analysis_symbol ON external_analysis (blob_hash, symbol_ordinal);",
    )?;
    let revision = tx
        .query_row("SELECT value FROM meta WHERE key = 'revision'", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
        .map(|value| value.parse::<i64>())
        .transpose()
        .context("external extract revision is not an integer")?
        .unwrap_or(0);
    tx.execute("DELETE FROM external_analysis", [])?;
    {
        let mut statement = tx.prepare(
            "INSERT INTO external_analysis
             (path, blob_hash, symbol_ordinal, reference_score, test_quality, linked_tests, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for row in rows {
            statement.execute(params![
                row.path,
                row.blob_hash,
                row.symbol_ordinal,
                row.reference_score,
                row.test_quality,
                row.linked_tests,
                revision,
            ])?;
        }
    }
    mark_external_extract_analysis_current_on(&tx, Some(revision))?;
    tx.commit()?;
    Ok(())
}
