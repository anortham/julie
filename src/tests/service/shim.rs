use super::http_api::Running;
use crate::service::client::{ServiceClient, connect_or_start};
use crate::service::discovery::{self, ServiceRecord};
use crate::service::shim::forward;
use julie_core::paths::RegistryPaths;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, Option<Value>) {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let read = stream.read(&mut buffer).await.unwrap();
        if read == 0 {
            panic!("connection closed before the request body was complete");
        }
        request.extend_from_slice(&buffer[..read]);
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&request[..end]);
            let path = headers
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap()
                .to_string();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + content_length {
                let body = (content_length > 0).then(|| {
                    serde_json::from_slice(&request[end + 4..end + 4 + content_length]).unwrap()
                });
                return (path, body);
            }
        }
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Value {
    read_http_request(stream).await.1.unwrap()
}

async fn wait_for_in_flight(running: &Running, expected: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if running.status().await["in_flight"].as_u64() == Some(expected as u64) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn wait_for_file_contents(path: &std::path::Path, expected: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if matches!(std::fs::read_to_string(path), Ok(contents) if contents == expected) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn client_for_port(port: u16) -> ServiceClient {
    ServiceClient::from_record(&ServiceRecord {
        port,
        token: "0".repeat(64),
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
        started_at: "test".into(),
    })
}

fn meta() -> Value {
    json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}})
}

#[tokio::test]
async fn shim_forwards_requests_and_drops_notifications() {
    let running = Running::start(None).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let input = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta": meta()}}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99,"_meta": meta()}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"manage_workspace","arguments":{"operation":"list"},"_meta": meta()}}),
    );
    let mut output = Vec::new();
    forward(
        &running.paths,
        &|| Ok(()),
        client,
        tokio::io::BufReader::new(input.as_bytes()),
        &mut output,
    )
    .await
    .unwrap();
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "one line per request, none for the notification"
    );
    let discovery = lines.iter().find(|line| line["id"] == 1).unwrap();
    assert!(discovery["result"]["supportedVersions"].is_array());
    let workspace = lines.iter().find(|line| line["id"] == 2).unwrap();
    assert_eq!(workspace["result"]["resultType"], "complete");
}

#[tokio::test]
async fn shim_result_equals_direct_http_result_for_the_same_call() {
    let running = Running::start(None).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let call = json!({"jsonrpc":"2.0","id":7,"method":"tools/list","params":{"_meta": meta()}});
    let direct: Value = client
        .post_mcp(call.to_string().as_bytes(), "tools/list")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut output = Vec::new();
    forward(
        &running.paths,
        &|| Ok(()),
        client,
        tokio::io::BufReader::new(format!("{call}\n").as_bytes()),
        &mut output,
    )
    .await
    .unwrap();
    let via_shim: Value =
        serde_json::from_str(String::from_utf8(output).unwrap().lines().next().unwrap()).unwrap();
    assert_eq!(direct["result"]["tools"], via_shim["result"]["tools"]);
}

#[tokio::test]
async fn shim_forwards_a_legacy_initialize_sequence_without_modern_metadata() {
    let running = Running::start(None).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let input = format!(
        "{}\n{}\n{}\n",
        json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"initialize",
            "params":{
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"legacy-test","version":"1"}
            }
        }),
        json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    );
    let mut output = Vec::new();
    forward(
        &running.paths,
        &|| Ok(()),
        client,
        tokio::io::BufReader::new(input.as_bytes()),
        &mut output,
    )
    .await
    .unwrap();

    let replies: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    assert!(replies[1]["result"]["tools"].is_array());
}

#[tokio::test]
async fn shim_rejects_non_object_tool_call_params_and_meta_and_keeps_serving() {
    let running = Running::start(None).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let input = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":"invalid"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"_meta":"invalid"}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":meta()}}),
    );
    let mut output = Vec::new();

    forward(
        &running.paths,
        &|| Ok(()),
        client,
        tokio::io::BufReader::new(input.as_bytes()),
        &mut output,
    )
    .await
    .unwrap();

    let mut replies: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    replies.sort_by_key(|reply| reply["id"].as_u64());
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["id"], 1);
    assert!(replies[0]["error"].is_object());
    assert_eq!(replies[1]["id"], 2);
    assert!(replies[1]["error"].is_object());
    assert_eq!(replies[2]["id"], 3);
    assert!(replies[2]["result"]["tools"].is_array());
}

