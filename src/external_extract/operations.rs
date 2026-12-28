use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use julie_core::file_policy::detect_language_for_indexing;
use julie_facts::{FactsStore, FactsWriter, PathChange};
use rusqlite::{
    Connection,
    backup::{Backup, StepResult},
};

use crate::external_extract::extract_write::{
    RootExtractor, extract_normalization, filter_scan_delta, path_blob_hash, upsert_change,
};
use crate::external_extract::metadata::EXTRACT_HASH_ALGORITHM;
use crate::external_extract::{
    EXTRACT_CONTRACT_VERSION, ExternalExtractArgs, ExternalExtractCommand, ExternalExtractReport,
    ExternalExtractStatus, ExternalInfoSchemaState, ensure_external_extract_metadata,
    ensure_external_extract_metadata_with_root_policy, load_external_extract_metadata,
    normalize_deleted_external_file, normalize_existing_external_file, normalize_external_root,
    open_facts_store,
};
use crate::indexing_core::discovery::{discover_external_files, is_external_file_indexable};
use julie_facts::version::FACTS_SCHEMA_VERSION;
use uuid::Uuid;

async fn acquire_extract_lock(db: &Path) -> Result<std::fs::File> {
    let mut lock_path = db.as_os_str().to_owned();
    lock_path.push(".julie-extract.lock");
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open extract lock for {}", db.display()))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(anyhow!(
                        "timed out waiting for extract lock on {}",
                        db.display()
                    ));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

pub async fn run_external_extract(args: &ExternalExtractArgs) -> Result<ExternalExtractReport> {
    let _lock = match args.command {
        ExternalExtractCommand::Info => None,
        _ => Some(acquire_extract_lock(&args.db).await?),
    };
    match args.command {
        ExternalExtractCommand::Scan { .. } => run_external_scan(args).await,
        ExternalExtractCommand::Update { .. } => run_external_update(args).await,
        ExternalExtractCommand::Delete { .. } => run_external_delete(args).await,
        ExternalExtractCommand::Analyze => run_external_analyze(args).await,
        ExternalExtractCommand::Info => run_external_info(args),
    }
}

pub(crate) fn apply_external_changes(
    store: &mut FactsStore,
    extractor: &dyn julie_facts::Extractor,
    changes: &[PathChange],
) -> Result<julie_facts::Applied> {
    FactsWriter::new(store, extractor, extract_normalization()).apply_with(
        changes,
        |tx, applied| {
            if !applied.paths_now.is_empty() || applied.removed_paths > 0 {
                tx.execute(
                    "UPDATE meta SET value = CASE key
                     WHEN 'revision' THEN CAST(value AS INTEGER) + 1
                     WHEN 'analysis_state' THEN 'stale'
                     WHEN 'updated_at' THEN unixepoch() END
                 WHERE key IN ('revision', 'analysis_state', 'updated_at')",
                    [],
                )?;
            }
            Ok(())
        },
    )
}

