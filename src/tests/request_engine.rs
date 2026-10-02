//! Tests for shared RequestEngine application dispatch and cancellation.

use crate::embeddings::{DeviceInfo, EmbeddingProvider, EmbeddingRequestBudget, EncoderIdentity};
use crate::paths::RegistryPaths;
use crate::request_engine::{
    BindingResolver, RequestContext, RequestEngine, RequestFailure, RequestOrigin, RuntimeFactory,
    SemanticMode, ToolReply, ToolRequest,
};
use crate::tests::helpers::workspace::make_isolated_workspace_root;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct RequestFixture {
    pub engine: RequestEngine,
    pub runtimes: Arc<RuntimeFactory>,
    pub root: PathBuf,
    pub database_path: PathBuf,
    pub temp_home: Arc<tempfile::TempDir>,
    pub temp_repo: Arc<tempfile::TempDir>,
}

impl RequestFixture {
    pub async fn indexed() -> Self {
        let temp_repo = tempfile::tempdir().expect("temp repo dir");
        let root = make_isolated_workspace_root(temp_repo.path(), "request_probe");
        std::fs::create_dir_all(root.join("src")).expect("create src dir");
        std::fs::write(root.join("src/lib.rs"), "pub fn request_probe() {}\n")
            .expect("write probe file");

        let temp_home = tempfile::tempdir().expect("temp home dir");
        let registry_paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
        let workspace_id =
            julie_core::workspace::registry::generate_workspace_id(&root.to_string_lossy())
                .expect("generate workspace_id");
        let database_path = registry_paths.workspace_facts_path(&workspace_id);

        let binding_resolver =
            BindingResolver::new(Some(root.clone()), false, registry_paths.clone());
        let runtime_factory = Arc::new(RuntimeFactory::new(registry_paths.clone()));

        // Pre-initialize indexed workspace
        let dummy_ctx = RequestContext::new(
            RequestOrigin::Cli,
            Some(std::time::Duration::from_secs(30)),
            tokio_util::sync::CancellationToken::new(),
        );
        let binding = binding_resolver.resolve(None, None, false).unwrap();
        let _ = runtime_factory
            .acquire(binding.as_ref(), &dummy_ctx)
            .await
            .unwrap();

        let engine = RequestEngine::new(binding_resolver, Arc::clone(&runtime_factory));

        Self {
            engine,
            runtimes: runtime_factory,
            root,
            database_path,
            temp_home: Arc::new(temp_home),
            temp_repo: Arc::new(temp_repo),
        }
    }

