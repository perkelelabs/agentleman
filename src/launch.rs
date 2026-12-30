use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bookkeeping::{
    NO_KOPPI_ENV, is_codex_app_server_args, is_non_interactive_agent_args_for, keep_koppi_choice,
    parse_env_truthy, strip_agentleman_launch_prefix, unwrap_agents_codex_args,
    unwrap_tokenhub_run_args, wrap_restore_command_with_launcher,
};

const BURST_WINDOW_MS: u64 = 15_000;
const FIRST_SLOT_HEADSTART_MS: u64 = 4_500;
const STAGGER_STEP_MS: u64 = 1_200;
const DNS_TIMEOUT: Duration = Duration::from_millis(2_500);
const TCP_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_SLICE: Duration = Duration::from_millis(500);
const NON_TTY_MAX_WAIT: Duration = Duration::from_secs(15);
const HUB_MAX_WAIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchState {
    pub burst_start_ms: u64,
    pub slot: u32,
    pub last_exec_ms: u64,
}

impl LaunchState {
    pub fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.split_whitespace();
        let burst_start_ms = parts.next()?.parse::<u64>().ok()?;
        let slot = parts.next()?.parse::<u32>().ok()?;
        let last_exec_ms = parts.next()?.parse::<u64>().ok()?;
        Some(Self {
            burst_start_ms,
            slot,
            last_exec_ms,
        })
    }

    pub fn format(self) -> String {
        format!(
            "{} {} {}\n",
            self.burst_start_ms, self.slot, self.last_exec_ms
        )
    }
}

/// Maps an online agent CLI binary name to the auth host and port it contacts at startup.
pub fn auth_probe_target(program: &str) -> Option<(&'static str, u16)> {
    let base = Path::new(program.trim())
        .file_name()
        .and_then(|s| s.to_str())?;
    match base {
        "agy" => Some(("oauth2.googleapis.com", 443)),
        "claude" => Some(("api.anthropic.com", 443)),
        "codex" => Some(("auth.openai.com", 443)),
        _ => None,
    }
}

/// Resolves the network auth probe target for an `agentleman launch -- <argv...>` command,
/// including `agents codex ...` and `tokenhub run <provider> ...` wrapper invocations.
pub fn auth_probe_target_for_argv(argv: &[String]) -> Option<(&'static str, u16)> {
    if let Some((provider, _)) = unwrap_tokenhub_run_args(argv) {
        return auth_probe_target(provider);
    }
    if unwrap_agents_codex_args(argv).is_some() {
        return Some(("auth.openai.com", 443));
    }
    argv.first().and_then(|p| auth_probe_target(p))
}

/// Returns the stagger bucket name for `agentleman launch -- <argv...>`.
pub fn agent_stagger_name(argv: &[String]) -> Option<&str> {
    if let Some((provider, _)) = unwrap_tokenhub_run_args(argv) {
        return Some(provider);
    }
    if unwrap_agents_codex_args(argv).is_some() {
        return Some("codex");
    }
    argv.first()
        .and_then(|p| Path::new(p.trim()).file_name()?.to_str())
}

/// Pure burst stagger scheduler: slot 0 starts immediately (`Duration::ZERO`), slot 1 waits
/// `FIRST_SLOT_HEADSTART_MS` so the first instance can finish OAuth refresh and write the
/// keyring/DB, and subsequent slots space out by `STAGGER_STEP_MS` (also giving each `agy`
/// process a distinct `cli-YYYYMMDD_HHMMSS.log` timestamp).
pub fn plan_launch_slot(prev: Option<LaunchState>, now_ms: u64) -> (Duration, LaunchState) {
    let is_fresh_burst = match prev {
        None => true,
        Some(st) => {
            now_ms.saturating_sub(st.last_exec_ms) > BURST_WINDOW_MS
                || st.last_exec_ms > now_ms.saturating_add(60_000)
        }
    };
    if is_fresh_burst {
        return (
            Duration::ZERO,
            LaunchState {
                burst_start_ms: now_ms,
                slot: 0,
                last_exec_ms: now_ms,
            },
        );
    }

    let prev = prev.expect("checked above");
    let next_slot = prev.slot.saturating_add(1);
    let target_ms = prev
        .burst_start_ms
        .saturating_add(FIRST_SLOT_HEADSTART_MS)
        .max(prev.last_exec_ms.saturating_add(STAGGER_STEP_MS));
    let delay_ms = target_ms.saturating_sub(now_ms);
    (
        Duration::from_millis(delay_ms),
        LaunchState {
            burst_start_ms: prev.burst_start_ms,
            slot: next_slot,
            last_exec_ms: now_ms.max(target_ms),
        },
    )
}

