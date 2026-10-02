use std::{sync::Arc, time::Instant};

use axum::{body::Body, http::Request};
use std::sync::RwLock;
use tower::ServiceExt;

use crate::{
    dashboard::state::DashboardState,
    dashboard::{DashboardConfig, create_router},
    registry::lifecycle::LifecyclePhase,
    tests::service::http_api,
};

fn dashboard_state() -> DashboardState {
    DashboardState::new(
        None,
        Arc::new(RwLock::new(LifecyclePhase::Ready)),
        Instant::now(),
        50,
    )
}

#[tokio::test]
async fn dashboard_security_contract() {
    let mut failures = Vec::new();

    if DashboardConfig::default().dev_mode {
        failures.push("default config enabled disk templates");
    }

    let temp = tempfile::tempdir().unwrap();
    let dashboard_dir = temp.path().join("dashboard");
    std::fs::create_dir_all(dashboard_dir.join("templates")).unwrap();
    std::fs::create_dir_all(dashboard_dir.join("static")).unwrap();
    std::fs::write(dashboard_dir.join("templates/page.html"), "safe").unwrap();
    std::fs::write(dashboard_dir.join("outside.txt"), "secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        dashboard_dir.join("outside.txt"),
        dashboard_dir.join("static/escaped.txt"),
    )
    .unwrap();
    let dashboard = create_router(
        dashboard_state(),
        DashboardConfig {
            dev_mode: true,
            dashboard_dir,
        },
    )
    .unwrap();
    let traversal = dashboard
        .clone()
        .oneshot(
            Request::builder()
                .uri("/static/%2e%2e%2foutside.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    if traversal.status() != axum::http::StatusCode::NOT_FOUND {
        failures.push("encoded static traversal was served");
    }
    #[cfg(unix)]
    {
        let symlink_escape = dashboard
            .oneshot(
                Request::builder()
                    .uri("/static/escaped.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if symlink_escape.status() != axum::http::StatusCode::NOT_FOUND {
            failures.push("static symlink escape was served");
        }
    }

    let running = http_api::Running::start(None).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let bootstrap = client
        .get(format!("{}/?token={}", running.base, running.token))
        .send()
        .await
        .unwrap();
    if bootstrap.status() != reqwest::StatusCode::SEE_OTHER
        || bootstrap
            .headers()
            .get(reqwest::header::LOCATION)
            .map(|value| value.as_bytes())
            != Some(b"/".as_slice())
    {
        failures.push("dashboard token bootstrap did not redirect to the clean URL");
    }
    let set_cookie = bootstrap
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok());
    if let Some(set_cookie) = set_cookie {
        if set_cookie.contains(&running.token)
            || !set_cookie.contains("HttpOnly")
            || !set_cookie.contains("SameSite=Strict")
            || !set_cookie.contains("Path=/")
        {
            failures.push("dashboard cookie was not scoped and protected");
        }
        let cookie = set_cookie.split(';').next().unwrap_or_default();
        let page = client
            .get(format!("{}/", running.base))
            .header(reqwest::header::COOKIE, cookie)
            .send()
            .await
            .unwrap();
        if page.status() != reqwest::StatusCode::OK {
            failures.push("dashboard cookie did not authorize dashboard HTML");
        }
        let asset = client
            .get(format!("{}/static/app.css", running.base))
            .header(reqwest::header::COOKIE, cookie)
            .send()
            .await
            .unwrap();
        if asset.status() != reqwest::StatusCode::OK {
            failures.push("dashboard cookie did not authorize static assets");
        }
        let search = client
            .post(format!("{}/search", running.base))
            .header(reqwest::header::COOKIE, cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body("query=test&search_target=definitions")
            .send()
            .await
            .unwrap();
        if search.status() != reqwest::StatusCode::OK {
            failures.push("dashboard cookie did not authorize read-only search");
        }
        let api_write = client
            .post(format!("{}/api/edit_file", running.base))
            .header(reqwest::header::COOKIE, cookie)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        if api_write.status() != reqwest::StatusCode::UNAUTHORIZED {
            failures.push("dashboard cookie authorized an API write");
        }
        let mcp = client
            .post(format!("{}/mcp", running.base))
            .header(reqwest::header::COOKIE, cookie)
            .body("{}")
            .send()
            .await
            .unwrap();
        if mcp.status() != reqwest::StatusCode::UNAUTHORIZED {
            failures.push("dashboard cookie authorized MCP");
        }
        let shutdown = client
            .post(format!("{}/shutdown", running.base))
            .header(reqwest::header::COOKIE, cookie)
            .send()
            .await
            .unwrap();
        if shutdown.status() != reqwest::StatusCode::UNAUTHORIZED {
            failures.push("dashboard cookie authorized service shutdown");
        }
    } else {
        failures.push("dashboard token bootstrap did not set a cookie");
    }

    let bearer = client
        .get(format!("{}/status", running.base))
        .bearer_auth(&running.token)
        .send()
        .await
        .unwrap();
    if bearer.status() != reqwest::StatusCode::OK {
        failures.push("bearer API authentication stopped working");
    }

    assert!(failures.is_empty(), "{}", failures.join("; "));
}