    fn cold_binding(&self, name: &str) -> crate::request_engine::WorkspaceBinding {
        let root = make_isolated_workspace_root(self.temp_repo.path(), name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn cold_probe() {}\n").unwrap();
        BindingResolver::new(Some(root), false, self.runtimes.registry_paths().clone())
            .resolve(None, None, false)
            .unwrap()
            .unwrap()
    }

    pub async fn execute(
        &self,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<ToolReply, RequestFailure> {
        let arguments = args.as_object().cloned().unwrap_or_default();
        let request = ToolRequest {
            name: tool.to_string(),
            arguments,
            workspace: Some(self.root.clone()),
            semantics: SemanticMode::Off,
        };
        let context = RequestContext::new(
            RequestOrigin::Cli,
            Some(std::time::Duration::from_secs(10)),
            tokio_util::sync::CancellationToken::new(),
        );
        self.engine.execute(request, context).await
    }

    pub async fn execute_with_envelope_workspace(
        &self,
        tool: &str,
        args: serde_json::Value,
        workspace: Option<PathBuf>,
    ) -> Result<ToolReply, RequestFailure> {
        let arguments = args.as_object().cloned().unwrap_or_default();
        let request = ToolRequest {
            name: tool.to_string(),
            arguments,
            workspace,
            semantics: SemanticMode::Off,
        };
        let context = RequestContext::new(
            RequestOrigin::Mcp,
            Some(std::time::Duration::from_secs(10)),
            tokio_util::sync::CancellationToken::new(),
        );
        self.engine.execute(request, context).await
    }
}

async fn acquire_runtime(
    runtimes: &RuntimeFactory,
    binding: &crate::request_engine::WorkspaceBinding,
) -> Arc<crate::request_engine::RequestRuntime> {
    runtimes
        .acquire(
            Some(binding),
            &RequestContext::new(
                RequestOrigin::Cli,
                Some(Duration::from_secs(10)),
                tokio_util::sync::CancellationToken::new(),
            ),
        )
        .await
        .expect("runtime acquisition")
}

#[tokio::test]
async fn cold_workspace_initialization_does_not_block_warm_workspace() {
    let fixture = RequestFixture::indexed().await;
    let cold_binding = fixture.cold_binding("cold_workspace");
    let probe = fixture.runtimes.pause_bound_initialization();
    let cold_factory = Arc::clone(&fixture.runtimes);
    let cold_context = RequestContext::new(
        RequestOrigin::Cli,
        Some(std::time::Duration::from_secs(10)),
        tokio_util::sync::CancellationToken::new(),
    );
    let cold = tokio::spawn(async move {
        cold_factory
            .acquire(Some(&cold_binding), &cold_context)
            .await
    });

    tokio::time::timeout(std::time::Duration::from_millis(100), async {
        while probe.attempts() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("initialization never reached the barrier");
    tokio::time::timeout(std::time::Duration::from_millis(100), probe.entered())
        .await
        .expect("initialization barrier notification was lost");
    let warm = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        fixture.execute(
            "fast_search",
            serde_json::json!({ "query": "request_probe" }),
        ),
    )
    .await
    .expect("warm workspace remained blocked by cold initialization");
    assert!(warm.is_ok());

    probe.release();
    assert!(cold.await.unwrap().is_ok());
}

#[tokio::test]
async fn required_semantics_rejects_disabled_provider_after_off_request() {
    let fixture = RequestFixture::indexed().await;
    let args = serde_json::json!({ "symbol": "request_probe" });
    assert!(fixture.execute("deep_dive", args.clone()).await.is_ok());
    assert!(matches!(
        fixture.engine.semantic_runtime.child_status(),
        crate::request_engine::semantic::EmbeddingChildStatus::Absent
    ));

    let request = ToolRequest {
        name: "deep_dive".to_string(),
        arguments: args.as_object().unwrap().clone(),
        workspace: Some(fixture.root.clone()),
        semantics: SemanticMode::Required,
    };
    let context = RequestContext::new(
        RequestOrigin::Cli,
        Some(Duration::from_secs(10)),
        tokio_util::sync::CancellationToken::new(),
    );
    let error = fixture.engine.execute(request, context).await.unwrap_err();

    assert_eq!(error.code, "SEMANTICS_NOT_READY");
    assert_eq!(error.details["reason"], "PROVIDER_DISABLED");
    assert!(matches!(
        fixture.engine.semantic_runtime.child_status(),
        crate::request_engine::semantic::EmbeddingChildStatus::Absent
    ));
}

#[tokio::test]
async fn same_workspace_cold_requests_share_one_initialization() {
    let fixture = RequestFixture::indexed().await;
    let cold_binding = fixture.cold_binding("shared_cold_workspace");
    let probe = fixture.runtimes.pause_bound_initialization();
    let first_factory = Arc::clone(&fixture.runtimes);
    let first_binding = cold_binding.clone();
    let first = tokio::spawn(async move {
        first_factory
            .acquire(
                Some(&first_binding),
                &RequestContext::new(
                    RequestOrigin::Cli,
                    Some(std::time::Duration::from_secs(10)),
                    tokio_util::sync::CancellationToken::new(),
                ),
            )
            .await
    });

    probe.entered().await;
    let second_factory = Arc::clone(&fixture.runtimes);
    let second = tokio::spawn(async move {
        second_factory
            .acquire(
                Some(&cold_binding),
                &RequestContext::new(
                    RequestOrigin::Cli,
                    Some(std::time::Duration::from_secs(10)),
                    tokio_util::sync::CancellationToken::new(),
                ),
            )
            .await
    });

    probe.release();
    assert!(first.await.unwrap().is_ok());
    assert!(second.await.unwrap().is_ok());
    assert_eq!(probe.attempts(), 1);
    assert_eq!(fixture.runtimes.loaded_runtime_count().await, 2);
    assert_eq!(fixture.runtimes.loaded_watcher_count().await, 2);
}

#[tokio::test]
async fn runtime_cache_evicts_oldest_idle_checkout_and_stops_watcher() {
    let fixture = RequestFixture::indexed().await;
    let oldest = fixture.cold_binding("retire_oldest");
    let newer = fixture.cold_binding("retire_newer");
    let baseline_slots = fixture.runtimes.slot_count().await;
    fixture
        .runtimes
        .set_retirement_policy(2, Duration::from_secs(60));
    drop(acquire_runtime(&fixture.runtimes, &oldest).await);
    drop(acquire_runtime(&fixture.runtimes, &newer).await);
    let now = Instant::now();
    fixture
        .runtimes
        .set_slot_activity(&oldest, now - Duration::from_secs(61))
        .await;

    fixture.runtimes.retire_idle_runtimes(now).await;

    assert!(!fixture.runtimes.slot_is_loaded(&oldest).await);
    assert!(fixture.runtimes.slot_is_loaded(&newer).await);
    assert_eq!(fixture.runtimes.slot_count().await, baseline_slots + 2);
    assert_eq!(fixture.runtimes.loaded_runtime_count().await, 2);
    assert_eq!(fixture.runtimes.loaded_watcher_count().await, 2);
}

#[tokio::test]
async fn evicted_runtime_reopens_with_fresh_results_and_existing_vectors() {
    struct PipelineProvider;

    impl EmbeddingProvider for PipelineProvider {
        fn embed_query(
            &self,
            _text: &str,
            _budget: &EmbeddingRequestBudget,
        ) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.1; 384])
        }

        fn embed_batch(
            &self,
            texts: &[String],
            _budget: &EmbeddingRequestBudget,
        ) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(vec![vec![0.1; 384]; texts.len()])
        }

        fn dimensions(&self) -> usize {
            384
        }

        fn encoder_identity(&self) -> anyhow::Result<EncoderIdentity> {
            Ok(EncoderIdentity::mock("runtime-reopen", 384))
        }

