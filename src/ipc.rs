use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::bookkeeping::AgentOutcome;

pub fn socket_path() -> PathBuf {
    if let Ok(custom) = env::var("AGENTLEMAN_SOCKET") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.trim().is_empty() {
            return PathBuf::from(runtime_dir).join("agentleman.sock");
        }
    }
    #[cfg(target_os = "linux")]
    let uid = unsafe { libc::getuid() };
    #[cfg(not(target_os = "linux"))]
    let uid = 0u32;
    PathBuf::from(format!("/tmp/agentleman-{uid}.sock"))
}

#[derive(Debug)]
pub enum IpcRequest {
    Start {
        id: String,
        label: String,
        source: String,
        detail: Option<String>,
        kukka_pane: Option<u64>,
        pid: Option<u32>,
        reply: SyncSender<String>,
    },
    Stop {
        id: String,
        label: String,
        source: String,
        detail: Option<String>,
        kukka_pane: Option<u64>,
        outcome: AgentOutcome,
        reply: SyncSender<String>,
    },
    Clear {
        reply: SyncSender<String>,
    },
    Status {
        reply: SyncSender<String>,
    },
    ManualHoldAcquired {
        pid: Option<u32>,
        reply: SyncSender<String>,
    },
    ManualHoldReleased {
        pid: Option<u32>,
    },
    RolloutStart {
        id: String,
        label: String,
        source: String,
        cwd: Option<String>,
    },
    RolloutStopIfActive {
        id: String,
        label: String,
        source: String,
        outcome: AgentOutcome,
    },
}

pub struct IpcServer {
    path: PathBuf,
    tx: Sender<IpcRequest>,
    pub rx: Receiver<IpcRequest>,
}

impl IpcServer {
    pub fn sender(&self) -> Sender<IpcRequest> {
        self.tx.clone()
    }

    pub fn bind(path: PathBuf) -> Result<Self, String> {
        if path.exists() {
            // Check if another daemon is already listening on this socket
            if UnixStream::connect(&path).is_ok() {
                return Err(format!(
                    "another agentleman daemon is already listening on {}",
                    path.display()
                ));
            }
            let _ = fs::remove_file(&path);
        }

        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let listener = UnixListener::bind(&path)
            .map_err(|e| format!("failed to bind {}: {e}", path.display()))?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));

        let (tx, rx) = mpsc::channel();
        let accept_tx = tx.clone();
        let accept_path = path.clone();
        thread::Builder::new()
            .name("ipc-accept".to_string())
            .spawn(move || {
                for incoming in listener.incoming() {
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    let tx_conn = accept_tx.clone();
                    let _ = thread::Builder::new()
                        .name("ipc-client".to_string())
                        .spawn(move || handle_client(stream, tx_conn));
                }
                let _ = accept_path;
            })
            .map_err(|e| format!("failed to spawn IPC listener thread: {e}"))?;

        Ok(Self { path, tx, rx })
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn handle_client(stream: UnixStream, tx: Sender<IpcRequest>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let Ok(write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).ok().unwrap_or(0) == 0 {
        return;
    }

    let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
        let mut w = write_stream;
        let _ = writeln!(w, "{}", json!({"ok": false, "error": "invalid json"}));
        return;
    };

    let op = val.get("op").and_then(Value::as_str).unwrap_or("");
    let (reply_tx, reply_rx) = mpsc::sync_channel::<String>(1);

    match op {
        "start" => {
            let id = val
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let label = val
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let source = val
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("cli")
                .to_string();
            let detail = val
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty());
            let kukka_pane = val.get("kukka_pane").and_then(Value::as_u64);
            let pid = val.get("pid").and_then(Value::as_u64).map(|p| p as u32);

            if tx
                .send(IpcRequest::Start {
                    id,
                    label,
                    source,
                    detail,
                    kukka_pane,
                    pid,
                    reply: reply_tx,
                })
                .is_err()
            {
                return;
            }
            send_reply(write_stream, reply_rx);
        }
        "stop" => {
            let id = val
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let label = val
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let source = val
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("cli")
                .to_string();
            let detail = val
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty());
            let kukka_pane = val.get("kukka_pane").and_then(Value::as_u64);
            let outcome = val
                .get("outcome")
                .and_then(Value::as_str)
                .map(AgentOutcome::from_str_lossy)
                .unwrap_or(AgentOutcome::Done);

            if tx
                .send(IpcRequest::Stop {
                    id,
                    label,
                    source,
                    detail,
                    kukka_pane,
                    outcome,
                    reply: reply_tx,
                })
                .is_err()
            {
                return;
            }
            send_reply(write_stream, reply_rx);
        }
        "clear" => {
            if tx.send(IpcRequest::Clear { reply: reply_tx }).is_err() {
                return;
            }
            send_reply(write_stream, reply_rx);
        }
        "status" => {
            if tx.send(IpcRequest::Status { reply: reply_tx }).is_err() {
                return;
            }
            send_reply(write_stream, reply_rx);
        }
        "hold_manual" => {
            let pid = val.get("pid").and_then(Value::as_u64).map(|p| p as u32);
            if tx
                .send(IpcRequest::ManualHoldAcquired {
                    pid,
                    reply: reply_tx,
                })
                .is_err()
            {
                return;
            }
            send_reply(write_stream, reply_rx);

            // Wait indefinitely until the manual client disconnects (process exit or drop)
            let stream = reader.into_inner();
            let _ = stream.set_read_timeout(None);
            let mut buf = [0u8; 32];
            let mut s = stream;
            loop {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            let _ = tx.send(IpcRequest::ManualHoldReleased { pid });
        }
        _ => {
            let mut w = write_stream;
            let _ = writeln!(w, "{}", json!({"ok": false, "error": "unknown op"}));
        }
    }
}

