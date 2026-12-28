use crate::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{File, read_to_string};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const START_POLL: Duration = Duration::from_millis(10);

static SANDBOX_BLOCKED: AtomicBool = AtomicBool::new(false);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Call = (Value, oneshot::Sender<Value>);

pub struct Browser {
    calls: mpsc::UnboundedSender<Call>,
    connection: JoinHandle<()>,
    _process: Process,
}

struct Process {
    child: Child,
    profile: TempDir,
}

impl Browser {
    pub async fn launch(program: &Path, agent: &str) -> Result<Browser> {
        let no_sandbox = root() || SANDBOX_BLOCKED.load(Ordering::Relaxed);
        let mut process = Process::spawn(program, agent, no_sandbox)?;
        let endpoint = match process.endpoint().await {
            Err(reason) if !no_sandbox && reason.contains("No usable sandbox") => {
                SANDBOX_BLOCKED.store(true, Ordering::Relaxed);
                return Box::pin(Browser::launch(program, agent)).await;
            }
            endpoint => endpoint.map_err(launch_error)?,
        };
        let limits = WebSocketConfig::default()
            .max_message_size(None)
            .max_frame_size(None);
        let connected = connect_async_with_config(endpoint, Some(limits), true).await;
        let (socket, _) = connected.map_err(launch_error)?;
        let (calls, received) = mpsc::unbounded_channel();
        Ok(Browser {
            calls,
            connection: tokio::spawn(serve(socket, received)),
            _process: process,
        })
    }

    pub fn alive(&self) -> bool {
        !self.connection.is_finished()
    }

    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Option<Value> {
        let mut message = json!({"method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let (sender, receiver) = oneshot::channel();
        self.calls.send((message, sender)).ok()?;
        let reply = tokio::time::timeout(CALL_TIMEOUT, receiver).await.ok()?;
        let reply = reply.ok().filter(|reply| reply["error"].is_null())?;
        Some(reply["result"].clone())
    }
}

impl Process {
    fn spawn(program: &Path, agent: &str, no_sandbox: bool) -> Result<Process> {
        let profile = TempDir::new().map_err(launch_error)?;
        #[cfg(unix)]
        std::fs::set_permissions(
            profile.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .map_err(launch_error)?;
        let log =
            File::create(profile.path().join("chrome.log")).map_err(launch_error)?;
        let free = TcpListener::bind("127.0.0.1:0").and_then(|probe| probe.local_addr());
        let port = free.map_err(launch_error)?.port();

        let mut command = Command::new(program);
        command
            .args(["--headless=new", "--no-first-run"])
            .arg("--disable-dev-shm-usage")
            .arg(format!("--remote-debugging-port={port}"))
            .arg(format!("--user-agent={agent}"))
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args(no_sandbox.then_some("--no-sandbox"))
            .arg("about:blank")
            // Chrome leaves its singleton folder behind when it is killed.
            .env("TMPDIR", profile.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let child = command.spawn().map_err(launch_error)?;
        Ok(Process { child, profile })
    }

    async fn endpoint(&mut self) -> std::result::Result<String, String> {
        let log = self.profile.path().join("chrome.log");
        let started = Instant::now();
        while started.elapsed() < CALL_TIMEOUT {
            let exited = !matches!(self.child.try_wait(), Ok(None));
            let output = read_to_string(&log).unwrap_or_default();
            if let Some(endpoint) = find_endpoint(&output) {
                return Ok(endpoint.into());
            }
            if exited {
                let fatal = output.lines().find(|line| line.contains("FATAL"));
                return Err(fatal.unwrap_or("it exited").into());
            }
            tokio::time::sleep(START_POLL).await;
        }
        Err("no DevTools endpoint".into())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Surviving child processes would write into the profile being deleted.
        #[cfg(unix)]
        unsafe {
            libc::killpg(self.child.id() as i32, libc::SIGKILL);
        }
        #[cfg(windows)]
        Command::new("taskkill")
            .args(["/F", "/T", "/PID", &self.child.id().to_string()])
            .output()
            .ok();
        self.child.wait().ok();
    }
}

#[cfg(unix)]
fn root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(windows)]
fn root() -> bool {
    false
}

fn launch_error(error: impl std::fmt::Display) -> Error {
    Error::Browser(format!("did not start: {error}"))
}

fn find_endpoint(output: &str) -> Option<&str> {
    let (_, rest) = output.split_once("listening on ")?;
    // Without the line break the address may only be half written.
    Some(rest.split_once('\n')?.0.trim())
}

async fn serve(mut socket: Socket, mut calls: mpsc::UnboundedReceiver<Call>) {
    let mut pending = HashMap::new();
    let mut number = 0;
    loop {
        tokio::select! {
            call = calls.recv() => {
                let Some((mut message, sender)) = call else { return };
                number += 1;
                message["id"] = json!(number);
                pending.insert(number, sender);
                if socket.send(Message::text(message.to_string())).await.is_err() {
                    return;
                }
            }
            message = socket.next() => {
                let Some(Ok(message)) = message else { return };
                let text = message.to_text().unwrap_or_default();
                let reply: Value = serde_json::from_str(text).unwrap_or_default();
                let id = reply["id"].as_u64();
                if let Some(sender) = id.and_then(|id| pending.remove(&id)) {
                    sender.send(reply).ok();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::find_endpoint;

    #[test]
    fn reads_only_complete_endpoints() {
        let output = "\nDevTools listening on ws://127.0.0.1:1/devtools";
        assert_eq!(find_endpoint(output), None);
        let complete = format!("{output}/browser/a\r\n");
        let endpoint = "ws://127.0.0.1:1/devtools/browser/a";
        assert_eq!(find_endpoint(&complete), Some(endpoint));
    }
}
