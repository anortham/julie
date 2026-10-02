use crate::watcher::{
    events::process_file_system_event,
    filtering::{build_gitignore_matcher, build_supported_extensions},
    queue::enqueue_file_change,
    types::{FileChangeEvent, FileChangeType},
};
use ignore::gitignore::Gitignore;
use notify::event::{AccessKind, CreateKind, ModifyKind, RenameMode};
use notify::{Event, EventKind};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;
use tokio::sync::Mutex;

async fn classify_rename(
    from: PathBuf,
    to: PathBuf,
    supported_extensions: &HashSet<String>,
    gitignore: &mut Gitignore,
    workspace_root: &Path,
) -> Vec<FileChangeEvent> {
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    process_event(
        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(from)
            .add_path(to),
        supported_extensions,
        gitignore,
        workspace_root,
        &queue,
        &Arc::new(AtomicBool::new(false)),
    )
    .await;
    queue.lock().await.iter().cloned().collect()
}

async fn process_event(
    event: Event,
    supported_extensions: &HashSet<String>,
    gitignore: &mut Gitignore,
    workspace_root: &Path,
    queue: &Arc<Mutex<VecDeque<FileChangeEvent>>>,
    needs_rescan: &Arc<AtomicBool>,
) {
    process_file_system_event(
        supported_extensions,
        gitignore,
        workspace_root,
        Arc::clone(queue),
        event,
        needs_rescan,
    )
    .await
    .unwrap();
}

fn file_change(path: &str, change_type: FileChangeType) -> FileChangeEvent {
    FileChangeEvent {
        path: PathBuf::from(path),
        change_type,
        timestamp: SystemTime::now(),
    }
}

fn renamed(from: &str, to: &str) -> FileChangeEvent {
    file_change(
        to,
        FileChangeType::Renamed {
            from: PathBuf::from(from),
            to: PathBuf::from(to),
        },
    )
}

#[tokio::test]
async fn rename_endpoint_relevance_determines_event_kind() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::create_dir_all(root.path().join("ignored")).unwrap();
    std::fs::write(root.path().join(".gitignore"), "ignored/\n").unwrap();
    std::fs::write(
        root.path().join("ignored/destination.rs"),
        "fn ignored() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("src/destination.rs"),
        "fn destination() {}\n",
    )
    .unwrap();

    let supported_extensions = build_supported_extensions();
    let mut gitignore = build_gitignore_matcher(root.path()).unwrap();

    let source = root.path().join("src/source.rs");
    let ignored_destination = root.path().join("ignored/destination.rs");
    let source_only = classify_rename(
        source.clone(),
        ignored_destination,
        &supported_extensions,
        &mut gitignore,
        root.path(),
    )
    .await;
    assert_eq!(source_only.len(), 1);
    assert_eq!(source_only[0].path, source);
    assert!(matches!(
        &source_only[0].change_type,
        FileChangeType::Deleted
    ));

    let source = root.path().join("src/source_with_destination.rs");
    let destination = root.path().join("src/destination.rs");
    let both = classify_rename(
        source.clone(),
        destination.clone(),
        &supported_extensions,
        &mut gitignore,
        root.path(),
    )
    .await;
    assert_eq!(both.len(), 1);
    assert!(matches!(
        &both[0].change_type,
        FileChangeType::Renamed { from, to } if from == &source && to == &destination
    ));

    let ignored_source = root.path().join("ignored/source.rs");
    let destination_only = classify_rename(
        ignored_source,
        destination.clone(),
        &supported_extensions,
        &mut gitignore,
        root.path(),
    )
    .await;
    assert_eq!(destination_only.len(), 1);
    assert_eq!(destination_only[0].path, destination);
    assert!(matches!(
        &destination_only[0].change_type,
        FileChangeType::Created
    ));
}

