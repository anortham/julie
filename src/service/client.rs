use crate::service::discovery::{self, ServiceRecord};
use julie_core::paths::RegistryPaths;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(130);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(130);
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum ConnectError {
    VersionMismatch { service: String, client: String },
    NotReady(u32),
    Unavailable(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::VersionMismatch { service, client } => write!(
                f,
                "julie: service version {service} does not match client version {client}; run: \"{}\" service restart; then restart old harness clients",
                std::env::current_exe()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| "julie-server".into())
            ),
            ConnectError::NotReady(pid) => write!(f, "julie: service {pid} is not responding"),
            ConnectError::Unavailable(why) => write!(f, "julie: service unavailable: {why}"),
        }
    }
}
impl std::error::Error for ConnectError {}

pub fn exit_code(e: &ConnectError) -> i32 {
    match e {
        ConnectError::VersionMismatch { .. } => 3,
        ConnectError::NotReady(_) => 1,
        ConnectError::Unavailable(_) => 1,
    }
}

#[derive(Clone)]
pub struct ServiceClient {
    pub base: String,
    pub token: String,
    pub version: String,
    http: reqwest::Client,
}

impl ServiceClient {
    pub fn from_record(record: &ServiceRecord) -> Self {
        Self {
            base: format!("http://127.0.0.1:{}", record.port),
            token: record.token.clone(),
            version: record.version.clone(),
            http: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client"),
        }
    }

    pub async fn status(&self) -> reqwest::Result<serde_json::Value> {
        self.http
            .get(format!("{}/status", self.base))
            .bearer_auth(&self.token)
            .timeout(STATUS_TIMEOUT)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    pub async fn post_mcp(&self, body: &[u8], method: &str) -> reqwest::Result<reqwest::Response> {
        let message = serde_json::from_slice::<serde_json::Value>(body).ok();
        let mut request = self
            .http
            .post(format!("{}/mcp", self.base))
            .bearer_auth(&self.token)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("Mcp-Method", method);
        if let Some(version) = message.as_ref().and_then(|value| {
            value["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str()
        }) {
            request = request.header("MCP-Protocol-Version", version);
        }
        if method == "tools/call"
            && let Some(name) = message
                .as_ref()
                .and_then(|value| value["params"]["name"].as_str())
        {
            request = request.header("Mcp-Name", name);
        }
        let is_write_exempt = method == "tools/call"
            && message.as_ref().is_some_and(|value| {
                value["params"]["name"].as_str().is_some_and(|name| {
                    crate::handler::is_write_exempt(name, value["params"]["arguments"].as_object())
                })
            });
        let request = request.body(body.to_vec());
        if is_write_exempt {
            request.send().await
        } else {
            request.timeout(REQUEST_TIMEOUT).send().await
        }
    }

    pub async fn post_api(
        &self,
        tool: &str,
        body: &[u8],
        timeout: Option<Duration>,
    ) -> reqwest::Result<reqwest::Response> {
        let request = self
            .http
            .post(format!("{}/api/{tool}", self.base))
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .header("X-Julie-Request-Envelope", "1")
            .body(body.to_vec());
        match timeout {
            Some(timeout) => {
                request
                    .header(
                        "X-Julie-Request-Timeout-Ms",
                        timeout.as_millis().to_string(),
                    )
                    .timeout(timeout)
                    .send()
                    .await
            }
            None => request.send().await,
        }
    }

    pub async fn post_shutdown(&self) -> reqwest::Result<reqwest::Response> {
        self.http
            .post(format!("{}/shutdown", self.base))
            .bearer_auth(&self.token)
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await
    }
}

async fn try_connect(paths: &RegistryPaths) -> Result<Option<ServiceClient>, ConnectError> {
    let Some(record) =
        discovery::read_record(paths).map_err(|e| ConnectError::Unavailable(e.to_string()))?
    else {
        return Ok(None);
    };
    if !discovery::pid_alive(record.pid) {
        discovery::remove_record(paths).map_err(|e| ConnectError::Unavailable(e.to_string()))?;
        return Ok(None);
    }
    let client = ServiceClient::from_record(&record);
    match client.status().await {
        Ok(_) => {
            if record.version != env!("CARGO_PKG_VERSION") {
                return Err(ConnectError::VersionMismatch {
                    service: record.version,
                    client: env!("CARGO_PKG_VERSION").to_string(),
                });
            }
            Ok(Some(client))
        }
        Err(_) => {
            if discovery::pid_alive(record.pid) {
                return Err(ConnectError::NotReady(record.pid));
            }
            discovery::remove_record(paths)
                .map_err(|e| ConnectError::Unavailable(e.to_string()))?;
            Ok(None)
        }
    }
}

pub async fn connect_or_start(
    paths: &RegistryPaths,
    spawn: impl Fn() -> std::io::Result<()>,
) -> Result<ServiceClient, ConnectError> {
    connect_or_start_within(paths, spawn, Duration::from_secs(10)).await
}

/// Connect to the running service, or spawn one and poll until `deadline` elapses.
pub async fn connect_or_start_within(
    paths: &RegistryPaths,
    spawn: impl Fn() -> std::io::Result<()>,
    deadline: Duration,
) -> Result<ServiceClient, ConnectError> {
    let give_up_at = tokio::time::Instant::now() + deadline;
    let mut spawned = false;
    let mut not_ready = None;
    loop {
        match tokio::time::timeout_at(give_up_at, try_connect(paths)).await {
            Err(_) => break,
            Ok(Ok(Some(client))) => return Ok(client),
            Ok(Ok(None)) if !spawned => {
                spawn().map_err(|e| {
                    ConnectError::Unavailable(format!("could not start service: {e}"))
                })?;
                spawned = true;
            }
            Ok(Ok(None)) => {}
            Ok(Err(ConnectError::NotReady(pid))) => not_ready = Some(pid),
            Ok(Err(error)) => return Err(error),
        }
        if tokio::time::Instant::now() >= give_up_at {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(not_ready.map(ConnectError::NotReady).unwrap_or_else(|| {
        ConnectError::Unavailable(format!(
            "service did not start within {}",
            describe_deadline(deadline)
        ))
    }))
}

fn describe_deadline(deadline: Duration) -> String {
    if deadline < Duration::from_secs(1) {
        format!("{} ms", deadline.as_millis())
    } else {
        format!("{} s", deadline.as_secs())
    }
}

pub fn spawn_detached_service() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        return spawn_detached_service_without_inherited_handles();
    }

    #[cfg(not(windows))]
    {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .arg("service")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        reap_in_background(command.spawn()?);
        Ok(())
    }
}

#[cfg(windows)]
fn spawn_detached_service_without_inherited_handles() -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION,
        STARTUPINFOW,
    };

    let executable = std::env::current_exe()?;
    let application: Vec<u16> = executable
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut command_line = Vec::new();
    command_line.push('"' as u16);
    command_line.extend(executable.as_os_str().encode_wide());
    command_line.extend("\" service\0".encode_utf16());
    let mut startup = STARTUPINFOW::default();
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process = PROCESS_INFORMATION::default();

    let spawned = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut process,
        )
    };
    if spawned == 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn reap_in_background(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}