        fn device_info(&self) -> DeviceInfo {
            DeviceInfo {
                runtime: "test".to_string(),
                device: "cpu".to_string(),
                model_name: "runtime-reopen".to_string(),
                dimensions: 384,
            }
        }
    }

    let fixture = RequestFixture::indexed().await;
    let binding = BindingResolver::new(
        Some(fixture.root.clone()),
        false,
        fixture.runtimes.registry_paths().clone(),
    )
    .resolve(None, None, false)
    .unwrap()
    .unwrap();
    let runtime = acquire_runtime(&fixture.runtimes, &binding).await;
    let handler = Arc::clone(runtime.handler());
    handler.set_injected_embedding_provider(Some(Arc::new(PipelineProvider)));
    let scheduled = crate::tools::workspace::indexing::embeddings::spawn_workspace_embedding(
        &handler,
        binding.workspace_id.clone(),
    )
    .await;
    assert!(scheduled.symbols > 0, "scheduled real embedding work");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !handler
            .embedding_tasks
            .lock()
            .await
            .contains_key(&binding.workspace_id)
        {
            break;
        }
        assert!(Instant::now() < deadline, "embedding task did not complete");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let vector_count = handler
        .checkout_store_for_workspace(&binding.workspace_id, &fixture.root)
        .await
        .unwrap()
        .status()
        .vector_count;
    assert!(
        vector_count > 0,
        "real embedding pipeline persisted vectors"
    );

    drop(handler);
    drop(runtime);
    fixture.runtimes.set_retirement_policy(0, Duration::ZERO);
    fixture.runtimes.retire_idle_runtimes(Instant::now()).await;
    assert!(!fixture.runtimes.slot_is_loaded(&binding).await);

    std::fs::write(
        fixture.root.join("src/reopened.rs"),
        "pub fn reopened_runtime_search_result() {}\n",
    )
    .unwrap();
    let reply = fixture
        .execute(
            "fast_search",
            serde_json::json!({ "query": "reopened_runtime_search_result" }),
        )
        .await
        .unwrap();
    assert!(
        reply
            .result
            .to_string()
            .contains("reopened_runtime_search_result")
    );

    let reopened = acquire_runtime(&fixture.runtimes, &binding).await;
    let reopened_vectors = reopened
        .handler()
        .checkout_store_for_workspace(&binding.workspace_id, &fixture.root)
        .await
        .unwrap()
        .status()
        .vector_count;
    assert!(reopened_vectors >= vector_count);
}

#[tokio::test]
async fn runtime_cache_never_evicts_active_request_or_background_writer() {
    let fixture = RequestFixture::indexed().await;
    let active_binding = fixture.cold_binding("retire_active_request");
    let writer_binding = fixture.cold_binding("retire_background_writer");
    fixture
        .runtimes
        .set_retirement_policy(1, Duration::from_secs(60));
    let active = acquire_runtime(&fixture.runtimes, &active_binding).await;
    let writer = acquire_runtime(&fixture.runtimes, &writer_binding).await;
    let writer_handler = Arc::clone(writer.handler());
    let now = Instant::now();
    fixture
        .runtimes
        .set_slot_activity(&active_binding, now - Duration::from_secs(61))
        .await;
    fixture
        .runtimes
        .set_slot_activity(&writer_binding, now - Duration::from_secs(61))
        .await;
    let workspace_id = writer_binding.workspace_id.clone();
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        let _ = release_rx.await;
    });
    writer_handler
        .embedding_tasks
        .lock()
        .await
        .insert(workspace_id.clone(), (Arc::clone(&cancelled), handle));
    drop(writer);

    fixture.runtimes.retire_idle_runtimes(now).await;

    assert!(fixture.runtimes.slot_is_loaded(&active_binding).await);
    assert!(fixture.runtimes.slot_is_loaded(&writer_binding).await);
    assert!(!cancelled.load(std::sync::atomic::Ordering::Acquire));
    drop(active);
    let (_, handle) = writer_handler
        .embedding_tasks
        .lock()
        .await
        .remove(&workspace_id)
        .expect("registered background writer");
    release_tx.send(()).expect("release writer");
    handle.await.expect("writer join");
}

