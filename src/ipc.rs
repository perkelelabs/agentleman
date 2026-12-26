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

use crate::bookkeeping::{AgentOutcome, AgentTurn};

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
        turn: AgentTurn,
        pytty_pane: Option<u64>,
        pid: Option<u32>,
        keep_alive: bool,
        reply: SyncSender<String>,
    },
    Stop {
        turn: AgentTurn,
        last_message: Option<String>,
        pytty_pane: Option<u64>,
        outcome: AgentOutcome,
        background_work: bool,
        reply: SyncSender<String>,
    },
    NeedsInput {
        id: String,
        label: String,
        source: String,
        message: Option<String>,
        pytty_pane: Option<u64>,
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
            let turn = parse_turn(&val);
            let pytty_pane = val.get("pytty_pane").and_then(Value::as_u64);
            let pid = val.get("pid").and_then(Value::as_u64).map(|p| p as u32);
            let keep_alive = val
                .get("keep_alive")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if tx
                .send(IpcRequest::Start {
                    turn,
                    pytty_pane,
                    pid,
                    keep_alive,
                    reply: reply_tx,
                })
                .is_err()
            {
                return;
            }
            send_reply(write_stream, reply_rx);
        }
        "stop" => {
            let turn = parse_turn(&val);
            let last_message = val
                .get("last_message")
                .and_then(Value::as_str)
                .map(str::to_string);
            let pytty_pane = val.get("pytty_pane").and_then(Value::as_u64);
            let outcome = val
                .get("outcome")
                .and_then(Value::as_str)
                .map(AgentOutcome::from_str_lossy)
                .unwrap_or(AgentOutcome::Done);
            let background_work = val
                .get("background_work")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if tx
                .send(IpcRequest::Stop {
                    turn,
                    last_message,
                    pytty_pane,
                    outcome,
                    background_work,
                    reply: reply_tx,
                })
                .is_err()
            {
                return;
            }
            send_reply(write_stream, reply_rx);
        }
        "needs_input" => {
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
            let message = val
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string);
            let pytty_pane = val.get("pytty_pane").and_then(Value::as_u64);

            if tx
                .send(IpcRequest::NeedsInput {
                    id,
                    label,
                    source,
                    message,
                    pytty_pane,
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

fn parse_turn(val: &Value) -> AgentTurn {
    let text = |key: &str| val.get(key).and_then(Value::as_str);
    AgentTurn {
        id: text("id").unwrap_or("default").to_string(),
        label: text("label").unwrap_or("").to_string(),
        source: text("source").unwrap_or("cli").to_string(),
        detail: text("detail")
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string),
        prompt_id: text("prompt_id").map(str::to_string),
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
    turn: &AgentTurn,
    pytty_pane: Option<u64>,
    pid: Option<u32>,
    keep_alive: bool,
    timeout: Duration,
) -> Result<Value, String> {
    send_request_to(
        &socket_path(),
        &json!({
            "op": "start",
            "id": turn.id,
            "label": turn.label,
            "source": turn.source,
            "detail": turn.detail,
            "prompt_id": turn.prompt_id,
            "pytty_pane": pytty_pane,
            "pid": pid,
            "keep_alive": keep_alive,
        }),
        timeout,
    )
}

pub fn send_stop(
    turn: &AgentTurn,
    last_message: Option<&str>,
    pytty_pane: Option<u64>,
    outcome: AgentOutcome,
    background_work: bool,
    timeout: Duration,
) -> Result<Value, String> {
    send_request_to(
        &socket_path(),
        &json!({
            "op": "stop",
            "id": turn.id,
            "label": turn.label,
            "source": turn.source,
            "detail": turn.detail,
            "prompt_id": turn.prompt_id,
            "last_message": last_message,
            "pytty_pane": pytty_pane,
            "outcome": outcome.as_str(),
            "background_work": background_work,
        }),
        timeout,
    )
}

pub fn send_needs_input(
    id: &str,
    label: &str,
    source: &str,
    message: Option<&str>,
    pytty_pane: Option<u64>,
    timeout: Duration,
) -> Result<Value, String> {
    send_request_to(
        &socket_path(),
        &json!({
            "op": "needs_input",
            "id": id,
            "label": label,
            "source": source,
            "message": message,
            "pytty_pane": pytty_pane,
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

/// Returns `(candidates, authoritative)` for PyTTY's scripting IPC socket.
///
/// Inside Flatpak, PyTTY sets `PYTTY_SOCKET=$XDG_RUNTIME_DIR/pytty/ipc.sock` (the path inside
/// the sandbox), whereas host processes reach the same socket at
/// `$XDG_RUNTIME_DIR/.flatpak/com.perkelelabs.PyTTY/xdg-run/pytty/ipc.sock`. When the explicit
/// socket equals the default native path, both Flatpak (preferred) and native candidates are
/// returned so host hooks find Flatpak PyTTY cleanly even if another native PyTTY is running.
pub fn pytty_candidate_sockets(
    override_path: Option<&Path>,
    env_socket: Option<&str>,
    runtime_dir: Option<&str>,
    state_home: Option<&str>,
    home: Option<&str>,
) -> (Vec<PathBuf>, bool) {
    let runtime = runtime_dir.map(str::trim).filter(|s| !s.is_empty());
    let default_native = runtime.map(|rt| PathBuf::from(rt).join("pytty").join("ipc.sock"));
    let flatpak_sock = runtime.map(|rt| {
        PathBuf::from(rt)
            .join(".flatpak")
            .join("com.perkelelabs.PyTTY")
            .join("xdg-run")
            .join("pytty")
            .join("ipc.sock")
    });

    let explicit = override_path
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| {
            env_socket
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
    if let Some(ref explicit_path) = explicit {
        let is_default_native = default_native
            .as_ref()
            .is_some_and(|native| native == explicit_path);
        if !is_default_native {
            return (vec![explicit_path.clone()], true);
        }
    }

    let mut candidates = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    };
    if let Some(p) = flatpak_sock {
        push_unique(p);
    }
    if let Some(p) = default_native {
        push_unique(p);
    }
    if let Some(st) = state_home.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(PathBuf::from(st).join("pytty").join("ipc.sock"));
    } else if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(
            PathBuf::from(h)
                .join(".local")
                .join("state")
                .join("pytty")
                .join("ipc.sock"),
        );
    }
    (candidates, false)
}

#[cfg(target_os = "linux")]
fn pid_ancestors(start_pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut pid = start_pid;
    for _ in 0..32 {
        if pid <= 1 || out.contains(&pid) {
            break;
        }
        out.push(pid);
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            break;
        };
        let Some((ppid, _, _, _)) = crate::bookkeeping::parse_proc_stat_ids(&stat) else {
            break;
        };
        if ppid == pid {
            break;
        }
        pid = ppid;
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn pid_ancestors(_start_pid: u32) -> Vec<u32> {
    Vec::new()
}

fn find_live_pytty_pane(
    path: &Path,
    ancestors: &[u32],
    fallback_pane: Option<u64>,
    timeout: Duration,
) -> Option<Option<u64>> {
    let mut stream = UnixStream::connect(path).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream
        .write_all(b"{\"v\":1,\"id\":1,\"cmd\":\"list\"}\n")
        .ok()?;
    let _ = stream.flush();
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).ok()?;
    let parsed: Value = serde_json::from_str(resp.trim()).ok()?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let windows = parsed.get("result").and_then(Value::as_array)?;
    for w in windows {
        let tab_panes = w
            .get("tabs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| t.get("panes").and_then(Value::as_array))
            .flatten();
        let pinned_panes = w
            .get("pinned")
            .and_then(|p| p.get("panes"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for p in tab_panes.chain(pinned_panes) {
            let Some(pane_id) = p.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if ancestors.is_empty() {
                if fallback_pane == Some(pane_id) {
                    return Some(Some(pane_id));
                }
            } else {
                let pane_pid = p.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                if pane_pid != 0 && ancestors.contains(&pane_pid) {
                    return Some(Some(pane_id));
                }
            }
        }
    }
    Some(None)
}

fn candidate_pytty_sockets(socket_override: Option<&Path>) -> (Vec<PathBuf>, bool) {
    let env_socket = env::var("PYTTY_SOCKET").ok();
    let runtime_dir = env::var("XDG_RUNTIME_DIR").ok();
    let state_home = env::var("XDG_STATE_HOME").ok();
    let home = env::var("HOME").ok();
    pytty_candidate_sockets(
        socket_override,
        env_socket.as_deref(),
        runtime_dir.as_deref(),
        state_home.as_deref(),
        home.as_deref(),
    )
}

fn resolve_pytty_target(
    socket_override: Option<&Path>,
    fallback_pane: Option<u64>,
    pid: Option<u32>,
    timeout: Duration,
) -> Result<(PathBuf, u64), String> {
    let (candidates, _authoritative) = candidate_pytty_sockets(socket_override);
    if candidates.is_empty() {
        return Err("no pytty socket path".to_string());
    }
    let existing: Vec<PathBuf> = candidates.into_iter().filter(|p| p.exists()).collect();
    if existing.is_empty() {
        return Err("no live pytty socket found".to_string());
    }

    let ancestors = pid.map(pid_ancestors).unwrap_or_default();
    let mut any_answered = false;
    for path in &existing {
        match find_live_pytty_pane(path, &ancestors, fallback_pane, timeout) {
            Some(Some(live_pane)) => return Ok((path.clone(), live_pane)),
            Some(None) => any_answered = true,
            None => continue,
        }
    }

    if any_answered {
        return Err("pane not found on any live pytty socket".to_string());
    }
    if existing.len() == 1
        && let Some(pane) = fallback_pane
    {
        return Ok((existing.into_iter().next().unwrap(), pane));
    }
    Err("no responsive pytty socket found".to_string())
}

/// Resolves the live PyTTY pane ID for an agent process, matching its PID ancestry against
/// live PyTTY IPC sockets so stale `PYTTY_PANE` values inherited across PyTTY restarts still
/// jump to the right pane.
pub fn resolve_live_pytty_pane(
    socket_override: Option<&Path>,
    fallback_pane: Option<u64>,
    pid: Option<u32>,
    timeout: Duration,
) -> Option<u64> {
    match resolve_pytty_target(socket_override, fallback_pane, pid, timeout) {
        Ok((_path, live_pane)) => Some(live_pane),
        // A responsive socket explicitly confirmed no matching pane exists: never collide.
        Err(err) if err == "pane not found on any live pytty socket" => None,
        // No live socket answered at all: keep fallback only when available.
        Err(_) => fallback_pane,
    }
}

fn send_pytty_ipc_request(path: &Path, payload: Value, timeout: Duration) -> Result<(), String> {
    let mut stream = UnixStream::connect(path)
        .map_err(|e| format!("failed to connect to pytty socket {}: {e}", path.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let line = format!("{payload}\n");
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("failed to write pytty ipc request: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader
        .read_line(&mut resp)
        .map_err(|e| format!("failed to read pytty ipc reply: {e}"))?;
    let parsed: Value = serde_json::from_str(resp.trim())
        .map_err(|e| format!("invalid pytty ipc reply '{}': {e}", resp.trim()))?;
    if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        let err = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        Err(format!("pytty ipc error: {err}"))
    }
}

/// Sanitizes a title string for PyTTY's `set-pane-title` IPC (single line, no control chars).
pub fn sanitize_pytty_pane_title(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter_map(|c| match c {
            '\r' | '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

fn build_pytty_set_pane_title_payload(pane: u64, title: Option<&str>) -> Value {
    let cleaned = title.and_then(sanitize_pytty_pane_title);
    json!({
        "v": 1,
        "id": 1,
        "cmd": "set-pane-title",
        "pane": pane,
        "title": cleaned,
    })
}

/// Sends PyTTY's `set-pane-title` IPC request so a pane's dynamic reported title follows the
/// active agent session name without overwriting user-set tab titles.
pub fn send_pytty_set_pane_title(
    socket_override: Option<&Path>,
    pane: u64,
    pid: Option<u32>,
    title: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let (path, live_pane) = resolve_pytty_target(socket_override, Some(pane), pid, timeout)?;
    send_pytty_set_pane_title_to(&path, live_pane, title, timeout)
}

fn send_pytty_set_pane_title_to(
    path: &Path,
    pane: u64,
    title: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    send_pytty_ipc_request(
        path,
        build_pytty_set_pane_title_payload(pane, title),
        timeout,
    )
}

/// Sends PyTTY's `set-restore-command` IPC request so a pane restarts with the exact
/// session resume command after a reboot or crash.
pub fn send_pytty_set_restore_command(
    socket_override: Option<&Path>,
    pane: u64,
    pid: Option<u32>,
    command: &[String],
    timeout: Duration,
) -> Result<(), String> {
    if command.is_empty() {
        return Err("empty restore command".to_string());
    }
    let (path, live_pane) = resolve_pytty_target(socket_override, Some(pane), pid, timeout)?;
    send_pytty_set_restore_command_to(&path, live_pane, pid, command, timeout)
}

fn send_pytty_set_restore_command_to(
    path: &Path,
    pane: u64,
    pid: Option<u32>,
    command: &[String],
    timeout: Duration,
) -> Result<(), String> {
    let mut payload = json!({
        "v": 1,
        "id": 1,
        "cmd": "set-restore-command",
        "pane": pane,
        "command": command,
    });
    if let Some(pid) = pid.filter(|&p| p != 0)
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("pid".to_string(), json!(pid));
    }

    send_pytty_ipc_request(path, payload, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_turn_gives_the_defaults_for_missing_fields() {
        assert_eq!(parse_turn(&json!({})), AgentTurn::new("default", "", "cli"));
        assert_eq!(parse_turn(&json!({"detail": " \n "})).detail, None);
    }

    /// Sends one request line to `handle_client` and returns the request that it gives the daemon.
    fn deliver_request(request: Value) -> IpcRequest {
        let (client, server) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || handle_client(server, tx));
        writeln!(&client, "{request}").unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap()
    }

    #[test]
    fn stop_request_without_last_message_gives_none() {
        let request = deliver_request(json!({"op": "stop", "id": "s1", "detail": "Fix the test"}));
        let IpcRequest::Stop {
            turn, last_message, ..
        } = request
        else {
            panic!("expected a stop request, got {request:?}");
        };
        assert_eq!(turn.detail.as_deref(), Some("Fix the test"));
        assert_eq!(last_message, None);
    }

    #[test]
    fn pytty_candidate_sockets_prefers_flatpak_when_socket_is_default_native() {
        let (cands, auth) = pytty_candidate_sockets(
            Some(Path::new("/run/user/1000/pytty/ipc.sock")),
            None,
            Some("/run/user/1000"),
            None,
            Some("/home/mpa"),
        );
        assert!(!auth);
        assert_eq!(
            cands,
            vec![
                PathBuf::from(
                    "/run/user/1000/.flatpak/com.perkelelabs.PyTTY/xdg-run/pytty/ipc.sock"
                ),
                PathBuf::from("/run/user/1000/pytty/ipc.sock"),
                PathBuf::from("/home/mpa/.local/state/pytty/ipc.sock"),
            ]
        );

        let (custom, auth) = pytty_candidate_sockets(
            Some(Path::new("/tmp/custom-pytty.sock")),
            None,
            Some("/run/user/1000"),
            None,
            Some("/home/mpa"),
        );
        assert!(auth);
        assert_eq!(custom, vec![PathBuf::from("/tmp/custom-pytty.sock")]);
    }

    #[test]
    fn send_pytty_set_restore_command_speaks_pytty_v1_json_lines() {
        let sock = PathBuf::from(format!(
            "/tmp/agentleman-pytty-test-{}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(line.trim()).unwrap();
            let _ = writeln!(conn, r#"{{"v":1,"id":1,"ok":true,"result":null}}"#);
            req
        });

        let cmd = vec![
            "agy".to_string(),
            "--dangerously-skip-permissions".to_string(),
            "--resume".to_string(),
            "1a701133".to_string(),
        ];
        send_pytty_set_restore_command_to(&sock, 5, Some(8245), &cmd, Duration::from_secs(2))
            .unwrap();
        let req = srv.join().unwrap();
        let _ = fs::remove_file(&sock);

        assert_eq!(req["v"], json!(1));
        assert_eq!(req["cmd"], json!("set-restore-command"));
        assert_eq!(req["pane"], json!(5));
        assert_eq!(req["pid"], json!(8245));
        assert_eq!(req["command"], json!(cmd));
    }

    #[test]
    fn set_pane_title_payload_sanitizes_and_clears_on_empty() {
        assert_eq!(
            build_pytty_set_pane_title_payload(7, Some("  Fix\tbug\nnow\x07  ")),
            json!({
                "v": 1,
                "id": 1,
                "cmd": "set-pane-title",
                "pane": 7,
                "title": "Fix bug now",
            })
        );
        assert_eq!(
            build_pytty_set_pane_title_payload(7, Some(" \n\t ")),
            json!({
                "v": 1,
                "id": 1,
                "cmd": "set-pane-title",
                "pane": 7,
                "title": Value::Null,
            })
        );
        assert_eq!(
            build_pytty_set_pane_title_payload(7, None),
            json!({
                "v": 1,
                "id": 1,
                "cmd": "set-pane-title",
                "pane": 7,
                "title": Value::Null,
            })
        );
    }

    #[test]
    fn send_pytty_set_pane_title_speaks_pytty_v1_json_lines() {
        let sock = PathBuf::from(format!(
            "/tmp/agentleman-pytty-title-test-{}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(line.trim()).unwrap();
            let _ = writeln!(conn, r#"{{"v":1,"id":1,"ok":true,"result":null}}"#);
            req
        });

        send_pytty_set_pane_title_to(&sock, 9, Some("Investigate\nUI"), Duration::from_secs(2))
            .unwrap();
        let req = srv.join().unwrap();
        let _ = fs::remove_file(&sock);

        assert_eq!(req["v"], json!(1));
        assert_eq!(req["cmd"], json!("set-pane-title"));
        assert_eq!(req["pane"], json!(9));
        assert_eq!(req["title"], json!("Investigate UI"));
    }

    #[test]
    fn find_live_pytty_pane_matches_ancestor_pid_over_stale_pane_id() {
        let sock = PathBuf::from(format!(
            "/tmp/agentleman-pytty-list-test-{}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let _ = writeln!(
                    conn,
                    r#"{{"v":1,"id":1,"ok":true,"result":[{{"tabs":[{{"panes":[{{"id":2,"pid":5572}},{{"id":4,"pid":5643}}]}}],"pinned":{{"panes":[{{"id":9,"pid":9001}}]}}}}]}}"#
                );
            }
        });

        // Stale PYTTY_PANE=4, but live ancestor PID 5572 now sits in pane 2.
        assert_eq!(
            find_live_pytty_pane(&sock, &[7777, 5572], Some(4), Duration::from_secs(2)),
            Some(Some(2))
        );
        // Non-matching ancestor PID on a responsive socket returns None instead of colliding.
        assert_eq!(
            find_live_pytty_pane(&sock, &[8888], Some(4), Duration::from_secs(2)),
            Some(None)
        );
        // Empty ancestors falls back to matching the requested pane ID.
        assert_eq!(
            find_live_pytty_pane(&sock, &[], Some(9), Duration::from_secs(2)),
            Some(Some(9))
        );
        srv.join().unwrap();
        let _ = fs::remove_file(&sock);
    }
}
