use crate::registry::database::DaemonDatabase;
use crate::registry::workspace_registry_store::WorkspaceRegistryStore;
use crate::service::{ServiceApp, ServiceConfig, discovery};
use crate::tools::workspace::commands::registry::registry_store_for;
use julie_core::paths::RegistryPaths;
use std::time::Duration;

pub(crate) struct Running {
    pub paths: RegistryPaths,
    pub base: String,
    pub token: String,
    pub engine: std::sync::Arc<crate::request_engine::RequestEngine>,
    _home: tempfile::TempDir,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Running {
    pub(crate) async fn start(idle: Option<Duration>) -> Running {
        Running::start_in(tempfile::tempdir().unwrap(), idle).await
    }

    pub(crate) async fn start_in(home: tempfile::TempDir, idle: Option<Duration>) -> Running {
        let paths = RegistryPaths::with_home(home.path().to_path_buf());
        let app = ServiceApp::new(ServiceConfig {
            idle,
            registry_paths: paths.clone(),
        })
        .unwrap();
        let engine = app.engine().clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(app.serve(listener));
        let record = wait_for_record(&paths).await;
        assert_eq!(record.port, port);
        Running {
            paths,
            base: format!("http://127.0.0.1:{port}"),
            token: record.token,
            engine,
            _home: home,
            task,
        }
    }

    async fn start_with_request_timeout(timeout: Duration) -> Running {
        let home = tempfile::tempdir().unwrap();
        let paths = RegistryPaths::with_home(home.path().to_path_buf());
        let app = ServiceApp::new(ServiceConfig {
            idle: None,
            registry_paths: paths.clone(),
        })
        .unwrap();
        let mut state = app.state().clone();
        state.request_timeout = timeout;
        let engine = state.engine.clone();
        let token = state.token.to_string();
        let router = crate::service::http::router(
            state.clone(),
            crate::dashboard::dashboard_router(&paths).unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = state.shutdown.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .map_err(anyhow::Error::from)
        });
        Running {
            paths,
            base: format!("http://127.0.0.1:{port}"),
            token,
            engine,
            _home: home,
            task,
        }
    }
    pub(crate) fn client(&self) -> reqwest::Client {
        reqwest::Client::new()
    }
    pub(crate) fn engine(&self) -> &std::sync::Arc<crate::request_engine::RequestEngine> {
        &self.engine
    }
    pub(crate) async fn api(&self, tool: &str, params: serde_json::Value) -> reqwest::Response {
        self.client()
            .post(format!("{}/api/{}", self.base, tool))
            .bearer_auth(&self.token)
            .json(&params)
            .send()
            .await
            .unwrap()
    }
    pub(crate) async fn status(&self) -> serde_json::Value {
        self.client()
            .get(format!("{}/status", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    pub(crate) async fn finished(self) -> anyhow::Result<()> {
        self.task.await.unwrap()
    }
}

pub(crate) async fn wait_for_record(paths: &RegistryPaths) -> discovery::ServiceRecord {
    for _ in 0..100 {
        if let Ok(Some(r)) = discovery::read_record(paths) {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("service.json not written");
}

#[tokio::test]
async fn service_json_names_the_bound_port_and_a_64_hex_token() {
    let running = Running::start(None).await;
    assert_eq!(running.token.len(), 64);
    assert!(running.token.chars().all(|c| c.is_ascii_hexdigit()));
    let record = discovery::read_record(&running.paths).unwrap().unwrap();
    assert_eq!(record.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(record.pid, std::process::id());
}

#[cfg(unix)]
#[tokio::test]
async fn service_json_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let running = Running::start(None).await;
    let mode = std::fs::metadata(running.paths.service_json())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn status_without_token_is_401() {
    let running = Running::start(None).await;
    let res = running
        .client()
        .get(format!("{}/status", running.base))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    assert_eq!(res.text().await.unwrap(), r#"{"error":"unauthorized"}"#);
}

#[tokio::test]
async fn status_with_header_or_query_token_reports_version_and_uptime() {
    let running = Running::start(None).await;
    let by_header = running
        .client()
        .get(format!("{}/status", running.base))
        .bearer_auth(&running.token)
        .send()
        .await
        .unwrap();
    assert_eq!(by_header.status(), 200);
    let body: serde_json::Value = by_header.json().await.unwrap();
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert!(body["uptime_seconds"].is_number());
    assert_eq!(body["loaded_runtime_count"], 0);
    assert!(body["requests"].is_array());
    assert_eq!(body["embedding_child"]["state"], "absent");
    let by_query = running
        .client()
        .get(format!("{}/status?token={}", running.base, running.token))
        .send()
        .await
        .unwrap();
    assert_eq!(by_query.status(), 200);
}

#[tokio::test]
async fn api_workspace_list_returns_a_tool_reply_envelope() {
    let running = Running::start(None).await;
    let res = running
        .client()
        .post(format!("{}/api/manage_workspace", running.base))
        .bearer_auth(&running.token)
        .json(&serde_json::json!({"operation": "list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["tool"], "manage_workspace");
    assert_eq!(body["schema_version"], 1);
    assert!(body["result"].is_object());
}

#[tokio::test]
async fn api_tool_request_enforces_an_expired_cli_deadline_before_runtime_acquisition() {
    let running = Running::start(None).await;
    let res = running
        .client()
        .post(format!("{}/api/manage_workspace", running.base))
        .bearer_auth(&running.token)
        .header("X-Julie-Request-Envelope", "1")
        .header("X-Julie-Request-Timeout-Ms", "0")
        .json(&serde_json::json!({
            "name": "manage_workspace",
            "arguments": { "operation": "list" },
            "semantics": "off"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), reqwest::StatusCode::BAD_REQUEST);
    let failure: serde_json::Value = res.json().await.unwrap();
    assert_eq!(failure["code"], "DEADLINE_EXCEEDED");
    assert_eq!(running.engine().runtimes.loaded_runtime_count().await, 0);
}

#[tokio::test]
async fn api_tool_request_rejects_a_name_that_does_not_match_its_route() {
    let running = Running::start(None).await;
    let res = running
        .client()
        .post(format!("{}/api/manage_workspace", running.base))
        .bearer_auth(&running.token)
        .header("X-Julie-Request-Envelope", "1")
        .json(&serde_json::json!({
            "name": "fast_search",
            "arguments": { "query": "route mismatch" },
            "semantics": "off"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), reqwest::StatusCode::BAD_REQUEST);
    let failure: serde_json::Value = res.json().await.unwrap();
    assert_eq!(failure["code"], "INVALID_ARGUMENTS");
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .contains("does not match API route")
    );
    assert_eq!(running.engine().runtimes.loaded_runtime_count().await, 0);
}

#[tokio::test]
async fn api_default_deadline_does_not_abort_a_gated_index_write() {
    let running = Running::start_with_request_timeout(Duration::from_millis(1)).await;
    let root_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path().canonicalize().unwrap();
    std::fs::write(root.join(".git"), "gitdir: nowhere\n").unwrap();
    std::fs::write(root.join("main.rs"), "pub fn deadline_probe() {}\n").unwrap();
    let workspace_id =
        crate::workspace::registry::generate_workspace_id(&root.to_string_lossy()).unwrap();
    let gate = julie_core::workspace::mutation_gate::acquire_gate(&workspace_id).await;
    let client = running.client();
    let url = format!("{}/api/manage_workspace", running.base);
    let token = running.token.clone();
    let path = root.to_string_lossy().into_owned();
    let mut request = tokio::spawn(async move {
        client
            .post(url)
            .bearer_auth(token)
            .header("X-Julie-Request-Envelope", "1")
            .json(&serde_json::json!({
                "name": "manage_workspace",
                "arguments": { "operation": "index", "path": path },
                "semantics": "off"
            }))
            .send()
            .await
            .unwrap()
    });

    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut request)
            .await
            .is_err()
    );
    drop(gate);
    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let reply: serde_json::Value = response.json().await.unwrap();
    assert_eq!(reply["tool"], "manage_workspace");
    running
        .client()
        .post(format!("{}/shutdown", running.base))
        .bearer_auth(&running.token)
        .send()
        .await
        .unwrap();
    running.finished().await.unwrap();
}

#[tokio::test]
async fn api_tool_request_accepts_payloads_over_two_mib() {
    let running = Running::start(None).await;
    let padding = "x".repeat(3 * 1024 * 1024);
    let response = running
        .client()
        .post(format!("{}/api/manage_workspace", running.base))
        .bearer_auth(&running.token)
        .header("X-Julie-Request-Envelope", "1")
        .json(&serde_json::json!({
            "name": "manage_workspace",
            "arguments": { "operation": "list", "padding": padding },
            "semantics": "off"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let reply: serde_json::Value = response.json().await.unwrap();
    assert_eq!(reply["tool"], "manage_workspace");
    running
        .client()
        .post(format!("{}/shutdown", running.base))
        .bearer_auth(&running.token)
        .send()
        .await
        .unwrap();
    running.finished().await.unwrap();
}

#[tokio::test]
async fn api_unknown_tool_returns_request_failure_as_400() {
    let running = Running::start(None).await;
    let res = running
        .client()
        .post(format!("{}/api/no_such_tool", running.base))
        .bearer_auth(&running.token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    let body: serde_json::Value = res.json().await.unwrap();
    assert!(body["code"].is_string());
    assert!(body["message"].is_string());
}

#[tokio::test]
async fn api_semantics_mode_reaches_request_readiness_and_required_failure() {
    let running = Running::start(None).await;
    let root_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path().join("semantic-api");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn api_probe() {}\n").unwrap();
    let indexed = running
        .api(
            "manage_workspace",
            serde_json::json!({ "operation": "index", "path": root }),
        )
        .await;
    assert_eq!(indexed.status(), reqwest::StatusCode::OK);

    let required = running
        .api(
            "get_context",
            serde_json::json!({
                "query": "api probe",
                "workspace": root,
                "semantics": "required"
            }),
        )
        .await;
    assert_eq!(required.status(), reqwest::StatusCode::BAD_REQUEST);
    let failure: serde_json::Value = required.json().await.unwrap();
    assert_eq!(failure["code"], "SEMANTICS_NOT_READY");

    let off = running
        .api(
            "fast_search",
            serde_json::json!({
                "query": "api_probe",
                "backend": "lexical",
                "workspace": root,
                "semantics": "off"
            }),
        )
        .await;
    assert_eq!(off.status(), reqwest::StatusCode::OK);
    let reply: serde_json::Value = off.json().await.unwrap();
    assert_eq!(reply["readiness"]["mode"], "off");
    assert_eq!(reply["readiness"]["status"], "disabled");

    let invalid = running
        .api(
            "fast_search",
            serde_json::json!({
                "query": "api_probe",
                "workspace": root,
                "semantics": "sometimes"
            }),
        )
        .await;
    assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);
    let failure: serde_json::Value = invalid.json().await.unwrap();
    assert_eq!(failure["code"], "INVALID_ARGUMENTS");

    let mut nullable = serde_json::json!({ "semantics": null })
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        crate::request_engine::types::take_semantic_mode(&mut nullable).unwrap(),
        crate::request_engine::SemanticMode::Auto
    );
}

#[tokio::test]
async fn status_lists_the_last_requests_newest_first() {
    let running = Running::start(None).await;
    for _ in 0..3 {
        running
            .client()
            .post(format!("{}/api/manage_workspace", running.base))
            .bearer_auth(&running.token)
            .json(&serde_json::json!({"operation": "list"}))
            .send()
            .await
            .unwrap();
    }
    let body: serde_json::Value = running
        .client()
        .get(format!("{}/status", running.base))
        .bearer_auth(&running.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let requests = body["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["tool"], "manage_workspace");
    assert!(requests[0]["latency_ms"].is_number());
    assert_eq!(requests[0]["outcome"], "ok");
}

#[tokio::test]
async fn status_carries_every_checkout() {
    let running = Running::start(None).await;
    let initial = running.status().await;
    assert_eq!(initial["loaded_runtime_count"], 0);
    assert_eq!(initial["loaded_watcher_count"], 0);
    assert_eq!(running.engine().runtimes.loaded_runtime_count().await, 1);
    let root_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path().canonicalize().unwrap();
    std::fs::write(root.join(".git"), "gitdir: nowhere\n").unwrap();
    std::fs::write(root.join("lib.rs"), "pub fn status_probe() {}\n").unwrap();
    let indexed = running
        .client()
        .post(format!("{}/api/manage_workspace", running.base))
        .bearer_auth(&running.token)
        .json(&serde_json::json!({"operation": "index", "path": root.to_string_lossy()}))
        .send()
        .await
        .unwrap();
    assert_eq!(indexed.status(), 200);

    let expected_id =
        crate::workspace::registry::generate_workspace_id(&root.to_string_lossy()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let body = loop {
        let body = running.status().await;
        let index_is_present = body["checkouts"].as_array().is_some_and(|checkouts| {
            checkouts.iter().any(|checkout| {
                checkout["workspace_id"] == expected_id && checkout["tantivy"] == "present"
            })
        });
        if index_is_present {
            break body;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("checkout Tantivy index did not become present: {body}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let checkouts = body["checkouts"].as_array().unwrap();
    assert_eq!(body["loaded_runtime_count"], 2);
    assert_eq!(body["loaded_watcher_count"], 1);
    let checkout = checkouts
        .iter()
        .find(|c| c["workspace_id"] == expected_id)
        .unwrap_or_else(|| panic!("checkout missing: {checkouts:?}"));
    assert_eq!(checkout["root"], root.to_string_lossy().as_ref());
    assert_eq!(checkout["root_exists"], true);
    assert_eq!(checkout["file_count"], 1);
    assert_eq!(checkout["symbol_count"], 1);
    assert_eq!(checkout["tantivy"], "present");
    assert!(checkout["facts_bytes"].as_u64().unwrap() > 0);
    assert_eq!(checkout["vector_count"], 0);
    assert!(checkout.get("vector_scan_millis").is_some());
    assert!(checkout["last_write_at"].is_string());
}

#[tokio::test]
async fn status_uses_the_live_checkout_after_another_runtime_indexes_it() {
    let running = Running::start(None).await;
    let root_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path().canonicalize().unwrap();
    std::fs::write(root.join(".git"), "gitdir: nowhere\n").unwrap();
    std::fs::write(root.join("before.rs"), "pub fn before_status_probe() {}\n").unwrap();
    let path = root.to_string_lossy().to_string();
    let expected_id = crate::workspace::registry::generate_workspace_id(&path).unwrap();

    let indexed = running
        .api(
            "manage_workspace",
            serde_json::json!({"operation": "index", "path": path}),
        )
        .await;
    assert_eq!(indexed.status(), 200);

    let initial = running.status().await;
    let initial_checkouts = initial["checkouts"].as_array().unwrap();
    let initial_checkout = initial_checkouts
        .iter()
        .find(|checkout| checkout["workspace_id"] == expected_id)
        .unwrap();
    assert_eq!(initial_checkout["file_count"], 1);
    assert_eq!(initial_checkout["symbol_count"], 1);

    std::fs::write(root.join("after.rs"), "pub fn after_status_probe() {}\n").unwrap();
    let indexed = running
        .api(
            "manage_workspace",
            serde_json::json!({"operation": "index", "path": root.to_string_lossy()}),
        )
        .await;
    assert_eq!(indexed.status(), 200);

    let updated = running.status().await;
    let updated_checkouts = updated["checkouts"].as_array().unwrap();
    let updated_checkout = updated_checkouts
        .iter()
        .find(|checkout| checkout["workspace_id"] == expected_id)
        .unwrap();
    assert_eq!(updated_checkout["file_count"], 2);
    assert_eq!(updated_checkout["symbol_count"], 2);
    assert_eq!(updated_checkout["watcher"], "running");

    std::fs::write(root.join("copy.rs"), "pub fn before_status_probe() {}\n").unwrap();
    let indexed = running
        .api(
            "manage_workspace",
            serde_json::json!({"operation": "index", "path": root.to_string_lossy()}),
        )
        .await;
    assert_eq!(indexed.status(), 200);

    running
        .engine()
        .runtimes
        .set_retirement_policy(0, std::time::Duration::ZERO);
    running
        .engine()
        .runtimes
        .retire_idle_runtimes(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;

    let cold = running.status().await;
    assert_eq!(cold["loaded_runtime_count"], 1);
    assert_eq!(cold["loaded_watcher_count"], 0);
    assert_eq!(running.engine().runtimes.loaded_runtime_count().await, 1);
    let cold_checkouts = cold["checkouts"].as_array().unwrap();
    let cold_checkout = cold_checkouts
        .iter()
        .find(|checkout| checkout["workspace_id"] == expected_id)
        .unwrap();
    assert_eq!(cold_checkout["file_count"], 3);
    assert_eq!(cold_checkout["symbol_count"], 3);
    assert_eq!(cold_checkout["watcher"], "stopped");
}

#[tokio::test]
async fn idle_exit_removes_service_json() {
    let running = Running::start(Some(Duration::from_millis(300))).await;
    let paths = running.paths.clone();
    tokio::time::timeout(Duration::from_secs(5), running.finished())
        .await
        .expect("service did not exit when idle")
        .unwrap();
    assert!(discovery::read_record(&paths).unwrap().is_none());
}

#[tokio::test]
async fn status_reports_a_service_log_under_the_julie_home() {
    let running = Running::start(None).await;
    running
        .api("manage_workspace", serde_json::json!({"operation": "list"}))
        .await;
    let body = running.status().await;
    let log = body["log"].as_str().expect("status has no log path");
    let expected_prefix = running
        .paths
        .logs_dir()
        .join("julie-service.log.")
        .to_string_lossy()
        .into_owned();
    assert!(log.starts_with(&expected_prefix), "{log}");
    let mut contents = String::new();
    for _ in 0..100 {
        contents = std::fs::read_to_string(log).unwrap_or_default();
        if contents.contains("Cleanup sweep finished at service start") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        contents.contains("tool_call: manage_workspace"),
        "{contents}"
    );
    assert!(
        contents.contains("Cleanup sweep finished at service start"),
        "{contents}"
    );
}

fn registry_store_at(paths: &RegistryPaths) -> WorkspaceRegistryStore {
    let db = std::sync::Arc::new(DaemonDatabase::open(&paths.registry_db()).unwrap());
    registry_store_for(&db).unwrap()
}

#[tokio::test]
async fn service_start_prunes_dead_registry_rows() {
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let live_root = tempfile::tempdir().unwrap();
    let dead_path = home.path().join("gone");

    let store = registry_store_at(&paths);
    store
        .upsert_workspace("dead_00000000", dead_path.to_str().unwrap(), "ready")
        .unwrap();
    store
        .upsert_workspace("live_00000000", live_root.path().to_str().unwrap(), "ready")
        .unwrap();
    std::fs::create_dir_all(store.index_dir_for("live_00000000")).unwrap();
    std::fs::create_dir_all(paths.indexes_dir().join("orphan_00000000")).unwrap();
    drop(store);

    let running = Running::start_in(home, None).await;

    let store = registry_store_at(&running.paths);
    let orphan_dir = running.paths.indexes_dir().join("orphan_00000000");
    let mut swept = false;
    for _ in 0..100 {
        if store.get_workspace("dead_00000000").unwrap().is_none() && !orphan_dir.exists() {
            swept = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(swept, "the start sweep left the dead row or the orphan dir");
    assert!(store.get_workspace("live_00000000").unwrap().is_some());
    assert!(running.paths.indexes_dir().join("live_00000000").is_dir());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_start_finishes_cleanup_before_publishing_discovery() {
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let store = registry_store_at(&paths);
    let orphan_dir = paths.indexes_dir().join("orphan_00000000");
    std::fs::create_dir_all(&orphan_dir).unwrap();
    drop(store);

    let lock = rusqlite::Connection::open(paths.registry_db()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let app = crate::service::ServiceApp::new(crate::service::ServiceConfig {
        idle: None,
        registry_paths: paths.clone(),
    })
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let task = tokio::spawn(app.serve(listener));

    tokio::time::timeout(Duration::from_secs(2), async {
        while orphan_dir.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    assert!(
        crate::service::discovery::read_record(&paths)
            .unwrap()
            .is_none()
    );

    drop(lock);
    wait_for_record(&paths).await;
    task.abort();
    let _ = task.await;
}