#[tokio::test]
async fn shim_does_not_infer_a_workspace_for_tool_calls() {
    let running = Running::start(None).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let call = json!({
        "jsonrpc":"2.0",
        "id":8,
        "method":"tools/call",
        "params":{
            "name":"fast_search",
            "arguments":{"query":"probe","semantics":"off"},
            "_meta":meta()
        }
    });
    let mut output = Vec::new();
    forward(
        &running.paths,
        &|| Ok(()),
        client,
        tokio::io::BufReader::new(format!("{call}\n").as_bytes()),
        &mut output,
    )
    .await
    .unwrap();

    let reply: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        reply["error"]["data"]["code"], "WORKSPACE_REQUIRED",
        "unexpected MCP response: {reply}"
    );
    assert!(
        std::fs::read_dir(running.paths.julie_home().join("indexes"))
            .map(|entries| entries.count() == 0)
            .unwrap_or(true)
    );
}

#[tokio::test]
async fn shim_rejects_relative_manage_workspace_paths() {
    let running = Running::start(None).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let call = json!({
        "jsonrpc":"2.0",
        "id":10,
        "method":"tools/call",
        "params":{
            "name":"manage_workspace",
            "arguments":{"operation":"open","path":"."},
            "_meta":meta()
        }
    });
    let mut output = Vec::new();
    forward(
        &running.paths,
        &|| Ok(()),
        client,
        tokio::io::BufReader::new(format!("{call}\n").as_bytes()),
        &mut output,
    )
    .await
    .unwrap();

    let reply: Value = serde_json::from_slice(&output).unwrap();
    assert!(reply["error"].is_object());
    assert!(
        std::fs::read_dir(running.paths.julie_home().join("indexes"))
            .map(|entries| entries.count() == 0)
            .unwrap_or(true)
    );
}

#[tokio::test]
async fn shim_reconnects_when_the_service_goes_away_mid_session() {
    let running = Running::start(None).await;
    let paths = running.paths.clone();
    let first = connect_or_start(&paths, || Ok(())).await.unwrap();
    first.post_shutdown().await.unwrap();
    running.finished().await.unwrap();
    assert!(
        crate::service::discovery::read_record(&paths)
            .unwrap()
            .is_none()
    );

    let respawn_paths = paths.clone();
    let spawn = move || {
        let paths = respawn_paths.clone();
        tokio::spawn(async move {
            let app = crate::service::ServiceApp::new(crate::service::ServiceConfig {
                idle: None,
                registry_paths: paths,
            })
            .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            app.serve(listener).await.unwrap();
        });
        Ok(())
    };
    let call = json!({"jsonrpc":"2.0","id":9,"method":"tools/list","params":{"_meta": meta()}});
    let mut output = Vec::new();
    forward(
        &paths,
        &spawn,
        first,
        tokio::io::BufReader::new(format!("{call}\n").as_bytes()),
        &mut output,
    )
    .await
    .unwrap();
    let reply: Value =
        serde_json::from_str(String::from_utf8(output).unwrap().lines().next().unwrap()).unwrap();
    assert_eq!(reply["id"], 9);
    assert!(reply["result"]["tools"].is_array(), "got {reply}");
}

#[tokio::test]
async fn shim_does_not_retry_ambiguous_transport_failures() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request["id"], 1);
    });
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawn_count = Arc::clone(&spawns);
    let spawn = move || {
        spawn_count.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::other("unexpected retry"))
    };
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "edit_file", "arguments": {"path": "a", "content": "b"}, "_meta": meta()}
    });
    let input = format!("{call}\nnot-json\n");
    let mut output = Vec::new();
    let result = forward(
        &paths,
        &spawn,
        client_for_port(port),
        tokio::io::BufReader::new(input.as_bytes()),
        &mut output,
    )
    .await;
    server.await.unwrap();

    assert!(result.is_ok());
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    let transport_error = lines.iter().find(|line| line["id"] == 1).unwrap();
    assert!(
        transport_error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outcome unknown")
    );
    assert!(lines.iter().any(|line| line["error"]["code"] == -32700));
}