fn send_reply(mut stream: UnixStream, reply_rx: Receiver<String>) {
    if let Ok(resp) = reply_rx.recv_timeout(Duration::from_secs(2)) {
        let _ = writeln!(stream, "{resp}");
        let _ = stream.flush();
    }
}

fn send_request_to(path: &Path, payload: &Value, timeout: Duration) -> Result<Value, String> {
    let mut stream = UnixStream::connect(path)
        .map_err(|e| format!("daemon not reachable ({}): {e}", path.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let line = format!("{payload}\n");
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("failed to write request: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader
        .read_line(&mut resp)
        .map_err(|e| format!("failed to read daemon reply: {e}"))?;
    serde_json::from_str(resp.trim())
        .map_err(|e| format!("invalid daemon reply '{}': {e}", resp.trim()))
}

pub fn send_start(
    id: &str,
    label: &str,
    source: &str,
    detail: Option<&str>,
    kukka_pane: Option<u64>,
    pid: Option<u32>,
    timeout: Duration,
) -> Result<Value, String> {
    send_request_to(
        &socket_path(),
        &json!({
            "op": "start",
            "id": id,
            "label": label,
            "source": source,
            "detail": detail,
            "kukka_pane": kukka_pane,
            "pid": pid,
        }),
        timeout,
    )
}

pub fn send_stop(
    id: &str,
    label: &str,
    source: &str,
    detail: Option<&str>,
    kukka_pane: Option<u64>,
    outcome: AgentOutcome,
    timeout: Duration,
) -> Result<Value, String> {
    send_request_to(
        &socket_path(),
        &json!({
            "op": "stop",
            "id": id,
            "label": label,
            "source": source,
            "detail": detail,
            "kukka_pane": kukka_pane,
            "outcome": outcome.as_str(),
        }),
        timeout,
    )
}

pub fn send_clear(timeout: Duration) -> Result<Value, String> {
    send_request_to(&socket_path(), &json!({"op": "clear"}), timeout)
}

pub fn query_status(timeout: Duration) -> Result<Value, String> {
    send_request_to(&socket_path(), &json!({"op": "status"}), timeout)
}

/// Keeps a `hold_manual` socket open to the running daemon so a manual `agentleman`
/// invocation cleanly takes ownership of WakeGuard/LEDs/suspend until it exits.
pub struct ManualHoldGuard {
    _stream: UnixStream,
}

impl ManualHoldGuard {
    pub fn try_acquire() -> Option<Self> {
        let path = socket_path();
        let mut stream = UnixStream::connect(&path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));

        let payload = json!({
            "op": "hold_manual",
            "pid": std::process::id(),
        });
        writeln!(stream, "{payload}").ok()?;
        let _ = stream.flush();

        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut resp = String::new();
        reader.read_line(&mut resp).ok()?;
        Some(Self { _stream: stream })
    }
}