pub async fn run_external_scan(args: &ExternalExtractArgs) -> Result<ExternalExtractReport> {
    let force = match args.command {
        ExternalExtractCommand::Scan { force } => force,
        _ => return Err(anyhow!("run_external_scan requires a scan command")),
    };
    let root_arg = args
        .root
        .as_ref()
        .context("external scan requires a root path")?;
    let root = normalize_external_root(root_arg)?;
    let discovered_files = discover_external_files(&root, &args.ignore_files)?;
    let files_scanned = discovered_files.len() as u64;
    if force && args.db.exists() {
        let existing = FactsStore::open_read_only(&args.db)?;
        if let Some((found_schema, found_engine)) =
            julie_facts::schema::read_versions(existing.conn())?
        {
            if found_schema == 0 || !found_engine.starts_with("extractors=") {
                return Err(anyhow!(
                    "database {} does not contain a recognized Julie extraction store",
                    args.db.display()
                ));
            }
            if found_schema > FACTS_SCHEMA_VERSION {
                return Err(anyhow!(
                    "facts.sqlite schema {found_schema} is newer than this Julie build ({FACTS_SCHEMA_VERSION})"
                ));
            }
            if args.strict_schema
                && (found_schema != FACTS_SCHEMA_VERSION
                    || found_engine != julie_facts::version::SEMANTIC_INDEX_ENGINE_VERSION)
            {
                return Err(anyhow!(
                    "facts.sqlite version does not match this Julie build and strict schema mode is enabled"
                ));
            }
        }
    }
    let staged = force.then(|| StagedDatabase::new(&args.db)).transpose()?;
    let db_path = staged
        .as_ref()
        .map_or(args.db.as_path(), StagedDatabase::path);

    let mut store = open_facts_store(db_path, args.strict_schema)?;
    let metadata = ensure_external_extract_metadata_with_root_policy(
        &store,
        &root,
        args.workspace_id.as_deref(),
        force,
    )?;
    let workspace_id = metadata.workspace_id;
    let (files_to_extract, orphaned_files) = if force {
        (discovered_files, Vec::new())
    } else {
        filter_scan_delta(&store, &root, discovered_files)?
    };

    let extractor = RootExtractor { root: root.clone() };
    let mut changes = Vec::new();
    for file_path in &files_to_extract {
        changes.push(upsert_change(&root, file_path)?);
    }
    for path in &orphaned_files {
        changes.push(PathChange::Remove { path: path.clone() });
    }
    let applied = apply_external_changes(&mut store, &extractor, &changes)?;
    let changed = applied.new_blobs > 0 || applied.reused_blobs > 0 || applied.removed_paths > 0;
    if args.analyze {
        super::analysis::analyze(&store)?;
    }

    let report = success_report(
        args,
        if force {
            ExternalExtractStatus::Rebuilt
        } else if changed {
            ExternalExtractStatus::Scanned
        } else {
            ExternalExtractStatus::Unchanged
        },
        "scan",
        Some(root),
        Some(workspace_id),
        ReportCounts {
            files_scanned,
            files_updated: applied.paths_now.len() as u64,
            files_deleted: applied.removed_paths as u64,
            symbols_extracted: applied.symbols_extracted,
        },
        &store,
    )?;
    drop(store);
    if let Some(staged) = staged {
        publish_staged_database(staged.path(), &args.db)?;
    }
    Ok(report)
}

struct StagedDatabase {
    path: PathBuf,
}

