use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

static SANDBOX_BLOCKED: AtomicBool = AtomicBool::new(false);
static PROFILES: AtomicU64 = AtomicU64::new(0);

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

pub struct Browser {
    child: Mutex<Child>,
    commands: Mutex<File>,
    pending: Pending,
    next: AtomicU64,
    profile: PathBuf,
}

fn inherit(descriptor: RawFd, target: RawFd) -> std::io::Result<()> {
    let result = unsafe {
        if descriptor == target {
            libc::fcntl(target, libc::F_SETFD, 0)
        } else {
            libc::dup2(descriptor, target)
        }
    };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

impl Browser {
    pub async fn launch(program: &str, agent: &str) -> Result<Browser> {
        let no_sandbox = root() || SANDBOX_BLOCKED.load(Ordering::Relaxed);
        let browser = Browser::spawn(program, agent, no_sandbox)?;
        if browser
            .call(None, "Browser.getVersion", json!({}))
            .await
            .is_some()
        {
            return Ok(browser);
        }
        let log = std::fs::read_to_string(browser.profile.join("chrome.log"))
            .unwrap_or_default();
        if no_sandbox || !log.contains("No usable sandbox") {
            let fatal = log.lines().find(|line| line.contains("FATAL"));
            let reason = fatal.unwrap_or("no answer over the DevTools pipe");
            return Err(Error::Browser(format!("did not start: {reason}")));
        }
        drop(browser);
        SANDBOX_BLOCKED.store(true, Ordering::Relaxed);
        Box::pin(Browser::launch(program, agent)).await
    }

    fn spawn(program: &str, agent: &str, no_sandbox: bool) -> Result<Browser> {
        let number = PROFILES.fetch_add(1, Ordering::Relaxed);
        let name = format!("cloudflare-skip-{}-{number}", std::process::id());
        let profile = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&profile).map_err(launch_error)?;
        let log = File::create(profile.join("chrome.log")).map_err(launch_error)?;

        let (command_read, command_write) = std::io::pipe().map_err(launch_error)?;
        let (reply_read, reply_write) = std::io::pipe().map_err(launch_error)?;
        let (child_in, child_out) = (command_read.as_raw_fd(), reply_write.as_raw_fd());

        let mut command = Command::new(program);
        command
            .args([
                "--headless=new",
                "--remote-debugging-pipe",
                "--no-first-run",
            ])
            .args(["--disable-dev-shm-usage", "--lang=en-US"])
            .arg("--disable-blink-features=AutomationControlled")
            .arg(format!("--user-agent={agent}"))
            .arg(format!("--user-data-dir={}", profile.display()))
            .args(no_sandbox.then_some("--no-sandbox"))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        unsafe {
            command.pre_exec(move || {
                inherit(child_in, 3)?;
                inherit(child_out, 4)
            });
        }
        let child = command.spawn().map_err(launch_error)?;
        drop((command_read, reply_write));

        let pending: Pending = Arc::default();
        let readers = pending.clone();
        std::thread::spawn(move || read_replies(BufReader::new(reply_read), readers));
        Ok(Browser {
            child: Mutex::new(child),
            commands: Mutex::new(File::from(std::os::fd::OwnedFd::from(command_write))),
            pending,
            next: AtomicU64::new(1),
            profile,
        })
    }

    pub fn alive(&self) -> bool {
        let mut child = self.child.lock().unwrap();
        child.try_wait().is_ok_and(|status| status.is_none())
    }

    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Option<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, sender);
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        let written = self.commands.lock().unwrap().write_all(&bytes);
        let reply = match written {
            Ok(()) => tokio::time::timeout(CALL_TIMEOUT, receiver)
                .await
                .ok()?
                .ok(),
            Err(_) => None,
        };
        self.pending.lock().unwrap().remove(&id);
        let reply = reply.filter(|reply| reply["error"].is_null())?;
        Some(reply["result"].clone())
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let close = json!({"id": 0, "method": "Browser.close"}).to_string() + "\0";
        self.commands
            .lock()
            .unwrap()
            .write_all(close.as_bytes())
            .ok();
        let started = Instant::now();
        while self.alive() && started.elapsed() < CLOSE_TIMEOUT {
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut child = self.child.lock().unwrap();
        child.kill().ok();
        child.wait().ok();
        std::fs::remove_dir_all(&self.profile).ok();
    }
}

fn launch_error(error: std::io::Error) -> Error {
    Error::Browser(error.to_string())
}

fn read_replies(mut replies: BufReader<std::io::PipeReader>, pending: Pending) {
    let mut message = Vec::new();
    while replies
        .read_until(0, &mut message)
        .is_ok_and(|read| read > 0)
    {
        message.pop();
        let reply: Option<Value> = serde_json::from_slice(&message).ok();
        message.clear();
        let Some(id) = reply.as_ref().and_then(|reply| reply["id"].as_u64()) else {
            continue;
        };
        if let Some(sender) = pending.lock().unwrap().remove(&id) {
            sender.send(reply.unwrap_or_default()).ok();
        }
    }
    pending.lock().unwrap().clear();
}