/// Strips `-r` / `--resume` / `--conversation` from `agy` argv when the target conversation
/// does not exist locally (e.g. a brand-new session before its first turn was saved).
pub fn sanitize_agy_resume_args(argv: Vec<String>, app_data_dir: &Path) -> Vec<String> {
    if argv.is_empty() {
        return argv;
    }
    let (prefix_len, target_args): (usize, &[String]) =
        if let Some(("agy", inner)) = unwrap_tokenhub_run_args(&argv) {
            (argv.len() - inner.len(), inner)
        } else if Path::new(&argv[0]).file_name().and_then(|s| s.to_str()) == Some("agy") {
            (1, &argv[1..])
        } else {
            return argv;
        };
    if target_args.iter().any(|a| a == "--remote-agent") {
        return argv;
    }

    let conv_dir = app_data_dir.join("conversations");
    let has_any_local_conv = fs::read_dir(&conv_dir).ok().is_some_and(|entries| {
        entries.flatten().any(|e| {
            e.path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| matches!(ext, "db" | "pb"))
        })
    });
    if !has_any_local_conv {
        return argv;
    }

    let conv_exists = |id: &str| -> bool {
        let id = id.trim();
        !id.is_empty()
            && !id.contains('/')
            && !id.contains('\\')
            && (conv_dir.join(format!("{id}.db")).exists()
                || conv_dir.join(format!("{id}.pb")).exists()
                || app_data_dir.join("brain").join(id).exists())
    };

    let mut out = Vec::with_capacity(argv.len());
    out.extend(argv[..prefix_len].iter().cloned());
    let mut i = 0;
    let mut after_double_dash = false;
    while i < target_args.len() {
        let arg = &target_args[i];
        if after_double_dash {
            out.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            out.push(arg.clone());
            i += 1;
            continue;
        }
        if matches!(arg.as_str(), "-r" | "--resume" | "--conversation") {
            if let Some(id) = target_args.get(i + 1).filter(|next| !next.starts_with('-')) {
                if conv_exists(id) {
                    out.push(arg.clone());
                    out.push(id.clone());
                }
                i += 2;
                continue;
            }
        } else if let Some((_, id)) = arg
            .split_once('=')
            .filter(|(flag, _)| matches!(*flag, "-r" | "--resume" | "--conversation"))
        {
            if conv_exists(id) {
                out.push(arg.clone());
            }
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn resolve_addrs_with_timeout(host: &str, port: u16, timeout: Duration) -> Vec<SocketAddr> {
    let target = format!("{host}:{port}");
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let addrs = target
            .to_socket_addrs()
            .map(|iter| iter.collect::<Vec<_>>())
            .unwrap_or_default();
        let _ = tx.send(addrs);
    });
    rx.recv_timeout(timeout).unwrap_or_default()
}

fn probe_host_reachable(host: &str, port: u16) -> bool {
    let addrs = resolve_addrs_with_timeout(host, port, DNS_TIMEOUT);
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, TCP_TIMEOUT).is_ok() {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn poll_stdin_enter(timeout: Duration) -> bool {
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let mut pfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
        let mut buf = [0u8; 64];
        let _ = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        return true;
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn poll_stdin_enter(timeout: Duration) -> bool {
    thread::sleep(timeout);
    false
}

fn sleep_or_enter_skip(dur: Duration, is_tty: bool) -> bool {
    let deadline = Instant::now() + dur;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let slice = (deadline - now).min(PROBE_SLICE);
        if is_tty {
            if poll_stdin_enter(slice) {
                return true;
            }
        } else {
            thread::sleep(slice);
        }
    }
}

fn clear_status_line(printed: bool) {
    if printed {
        let mut err = io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K");
        let _ = err.flush();
    }
}

fn wait_for_network(host: &str, port: u16) {
    if probe_host_reachable(host, port) {
        return;
    }

    let is_tty = io::stdin().is_terminal();
    let started = Instant::now();

    loop {
        let elapsed = started.elapsed().as_secs();
        {
            let mut err = io::stderr().lock();
            if is_tty {
                let _ = write!(
                    err,
                    "\r\x1b[2KWaiting for network ({host})... {elapsed}s (Enter = start now, Ctrl+C = cancel)"
                );
            } else {
                let _ = write!(err, "\r\x1b[2KWaiting for network ({host})... {elapsed}s");
            }
            let _ = err.flush();
        }

        if !is_tty && started.elapsed() >= NON_TTY_MAX_WAIT {
            break;
        }
        if sleep_or_enter_skip(PROBE_SLICE, is_tty) {
            break;
        }
        if probe_host_reachable(host, port) {
            break;
        }
    }

    clear_status_line(true);
}

fn launch_lock_paths(agent_base: &str) -> (PathBuf, PathBuf) {
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let safe: String = agent_base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let prefix = if dir == env::temp_dir() {
        #[cfg(target_os = "linux")]
        let uid = unsafe { libc::geteuid() };
        #[cfg(not(target_os = "linux"))]
        let uid = 0u32;
        format!("agentleman-launch-{uid}-{safe}")
    } else {
        format!("agentleman-launch-{safe}")
    };
    (
        dir.join(format!("{prefix}.lock")),
        dir.join(format!("{prefix}.state")),
    )
}

#[cfg(target_os = "linux")]
struct FlockGuard(File);

#[cfg(target_os = "linux")]
impl Drop for FlockGuard {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(target_os = "linux")]
fn acquire_launch_lock(path: &Path) -> io::Result<FlockGuard> {
    use std::os::fd::AsRawFd;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FlockGuard(file))
}