#[tokio::test]
async fn shim_returns_correlated_errors_for_http_and_body_failures() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            match request["id"].as_u64().unwrap() {
                1 => {
                    let body = "<html>failed</html>";
                    let response = format!(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
                2 => {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{")
                        .await
                        .unwrap();
                }
                3 => {
                    let body = r#"{"jsonrpc":"2.0","id":3,"result":{"ok":true}}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
                _ => {
                    let body = r#"{"jsonrpc":"2.0","id":404,"error":{"code":-32602,"message":"other request","data":{"code":"WORKSPACE_REQUIRED"}}}"#;
                    let response = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            }
        }
    });
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let calls = (1..=4)
        .map(|id| {
            json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":{"_meta":meta()}})
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut output = Vec::new();
    let result = forward(
        &paths,
        &|| Err(std::io::Error::other("unexpected retry")),
        client_for_port(port),
        tokio::io::BufReader::new(format!("{calls}\n").as_bytes()),
        &mut output,
    )
    .await;
    if result.is_err() {
        server.abort();
    } else {
        server.await.unwrap();
    }

    assert!(result.is_ok(), "shim stopped after a response body failure");
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    let http_error = lines.iter().find(|line| line["id"] == 1).unwrap();
    assert!(
        http_error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("503")
    );
    let body_error = lines.iter().find(|line| line["id"] == 2).unwrap();
    assert!(body_error["error"].is_object());
    let success = lines.iter().find(|line| line["id"] == 3).unwrap();
    assert_eq!(success["result"]["ok"], true);
    let mismatched_error = lines.iter().find(|line| line["id"] == 4).unwrap();
    assert_eq!(mismatched_error["error"]["code"], -32000);
    assert!(mismatched_error["error"]["data"].is_null());
    assert!(
        mismatched_error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("HTTP 400")
    );
}

#[tokio::test]
async fn shim_reuses_the_reconnected_service_client_for_following_requests() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let status_requests = Arc::new(AtomicUsize::new(0));
    let status_count = Arc::clone(&status_requests);
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (path, request) = read_http_request(&mut socket).await;
            let body = match path.as_str() {
                "/status" => {
                    status_count.fetch_add(1, Ordering::SeqCst);
                    json!({"version": env!("CARGO_PKG_VERSION")}).to_string()
                }
                "/mcp" => {
                    let request = request.unwrap();
                    json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": {"tools": []}
                    })
                    .to_string()
                }
                other => panic!("unexpected request path {other}"),
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let record = ServiceRecord {
        port,
        token: "replacement-token".into(),
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
        started_at: "test".into(),
    };
    discovery::write_record(&paths, &record).unwrap();
    let unavailable = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stale_port = unavailable.local_addr().unwrap().port();
    drop(unavailable);
    let stale_client = ServiceClient::from_record(&ServiceRecord {
        port: stale_port,
        token: "stale-token".into(),
        ..record
    });
    let (mut input, shim_input) = tokio::io::duplex(8192);
    let (shim_output, output) = tokio::io::duplex(8192);
    let forward_paths = paths.clone();
    let forward_task = tokio::spawn(async move {
        let spawn = || Err(std::io::Error::other("unexpected service start"));
        forward(
            &forward_paths,
            &spawn,
            stale_client,
            tokio::io::BufReader::new(shim_input),
            shim_output,
        )
        .await
    });
    let mut output = tokio::io::BufReader::new(output);
    for id in [1, 2] {
        let call = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list",
            "params": {"_meta": meta()}
        });
        input
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            output.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        assert!(response["result"]["tools"].is_array());
    }
    drop(input);
    assert!(forward_task.await.unwrap().is_ok());
    server.abort();

    assert_eq!(status_requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shim_cancellation_keeps_reading_and_cancels_the_active_edit() {
    let workspace = tempfile::tempdir().unwrap();
    let workspace_root = workspace.path().canonicalize().unwrap();
    std::fs::create_dir_all(workspace_root.join(".git")).unwrap();
    let source_path = workspace_root.join("src.rs");
    let original = "pub fn marker() { before(); }\n";
    std::fs::write(&source_path, original).unwrap();
    let workspace_argument = workspace_root.to_string_lossy().into_owned();
    let running = Running::start(None).await;
    let warm_call = json!({
        "jsonrpc":"2.0",
        "id":1,
        "method":"tools/call",
        "params":{
            "name":"edit_file",
            "arguments":{
                "file_path":"src.rs",
                "old_text":"before();",
                "new_text":"warmed();",
                "workspace":workspace_argument,
                "dry_run":true
            },
            "_meta":meta()
        }
    });
    let mut warm_output = Vec::new();
    forward(
        &running.paths,
        &|| Ok(()),
        connect_or_start(&running.paths, || Ok(())).await.unwrap(),
        tokio::io::BufReader::new(format!("{warm_call}\n").as_bytes()),
        &mut warm_output,
    )
    .await
    .unwrap();
    let warm_reply: Value = serde_json::from_slice(&warm_output).unwrap();
    assert!(warm_reply["error"].is_null(), "got {warm_reply}");

    let lock_path = workspace_root
        .join(".julie")
        .join("locks")
        .join("source-edit.lock");
    let lock_key = lock_path.to_string_lossy().into_owned();
    let _gate = julie_core::workspace::mutation_gate::acquire_gate(&lock_key).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let (mut input, shim_input) = tokio::io::duplex(8192);
    let (shim_output, output) = tokio::io::duplex(8192);
    let paths = running.paths.clone();
    let forward_task = tokio::spawn(async move {
        let spawn = || Ok(());
        forward(
            &paths,
            &spawn,
            client,
            tokio::io::BufReader::new(shim_input),
            shim_output,
        )
        .await
    });
    let slow_call = json!({
        "jsonrpc":"2.0",
        "id":10,
        "method":"tools/call",
        "params":{
            "name":"edit_file",
            "arguments":{
                "file_path":"src.rs",
                "old_text":"before();",
                "new_text":"after();",
                "workspace":workspace_argument,
                "dry_run":false
            },
            "_meta":meta()
        }
    });
    input
        .write_all(format!("{slow_call}\n").as_bytes())
        .await
        .unwrap();
    wait_for_in_flight(&running, 1).await;
    let cancel = json!({
        "jsonrpc":"2.0",
        "method":"notifications/cancelled",
        "params":{"requestId":10,"_meta":meta()}
    });
    let fast_call = json!({
        "jsonrpc":"2.0",
        "id":11,
        "method":"tools/list",
        "params":{"_meta":meta()}
    });
    input
        .write_all(format!("{cancel}\n{fast_call}\n").as_bytes())
        .await
        .unwrap();
    drop(input);
    let mut output = tokio::io::BufReader::new(output);
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        output.read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 11, "got {reply}");
    assert!(reply["result"]["tools"].is_array(), "got {reply}");
    wait_for_in_flight(&running, 0).await;
    drop(_gate);
    assert_eq!(std::fs::read_to_string(source_path).unwrap(), original);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(3), forward_task)
            .await
            .unwrap()
            .unwrap()
            .is_ok()
    );
}