#[tokio::test]
async fn ignore_file_edits_refresh_rules_and_request_rescan() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(".gitignore"), "").unwrap();
    std::fs::write(root.path().join(".julieignore"), "").unwrap();
    let blocked = root.path().join("blocked");
    std::fs::create_dir_all(&blocked).unwrap();
    let blocked_file = blocked.join("file.rs");
    std::fs::write(&blocked_file, "fn blocked() {}\n").unwrap();

    let supported_extensions = build_supported_extensions();
    let mut gitignore = build_gitignore_matcher(root.path()).unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    let needs_rescan = Arc::new(AtomicBool::new(false));
    let gitignore_path = root.path().join(".gitignore");

    std::fs::write(&gitignore_path, "blocked/\n").unwrap();
    process_event(
        Event::new(EventKind::Modify(ModifyKind::Any)).add_path(gitignore_path.clone()),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    assert!(needs_rescan.load(std::sync::atomic::Ordering::Acquire));
    {
        let queued = queue.lock().await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].path, gitignore_path);
        assert!(matches!(&queued[0].change_type, FileChangeType::Modified));
    }
    needs_rescan.store(false, std::sync::atomic::Ordering::Release);

    process_event(
        Event::new(EventKind::Create(CreateKind::File)).add_path(blocked_file.clone()),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    {
        let queued = queue.lock().await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].path, gitignore_path);
    }

    std::fs::write(&gitignore_path, "").unwrap();
    process_event(
        Event::new(EventKind::Modify(ModifyKind::Any)).add_path(gitignore_path.clone()),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    assert!(needs_rescan.load(std::sync::atomic::Ordering::Acquire));
    needs_rescan.store(false, std::sync::atomic::Ordering::Release);

    process_event(
        Event::new(EventKind::Create(CreateKind::File)).add_path(blocked_file.clone()),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    assert!(
        queue
            .lock()
            .await
            .iter()
            .any(|event| event.path == blocked_file)
    );

    queue.lock().await.clear();
    let private_dir = root.path().join("private");
    std::fs::create_dir_all(&private_dir).unwrap();
    let private_file = private_dir.join("file.rs");
    std::fs::write(&private_file, "fn private_code() {}\n").unwrap();
    let julieignore_path = root.path().join(".julieignore");
    std::fs::write(&julieignore_path, "private/\n").unwrap();
    process_event(
        Event::new(EventKind::Modify(ModifyKind::Any)).add_path(julieignore_path),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    assert!(needs_rescan.load(std::sync::atomic::Ordering::Acquire));

    process_event(
        Event::new(EventKind::Create(CreateKind::File)).add_path(private_file),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    assert!(queue.lock().await.is_empty());
}

#[tokio::test]
async fn ignore_config_access_events_do_not_request_rescan() {
    let root = tempfile::tempdir().unwrap();
    let gitignore_path = root.path().join(".gitignore");
    let julieignore_path = root.path().join(".julieignore");
    std::fs::write(&gitignore_path, "").unwrap();
    std::fs::write(&julieignore_path, "").unwrap();

    let supported_extensions = build_supported_extensions();
    let mut gitignore = build_gitignore_matcher(root.path()).unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    let needs_rescan = Arc::new(AtomicBool::new(false));

    for path in [gitignore_path, julieignore_path] {
        process_event(
            Event::new(EventKind::Access(AccessKind::Read)).add_path(path),
            &supported_extensions,
            &mut gitignore,
            root.path(),
            &queue,
            &needs_rescan,
        )
        .await;
    }

    assert!(!needs_rescan.load(std::sync::atomic::Ordering::Acquire));
    assert!(queue.lock().await.is_empty());
}

#[tokio::test]
async fn nested_ignore_file_edits_refresh_rules() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("packages/core");
    let generated = nested.join("generated");
    std::fs::create_dir_all(&generated).unwrap();
    let nested_ignore = nested.join(".gitignore");
    std::fs::write(&nested_ignore, "").unwrap();
    let generated_file = generated.join("types.rs");
    std::fs::write(&generated_file, "fn generated() {}\n").unwrap();

    let supported_extensions = build_supported_extensions();
    let mut gitignore = build_gitignore_matcher(root.path()).unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    let needs_rescan = Arc::new(AtomicBool::new(false));

    std::fs::write(&nested_ignore, "generated/\n").unwrap();
    process_event(
        Event::new(EventKind::Modify(ModifyKind::Any)).add_path(nested_ignore.clone()),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    assert!(needs_rescan.load(std::sync::atomic::Ordering::Acquire));

    process_event(
        Event::new(EventKind::Create(CreateKind::File)).add_path(generated_file),
        &supported_extensions,
        &mut gitignore,
        root.path(),
        &queue,
        &needs_rescan,
    )
    .await;
    let queued = queue.lock().await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].path, nested_ignore);
}

#[test]
fn enqueue_rename_sequences_preserves_all_removed_paths() {
    let mut queue = VecDeque::new();
    enqueue_file_change(&mut queue, renamed("src/a.rs", "src/b.rs"));
    enqueue_file_change(&mut queue, file_change("src/b.rs", FileChangeType::Deleted));

    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].path, Path::new("src/a.rs"));
    assert!(matches!(&queue[0].change_type, FileChangeType::Deleted));
    assert_eq!(queue[1].path, Path::new("src/b.rs"));
    assert!(matches!(&queue[1].change_type, FileChangeType::Deleted));

    queue.clear();
    enqueue_file_change(&mut queue, renamed("src/a.rs", "src/b.rs"));
    enqueue_file_change(&mut queue, renamed("src/b.rs", "src/c.rs"));
    enqueue_file_change(&mut queue, file_change("src/c.rs", FileChangeType::Deleted));

    assert_eq!(queue.len(), 3);
    assert!(matches!(
        &queue[0].change_type,
        FileChangeType::Renamed { from, to }
            if from == Path::new("src/a.rs") && to == Path::new("src/b.rs")
    ));
    assert_eq!(queue[1].path, Path::new("src/b.rs"));
    assert!(matches!(&queue[1].change_type, FileChangeType::Deleted));
    assert_eq!(queue[2].path, Path::new("src/c.rs"));
    assert!(matches!(&queue[2].change_type, FileChangeType::Deleted));

    queue.clear();
    enqueue_file_change(&mut queue, renamed("src/a.rs", "src/b.rs"));
    enqueue_file_change(&mut queue, renamed("src/c.rs", "src/b.rs"));

    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].path, Path::new("src/a.rs"));
    assert!(matches!(&queue[0].change_type, FileChangeType::Deleted));
    assert!(matches!(
        &queue[1].change_type,
        FileChangeType::Renamed { from, to }
            if from == Path::new("src/c.rs") && to == Path::new("src/b.rs")
    ));

    queue.clear();
    enqueue_file_change(&mut queue, renamed("src/a.rs", "src/b.rs"));
    enqueue_file_change(&mut queue, file_change("src/b.rs", FileChangeType::Created));

    assert_eq!(queue.len(), 1);
    assert!(matches!(
        &queue[0].change_type,
        FileChangeType::Renamed { from, to }
            if from == Path::new("src/a.rs") && to == Path::new("src/b.rs")
    ));
}