fn reserve_and_wait_stagger(agent_base: &str) {
    let (lock_path, state_path) = launch_lock_paths(agent_base);
    let delay = {
        #[cfg(target_os = "linux")]
        let _lock = acquire_launch_lock(&lock_path).ok();
        let prev = fs::read_to_string(&state_path)
            .ok()
            .and_then(|s| LaunchState::parse(&s));
        let (delay, next) = plan_launch_slot(prev, now_epoch_ms());
        let _ = fs::write(&state_path, next.format());
        delay
    };

    if !delay.is_zero() {
        let is_tty = io::stdin().is_terminal();
        let mut err = io::stderr().lock();
        let secs = delay.as_secs_f32();
        let _ = write!(
            err,
            "\r\x1b[2KStaggering {agent_base} startup ({secs:.1}s)..."
        );
        let _ = err.flush();
        drop(err);
        let _ = sleep_or_enter_skip(delay, is_tty);
        clear_status_line(true);
    }
}

fn default_agy_app_data_dir() -> Option<PathBuf> {
    let home = env::var_os("HOME").filter(|s| !s.is_empty())?;
    Some(PathBuf::from(home).join(".gemini").join("antigravity-cli"))
}

/// Stable host path to `agentleman` for PyTTY restore commands (preferring `$HOME/.local/bin/agentleman`
/// over `current_exe()`, which could be transient or inside a container mount).
pub fn stable_agentleman_path() -> PathBuf {
    if let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty()) {
        let local = PathBuf::from(home)
            .join(".local")
            .join("bin")
            .join("agentleman");
        if local.is_file() {
            return local;
        }
    }
    env::current_exe().unwrap_or_else(|_| PathBuf::from("agentleman"))
}

/// Pure guard for deciding whether `agentleman launch` should register its wrapped command
/// on the enclosing PyTTY pane before `exec()`.
pub fn should_register_pytty_restore_before_exec(
    argv: &[String],
    pytty_pane: Option<&str>,
    nested_delegate: Option<&str>,
    ignore_env: bool,
) -> Option<u64> {
    if ignore_env || parse_env_truthy(nested_delegate) {
        return None;
    }
    auth_probe_target_for_argv(argv)?;
    let (provider_hint, effective_owned): (Option<&str>, Vec<String>) =
        if let Some((provider, inner)) = unwrap_tokenhub_run_args(argv) {
            let mut normalized = Vec::with_capacity(inner.len() + 1);
            if inner
                .first()
                .is_none_or(|a| Path::new(a).file_name().and_then(|s| s.to_str()) != Some(provider))
            {
                normalized.push(provider.to_string());
            }
            normalized.extend(inner.iter().cloned());
            (Some(provider), normalized)
        } else if let Some((_, inner)) = unwrap_agents_codex_args(argv) {
            (Some("codex"), inner.to_vec())
        } else {
            (None, argv.to_vec())
        };
    if is_non_interactive_agent_args_for(provider_hint, &effective_owned)
        || is_codex_app_server_args(&effective_owned)
    {
        return None;
    }
    pytty_pane
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&p| p != 0)
}

fn register_pytty_restore_before_exec(argv: &[String], is_without_koppi: bool) {
    let pytty_pane = env::var("PYTTY_PANE").ok();
    let nested = env::var("AGY_NESTED_DELEGATE").ok();
    let ignore_env = parse_env_truthy(env::var("AGENTLEMAN_IGNORE").ok().as_deref())
        || parse_env_truthy(env::var("AGENTLEMAN_DISABLE").ok().as_deref());
    let Some(pane_id) = should_register_pytty_restore_before_exec(
        argv,
        pytty_pane.as_deref(),
        nested.as_deref(),
        ignore_env,
    ) else {
        return;
    };

    let pytty_socket = env::var("PYTTY_SOCKET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let wrapped = keep_koppi_choice(
        wrap_restore_command_with_launcher(&stable_agentleman_path(), argv.to_vec()),
        is_without_koppi,
    );
    let _ = crate::ipc::send_pytty_set_restore_command(
        pytty_socket.as_deref(),
        pane_id,
        Some(std::process::id()),
        &wrapped,
        Duration::from_millis(150),
    );
}

