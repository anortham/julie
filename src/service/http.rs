use crate::registry::project_log::{ProjectLog, SERVICE_LOG_PREFIX};
use crate::request_engine::RequestEngine;
use crate::request_engine::types::{RequestContext, RequestFailure, RequestOrigin, ToolRequest};
use crate::service::status::{ErrorRecord, RequestRecord, StatusLog, now_rfc3339};
use crate::tools::workspace::commands::registry::CheckoutStatus;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<RequestEngine>,
    pub status: Arc<StatusLog>,
    pub token: Arc<str>,
    pub request_timeout: Duration,
    pub shutdown: tokio_util::sync::CancellationToken,
}

pub fn router(state: AppState, dashboard: Router) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/shutdown", post(shutdown))
        .route(
            "/api/{tool}",
            post(api_call).layer(axum::extract::DefaultBodyLimit::max(
                16 * 1024 * 1024 + 64 * 1024,
            )),
        )
        .nest_service(
            "/mcp",
            crate::service::mcp::mcp_service(Arc::clone(&state.engine)),
        )
        .with_state(state.clone())
        .merge(dashboard)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            track_mcp_activity,
        ))
        .layer(axum::middleware::from_fn_with_state(state, require_token))
}

async fn shutdown(State(state): State<AppState>) -> Response {
    let token = state.shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
    });
    (StatusCode::ACCEPTED, r#"{"stopping":true}"#).into_response()
}

async fn track_mcp_activity(
    State(state): State<AppState>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !request.uri().path().starts_with("/mcp") {
        return next.run(request).await;
    }
    let tool = ["mcp-name", "mcp-method"]
        .iter()
        .find_map(|name| request.headers().get(*name).and_then(|v| v.to_str().ok()))
        .unwrap_or("mcp")
        .to_owned();
    let started = Instant::now();
    let activity = state.status.activity();
    request.extensions_mut().insert(activity.clone());
    let response = next.run(request).await;
    let outcome = if response.status().is_success() {
        "ok"
    } else {
        "error"
    };
    activity.finish(
        RequestRecord {
            tool,
            workspace_id: None,
            latency_ms: started.elapsed().as_millis(),
            outcome,
            at: now_rfc3339(),
        },
        None,
    );
    response
}

async fn require_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let query_token_is_valid = query
        .get("token")
        .is_some_and(|token| token.as_str() == state.token.as_ref());
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
        .or_else(|| query.get("token").cloned());
    if presented.as_deref() == Some(&*state.token) {
        if query_token_is_valid
            && request.method() == axum::http::Method::GET
            && request.uri().path() == "/"
        {
            return dashboard_cookie_response(&state.token);
        }
        next.run(request).await
    } else if is_dashboard_cookie_request(&request) && has_dashboard_cookie(&headers, &state.token)
    {
        next.run(request).await
    } else {
        (StatusCode::UNAUTHORIZED, r#"{"error":"unauthorized"}"#).into_response()
    }
}

const DASHBOARD_COOKIE_NAME: &str = "julie_dashboard_read";

fn dashboard_cookie_value(token: &str) -> String {
    blake3::hash(format!("julie-dashboard-read-v1:{token}").as_bytes())
        .to_hex()
        .to_string()
}

