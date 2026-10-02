use super::http_api::Running;
use crate::service::client::{
    ConnectError, ServiceClient, connect_or_start, connect_or_start_within,
};
use crate::service::discovery::{self, ServiceRecord};
use julie_core::paths::RegistryPaths;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

#[tokio::test]
async fn connects_to_a_running_service_without_spawning() {
    let running = Running::start(None).await;
    let spawns = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&spawns);
    let client = connect_or_start(&running.paths, move || {
        s.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(client.token, running.token);
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    assert!(client.status().await.unwrap()["version"].is_string());
}

#[tokio::test]
async fn stale_record_is_removed_and_the_spawn_hook_runs_once() {
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = listener.local_addr().unwrap().port();
    discovery::write_record(
        &paths,
        &ServiceRecord {
            port: dead_port,
            token: "0".repeat(64),
            pid: 0,
            version: env!("CARGO_PKG_VERSION").into(),
            started_at: "0".into(),
        },
    )
    .unwrap();
    let spawns = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&spawns);
    let result = connect_or_start_within(
        &paths,
        move || {
            s.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        Duration::from_millis(200),
    )
    .await;
    assert!(matches!(
        result,
        Err(ConnectError::Unavailable(message))
            if message == "service did not start within 200 ms"
    ));
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    assert!(discovery::read_record(&paths).unwrap().is_none());
    listener.set_nonblocking(true).unwrap();
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[tokio::test]
async fn spawn_hook_that_writes_a_record_lets_the_client_connect() {
    let running = Running::start(None).await;
    let live = discovery::read_record(&running.paths).unwrap().unwrap();
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let target = paths.clone();
    let client = connect_or_start(&paths, move || discovery::write_record(&target, &live))
        .await
        .unwrap();
    assert_eq!(client.token, running.token);
}

#[tokio::test]
async fn waits_for_a_recorded_service_to_start_listening() {
    let running = Running::start(None).await;
    let live = discovery::read_record(&running.paths).unwrap().unwrap();
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let unavailable_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    discovery::write_record(
        &paths,
        &ServiceRecord {
            port: unavailable_port,
            ..live.clone()
        },
    )
    .unwrap();
    let replacement_paths = paths.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        discovery::write_record(&replacement_paths, &live).unwrap();
    });

    let client = connect_or_start_within(
        &paths,
        || panic!("spawn must not run"),
        Duration::from_secs(1),
    )
    .await
    .unwrap();
    assert_eq!(client.token, running.token);
}

#[tokio::test]
async fn connect_deadline_bounds_a_stalled_status_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    discovery::write_record(
        &paths,
        &ServiceRecord {
            port,
            token: "0".repeat(64),
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            started_at: "test".into(),
        },
    )
    .unwrap();
    let (accepted_tx, accepted_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        accepted_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });

    let result = tokio::time::timeout(
        Duration::from_millis(300),
        connect_or_start_within(
            &paths,
            || panic!("spawn must not run"),
            Duration::from_millis(50),
        ),
    )
    .await;
    let accepted = tokio::time::timeout(Duration::from_millis(50), accepted_rx).await;
    server.abort();

    assert!(result.is_ok(), "connection check exceeded its deadline");
    assert!(
        matches!(accepted, Ok(Ok(()))),
        "mock did not accept the status request"
    );
    assert!(matches!(result.unwrap(), Err(ConnectError::Unavailable(_))));
}

#[tokio::test(start_paused = true)]
async fn write_exempt_mcp_calls_outlive_the_default_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, accepted_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        accepted_tx.send(()).unwrap();
        release_rx.await.unwrap();
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await;
    });
    let client = ServiceClient::from_record(&ServiceRecord {
        port,
        token: "0".repeat(64),
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
        started_at: "test".into(),
    });
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "edit_file", "arguments": {"path": "a", "content": "b"}}
    })
    .to_string();
    let request = tokio::spawn(async move { client.post_mcp(body.as_bytes(), "tools/call").await });
    accepted_rx.await.unwrap();
    tokio::time::advance(Duration::from_secs(131)).await;
    tokio::task::yield_now().await;
    let still_waiting = !request.is_finished();
    let _ = release_tx.send(());
    let response = request.await.unwrap();
    server.await.unwrap();

    assert!(still_waiting, "write-exempt MCP call timed out");
    assert!(response.is_ok());
}

#[tokio::test]
async fn version_mismatch_is_reported_with_both_versions() {
    let running = Running::start(None).await;
    let mut record = discovery::read_record(&running.paths).unwrap().unwrap();
    record.version = "0.0.0-other".into();
    discovery::write_record(&running.paths, &record).unwrap();
    let err = connect_or_start(&running.paths, || Ok(()))
        .await
        .err()
        .unwrap();
    match err {
        ConnectError::VersionMismatch { service, client } => {
            assert_eq!(service, "0.0.0-other");
            assert_eq!(client, env!("CARGO_PKG_VERSION"));
        }
        other => panic!("expected mismatch, got {other:?}"),
    }
}

#[tokio::test]
async fn try_connect_keeps_the_record_while_its_pid_is_alive() {
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let dead_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let live_pid = std::process::id();
    discovery::write_record(
        &paths,
        &ServiceRecord {
            port: dead_port,
            token: "0".repeat(64),
            pid: live_pid,
            version: env!("CARGO_PKG_VERSION").into(),
            started_at: "0".into(),
        },
    )
    .unwrap();
    let result = connect_or_start_within(
        &paths,
        || panic!("spawn must not run"),
        Duration::from_millis(200),
    )
    .await;
    match result {
        Err(ConnectError::NotReady(pid)) => assert_eq!(pid, live_pid),
        Err(other) => panic!("expected not ready, got {other:?}"),
        Ok(_) => panic!("expected not ready, got a client"),
    }
    assert!(discovery::read_record(&paths).unwrap().is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn try_connect_removes_the_record_when_its_pid_is_dead() {
    let home = tempfile::tempdir().unwrap();
    let paths = RegistryPaths::with_home(home.path().to_path_buf());
    let dead_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut exited = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = exited.id();
    exited.wait().unwrap();
    discovery::write_record(
        &paths,
        &ServiceRecord {
            port: dead_port,
            token: "0".repeat(64),
            pid: dead_pid,
            version: env!("CARGO_PKG_VERSION").into(),
            started_at: "0".into(),
        },
    )
    .unwrap();
    let spawns = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&spawns);
    let started = Instant::now();
    let result = connect_or_start_within(
        &paths,
        move || {
            s.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        Duration::from_millis(200),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(matches!(result, Err(ConnectError::Unavailable(_))));
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    assert!(discovery::read_record(&paths).unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn pid_alive_reports_an_unreaped_exited_child_as_dead() {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    let exited = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT,
        )
    };
    let proc_entry_exists = std::path::Path::new(&format!("/proc/{pid}")).exists();
    let reported_alive = discovery::pid_alive(pid);
    child.wait().unwrap();
    assert_eq!(exited, 0);
    assert!(proc_entry_exists);
    assert!(!reported_alive);
}

#[cfg(target_os = "linux")]
#[test]
fn a_detached_service_child_is_reaped_after_it_exits() {
    let child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    crate::service::client::reap_in_background(child);
    let entry = std::path::PathBuf::from(format!("/proc/{pid}"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while entry.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!entry.exists());
}