/// Wraps a bare `agy`, `claude`, `codex` or `agents codex` command with
/// `<tokenhub> run <provider> --auto`. `--auto` keeps restored panes from stopping at the
/// account picker; `pick` leaves it out for the `a`, `c` and `x` wrappers. Returns `None` for
/// commands that already run through the hub and for commands the hub does not serve.
pub fn wrap_with_tokenhub(tokenhub: &str, argv: &[String], pick: bool) -> Option<Vec<String>> {
    if unwrap_tokenhub_run_args(argv).is_some() {
        return None;
    }
    let s = |v: &str| v.to_string();
    if let Some((agents_bin, inner)) = unwrap_agents_codex_args(argv) {
        if is_codex_app_server_args(inner) {
            return None;
        }
        let mut out = vec![s(tokenhub), s("run"), s("codex")];
        if !pick {
            out.push(s("--auto"));
        }
        out.extend([s("--bin"), s(agents_bin), s("--")]);
        out.extend(inner.iter().cloned());
        return Some(out);
    }
    let program = argv.first()?;
    let name = Path::new(program).file_name()?.to_str()?;
    let provider = name
        .strip_suffix("-koppi")
        .or_else(|| name.strip_suffix("-box"))
        .unwrap_or(name);
    if !matches!(provider, "agy" | "claude" | "codex")
        || (provider == "codex" && is_codex_app_server_args(argv))
    {
        return None;
    }
    let mut out = vec![s(tokenhub), s("run"), s(provider)];
    if !pick {
        out.push(s("--auto"));
    }
    if program.contains('/') {
        out.extend([s("--bin"), program.clone()]);
    }
    out.push(s("--"));
    // The hub adds its own `--no-server` to agy, and restore commands captured it.
    out.extend(
        argv[1..]
            .iter()
            .filter(|a| provider != "agy" || a.as_str() != "--no-server")
            .cloned(),
    );
    Some(out)
}

/// Set by the `a`, `c` and `x` wrappers to get the account picker of tokenhub.
const PICK_ENV: &str = "TOKENHUB_PICK";

fn tokenhub_path() -> Option<PathBuf> {
    if env::var_os("TOKENHUB_DISABLE").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let home = env::var_os("HOME").filter(|s| !s.is_empty())?;
    let path = PathBuf::from(home).join(".local/bin/tokenhub");
    path.is_file().then_some(path)
}

fn tokenhub_ping(tokenhub: &Path) -> bool {
    Command::new(tokenhub)
        .arg("ping")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success())
}

/// Pings the hub until it answers, because the tailnet can come up after the network when panes
/// are restored at boot. Returns `false` after `max_wait` (`None`: waits until Ctrl-C).
fn wait_for_tokenhub(ping: impl Fn() -> bool, max_wait: Option<Duration>) -> bool {
    let started = Instant::now();
    let mut printed = false;
    let ok = loop {
        if ping() {
            break true;
        }
        if max_wait.is_some_and(|max| started.elapsed() >= max) {
            break false;
        }
        let mut err = io::stderr().lock();
        let _ = write!(
            err,
            "\r\x1b[2KWaiting for tokenhub... {}s (Ctrl-C = stop)",
            started.elapsed().as_secs()
        );
        let _ = err.flush();
        drop(err);
        printed = true;
        thread::sleep(PROBE_SLICE);
    };
    clear_status_line(printed);
    ok
}

/// Routes `argv` through tokenhub. Never falls back to the local credentials: a session would keep
/// them for its whole life and fail when they expire. Returns `None` when the hub does not answer
/// and there is no terminal to wait in.
fn route_through_tokenhub(argv: Vec<String>, pick: bool) -> Option<Vec<String>> {
    let Some(tokenhub) = tokenhub_path() else {
        return Some(argv);
    };
    let Some(wrapped) = tokenhub
        .to_str()
        .and_then(|t| wrap_with_tokenhub(t, &argv, pick))
    else {
        return Some(argv);
    };
    let attended = io::stdin().is_terminal() && io::stdout().is_terminal();
    let max_wait = (!attended).then_some(HUB_MAX_WAIT);
    wait_for_tokenhub(|| tokenhub_ping(&tokenhub), max_wait).then_some(wrapped)
}