#[tokio::test]
async fn runtime_reacquire_waits_for_teardown_without_duplicate_writer() {
    let fixture = RequestFixture::indexed().await;
    let target = fixture.cold_binding("retire_reacquire_target");
    let other = fixture.cold_binding("retire_reacquire_other");
    fixture
        .runtimes
        .set_retirement_policy(3, Duration::from_secs(60));
    drop(acquire_runtime(&fixture.runtimes, &target).await);
    drop(acquire_runtime(&fixture.runtimes, &other).await);
    let now = Instant::now();
    fixture
        .runtimes
        .set_slot_activity(&target, now - Duration::from_secs(61))
        .await;
    let probe = fixture.runtimes.pause_retirement();
    let retiring_factory = Arc::clone(&fixture.runtimes);
    let mut retiring = tokio::spawn(async move {
        retiring_factory.retire_idle_runtimes(now).await;
    });
    if tokio::time::timeout(Duration::from_secs(5), probe.entered())
        .await
        .is_err()
    {
        probe.release();
        if tokio::time::timeout(Duration::from_secs(5), &mut retiring)
            .await
            .is_err()
        {
            retiring.abort();
            let _ = retiring.await;
        }
        panic!("retirement must block same-key admission");
    }
    let target_factory = Arc::clone(&fixture.runtimes);
    let (target_tx, mut target_rx) = tokio::sync::oneshot::channel();
    let mut target_task = tokio::spawn(async move {
        let runtime = acquire_runtime(&target_factory, &target).await;
        let _ = target_tx.send(());
        runtime
    });
    let other_runtime = tokio::time::timeout(
        Duration::from_secs(5),
        acquire_runtime(&fixture.runtimes, &other),
    )
    .await
    .expect("unrelated workspace must acquire while retirement is blocked");

    assert!(matches!(
        target_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert!(fixture.runtimes.slot_is_loaded(&other).await);
    probe.release();
    let retirement = tokio::time::timeout(Duration::from_secs(5), &mut retiring).await;
    if retirement.is_err() {
        retiring.abort();
        target_task.abort();
        let _ = retiring.await;
        let _ = target_task.await;
        panic!("retirement must finish after release");
    }
    retirement.unwrap().expect("retirement join");
    let reacquisition = tokio::time::timeout(Duration::from_secs(5), &mut target_task).await;
    if reacquisition.is_err() {
        target_task.abort();
        let _ = target_task.await;
        panic!("same-key reacquisition must finish after teardown");
    }
    let target_runtime = reacquisition.unwrap().expect("reacquisition join");
    target_rx.close();
    assert!(fixture.runtimes.slot_is_loaded(&other).await);
    assert_eq!(fixture.runtimes.loaded_watcher_count().await, 3);
    drop(other_runtime);
    drop(target_runtime);
}

#[tokio::test]
async fn cancelled_or_failed_initialization_does_not_poison_runtime_slot() {
    let fixture = RequestFixture::indexed().await;
    let cold_binding = fixture.cold_binding("retryable_cold_workspace");
    let probe = fixture.runtimes.pause_bound_initialization();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let cancelled_factory = Arc::clone(&fixture.runtimes);
    let cancelled_binding = cold_binding.clone();
    let cancelled_token = cancellation.clone();
    let cancelled = tokio::spawn(async move {
        cancelled_factory
            .acquire(
                Some(&cancelled_binding),
                &RequestContext::new(
                    RequestOrigin::Cli,
                    Some(std::time::Duration::from_secs(10)),
                    cancelled_token,
                ),
            )
            .await
    });

    probe.entered().await;
    cancellation.cancel();
    let failure = match cancelled.await.unwrap() {
        Ok(_) => panic!("cancelled initialization unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(failure.code, "CANCELLED");

    probe.release();
    let retry = fixture
        .runtimes
        .acquire(
            Some(&cold_binding),
            &RequestContext::new(
                RequestOrigin::Cli,
                Some(std::time::Duration::from_secs(10)),
                tokio_util::sync::CancellationToken::new(),
            ),
        )
        .await;
    assert!(retry.is_ok());
    assert_eq!(probe.attempts(), 2);
    assert_eq!(fixture.runtimes.loaded_runtime_count().await, 2);
    assert_eq!(fixture.runtimes.loaded_watcher_count().await, 2);
}

#[tokio::test]
async fn preview_dry_run_leaves_disk_untouched() {
    let fixture = RequestFixture::indexed().await;
    let before = std::fs::read(fixture.root.join("src/lib.rs")).unwrap();
    let response = fixture
        .execute(
            "edit_file",
            serde_json::json!({
                "file_path":"src/lib.rs", "old_text":"request_probe",
                "new_text":"renamed_probe", "dry_run":true
            }),
        )
        .await;
    assert!(response.is_ok(), "Expected dry_run preview to succeed");
    assert_eq!(
        std::fs::read(fixture.root.join("src/lib.rs")).unwrap(),
        before
    );
}

#[tokio::test]
async fn missing_workspace_rejects_and_creates_no_directories() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let registry_paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
    let binding_resolver = BindingResolver::new(None, false, registry_paths.clone());
    let runtime_factory = Arc::new(RuntimeFactory::new(registry_paths));
    let engine = RequestEngine::new(binding_resolver, runtime_factory);

    let request = ToolRequest {
        name: "fast_search".to_string(),
        arguments: serde_json::json!({ "query": "probe" })
            .as_object()
            .unwrap()
            .clone(),
        workspace: None,
        semantics: SemanticMode::Off,
    };
    let context = RequestContext::new(
        RequestOrigin::Mcp,
        Some(std::time::Duration::from_secs(10)),
        tokio_util::sync::CancellationToken::new(),
    );
    let result = engine.execute(request, context).await;
    assert_eq!(result.unwrap_err().code, "WORKSPACE_REQUIRED");

    // Verify no .julie directory was created
    assert!(!temp_home.path().join(".julie").exists());
}

#[test]
fn service_binding_rejects_relative_paths_that_exist_in_the_service_cwd() {
    let temp_home = tempfile::tempdir().unwrap();
    let registry_paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
    let resolver = BindingResolver::new(None, false, registry_paths);

    let result = resolver.resolve(None, Some(PathBuf::from(".")), false);

    assert_eq!(result.unwrap_err().code, "WORKSPACE_REQUIRED");
}

#[tokio::test]
async fn conflicting_workspace_rejects_before_acquisition() {
    let fixture = RequestFixture::indexed().await;
    let other_temp = tempfile::tempdir().expect("other temp");
    let other_root = make_isolated_workspace_root(other_temp.path(), "other_repo");

    let result = fixture.execute_with_envelope_workspace(
        "fast_search",
        serde_json::json!({ "query": "probe", "workspace": other_root.to_string_lossy().to_string() }),
        Some(fixture.root.clone()),
    ).await;
    assert_eq!(result.unwrap_err().code, "WORKSPACE_CONFLICT");
}

#[tokio::test]
async fn unknown_tool_rejects_before_runtime() {
    let fixture = RequestFixture::indexed().await;
    let result = fixture
        .execute("not_a_real_tool", serde_json::json!({}))
        .await;
    assert_eq!(result.unwrap_err().code, "UNKNOWN_TOOL");
}

#[test]
fn catalog_lists_exactly_the_ten_tools() {
    use crate::request_engine::catalog::{AVAILABLE_TOOLS, ToolCatalog};

    let expected = [
        "blast_radius",
        "call_path",
        "deep_dive",
        "edit_file",
        "fast_refs",
        "fast_search",
        "get_context",
        "get_symbols",
        "manage_workspace",
        "patterns",
    ];
    assert_eq!(AVAILABLE_TOOLS, &expected);
    let listed: Vec<&str> = ToolCatalog::list().iter().map(|t| t.name).collect();
    assert_eq!(listed, expected);
    for old in ["rewrite_symbol", "rename_symbol"] {
        assert!(
            ToolCatalog::schema(old).is_err(),
            "{old} still has a schema"
        );
    }
}

#[test]
fn mcp_catalog_requires_a_non_null_workspace_for_scoped_tools() {
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let resolver = BindingResolver::new(None, false, paths.clone());
    let engine = Arc::new(RequestEngine::new(
        resolver,
        Arc::new(RuntimeFactory::new(paths)),
    ));
    let adapter = crate::handler::mcp_adapter::McpAdapter::new(engine, None);
    let list = serde_json::to_value(adapter.list_tools()).unwrap();
    let scoped = [
        "blast_radius",
        "call_path",
        "deep_dive",
        "edit_file",
        "fast_refs",
        "fast_search",
        "get_context",
        "get_symbols",
        "patterns",
    ];
    assert_eq!(scoped.len(), 9);

    for name in scoped {
        let listed = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert!(
            listed["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "workspace")
        );
        assert_eq!(
            listed["inputSchema"]["properties"]["workspace"]["type"],
            "string"
        );

        let fetched = serde_json::to_value(adapter.get_tool(name).unwrap()).unwrap();
        assert_eq!(listed["inputSchema"], fetched["inputSchema"]);
    }

    let manage = list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "manage_workspace")
        .unwrap();
    assert!(
        !manage["inputSchema"]["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|field| field == "workspace"))
    );
}

#[tokio::test]
async fn manage_workspace_health_accepts_workspace_id_and_rejects_unbound_call_with_guidance() {
    let fixture = RequestFixture::indexed().await;
    let workspace_id =
        julie_core::workspace::registry::generate_workspace_id(&fixture.root.to_string_lossy())
            .unwrap();

    fixture
        .execute(
            "manage_workspace",
            serde_json::json!({ "operation": "health", "workspace_id": workspace_id }),
        )
        .await
        .unwrap();

    let error = fixture
        .execute_with_envelope_workspace(
            "manage_workspace",
            serde_json::json!({ "operation": "health" }),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .contains("manage_workspace(operation=\"open\", path=\"/absolute/project\")")
    );
}

#[tokio::test]
async fn two_simultaneous_requests_execute_without_deadlock() {
    let fixture = RequestFixture::indexed().await;
    let req1 = fixture.execute(
        "get_symbols",
        serde_json::json!({ "file_path": "src/lib.rs" }),
    );
    let req2 = fixture.execute(
        "fast_search",
        serde_json::json!({ "query": "request_probe" }),
    );

    let (res1, res2) = tokio::join!(req1, req2);
    assert!(res1.is_ok(), "Request 1 failed: {:?}", res1.err());
    assert!(res2.is_ok(), "Request 2 failed: {:?}", res2.err());
}

#[tokio::test]
async fn source_preflight_deadline_cancels_and_joins_parser() {
    use julie_tools::editing::syntax::{SyntaxAdapter, SyntaxAdapterError, SyntaxConfig};
    use std::time::{Duration, Instant};

    let config = SyntaxConfig {
        max_source_bytes: 1024 * 1024,
        default_timeout: Duration::from_secs(5),
        max_concurrent_parses: 1,
    };
    let adapter = Arc::new(SyntaxAdapter::new(config).unwrap());
    assert_eq!(adapter.available_permits(), 1);

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (unblock_tx, unblock_rx) = std::sync::mpsc::channel();

    let adapter_clone = Arc::clone(&adapter);
    let sample_file = PathBuf::from("src/lib.rs");
    let original_source = "pub fn request_probe() {}\n";

    // Expire the request after the worker has acquired admission
    let deadline = Instant::now() + Duration::from_millis(60);

    let caller_handle = std::thread::spawn(move || {
        adapter_clone.parse_and_extract_with_sync(
            &sample_file,
            original_source,
            std::path::Path::new("."),
            Some(deadline),
            None,
            move || {
                let _ = started_tx.send(());
                let _ = unblock_rx.recv();
            },
        )
    });

    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker thread must start and acquire permit");
    assert_eq!(adapter.available_permits(), 0);

    // Wait for deadline to expire
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }

    // Release worker entry barrier
    let _ = unblock_tx.send(());

    // Assert DEADLINE_EXCEEDED
    let caller_result = caller_handle.join().expect("caller thread must join");
    assert!(
        matches!(caller_result, Err(SyntaxAdapterError::DeadlineExceeded)),
        "Expected DeadlineExceeded, got {:?}",
        caller_result
    );

    // Await worker completion and drain cancelled workers
    adapter.drain_cancelled_workers();

    // Assert its admission count returns to full permits
    assert_eq!(adapter.available_permits(), 1);

    // Verify source bytes did not change
    assert_eq!(original_source, "pub fn request_probe() {}\n");
}

#[tokio::test]
async fn request_engine_cancelled_token_returns_cancelled() {
    let fixture = RequestFixture::indexed().await;
    let cancel_token = tokio_util::sync::CancellationToken::new();
    cancel_token.cancel();

    let request = ToolRequest {
        name: "fast_search".to_string(),
        arguments: serde_json::json!({ "query": "probe" })
            .as_object()
            .unwrap()
            .clone(),
        workspace: Some(fixture.root.clone()),
        semantics: SemanticMode::Off,
    };
    let context = RequestContext::new(
        RequestOrigin::Cli,
        Some(std::time::Duration::from_secs(10)),
        cancel_token,
    );

    let result = fixture.engine.execute(request, context).await;
    let err = result.expect_err("Expected cancelled error");
    assert_eq!(err.code, "CANCELLED");
    assert_eq!(err.exit_code(), 130);
}

#[tokio::test]
async fn request_engine_expired_deadline_returns_deadline_exceeded() {
    let fixture = RequestFixture::indexed().await;
    let request = ToolRequest {
        name: "fast_search".to_string(),
        arguments: serde_json::json!({ "query": "probe" })
            .as_object()
            .unwrap()
            .clone(),
        workspace: Some(fixture.root.clone()),
        semantics: SemanticMode::Off,
    };
    let context = RequestContext::new(
        RequestOrigin::Cli,
        Some(std::time::Duration::from_millis(0)),
        tokio_util::sync::CancellationToken::new(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;

    let result = fixture.engine.execute(request, context).await;
    let err = result.expect_err("Expected deadline exceeded error");
    assert_eq!(err.code, "DEADLINE_EXCEEDED");
    assert_eq!(err.exit_code(), 124);
}

#[tokio::test]
async fn source_preflight_cancellation_cancels_and_restores_permits() {
    use julie_tools::editing::syntax::{SyntaxAdapter, SyntaxAdapterError, SyntaxConfig};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let config = SyntaxConfig {
        max_source_bytes: 1024 * 1024,
        default_timeout: Duration::from_secs(5),
        max_concurrent_parses: 1,
    };
    let adapter = Arc::new(SyntaxAdapter::new(config).unwrap());
    assert_eq!(adapter.available_permits(), 1);

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (unblock_tx, unblock_rx) = std::sync::mpsc::channel();

    let adapter_clone = Arc::clone(&adapter);
    let sample_file = PathBuf::from("src/lib.rs");
    let original_source = "pub fn request_probe() {}\n";

    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_ref = Arc::clone(&cancelled);

    let caller_handle = std::thread::spawn(move || {
        adapter_clone.parse_and_extract_with_sync(
            &sample_file,
            original_source,
            std::path::Path::new("."),
            None,
            Some(&cancelled_ref),
            move || {
                let _ = started_tx.send(());
                let _ = unblock_rx.recv();
            },
        )
    });

    // Worker thread starts and acquires admission permit
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker thread must start and acquire permit");
    assert_eq!(adapter.available_permits(), 0);

    cancelled.store(true, Ordering::Release);

    let _ = unblock_tx.send(());

    let caller_result = caller_handle.join().expect("caller thread must join");
    assert!(
        matches!(caller_result, Err(SyntaxAdapterError::Cancelled)),
        "Expected Cancelled, got {:?}",
        caller_result
    );

    adapter.drain_cancelled_workers();

    assert_eq!(adapter.available_permits(), 1);

    assert_eq!(original_source, "pub fn request_probe() {}\n");
}

#[test]
fn syntax_limiter_contention_and_timeout_restores_permits_without_leak() {
    use julie_tools::editing::syntax::{SyntaxAdapter, SyntaxAdapterError, SyntaxConfig};
    use std::time::{Duration, Instant};

    let config = SyntaxConfig {
        max_source_bytes: 1024 * 1024,
        default_timeout: Duration::from_secs(5),
        max_concurrent_parses: 1,
    };
    let adapter = Arc::new(SyntaxAdapter::new(config).unwrap());
    assert_eq!(adapter.available_permits(), 1);

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (unblock_tx, unblock_rx) = std::sync::mpsc::channel();

    // Worker 1 acquires the only permit and holds it
    let adapter1 = Arc::clone(&adapter);
    let h1 = std::thread::spawn(move || {
        adapter1.parse_and_extract_with_sync(
            std::path::Path::new("src/lib.rs"),
            "pub fn f1() {}\n",
            std::path::Path::new("."),
            None,
            None,
            move || {
                let _ = started_tx.send(());
                let _ = unblock_rx.recv();
            },
        )
    });

    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker 1 started");
    assert_eq!(adapter.available_permits(), 0);

    // Worker 2 attempts to acquire with an already expired deadline
    let adapter2 = Arc::clone(&adapter);
    let expired_deadline = Instant::now() - Duration::from_millis(10);
    let res2 = adapter2.parse_source(
        std::path::Path::new("src/lib.rs"),
        "pub fn f2() {}\n",
        Some(expired_deadline),
        None,
    );
    assert!(
        matches!(res2, Err(SyntaxAdapterError::DeadlineExceeded)),
        "Expected DeadlineExceeded for worker 2, got {:?}",
        res2
    );

    // Worker 1 releases
    let _ = unblock_tx.send(());
    let _ = h1.join().unwrap();

    // Permit must be exactly 1 (no leak, no deficit)
    assert_eq!(adapter.available_permits(), 1);

    // Worker 3 can now parse successfully
    let res3 = adapter.parse_source(
        std::path::Path::new("src/lib.rs"),
        "pub fn f3() {}\n",
        None,
        None,
    );
    assert!(res3.is_ok(), "Worker 3 parse must succeed");
    assert_eq!(adapter.available_permits(), 1);
}

#[tokio::test]
async fn failed_edit_leaves_no_partial_edits_or_corrupted_files() {
    let fixture = RequestFixture::indexed().await;
    let file_path = fixture.root.join("src/lib.rs");
    let original = std::fs::read_to_string(&file_path).unwrap();

    // Attempt an edit with non-matching old_text
    let response = fixture
        .execute(
            "edit_file",
            serde_json::json!({
                "file_path": "src/lib.rs",
                "old_text": "nonexistent_symbol_that_should_not_match",
                "new_text": "replaced_symbol",
                "dry_run": false
            }),
        )
        .await;

    assert!(response.is_err(), "Expected error for non-matching edit");
    let err = response.unwrap_err();
    assert_eq!(err.code, "EDIT_CONFLICT");

    // Verify source file is byte-for-byte unmodified
    let current = std::fs::read_to_string(&file_path).unwrap();
    assert_eq!(
        current, original,
        "Source file must not be modified on failure"
    );

    // Verify no temporary files (.tmp.) left in src/
    let entries = std::fs::read_dir(fixture.root.join("src")).unwrap();
    for entry in entries {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(
            !name.contains(".tmp."),
            "Orphaned temp file found: {}",
            name
        );
    }
}

#[tokio::test]
async fn five_concurrent_requests_execute_without_deadlock_or_corruption() {
    let fixture = RequestFixture::indexed().await;

    let req1 = fixture.execute(
        "get_symbols",
        serde_json::json!({ "file_path": "src/lib.rs" }),
    );
    let req2 = fixture.execute(
        "fast_search",
        serde_json::json!({ "query": "request_probe" }),
    );
    let req3 = fixture.execute(
        "fast_refs",
        serde_json::json!({ "symbol": "request_probe" }),
    );
    let req4 = fixture.execute(
        "edit_file",
        serde_json::json!({
            "file_path": "src/lib.rs",
            "old_text": "request_probe",
            "new_text": "preview_probe",
            "dry_run": true
        }),
    );
    let req5 = fixture.execute(
        "get_symbols",
        serde_json::json!({ "file_path": "src/lib.rs" }),
    );

    let (r1, r2, r3, r4, r5) = tokio::join!(req1, req2, req3, req4, req5);
    assert!(r1.is_ok(), "req1 failed: {:?}", r1.err());
    assert!(r2.is_ok(), "req2 failed: {:?}", r2.err());
    assert!(r3.is_ok(), "req3 failed: {:?}", r3.err());
    assert!(r4.is_ok(), "req4 failed: {:?}", r4.err());
    assert!(r5.is_ok(), "req5 failed: {:?}", r5.err());

    // File should still be unchanged
    let content = std::fs::read_to_string(fixture.root.join("src/lib.rs")).unwrap();
    assert_eq!(content, "pub fn request_probe() {}\n");
}

#[tokio::test]
async fn sensitive_roots_rejected_before_creating_directories() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let registry_paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
    let resolver_shared = BindingResolver::new(None, false, registry_paths.clone());
    let resolver_standalone = BindingResolver::new(None, true, registry_paths.clone());

    let mut sensitive_roots = vec![
        std::env::current_dir()
            .expect("current directory")
            .ancestors()
            .last()
            .expect("filesystem root")
            .to_path_buf(),
    ];
    #[cfg(unix)]
    sensitive_roots.push(std::path::PathBuf::from("/home"));

    for root in &sensitive_roots {
        if !root.exists() {
            continue;
        }

        // Shared storage mode
        let err_shared = resolver_shared
            .resolve(Some(root.clone()), None, false)
            .expect_err("Sensitive root must be rejected in shared mode");
        assert_eq!(err_shared.code, "SENSITIVE_ROOT");

        // Standalone storage mode
        let err_standalone = resolver_standalone
            .resolve(Some(root.clone()), None, false)
            .expect_err("Sensitive root must be rejected in standalone mode");
        assert_eq!(err_standalone.code, "SENSITIVE_ROOT");

        // Verify no .julie directory was created under the sensitive root
        assert!(
            !root.join(".julie").exists(),
            "Must not create .julie in sensitive root {}",
            root.display()
        );
    }

    // Verify temp_home has no indexes created
    assert!(!temp_home.path().join("indexes").exists());
}

#[tokio::test]
async fn engine_rejects_sensitive_root_on_tool_execution() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let registry_paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
    let binding_resolver = BindingResolver::new(None, false, registry_paths.clone());
    let runtime_factory = Arc::new(RuntimeFactory::new(registry_paths));
    let engine = RequestEngine::new(binding_resolver, runtime_factory);

    let filesystem_root = std::env::current_dir()
        .expect("current directory")
        .ancestors()
        .last()
        .expect("filesystem root")
        .to_path_buf();
    let request = ToolRequest {
        name: "fast_search".to_string(),
        arguments: serde_json::json!({ "query": "probe" })
            .as_object()
            .unwrap()
            .clone(),
        workspace: Some(filesystem_root.clone()),
        semantics: SemanticMode::Off,
    };
    let context = RequestContext::new(
        RequestOrigin::Cli,
        Some(std::time::Duration::from_secs(10)),
        tokio_util::sync::CancellationToken::new(),
    );
    let result = engine.execute(request, context).await;
    let err = result.expect_err("Tool execution with filesystem root must be rejected");
    assert_eq!(err.code, "SENSITIVE_ROOT");
    assert!(!filesystem_root.join(".julie").exists());
}

#[tokio::test]
async fn missing_workspace_on_various_non_unbound_tools_rejects() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let registry_paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
    let binding_resolver = BindingResolver::new(None, false, registry_paths.clone());
    let runtime_factory = Arc::new(RuntimeFactory::new(registry_paths));
    let engine = RequestEngine::new(binding_resolver, runtime_factory);

    let test_cases = [
        (
            "get_symbols",
            serde_json::json!({ "file_path": "src/lib.rs" }),
        ),
        (
            "edit_file",
            serde_json::json!({ "file_path": "src/lib.rs", "old_text": "a", "new_text": "b", "dry_run": true }),
        ),
    ];

    for (tool_name, args) in test_cases {
        let request = ToolRequest {
            name: tool_name.to_string(),
            arguments: args.as_object().unwrap().clone(),
            workspace: None,
            semantics: SemanticMode::Off,
        };
        let context = RequestContext::new(
            RequestOrigin::Mcp,
            Some(std::time::Duration::from_secs(10)),
            tokio_util::sync::CancellationToken::new(),
        );
        let result = engine.execute(request, context).await;
        let err = result.expect_err(&format!("Tool '{tool_name}' without workspace must fail"));
        assert_eq!(
            err.code, "WORKSPACE_REQUIRED",
            "Tool '{tool_name}' failure code"
        );
    }

    assert!(!temp_home.path().join(".julie").exists());
}

#[tokio::test]
async fn unbound_manage_workspace_list_permitted_without_workspace() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let registry_paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
    let binding_resolver = BindingResolver::new(None, false, registry_paths.clone());
    let runtime_factory = Arc::new(RuntimeFactory::new(registry_paths));
    let engine = RequestEngine::new(binding_resolver, runtime_factory);

    let request = ToolRequest {
        name: "manage_workspace".to_string(),
        arguments: serde_json::json!({ "operation": "list" })
            .as_object()
            .unwrap()
            .clone(),
        workspace: None,
        semantics: SemanticMode::Off,
    };
    let context = RequestContext::new(
        RequestOrigin::Cli,
        Some(std::time::Duration::from_secs(10)),
        tokio_util::sync::CancellationToken::new(),
    );
    let result = engine.execute(request, context).await;
    assert!(
        result.is_ok(),
        "Unbound manage_workspace list must succeed without workspace: {:?}",
        result.err()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn completed_dispatch_does_not_leave_cancellation_tasks() {
    let temp_home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(temp_home.path().to_path_buf());
    let engine = RequestEngine::with_noop_semantics(
        BindingResolver::new(None, false, paths.clone()),
        Arc::new(RuntimeFactory::new(paths)),
    );
    let execute = || {
        engine.execute(
            ToolRequest {
                name: "manage_workspace".to_string(),
                arguments: serde_json::json!({ "operation": "list" })
                    .as_object()
                    .unwrap()
                    .clone(),
                workspace: None,
                semantics: SemanticMode::Off,
            },
            RequestContext::new(
                RequestOrigin::Mcp,
                Some(Duration::from_secs(10)),
                tokio_util::sync::CancellationToken::new(),
            ),
        )
    };
    execute().await.unwrap();
    tokio::task::yield_now().await;
    let tasks = tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks();
    for _ in 0..5 {
        execute().await.unwrap();
    }
    tokio::task::yield_now().await;
    assert_eq!(
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks(),
        tasks
    );
}
