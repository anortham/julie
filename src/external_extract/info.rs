use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use serde::{Deserialize, Serialize};

use julie_facts::FactsStore;
use julie_facts::version::FACTS_SCHEMA_VERSION;

use crate::external_extract::metadata::{
    ExternalExtractMetadata, REQUIRED_METADATA_KEYS, metadata_from_map,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalInfoSchemaState {
    Missing,
    Older,
    Current,
    Newer,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalExtractCounts {
    pub files: u64,
    pub symbols: u64,
    pub relationships: u64,
    pub identifiers: u64,
    pub types: u64,
    pub type_arguments: u64,
    pub literals: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalExtractInfo {
    pub db: PathBuf,
    pub schema_version: Option<i32>,
    pub schema_state: ExternalInfoSchemaState,
    pub metadata: Option<ExternalExtractMetadata>,
    pub missing_metadata_keys: Vec<String>,
    pub latest_revision: Option<i64>,
    pub counts: ExternalExtractCounts,
}

pub fn read_external_extract_info(db_path: &Path) -> Result<ExternalExtractInfo> {
    if !db_path.try_exists()? {
        return Ok(empty_info(db_path, None));
    }
    let store = FactsStore::open_read_only(db_path)?;
    let _snapshot = store.conn().unchecked_transaction()?;
    let Some((schema, _)) = julie_facts::schema::read_versions(store.conn())? else {
        return Ok(empty_info(db_path, None));
    };
    if schema > FACTS_SCHEMA_VERSION {
        return Err(anyhow!(
            "database schema version ({schema}) is newer than current binary ({FACTS_SCHEMA_VERSION})"
        ));
    }
    if schema < FACTS_SCHEMA_VERSION {
        return Ok(empty_info(db_path, Some(schema)));
    }
    read_ready_info(db_path, &store)
}

fn empty_info(db_path: &Path, schema_version: Option<i32>) -> ExternalExtractInfo {
    ExternalExtractInfo {
        db: db_path.to_path_buf(),
        schema_version,
        schema_state: classify_schema(schema_version),
        metadata: None,
        missing_metadata_keys: missing_metadata_keys(None),
        latest_revision: None,
        counts: ExternalExtractCounts::default(),
    }
}

pub(super) fn read_ready_info(db_path: &Path, store: &FactsStore) -> Result<ExternalExtractInfo> {
    let metadata_values = super::metadata::load_metadata_map(store)?;
    let schema_version = metadata_values
        .get("schema_version")
        .map(|value| value.parse())
        .transpose()?;
    let missing_metadata_keys = missing_metadata_keys(Some(&metadata_values));
    let metadata = metadata_from_map(&metadata_values)?;
    let latest_revision = metadata_values
        .get("revision")
        .map(|value| value.parse())
        .transpose()?;
    Ok(ExternalExtractInfo {
        db: db_path.to_path_buf(),
        schema_version,
        schema_state: classify_schema(schema_version),
        metadata,
        missing_metadata_keys,
        latest_revision,
        counts: ExternalExtractCounts {
            files: count_table(store, "paths")?,
            symbols: store.reader().symbol_count()?,
            relationships: count_table(store, "relationships")?,
            identifiers: count_table(store, "identifiers")?,
            types: count_table(store, "types")?,
            type_arguments: count_table(store, "type_arguments")?,
            literals: count_table(store, "literals")?,
        },
    })
}

fn classify_schema(schema_version: Option<i32>) -> ExternalInfoSchemaState {
    match schema_version {
        None => ExternalInfoSchemaState::Missing,
        Some(version) if version < FACTS_SCHEMA_VERSION => ExternalInfoSchemaState::Older,
        Some(version) if version > FACTS_SCHEMA_VERSION => ExternalInfoSchemaState::Newer,
        Some(_) => ExternalInfoSchemaState::Current,
    }
}

fn missing_metadata_keys(values: Option<&HashMap<String, String>>) -> Vec<String> {
    REQUIRED_METADATA_KEYS
        .iter()
        .filter(|key| values.is_none_or(|values| !values.contains_key(**key)))
        .map(|key| (*key).to_string())
        .collect()
}

fn count_table(store: &FactsStore, table: &str) -> Result<u64> {
    assert!(
        table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "count_table table name must be identifier-safe: {table:?}"
    );
    let sql = if table == "paths" {
        "SELECT COUNT(*) FROM paths".to_owned()
    } else {
        format!(
            "SELECT COUNT(*) FROM {table} f WHERE EXISTS (SELECT 1 FROM paths p WHERE p.blob_hash = f.blob_hash)"
        )
    };
    Ok(store
        .conn()
        .query_row(&sql, [], |row| row.get::<_, i64>(0))? as u64)
}