/// Returns `true` when `argv` starts Claude Code directly in the home directory. Claude never
/// saves trust for it, so its trust dialog would stop every restored session.
fn needs_home_trust_skip(argv: &[String], cwd: &Path, home: &Path) -> bool {
    agent_stagger_name(argv) == Some("claude") && cwd == home
}

/// The agent of `argv` in a koppi: `claude-koppi`, `codex-koppi` or `agy-koppi` in the place of the program, when
/// `find` has it.
pub fn wrap_with_koppi(
    argv: &[String],
    find: impl Fn(&str) -> Option<String>,
) -> Option<Vec<String>> {
    if unwrap_tokenhub_run_args(argv).is_some() {
        return None;
    }
    let (provider, args) = match unwrap_agents_codex_args(argv) {
        Some((_, inner)) => ("codex", &inner[1..]),
        None => (Path::new(argv.first()?).file_name()?.to_str()?, &argv[1..]),
    };
    if !matches!(provider, "agy" | "claude" | "codex")
        || (provider == "codex" && is_codex_app_server_args(argv))
    {
        return None;
    }
    let mut out = vec![find(&format!("{provider}-koppi"))?];
    out.extend(args.iter().cloned());
    Some(out)
}

fn local_program(name: &str) -> Option<String> {
    let path = PathBuf::from(env::var_os("HOME")?)
        .join(".local/bin")
        .join(name);
    path.is_file().then(|| path.to_str().map(str::to_string))?
}

pub fn run_launch(raw_command: &[String], no_koppi: bool) -> ExitCode {
    let is_without_koppi = no_koppi
        || NO_KOPPI_ENV
            .iter()
            .any(|name| parse_env_truthy(env::var(name).ok().as_deref()));
    if is_without_koppi {
        // The agent has it in its environment, so that its hooks find the choice.
        // SAFETY: no other thread is there yet.
        unsafe { env::set_var(NO_KOPPI_ENV[0], "1") };
    }
    let stripped = strip_agentleman_launch_prefix(raw_command);
    if stripped.is_empty() {
        eprintln!("agentleman launch: missing command");
        return ExitCode::FAILURE;
    }

    let mut argv = stripped.to_vec();
    let probe_target = auth_probe_target_for_argv(&argv);
    let is_online_agent = probe_target.is_some();
    if let Some((host, port)) = probe_target {
        wait_for_network(host, port);
        if let Some(base) = agent_stagger_name(&argv) {
            reserve_and_wait_stagger(base);
        }
    }

    if let Some(app_data_dir) = default_agy_app_data_dir() {
        argv = sanitize_agy_resume_args(argv, &app_data_dir);
    }

    if is_online_agent {
        // Register the command without the hub: each launch decides the routing again.
        register_pytty_restore_before_exec(&argv, is_without_koppi);
        let pick = env::var_os(PICK_ENV).is_some_and(|v| !v.is_empty());
        if !is_without_koppi && let Some(isolated) = wrap_with_koppi(&argv, local_program) {
            argv = isolated;
        }
        let Some(routed) = route_through_tokenhub(argv, pick) else {
            eprintln!(
                "agentleman launch: tokenhub does not answer, so the agent was not started \
                 (TOKENHUB_DISABLE=1 starts it with the local credentials)"
            );
            return ExitCode::FAILURE;
        };
        argv = routed;
    }
    // Only for this launch, not for agents that start in the session.
    // SAFETY: the launcher is about to exec; only a finished or stuck DNS probe thread
    // can still exist, and `remove_var` takes the std environment lock.
    unsafe { env::remove_var(PICK_ENV) };

    if let (Ok(cwd), Some(home)) = (env::current_dir(), env::var_os("HOME"))
        && needs_home_trust_skip(&argv, &cwd, Path::new(&home))
    {
        // SAFETY: the launcher is about to exec; only a finished or stuck DNS probe thread
        // can still exist, and `set_var` takes the std environment lock.
        unsafe { env::set_var("CLAUDE_CODE_SANDBOXED", "1") };
    }

    let program = &argv[0];
    let args = &argv[1..];
    emit_osc7_cwd_if_tty();
    let err = Command::new(program).args(args).exec();
    if err.kind() == io::ErrorKind::NotFound
        && !program.contains('/')
        && let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty())
    {
        let fallback = PathBuf::from(home).join(".local").join("bin").join(program);
        if fallback.is_file() {
            let err2 = Command::new(&fallback).args(args).exec();
            eprintln!(
                "agentleman launch: failed to exec {}: {err2}",
                fallback.display()
            );
            return ExitCode::FAILURE;
        }
    }
    eprintln!("agentleman launch: failed to exec {program}: {err}");
    ExitCode::FAILURE
}