#[tokio::test]
async fn shim_keeps_activity_until_postcommit_publisher_finishes_after_disconnect() {
    let workspace = tempfile::tempdir().unwrap();
    let workspace_root = workspace.path().canonicalize().unwrap();
    std::fs::create_dir_all(workspace_root.join(".git")).unwrap();
    let source_path = workspace_root.join("src.rs");
    let original = "pub fn marker() { before(); }\n";
    let updated = "pub fn marker() { after(); }\n";
    std::fs::write(&source_path, original).unwrap();
    let workspace_argument = workspace_root.to_string_lossy().into_owned();
    let running = Running::start(None).await;
    let warm_call = json!({
        "jsonrpc":"2.0",
        "id":1,
        "method":"tools/call",
        "params":{
            "name":"edit_file",
            "arguments":{
                "file_path":"src.rs",
                "old_text":"before();",
                "new_text":"warmed();",
                "workspace":workspace_argument,
                "dry_run":true
            },
            "_meta":meta()
        }
    });
    let mut warm_output = Vec::new();
    forward(
        &running.paths,
        &|| Ok(()),
        connect_or_start(&running.paths, || Ok(())).await.unwrap(),
        tokio::io::BufReader::new(format!("{warm_call}\n").as_bytes()),
        &mut warm_output,
    )
    .await
    .unwrap();
    let warm_reply: Value = serde_json::from_slice(&warm_output).unwrap();
    assert!(warm_reply["error"].is_null(), "got {warm_reply}");
    wait_for_in_flight(&running, 0).await;

    let workspace_id = running.status().await["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|checkout| checkout["root"] == workspace_argument)
        .unwrap()["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let gate = julie_core::workspace::mutation_gate::acquire_gate(&workspace_id).await;
    let client = connect_or_start(&running.paths, || Ok(())).await.unwrap();
    let (mut input, shim_input) = tokio::io::duplex(8192);
    let (shim_output, output) = tokio::io::duplex(8192);
    let paths = running.paths.clone();
    let forward_task = tokio::spawn(async move {
        let spawn = || Ok(());
        forward(
            &paths,
            &spawn,
            client,
            tokio::io::BufReader::new(shim_input),
            shim_output,
        )
        .await
    });
    let slow_call = json!({
        "jsonrpc":"2.0",
        "id":20,
        "method":"tools/call",
        "params":{
            "name":"edit_file",
            "arguments":{
                "file_path":"src.rs",
                "old_text":"before();",
                "new_text":"after();",
                "workspace":workspace_argument,
                "dry_run":false
            },
            "_meta":meta()
        }
    });
    input
        .write_all(format!("{slow_call}\n").as_bytes())
        .await
        .unwrap();
    wait_for_file_contents(&source_path, updated).await;
    let cancel = json!({
        "jsonrpc":"2.0",
        "method":"notifications/cancelled",
        "params":{"requestId":20,"_meta":meta()}
    });
    let fast_call = json!({
        "jsonrpc":"2.0",
        "id":21,
        "method":"tools/list",
        "params":{"_meta":meta()}
    });
    input
        .write_all(format!("{cancel}\n{fast_call}\n").as_bytes())
        .await
        .unwrap();
    drop(input);
    let mut output = tokio::io::BufReader::new(output);
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        output.read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 21, "got {reply}");
    assert!(reply["result"]["tools"].is_array(), "got {reply}");
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(3), forward_task)
            .await
            .unwrap()
            .unwrap()
            .is_ok()
    );
    wait_for_in_flight(&running, 1).await;
    drop(gate);
    wait_for_in_flight(&running, 0).await;
    assert_eq!(std::fs::read_to_string(source_path).unwrap(), updated);
}