impl StagedDatabase {
    fn new(destination: &Path) -> Result<Self> {
        let name = destination
            .file_name()
            .context("database path must include a file name")?
            .to_string_lossy();
        Ok(Self {
            path: destination.with_file_name(format!(".{name}.rebuild-{}.sqlite", Uuid::new_v4())),
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagedDatabase {
    fn drop(&mut self) {
        for path in [
            self.path.clone(),
            PathBuf::from(format!("{}-wal", self.path.display())),
            PathBuf::from(format!("{}-shm", self.path.display())),
        ] {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn publish_staged_database(staged: &Path, destination: &Path) -> Result<()> {
    publish_staged_database_with_timeout(staged, destination, Duration::from_secs(30))
}

pub(crate) fn publish_staged_database_with_timeout(
    staged: &Path,
    destination: &Path,
    timeout: Duration,
) -> Result<()> {
    let source = Connection::open(staged)
        .with_context(|| format!("failed to open staged database {}", staged.display()))?;
    let mut target = Connection::open(destination).with_context(|| {
        format!(
            "failed to open destination database {}",
            destination.display()
        )
    })?;
    source.busy_timeout(timeout)?;
    target.busy_timeout(timeout)?;
    let backup = Backup::new(&source, &mut target).with_context(|| {
        format!(
            "failed to start database replacement for {}",
            destination.display()
        )
    })?;
    let deadline = Instant::now() + timeout;
    loop {
        match backup.step(128).with_context(|| {
            format!(
                "failed to publish rebuilt database to {}",
                destination.display()
            )
        })? {
            StepResult::Done => return Ok(()),
            StepResult::More => {}
            StepResult::Busy | StepResult::Locked if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            StepResult::Busy | StepResult::Locked => {
                return Err(anyhow!(
                    "timed out replacing database {} while another connection held a SQLite lock",
                    destination.display()
                ));
            }
            unexpected => {
                return Err(anyhow!(
                    "unexpected SQLite backup state {unexpected:?} while replacing {}",
                    destination.display()
                ));
            }
        }
    }
}

pub async fn run_external_update(args: &ExternalExtractArgs) -> Result<ExternalExtractReport> {
    let file_arg = match &args.command {
        ExternalExtractCommand::Update { file } => file,
        _ => return Err(anyhow!("run_external_update requires an update command")),
    };
    let root_arg = args
        .root
        .as_ref()
        .context("external update requires a root path")?;
    let root = normalize_external_root(root_arg)?;
    let normalized = normalize_existing_external_file(&root, file_arg).with_context(|| {
        format!(
            "failed to update {}; if the file was deleted, run extract delete",
            file_arg.display()
        )
    })?;

    let mut store = open_facts_store(&args.db, args.strict_schema)?;
    let metadata = ensure_external_extract_metadata(&store, &root, args.workspace_id.as_deref())?;
    let workspace_id = metadata.workspace_id.clone();
    let extractor = RootExtractor { root: root.clone() };

    if !is_external_file_indexable(&root, &normalized.absolute, &args.ignore_files)? {
        let applied = apply_external_changes(
            &mut store,
            &extractor,
            &[PathChange::Remove {
                path: normalized.relative.clone(),
            }],
        )?;
        if args.analyze {
            super::analysis::analyze(&store)?;
        }
        return Ok(success_report(
            args,
            ExternalExtractStatus::Ignored,
            "update",
            Some(root),
            Some(workspace_id),
            ReportCounts {
                files_scanned: 1,
                files_updated: 0,
                files_deleted: applied.removed_paths as u64,
                symbols_extracted: 0,
            },
            &store,
        )?);
    }

    let bytes = std::fs::read(&normalized.absolute)
        .with_context(|| format!("failed to read {}", normalized.absolute.display()))?;
    let current_hash = blake3::hash(&bytes).to_hex().to_string();
    if path_blob_hash(&store, &normalized.relative)? == Some(current_hash) {
        if args.analyze {
            super::analysis::analyze(&store)?;
        }
        return Ok(success_report(
            args,
            ExternalExtractStatus::Unchanged,
            "update",
            Some(root),
            Some(workspace_id),
            ReportCounts {
                files_scanned: 1,
                files_updated: 0,
                files_deleted: 0,
                symbols_extracted: 0,
            },
            &store,
        )?);
    }

    let language = detect_language_for_indexing(&normalized.absolute);
    let applied = apply_external_changes(
        &mut store,
        &extractor,
        &[PathChange::Upsert {
            path: normalized.relative,
            bytes,
            language,
        }],
    )?;
    if args.analyze {
        super::analysis::analyze(&store)?;
    }
    Ok(success_report(
        args,
        ExternalExtractStatus::Changed,
        "update",
        Some(root),
        Some(workspace_id),
        ReportCounts {
            files_scanned: 1,
            files_updated: applied.paths_now.len() as u64,
            files_deleted: 0,
            symbols_extracted: applied.symbols_extracted,
        },
        &store,
    )?)
}

pub async fn run_external_delete(args: &ExternalExtractArgs) -> Result<ExternalExtractReport> {
    let file_arg = match &args.command {
        ExternalExtractCommand::Delete { file } => file,
        _ => return Err(anyhow!("run_external_delete requires a delete command")),
    };
    let root_arg = args
        .root
        .as_ref()
        .context("external delete requires a root path")?;
    let root = normalize_external_root(root_arg)?;
    let normalized = normalize_deleted_external_file(&root, file_arg)?;
    let mut store = open_facts_store(&args.db, args.strict_schema)?;
    let metadata = ensure_external_extract_metadata(&store, &root, args.workspace_id.as_deref())?;
    let workspace_id = metadata.workspace_id.clone();
    let extractor = RootExtractor { root: root.clone() };
    let existed = path_blob_hash(&store, &normalized.relative)?.is_some();
    let applied = apply_external_changes(
        &mut store,
        &extractor,
        &[PathChange::Remove {
            path: normalized.relative,
        }],
    )?;
    if args.analyze {
        super::analysis::analyze(&store)?;
    }
    Ok(success_report(
        args,
        if existed {
            ExternalExtractStatus::Deleted
        } else {
            ExternalExtractStatus::NotFound
        },
        "delete",
        Some(root),
        Some(workspace_id),
        ReportCounts {
            files_scanned: 0,
            files_updated: 0,
            files_deleted: applied.removed_paths as u64,
            symbols_extracted: 0,
        },
        &store,
    )?)
}

pub async fn run_external_analyze(args: &ExternalExtractArgs) -> Result<ExternalExtractReport> {
    if !matches!(args.command, ExternalExtractCommand::Analyze) {
        return Err(anyhow!("run_external_analyze requires an analyze command"));
    }
    let store = open_facts_store(&args.db, args.strict_schema)?;
    let metadata = load_external_extract_metadata(&store)?
        .context("external extract metadata is missing; run extract scan first")?;
    super::analysis::analyze(&store)?;
    Ok(success_report(
        args,
        ExternalExtractStatus::Analyzed,
        "analyze",
        None,
        Some(metadata.workspace_id),
        ReportCounts {
            files_scanned: 0,
            files_updated: 0,
            files_deleted: 0,
            symbols_extracted: 0,
        },
        &store,
    )?)
}

pub fn run_external_info(args: &ExternalExtractArgs) -> Result<ExternalExtractReport> {
    if !matches!(args.command, ExternalExtractCommand::Info) {
        return Err(anyhow!("run_external_info requires an info command"));
    }
    let info = crate::external_extract::read_external_extract_info(&args.db)?;
    Ok(ExternalExtractReport {
        status: ExternalExtractStatus::Unchanged,
        operation: "info".to_string(),
        workspace_id: info
            .metadata
            .as_ref()
            .map(|metadata| metadata.workspace_id.clone()),
        db: args.db.clone(),
        root: info
            .metadata
            .as_ref()
            .map(|metadata| PathBuf::from(&metadata.root_path)),
        julie_version: info
            .metadata
            .as_ref()
            .map(|metadata| metadata.julie_version.clone()),
        schema_version: info.schema_version,
        schema_state: Some(info.schema_state),
        extract_contract_version: info
            .metadata
            .as_ref()
            .map(|metadata| metadata.extract_contract_version),
        hash_algorithm: info
            .metadata
            .as_ref()
            .map(|metadata| metadata.hash_algorithm.clone()),
        revision: info.latest_revision,
        analyzed_revision: info
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.analyzed_revision),
        analysis_state: info
            .metadata
            .as_ref()
            .map(|metadata| metadata.analysis_state.clone()),
        missing_metadata_keys: info.missing_metadata_keys,
        files_scanned: 0,
        files_updated: 0,
        files_deleted: 0,
        symbols_extracted: 0,
        files_total: info.counts.files,
        symbols_total: info.counts.symbols,
        relationships_total: info.counts.relationships,
        identifiers_total: info.counts.identifiers,
        types_total: info.counts.types,
        type_arguments_total: info.counts.type_arguments,
        literals_total: info.counts.literals,
        errors: Vec::new(),
    })
}

struct ReportCounts {
    files_scanned: u64,
    files_updated: u64,
    files_deleted: u64,
    symbols_extracted: u64,
}

fn success_report(
    args: &ExternalExtractArgs,
    status: ExternalExtractStatus,
    operation: &str,
    root: Option<PathBuf>,
    workspace_id: Option<String>,
    counts: ReportCounts,
    store: &FactsStore,
) -> Result<ExternalExtractReport> {
    let info = super::info::read_ready_info(&args.db, store)?;
    Ok(ExternalExtractReport {
        status,
        operation: operation.to_string(),
        workspace_id,
        db: args.db.clone(),
        root,
        julie_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        schema_version: info.schema_version,
        schema_state: Some(ExternalInfoSchemaState::Current),
        extract_contract_version: Some(EXTRACT_CONTRACT_VERSION),
        hash_algorithm: Some(EXTRACT_HASH_ALGORITHM.to_string()),
        revision: info.latest_revision,
        analyzed_revision: info
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.analyzed_revision),
        analysis_state: info
            .metadata
            .as_ref()
            .map(|metadata| metadata.analysis_state.clone()),
        missing_metadata_keys: info.missing_metadata_keys,
        files_scanned: counts.files_scanned,
        files_updated: counts.files_updated,
        files_deleted: counts.files_deleted,
        symbols_extracted: counts.symbols_extracted,
        files_total: info.counts.files,
        symbols_total: info.counts.symbols,
        relationships_total: info.counts.relationships,
        identifiers_total: info.counts.identifiers,
        types_total: info.counts.types,
        type_arguments_total: info.counts.type_arguments,
        literals_total: info.counts.literals,
        errors: Vec::new(),
    })
}