/// Formats an OSC 7 working-directory escape sequence (`\x1b]7;file://<host><encoded_path>\x07`)
/// so terminals attach `cwd` even when a foreground process runs directly without a shell.
pub fn format_osc7_cwd(host: &str, cwd: &Path) -> Option<String> {
    if !cwd.is_absolute() {
        return None;
    }
    let path_str = cwd.to_str()?;
    let clean_host: String = host
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    let mut encoded = String::with_capacity(path_str.len());
    for &b in path_str.as_bytes() {
        if matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/'
        ) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    Some(format!("\x1b]7;file://{clean_host}{encoded}\x07"))
}

fn emit_osc7_cwd_if_tty() {
    if !io::stdout().is_terminal() {
        return;
    }
    let Ok(cwd) = env::current_dir() else {
        return;
    };
    let host = fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("HOSTNAME").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_default();
    if let Some(seq) = format_osc7_cwd(&host, &cwd) {
        let mut out = io::stdout();
        let _ = out.write_all(seq.as_bytes());
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn waits_for_tokenhub_until_it_answers_or_the_limit() {
        let pings = std::cell::Cell::new(0);
        let up_at = |n: u32| {
            pings.set(0);
            let pings = &pings;
            move || {
                pings.set(pings.get() + 1);
                pings.get() >= n
            }
        };
        assert!(wait_for_tokenhub(up_at(3), None));
        assert_eq!(pings.get(), 3);
        assert!(!wait_for_tokenhub(up_at(9), Some(Duration::ZERO)));
        assert_eq!(pings.get(), 1);
    }

    #[test]
    fn an_agent_goes_into_a_box_and_through_the_hub() {
        let find = |name: &str| Some(format!("/h/{name}"));
        let isolated = wrap_with_koppi(&s(&["claude", "--foo"]), find).unwrap();
        assert_eq!(isolated, s(&["/h/claude-koppi", "--foo"]));
        assert_eq!(
            wrap_with_tokenhub("/h/tokenhub", &isolated, false),
            Some(s(&[
                "/h/tokenhub",
                "run",
                "claude",
                "--auto",
                "--bin",
                "/h/claude-koppi",
                "--",
                "--foo"
            ]))
        );
        let codex = wrap_with_koppi(&s(&["/b/agents", "codex", "resume", "id"]), find).unwrap();
        assert_eq!(codex, s(&["/h/codex-koppi", "resume", "id"]));
        assert_eq!(wrap_with_koppi(&s(&["claude"]), |_| None), None);
        assert_eq!(wrap_with_koppi(&s(&["vim"]), find), None);
    }

    #[test]
    fn wrap_with_tokenhub_routes_restored_agents_through_the_hub() {
        let hub = "/h/tokenhub";
        assert_eq!(
            wrap_with_tokenhub(hub, &s(&["claude", "--foo", "--resume", "id"]), false),
            Some(s(&[
                hub, "run", "claude", "--auto", "--", "--foo", "--resume", "id"
            ]))
        );
        assert_eq!(
            wrap_with_tokenhub(hub, &s(&["/o/agy", "--no-server", "--resume", "id"]), false),
            Some(s(&[
                hub, "run", "agy", "--auto", "--bin", "/o/agy", "--", "--resume", "id"
            ]))
        );
        let codex =
            wrap_with_tokenhub(hub, &s(&["/b/agents", "codex", "resume", "id"]), false).unwrap();
        assert_eq!(
            codex,
            s(&[
                hub,
                "run",
                "codex",
                "--auto",
                "--bin",
                "/b/agents",
                "--",
                "codex",
                "resume",
                "id"
            ])
        );
        // Already routed, not an agent, or a server without a terminal: unchanged.
        assert_eq!(wrap_with_tokenhub(hub, &codex, false), None);
        assert_eq!(wrap_with_tokenhub(hub, &s(&["vim", "a"]), false), None);
        assert_eq!(
            wrap_with_tokenhub(hub, &s(&["codex", "app-server"]), false),
            None
        );
        assert_eq!(wrap_with_tokenhub(hub, &[], false), None);
        // The wrappers want the picker.
        assert_eq!(
            wrap_with_tokenhub(hub, &s(&["claude", "--foo"]), true),
            Some(s(&[hub, "run", "claude", "--", "--foo"]))
        );
        assert_eq!(
            wrap_with_tokenhub(hub, &s(&["/b/agents", "codex"]), true),
            Some(s(&[
                hub,
                "run",
                "codex",
                "--bin",
                "/b/agents",
                "--",
                "codex"
            ]))
        );
    }

    #[test]
    fn home_trust_skip_is_only_for_claude_in_the_home_directory() {
        let home = Path::new("/home/u");
        let hub = s(&[
            "/h/tokenhub",
            "run",
            "claude",
            "--auto",
            "--",
            "--resume",
            "id",
        ]);
        assert!(needs_home_trust_skip(&hub, home, home));
        assert!(needs_home_trust_skip(&s(&["claude"]), home, home));
        assert!(!needs_home_trust_skip(&hub, Path::new("/home/u/dev"), home));
        assert!(!needs_home_trust_skip(&s(&["agy"]), home, home));
    }

    #[test]
    fn auth_probe_target_maps_known_online_agents() {
        assert_eq!(
            auth_probe_target("agy"),
            Some(("oauth2.googleapis.com", 443))
        );
        assert_eq!(
            auth_probe_target("/home/mpa/.local/bin/agy"),
            Some(("oauth2.googleapis.com", 443))
        );
        assert_eq!(
            auth_probe_target("claude"),
            Some(("api.anthropic.com", 443))
        );
        assert_eq!(auth_probe_target("codex"), Some(("auth.openai.com", 443)));
        assert_eq!(auth_probe_target("/usr/bin/true"), None);
        assert_eq!(auth_probe_target("zsh"), None);
    }

    #[test]
    fn plan_launch_slot_starts_fresh_and_staggers_burst() {
        let (d0, s0) = plan_launch_slot(None, 10_000);
        assert_eq!(d0, Duration::ZERO);
        assert_eq!(
            s0,
            LaunchState {
                burst_start_ms: 10_000,
                slot: 0,
                last_exec_ms: 10_000,
            }
        );

        // Second launch 200ms later waits until burst_start + 4500ms = 14_500ms (4300ms delay)
        let (d1, s1) = plan_launch_slot(Some(s0), 10_200);
        assert_eq!(d1, Duration::from_millis(4_300));
        assert_eq!(s1.slot, 1);
        assert_eq!(s1.last_exec_ms, 14_500);

        // Third launch 300ms later schedules 1200ms after slot 1 => 15_700ms (5400ms delay)
        let (d2, s2) = plan_launch_slot(Some(s1), 10_300);
        assert_eq!(d2, Duration::from_millis(5_400));
        assert_eq!(s2.slot, 2);
        assert_eq!(s2.last_exec_ms, 15_700);

        // After > 15s idle, a new burst begins cleanly at slot 0 with zero delay
        let (d_next, s_next) = plan_launch_slot(Some(s2), 35_000);
        assert_eq!(d_next, Duration::ZERO);
        assert_eq!(s_next.slot, 0);
        assert_eq!(s_next.burst_start_ms, 35_000);
    }

    #[test]
    fn launch_state_round_trips() {
        let st = LaunchState {
            burst_start_ms: 123456,
            slot: 4,
            last_exec_ms: 130000,
        };
        assert_eq!(LaunchState::parse(&st.format()), Some(st));
        assert_eq!(LaunchState::parse("bad"), None);
    }

    #[test]
    fn sanitize_agy_resume_args_drops_missing_conversation_when_store_exists() {
        let tmp = env::temp_dir().join(format!("agentleman-launch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("conversations")).unwrap();
        fs::write(tmp.join("conversations").join("existing-id.db"), b"").unwrap();
        fs::create_dir_all(tmp.join("brain").join("brain-only-id")).unwrap();

        assert_eq!(
            sanitize_agy_resume_args(
                s(&[
                    "agy",
                    "--dangerously-skip-permissions",
                    "--resume",
                    "missing-id"
                ]),
                &tmp
            ),
            s(&["agy", "--dangerously-skip-permissions"])
        );
        assert_eq!(
            sanitize_agy_resume_args(
                s(&[
                    "agy",
                    "--dangerously-skip-permissions",
                    "--resume",
                    "existing-id"
                ]),
                &tmp
            ),
            s(&[
                "agy",
                "--dangerously-skip-permissions",
                "--resume",
                "existing-id"
            ])
        );
        assert_eq!(
            sanitize_agy_resume_args(s(&["agy", "--resume=brain-only-id"]), &tmp),
            s(&["agy", "--resume=brain-only-id"])
        );
        assert_eq!(
            sanitize_agy_resume_args(
                s(&["agy", "--remote-agent", "--resume", "missing-id"]),
                &tmp
            ),
            s(&["agy", "--remote-agent", "--resume", "missing-id"])
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn should_register_pytty_restore_before_exec_filters_properly() {
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["agy", "--dangerously-skip-permissions"]),
                Some("7"),
                None,
                false,
            ),
            Some(7)
        );
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["agy", "-p", "hello"]),
                Some("7"),
                None,
                false,
            ),
            None
        );
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["agy", "--dangerously-skip-permissions"]),
                Some("7"),
                Some("1"),
                false,
            ),
            None
        );
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["agy", "--dangerously-skip-permissions"]),
                None,
                None,
                false,
            ),
            None
        );
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["agy", "--dangerously-skip-permissions"]),
                Some("7"),
                None,
                true,
            ),
            None
        );

        let proxied_codex = s(&[
            "/home/mpa/.local/bin/agents",
            "codex",
            "--dangerously-bypass-approvals-and-sandbox",
            "resume",
            "01a27540-134b-7341-9f68-b9edfeb9db6b",
        ]);
        assert_eq!(
            auth_probe_target_for_argv(&proxied_codex),
            Some(("auth.openai.com", 443))
        );
        assert_eq!(agent_stagger_name(&proxied_codex), Some("codex"));
        assert_eq!(
            should_register_pytty_restore_before_exec(&proxied_codex, Some("11"), None, false),
            Some(11)
        );
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["agents", "codex", "exec", "hi"]),
                Some("11"),
                None,
                false,
            ),
            None
        );

        let hub_agy = s(&[
            "/home/mpa/.local/bin/tokenhub",
            "run",
            "agy",
            "--",
            "--dangerously-skip-permissions",
        ]);
        assert_eq!(
            auth_probe_target_for_argv(&hub_agy),
            Some(("oauth2.googleapis.com", 443))
        );
        assert_eq!(agent_stagger_name(&hub_agy), Some("agy"));
        assert_eq!(
            should_register_pytty_restore_before_exec(&hub_agy, Some("9"), None, false),
            Some(9)
        );
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["tokenhub", "run", "agy", "--", "-p", "hi"]),
                Some("9"),
                None,
                false,
            ),
            None
        );

        let hub_codex = s(&[
            "/home/mpa/.local/bin/tokenhub",
            "run",
            "codex",
            "--bin",
            "/home/mpa/.local/bin/agents",
            "--",
            "codex",
            "--dangerously-bypass-approvals-and-sandbox",
        ]);
        assert_eq!(
            auth_probe_target_for_argv(&hub_codex),
            Some(("auth.openai.com", 443))
        );
        assert_eq!(agent_stagger_name(&hub_codex), Some("codex"));
        assert_eq!(
            should_register_pytty_restore_before_exec(&hub_codex, Some("12"), None, false),
            Some(12)
        );
        assert_eq!(
            should_register_pytty_restore_before_exec(
                &s(&["tokenhub", "run", "codex", "--", "codex", "exec", "hi"]),
                Some("12"),
                None,
                false,
            ),
            None
        );
    }

    #[test]
    fn sanitize_agy_resume_args_handles_tokenhub_wrapper() {
        let tmp =
            env::temp_dir().join(format!("agentleman-launch-hub-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("conversations")).unwrap();
        fs::write(tmp.join("conversations").join("existing-id.db"), b"").unwrap();

        assert_eq!(
            sanitize_agy_resume_args(
                s(&[
                    "/home/mpa/.local/bin/tokenhub",
                    "run",
                    "agy",
                    "--",
                    "--dangerously-skip-permissions",
                    "--resume",
                    "missing-id",
                ]),
                &tmp
            ),
            s(&[
                "/home/mpa/.local/bin/tokenhub",
                "run",
                "agy",
                "--",
                "--dangerously-skip-permissions",
            ])
        );
        assert_eq!(
            sanitize_agy_resume_args(
                s(&[
                    "/home/mpa/.local/bin/tokenhub",
                    "run",
                    "agy",
                    "--",
                    "--dangerously-skip-permissions",
                    "--resume",
                    "existing-id",
                ]),
                &tmp
            ),
            s(&[
                "/home/mpa/.local/bin/tokenhub",
                "run",
                "agy",
                "--",
                "--dangerously-skip-permissions",
                "--resume",
                "existing-id",
            ])
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn format_osc7_cwd_encodes_absolute_paths_and_rejects_relative() {
        assert_eq!(
            format_osc7_cwd("x\n", Path::new("/home/mpa/dev/pkilo")),
            Some("\x1b]7;file://x/home/mpa/dev/pkilo\x07".to_owned())
        );
        assert_eq!(
            format_osc7_cwd("my host", Path::new("/home/mpa/oma kansio/äö")),
            Some("\x1b]7;file://myhost/home/mpa/oma%20kansio/%C3%A4%C3%B6\x07".to_owned())
        );
        assert_eq!(
            format_osc7_cwd("", Path::new("/tmp")),
            Some("\x1b]7;file:///tmp\x07".to_owned())
        );
        assert_eq!(format_osc7_cwd("x", Path::new("relative/dir")), None);
    }
}
