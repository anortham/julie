use crate::service::client::{ServiceClient, connect_or_start, spawn_detached_service};
use anyhow::Context;
use futures::stream::{FuturesUnordered, StreamExt};
use julie_core::paths::RegistryPaths;
use std::collections::HashMap;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub struct ClientStamp {
    session: String,
    client: Option<String>,
}

impl ClientStamp {
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            client: None,
        }
    }

    pub fn observe(&mut self, message: &mut serde_json::Value) {
        match message["method"].as_str() {
            Some("initialize") => {
                let info = &message["params"]["clientInfo"];
                if let Some(name) = info["name"].as_str() {
                    let version = info["version"].as_str().unwrap_or("");
                    self.client = Some(format!("{name}/{version}"));
                }
            }
            Some("tools/call") => {
                if let Some(params) = message
                    .get_mut("params")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    let meta = params
                        .entry("_meta")
                        .or_insert_with(|| serde_json::json!({}));
                    if let Some(meta) = meta.as_object_mut() {
                        meta.insert(
                            "julie".into(),
                            serde_json::json!({
                                "client": self.client.clone().unwrap_or_default(),
                                "session": self.session,
                            }),
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn error_response(id: &serde_json::Value, message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": -32000, "message": message.into()}
    })
}

async fn write_reply<W: AsyncWrite + Unpin>(
    output: &mut W,
    reply: &serde_json::Value,
) -> anyhow::Result<()> {
    output.write_all(&serde_json::to_vec(reply)?).await?;
    output.write_all(b"\n").await?;
    output.flush().await?;
    Ok(())
}

struct ForwardedRequest {
    key: Option<String>,
    response: Option<serde_json::Value>,
    origin_token: String,
    replacement: Option<ServiceClient>,
}

async fn forward_request(
    paths: &RegistryPaths,
    spawn: &impl Fn() -> std::io::Result<()>,
    client: ServiceClient,
    method: String,
    body: Vec<u8>,
    id: Option<serde_json::Value>,
    key: Option<String>,
    cancellation: CancellationToken,
) -> ForwardedRequest {
    let origin_token = client.token.clone();
    let (response, replacement) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => (None, None),
        result = async {
            let mut replacement = None;
            let result = match client.post_mcp(&body, &method).await {
                Ok(response) => Ok(response),
                Err(error) if error.is_connect() => match connect_or_start(paths, spawn).await {
                    Ok(fresh) => {
                        replacement = Some(fresh.clone());
                        fresh.post_mcp(&body, &method).await.map_err(|error| {
                            if error.is_connect() {
                                format!("julie service unavailable: {error}")
                            } else {
                                format!("julie request outcome unknown: {error}")
                            }
                        })
                    }
                    Err(error) => Err(format!("julie service unavailable: {error}")),
                },
                Err(error) => Err(format!("julie request outcome unknown: {error}")),
            };
            let Some(id) = id.as_ref() else {
                return (None, replacement);
            };
            let response = match result {
                Ok(response) => {
                    let content_type = response
                        .headers()
                        .get("content-type")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let status = response.status();
                    match response.text().await {
                        Err(error) => {
                            error_response(id, format!("julie response body failed: {error}"))
                        }
                        Ok(body) => {
                            if !status.is_success() {
                                serde_json::from_str::<serde_json::Value>(body.trim())
                                    .ok()
                                    .filter(|reply| {
                                        reply["jsonrpc"] == "2.0"
                                            && reply.get("id") == Some(id)
                                            && reply.get("result").is_none()
                                            && reply["error"].as_object().is_some_and(|error| {
                                                error["code"].as_i64().is_some()
                                                    && error["message"].is_string()
                                            })
                                    })
                                    .unwrap_or_else(|| {
                                        error_response(
                                            id,
                                            format!(
                                                "julie service returned HTTP {status}: {body}"
                                            ),
                                        )
                                    })
                            } else {
                                let body = if content_type.starts_with("text/event-stream") {
                                    last_json_event(&body).unwrap_or(body)
                                } else {
                                    body
                                };
                                serde_json::from_str(body.trim()).unwrap_or_else(|error| {
                                    error_response(
                                        id,
                                        format!(
                                            "julie service returned an invalid JSON-RPC response: {error}"
                                        ),
                                    )
                                })
                            }
                        }
                    }
                }
                Err(message) => error_response(id, message),
            };
            (Some(response), replacement)
        } => result,
    };
    ForwardedRequest {
        key,
        response,
        origin_token,
        replacement,
    }
}

pub async fn forward<R, W>(
    paths: &RegistryPaths,
    spawn: &impl Fn() -> std::io::Result<()>,
    mut client: ServiceClient,
    input: R,
    mut output: W,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    enum Event {
        Input(std::io::Result<Option<String>>),
        Completed(ForwardedRequest),
    }

    let mut stamp = ClientStamp::new(uuid::Uuid::new_v4().to_string());
    let mut lines = input.lines();
    let mut input_done = false;
    let mut pending = FuturesUnordered::new();
    let mut cancellations: HashMap<String, CancellationToken> = HashMap::new();
    loop {
        if input_done && pending.is_empty() {
            return Ok(());
        }
        let event = tokio::select! {
            line = lines.next_line(), if !input_done => Event::Input(line),
            Some(completed) = pending.next(), if !pending.is_empty() => Event::Completed(completed),
        };
        match event {
            Event::Input(line) => {
                let Some(line) = line? else {
                    input_done = true;
                    continue;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let mut message: serde_json::Value = match serde_json::from_str(trimmed) {
                    Ok(value) => value,
                    Err(error) => {
                        let reply = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": {
                                "code": -32700,
                                "message": format!("parse error: {error}")
                            }
                        });
                        write_reply(&mut output, &reply).await?;
                        continue;
                    }
                };
                let method = message["method"].as_str().unwrap_or("").to_string();
                if method == "notifications/cancelled" {
                    if let Some(request_id) = message["params"].get("requestId")
                        && let Some(cancellation) = cancellations.get(&request_id.to_string())
                    {
                        cancellation.cancel();
                    }
                    continue;
                }
                stamp.observe(&mut message);
                let id = message.get("id").filter(|id| !id.is_null()).cloned();
                let key = id.as_ref().map(serde_json::Value::to_string);
                if let Some(id) = id.as_ref()
                    && let Some(key) = key.as_ref()
                    && cancellations.contains_key(key)
                {
                    let reply = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32600,
                            "message": "duplicate active JSON-RPC request ID"
                        }
                    });
                    write_reply(&mut output, &reply).await?;
                    continue;
                }
                let cancellation = CancellationToken::new();
                if let Some(key) = key.as_ref() {
                    cancellations.insert(key.clone(), cancellation.clone());
                }
                pending.push(forward_request(
                    paths,
                    spawn,
                    client.clone(),
                    method,
                    serde_json::to_vec(&message)?,
                    id,
                    key,
                    cancellation,
                ));
            }
            Event::Completed(completed) => {
                if client.token == completed.origin_token
                    && let Some(replacement) = completed.replacement
                {
                    client = replacement;
                }
                if let Some(key) = completed.key {
                    cancellations.remove(&key);
                }
                if let Some(response) = completed.response {
                    write_reply(&mut output, &response).await?;
                }
            }
        }
    }
}

fn last_json_event(sse: &str) -> Option<String> {
    sse.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .filter(|d| {
            serde_json::from_str::<serde_json::Value>(d)
                .map(|v| v.get("id").is_some())
                .unwrap_or(false)
        })
        .last()
        .map(str::to_owned)
}

pub async fn run_stdio_shim() -> anyhow::Result<()> {
    let paths = RegistryPaths::try_new().context("resolve Julie home")?;
    let client = connect_or_start(&paths, spawn_detached_service).await?;
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    forward(&paths, &spawn_detached_service, client, stdin, stdout).await
}