fn dashboard_cookie_response(token: &str) -> Response {
    let cookie = format!(
        "{DASHBOARD_COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/",
        dashboard_cookie_value(token)
    );
    let mut response = (
        StatusCode::SEE_OTHER,
        [
            (axum::http::header::LOCATION, "/"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (axum::http::header::REFERRER_POLICY, "no-referrer"),
        ],
    )
        .into_response();
    let Ok(cookie) = axum::http::HeaderValue::from_bytes(cookie.as_bytes()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    response
        .headers_mut()
        .insert(axum::http::header::SET_COOKIE, cookie);
    response
}

fn has_dashboard_cookie(headers: &HeaderMap, token: &str) -> bool {
    let expected = dashboard_cookie_value(token);
    headers
        .get(axum::http::header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|cookies| {
            cookies.split(';').any(|cookie| {
                cookie.trim().split_once('=').is_some_and(|(name, value)| {
                    name == DASHBOARD_COOKIE_NAME && value == expected.as_str()
                })
            })
        })
}

fn is_dashboard_cookie_request(request: &axum::http::Request<axum::body::Body>) -> bool {
    let path = request.uri().path();
    if request.method() == &axum::http::Method::POST {
        return path == "/search";
    }
    if request.method() != &axum::http::Method::GET && request.method() != &axum::http::Method::HEAD
    {
        return false;
    }

    matches!(
        path,
        "/" | "/status/live"
            | "/projects"
            | "/projects/statuses"
            | "/projects/table"
            | "/metrics"
            | "/metrics/table"
            | "/metrics/summary"
            | "/search"
            | "/search/analysis"
    ) || path
        .strip_prefix("/static/")
        .is_some_and(|asset| !asset.is_empty())
        || dashboard_parameter_path(path, "/projects/", "/detail")
        || dashboard_parameter_path(path, "/intelligence/", "")
        || dashboard_parameter_path(path, "/intelligence/", "/stories")
        || dashboard_parameter_path(path, "/signals/", "")
        || dashboard_parameter_path(path, "/signals/", "/summary")
}

fn dashboard_parameter_path(path: &str, prefix: &str, suffix: &str) -> bool {
    path.strip_prefix(prefix)
        .and_then(|remaining| remaining.strip_suffix(suffix))
        .is_some_and(|parameter| !parameter.is_empty() && !parameter.contains('/'))
}

async fn status(State(state): State<AppState>) -> Json<Value> {
    let embedding_child = state.engine.semantic_runtime().child_status();
    let loaded_runtime_count = state.engine.runtimes.loaded_runtime_count().await;
    let loaded_watcher_count = state.engine.runtimes.loaded_watcher_count().await;
    let document = state.status.document(
        checkouts(&state).await,
        loaded_runtime_count,
        loaded_watcher_count,
        embedding_child,
    );
    let mut body = serde_json::to_value(document).unwrap_or_else(|_| Value::Object(Map::new()));
    let log = ProjectLog::current_path(
        &state.engine.runtimes.registry_paths().logs_dir(),
        SERVICE_LOG_PREFIX,
    );
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "log".into(),
            Value::String(log.to_string_lossy().into_owned()),
        );
    }
    Json(body)
}

async fn checkouts(state: &AppState) -> Vec<CheckoutStatus> {
    let mut arguments = Map::new();
    arguments.insert("operation".into(), Value::String("status".into()));
    let context = RequestContext::new(
        RequestOrigin::Mcp,
        Some(state.request_timeout),
        tokio_util::sync::CancellationToken::new(),
    );
    let reply = state
        .engine
        .execute(ToolRequest::new("manage_workspace", arguments), context)
        .await;
    let mut checkouts: Vec<CheckoutStatus> = match reply {
        Ok(reply) => serde_json::from_value::<Vec<CheckoutStatus>>(
            reply.result["structuredContent"]["checkouts"].clone(),
        )
        .unwrap_or_default(),
        Err(failure) => {
            tracing::warn!(code = %failure.code, message = %failure.message, "status: checkout scan failed");
            return Vec::new();
        }
    };
    for checkout in &mut checkouts {
        let root = std::path::PathBuf::from(&checkout.root);
        let root = root.canonicalize().unwrap_or(root);
        let binding = crate::request_engine::types::WorkspaceBinding {
            workspace_id: checkout.workspace_id.clone(),
            index_root: state
                .engine
                .runtimes
                .registry_paths()
                .workspace_index_dir(&checkout.workspace_id),
            root: root.clone(),
        };
        let Some(runtime) = state.engine.runtimes.loaded_runtime(&binding).await else {
            continue;
        };
        match crate::tools::workspace::commands::registry::status::checkout_status(
            runtime.handler(),
            checkout.workspace_id.clone(),
            root,
        )
        .await
        {
            Ok(live) => *checkout = live,
            Err(error) => {
                tracing::warn!(
                    workspace_id = %checkout.workspace_id,
                    %error,
                    "status: loaded checkout scan failed"
                );
            }
        }
    }
    checkouts
}