#[test]
fn shim_stamps_client_and_session_meta_on_tool_calls() {
    let mut stamp = crate::service::shim::ClientStamp::new("shim-1");
    let mut init = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"clientInfo":{"name":"grok","version":"1.0.25"}}});
    stamp.observe(&mut init);
    let mut call = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"fast_refs","arguments":{"symbol":"x"}}});
    stamp.observe(&mut call);
    assert_eq!(call["params"]["_meta"]["julie"]["client"], "grok/1.0.25");
    assert_eq!(call["params"]["_meta"]["julie"]["session"], "shim-1");
    assert!(init["params"].get("_meta").is_none());
}

#[tokio::test]
async fn shim_answers_with_an_error_and_keeps_serving_when_the_service_cannot_restart() {
    let running = Running::start(None).await;
    let paths = running.paths.clone();
    let first = connect_or_start(&paths, || Ok(())).await.unwrap();
    first.post_shutdown().await.unwrap();
    running.finished().await.unwrap();

    let spawn = || Err(std::io::Error::other("no service tonight"));
    let calls = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta": meta()}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta": meta()}}),
    );
    let mut output = Vec::new();
    forward(
        &paths,
        &spawn,
        first,
        tokio::io::BufReader::new(calls.as_bytes()),
        &mut output,
    )
    .await
    .unwrap();
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "one error reply per request, shim still alive"
    );
    let first = lines.iter().find(|line| line["id"] == 1).unwrap();
    assert!(
        first["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no service tonight"),
        "got {}",
        first
    );
    let second = lines.iter().find(|line| line["id"] == 2).unwrap();
    assert!(second["error"].is_object());
}