async fn api_call(
    State(state): State<AppState>,
    Path(tool): Path<String>,
    headers: HeaderMap,
    Json(mut arguments): Json<Map<String, Value>>,
) -> Response {
    let started = Instant::now();
    let activity = state.status.activity();
    let envelope = match headers.get("X-Julie-Request-Envelope") {
        None => Ok(false),
        Some(value) if value.as_bytes() == b"1" => Ok(true),
        Some(_) => Err(RequestFailure::invalid_arguments(
            "X-Julie-Request-Envelope must be 1",
        )),
    };
    let request = match &envelope {
        Ok(true) => serde_json::from_value::<ToolRequest>(Value::Object(arguments))
            .map_err(|error| {
                RequestFailure::invalid_arguments(format!(
                    "Invalid Julie request envelope: {error}"
                ))
            })
            .and_then(|request| {
                if request.name == tool {
                    Ok(request)
                } else {
                    Err(RequestFailure::invalid_arguments(format!(
                        "Tool request name '{}' does not match API route '{}'",
                        request.name, tool
                    )))
                }
            }),
        Ok(false) => crate::request_engine::types::take_semantic_mode(&mut arguments)
            .map(|semantics| ToolRequest::new(tool.clone(), arguments).with_semantics(semantics)),
        Err(failure) => Err(failure.clone()),
    };
    let request_timeout = match &envelope {
        Ok(true) => match headers.get("X-Julie-Request-Timeout-Ms") {
            None => Ok(None),
            Some(value) => value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .map(|millis| Some(Duration::from_millis(millis)))
                .ok_or_else(|| {
                    RequestFailure::invalid_arguments(
                        "X-Julie-Request-Timeout-Ms must be an unsigned integer",
                    )
                }),
        },
        Ok(false) => Ok(None),
        Err(failure) => Err(failure.clone()),
    };
    let result = match (request, request_timeout) {
        (Err(failure), _) | (_, Err(failure)) => Err(failure),
        (Ok(request), Ok(explicit_timeout)) => {
            let exempt = crate::handler::is_write_exempt(&request.name, Some(&request.arguments));
            let timeout = explicit_timeout
                .map(|timeout| state.request_timeout.min(timeout))
                .or_else(|| (!exempt).then_some(state.request_timeout));
            if timeout.is_some_and(|timeout| timeout.is_zero()) {
                Err(RequestFailure::deadline_exceeded(
                    "Request deadline exceeded",
                ))
            } else {
                let cancellation = tokio_util::sync::CancellationToken::new();
                let _cancel_on_drop = cancellation.clone().drop_guard();
                let origin = if envelope.as_ref().is_ok_and(|is_typed| *is_typed) {
                    RequestOrigin::Cli
                } else {
                    RequestOrigin::Mcp
                };
                let context = RequestContext::new(origin, timeout, cancellation.clone());
                let deadline = context.deadline;
                if exempt {
                    let activity_ticket = activity.clone();
                    let deadline_cancellation = cancellation.clone();
                    let engine = Arc::clone(&state.engine);
                    let result = tokio::spawn(async move {
                        let _activity_ticket = activity_ticket;
                        let _deadline_timer = timeout.map(|_| {
                            let cancellation = deadline_cancellation.clone();
                            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                                tokio::time::sleep_until(deadline).await;
                                cancellation.cancel();
                            }))
                        });
                        engine.execute(request, context).await
                    })
                    .await
                    .map_err(|error| {
                        RequestFailure::internal(format!("Tool execution task failed: {error}"))
                    })
                    .and_then(std::convert::identity);
                    if timeout.is_some_and(|_| tokio::time::Instant::now() >= deadline) {
                        Err(RequestFailure::deadline_exceeded(
                            "Request deadline exceeded",
                        ))
                    } else {
                        result
                    }
                } else {
                    match tokio::time::timeout_at(deadline, state.engine.execute(request, context))
                        .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            cancellation.cancel();
                            Err(RequestFailure::deadline_exceeded(
                                "Request deadline exceeded",
                            ))
                        }
                    }
                }
            }
        }
    };
    let latency_ms = started.elapsed().as_millis();
    match result {
        Ok(reply) => {
            activity.finish(
                RequestRecord {
                    tool,
                    workspace_id: reply.workspace_id.clone(),
                    latency_ms,
                    outcome: "ok",
                    at: now_rfc3339(),
                },
                None,
            );
            Json(reply).into_response()
        }
        Err(failure) => {
            activity.finish(
                RequestRecord {
                    tool: tool.clone(),
                    workspace_id: None,
                    latency_ms,
                    outcome: "error",
                    at: now_rfc3339(),
                },
                Some(ErrorRecord {
                    tool,
                    code: failure.code.clone(),
                    message: failure.message.clone(),
                    at: now_rfc3339(),
                }),
            );
            failure_response(failure)
        }
    }
}

pub fn failure_response(failure: RequestFailure) -> Response {
    let code = if failure.code == RequestFailure::internal("").code {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::BAD_REQUEST
    };
    (code, Json(failure)).into_response()
}
