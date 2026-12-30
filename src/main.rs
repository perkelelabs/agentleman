mod bookkeeping;
mod common;
mod daemon;
mod ipc;
mod launch;
mod platform;
mod state;

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use clap::{Parser, Subcommand, ValueEnum};

use bookkeeping::{
    AgentOutcome, AgentTurn, BookkeeperConfig, HookAction, HookEnvContext, HookEvent,
    HookFilterDecision, build_agent_base_command, build_agent_restore_command,
    codex_config_has_trusted_hooks, extract_hook_cwd, extract_hook_transcript,
    hook_stdout_response, is_codex_app_server_args, is_non_interactive_agent_args_for,
    keep_koppi_choice, merge_agy_hooks_json, merge_claude_settings_json, merge_codex_hooks_json,
    parse_env_truthy, parse_hook_payload, payload_is_subagent, pytty_restore_owner_pid,
    remove_agy_hooks_json, remove_claude_settings_json, remove_codex_hooks_json,
    render_systemd_unit, should_track_hook, wrap_codex_restore_with_agents,
    wrap_restore_command_with_launcher,
};
use common::{LidLedMode, SensorReading, SideLedMode, WakeConfig, format_duration, parse_duration};
use daemon::DaemonConfig;
use platform::WakeGuard;
use state::{
    ClosedSessionSummary, ClosedSessionTracker, GuardConfig, GuardState, LidAction, LidTestTracker,
    NetTracker, SoundKind, StopReason, SuspendDecision, SuspendGateInput, evaluate_suspend_gate,
};

const DIVIDER: &str = "──────────────────────────────────────────────────────────────────────";

#[derive(Clone, Copy)]
struct Style {
    color: bool,
}

impl Style {
    fn stdout() -> Self {
        Self {
            color: io::stdout().is_terminal(),
        }
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    fn cyan(&self, text: &str) -> String {
        self.wrap("36", text)
    }

    fn yellow(&self, text: &str) -> String {
        self.wrap("33", text)
    }

    fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    fn divider(&self) -> String {
        self.dim(DIVIDER)
    }
}

fn format_live_status(
    style: Style,
    elapsed: Duration,
    max_duration: Option<Duration>,
    closed_since: Option<Duration>,
    reading: &SensorReading,
    net_short: Option<&str>,
    overheat_warning: bool,
    active_agents: Option<usize>,
) -> String {
    let elapsed_str = format_duration(elapsed);
    let timer = match max_duration {
        Some(limit) => {
            let rem = limit.saturating_sub(elapsed);
            format!("{elapsed_str} (-{})", format_duration(rem))
        }
        None => elapsed_str,
    };

    let state_badge = match closed_since {
        Some(since) => {
            let dur = format_duration(elapsed.saturating_sub(since));
            style.cyan(&format!("closed {dur}"))
        }
        None => style.green("armed"),
    };

    let mut cols = Vec::new();

    if let Some(n) = active_agents {
        if n > 0 {
            let word = if n == 1 { "agent" } else { "agents" };
            cols.push(style.cyan(&format!("{n} {word}")));
        }
    }

    if let Some(t) = reading.temp_c {
        let s = format!("{t:.1}°C");
        cols.push(if overheat_warning {
            style.red(&format!("{s} HOT!"))
        } else {
            s
        });
    }

    if let Some(pct) = reading.battery_pct {
        let icon = match reading.battery_status.as_deref() {
            Some(s) if s.eq_ignore_ascii_case("charging") => "⚡",
            Some(s) if s.eq_ignore_ascii_case("full") => "🔌",
            Some(s) if s.eq_ignore_ascii_case("not charging") => "🔌",
            _ => "🔋",
        };
        if let Some(w) = reading.power_watts {
            cols.push(format!("{icon} {pct}% ({w:.1}W)"));
        } else {
            cols.push(format!("{icon} {pct}%"));
        }
    }

    if let Some(ref prof) = reading.power_profile {
        cols.push(prof.clone());
    }

    if let Some(net) = net_short {
        cols.push(net.to_string());
    } else if let Some(ref iface) = reading.net_iface {
        cols.push(iface.clone());
    }

    let sep = style.dim(" | ");
    let right = cols.join(&sep);
    format!(
        "  {}  {}{}{}",
        style.dim(&format!("[{timer}]")),
        state_badge,
        if right.is_empty() { "" } else { &sep },
        right
    )
}

fn print_closed_session_block(
    style: Style,
    session: &ClosedSessionSummary,
    net: Option<&NetTracker>,
) {
    let header_idx = style.bold(&style.cyan(&format!("#{}", session.index)));
    let span = style.dim(&format!(
        "{} -> {}",
        format_duration(session.started_at),
        format_duration(session.ended_at)
    ));
    let dur = style.bold(&format!("({})", format_duration(session.duration)));
    println!("  {header_idx}  closed {span}  {dur}");

    if let Some(tracker) = net {
        if let Some(metrics) = tracker.format_metrics() {
            let styled_metrics = if tracker.lost == 0 {
                style.green(&metrics)
            } else if tracker.loss_pct() < 20.0 {
                style.yellow(&metrics)
            } else {
                style.red(&metrics)
            };
            println!("      {}  {styled_metrics}", style.dim("net   "));
        }
    }

    if let Some(power) = session.format_power_line() {
        println!("      {}  {power}", style.dim("power "));
    }

    for w in &session.warnings {
        println!("      {}  {}", style.yellow("warn  "), w);
    }

    println!("{}", style.divider());
}

pub(crate) struct NetProbeGuard {
    started: Instant,
    stop: Arc<(Mutex<bool>, Condvar)>,
    tracker: Arc<Mutex<NetTracker>>,
}

impl NetProbeGuard {
    pub(crate) fn start(host: String, interval: Duration) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let tracker = Arc::new(Mutex::new(NetTracker::default()));
        let stop_bg = Arc::clone(&stop);
        let tracker_bg = Arc::clone(&tracker);

        let _ = thread::Builder::new()
            .name("net-probe".to_string())
            .spawn(move || {
                // Brief initial delay after lid close so network/lid transition settles
                if wait_probe_stop(&stop_bg, Duration::from_secs(1)) {
                    return;
                }
                loop {
                    let sample = platform::ping_once(&host);
                    if let Ok(mut t) = tracker_bg.lock() {
                        t.record(sample);
                    }
                    if wait_probe_stop(&stop_bg, interval) {
                        break;
                    }
                }
            });

        Self {
            started: Instant::now(),
            stop,
            tracker,
        }
    }

    fn signal_stop(&self) {
        if let Ok(mut flag) = self.stop.0.lock() {
            *flag = true;
            self.stop.1.notify_all();
        }
    }

    fn latest_short(&self) -> Option<String> {
        self.tracker.lock().ok()?.format_short()
    }

    pub(crate) fn is_down(&self) -> bool {
        self.tracker
            .lock()
            .map(|t| t.is_latest_down())
            .unwrap_or(false)
    }

    pub(crate) fn finish(self) -> (Duration, NetTracker) {
        self.signal_stop();
        let elapsed = self.started.elapsed();
        let snapshot = self.tracker.lock().map(|t| t.clone()).unwrap_or_default();
        (elapsed, snapshot)
    }
}

impl Drop for NetProbeGuard {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn wait_probe_stop(stop: &(Mutex<bool>, Condvar), dur: Duration) -> bool {
    let Ok(guard) = stop.0.lock() else {
        return true;
    };
    if *guard {
        return true;
    }
    let (guard, _) = stop
        .1
        .wait_timeout_while(guard, dur, |stopped| !*stopped)
        .unwrap_or_else(|e| e.into_inner());
    *guard
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliLidLedMode {
    /// Calm double-pulse heartbeat (default on ThinkPads, works without root)
    Heartbeat,
    /// Steady slow blink (uses hardware EC blink if writable, else low-CPU D-Bus)
    Blink,
    /// Smooth software PWM breathe (requires direct sysfs write access; falls back to heartbeat)
    Breathe,
    /// Do not touch the lid LED
    Off,
}

impl From<CliLidLedMode> for LidLedMode {
    fn from(m: CliLidLedMode) -> Self {
        match m {
            CliLidLedMode::Heartbeat => LidLedMode::Heartbeat,
            CliLidLedMode::Blink => LidLedMode::Blink,
            CliLidLedMode::Breathe => LidLedMode::Breathe,
            CliLidLedMode::Off => LidLedMode::Off,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliSideLedMode {
    /// Pulse white (EC LED 2) in lockstep with the lid heartbeat (default)
    White,
    /// White when healthy, orange if net is down, CPU is hot, or battery is low
    Auto,
    /// Pulse orange (EC LED 1) while closed
    Orange,
    /// Pulse warm amber (EC LED 1 + LED 2) while closed
    Amber,
    /// Loop white -> orange -> amber -> white in lockstep with the heartbeat
    Cycle,
    /// Do not touch the side LED
    Off,
}

impl From<CliSideLedMode> for SideLedMode {
    fn from(m: CliSideLedMode) -> Self {
        match m {
            CliSideLedMode::Cycle => SideLedMode::Cycle,
            CliSideLedMode::Auto => SideLedMode::Auto,
            CliSideLedMode::White => SideLedMode::White,
            CliSideLedMode::Orange => SideLedMode::Orange,
            CliSideLedMode::Amber => SideLedMode::Amber,
            CliSideLedMode::Off => SideLedMode::Off,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliOutcome {
    Done,
    Error,
    Canceled,
}

impl From<CliOutcome> for AgentOutcome {
    fn from(o: CliOutcome) -> Self {
        match o {
            CliOutcome::Done => AgentOutcome::Done,
            CliOutcome::Error => AgentOutcome::Error,
            CliOutcome::Canceled => AgentOutcome::Canceled,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliHookEvent {
    Start,
    Stop,
    NeedsInput,
}

impl From<CliHookEvent> for HookEvent {
    fn from(e: CliHookEvent) -> Self {
        match e {
            CliHookEvent::Start => HookEvent::Start,
            CliHookEvent::Stop => HookEvent::Stop,
            CliHookEvent::NeedsInput => HookEvent::NeedsInput,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliSoundKind {
    LidClose,
    Sleep,
    UrgentSleep,
    AgentDone,
    AllDone,
    AgentError,
    NeedsInput,
}

impl From<CliSoundKind> for SoundKind {
    fn from(k: CliSoundKind) -> Self {
        match k {
            CliSoundKind::LidClose => SoundKind::LidClose,
            CliSoundKind::Sleep => SoundKind::Sleep,
            CliSoundKind::UrgentSleep => SoundKind::UrgentSleep,
            CliSoundKind::AgentDone => SoundKind::AgentDone,
            CliSoundKind::AllDone => SoundKind::AllAgentsDone,
            CliSoundKind::AgentError => SoundKind::AgentError,
            CliSoundKind::NeedsInput => SoundKind::NeedsInput,
        }
    }
}

#[derive(Subcommand, Debug)]
enum SubCmd {
    /// Run background daemon tracking agent start/stop bookkeeping and automatic wake protection
    Daemon {
        /// Seconds to wait after the last agent stops while lid is closed before suspending
        #[arg(long, default_value_t = 30)]
        idle_grace: u64,

        /// Seconds before an unrefreshed active agent entry is pruned as stale (0 = disabled)
        #[arg(long, default_value_t = 3600)]
        agent_ttl: u64,

        /// Seconds that background commands of a finished Claude Code turn keep the laptop awake (0 = never)
        #[arg(long, default_value_t = 7200)]
        background_ttl: u64,
    },

    /// Register an active agent/task with the running daemon
    Start {
        /// Unique identifier for this agent or task
        id: String,

        /// Short human-readable label (defaults to ID)
        #[arg(short, long)]
        label: Option<String>,

        /// Source name (e.g. agy, claude, codex, cli)
        #[arg(long, default_value = "cli")]
        source: String,

        /// Optional process ID to watch for automatic cleanup if the process exits
        #[arg(long)]
        pid: Option<u32>,
    },

    /// Mark an active agent/task as stopped and play completion chime
    Stop {
        /// Unique identifier for this agent or task
        id: String,

        /// Short human-readable label (defaults to ID)
        #[arg(short, long)]
        label: Option<String>,

        /// Source name (e.g. agy, claude, codex, cli)
        #[arg(long, default_value = "cli")]
        source: String,

        /// Completion outcome (canceled stays silent; error plays soft error chime)
        #[arg(long, value_enum, default_value_t = CliOutcome::Done)]
        outcome: CliOutcome,
    },

    /// Lifecycle hook adapter reading agent JSON from stdin (Antigravity CLI / Claude Code / Codex CLI)
    Hook {
        /// Lifecycle event to report
        #[arg(value_enum)]
        event: CliHookEvent,

        /// Hook source identifier (agy, claude, codex, or auto)
        #[arg(long, default_value = "auto")]
        source: String,
    },

    /// Wait for network readiness, stagger cold-start bursts, and exec an agent CLI in place
    Launch {
        /// Without a koppi
        #[arg(long, alias = "no-box")]
        no_koppi: bool,
        /// Command and arguments to run (separate with `--`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },

    /// Update PyTTY's per-pane restore command immediately for a live interactive agent session
    SyncRestore {
        /// Agent source identifier (agy, claude, or codex)
        #[arg(long)]
        source: String,

        /// Current conversation or session ID (empty when a new unsaved session was started)
        #[arg(long, default_value = "")]
        id: String,

        /// PID of the host agent process (defaults to parent PID)
        #[arg(long)]
        parent_pid: Option<u32>,

        /// Optional stamp file path to update atomically after PyTTY acknowledges
        #[arg(long)]
        stamp_file: Option<PathBuf>,
    },

    /// Update PyTTY's per-pane reported title immediately for a live interactive agent session
    SyncTitle {
        /// Agent source identifier (agy, claude, or codex)
        #[arg(long)]
        source: String,

        /// Current session title (empty to clear back to the terminal title)
        #[arg(long, default_value = "")]
        title: String,

        /// PID of the host agent process (defaults to parent PID)
        #[arg(long)]
        parent_pid: Option<u32>,

        /// Optional stamp file path to update atomically after PyTTY acknowledges
        #[arg(long)]
        stamp_file: Option<PathBuf>,
    },

    /// Show active and recently finished agents tracked by the daemon
    Agents,

    /// Clear any stuck active agent entries from daemon bookkeeping
    Clear,

    /// Play one of agentleman's synthesized audio chimes
    Sound {
        /// Which chime to play
        #[arg(value_enum)]
        kind: CliSoundKind,

        /// Temporarily unmute at quiet volume even if the audio sink is muted
        #[arg(long)]
        force_unmute: bool,
    },

    /// Install systemd user daemon service and agent lifecycle hooks (agy / Claude Code / Codex CLI)
    Install {
        /// Skip installing/starting the systemd user service
        #[arg(long)]
        no_service: bool,

        /// Skip configuring agent lifecycle hooks
        #[arg(long)]
        no_hooks: bool,

        /// Explicit path to the agentleman binary (defaults to current executable)
        #[arg(long)]
        binary: Option<String>,
    },

    /// Remove systemd user daemon service and agent lifecycle hooks
    Uninstall {
        /// Skip removing the systemd user service
        #[arg(long)]
        no_service: bool,

        /// Skip removing agent lifecycle hooks
        #[arg(long)]
        no_hooks: bool,
    },
}

#[derive(Parser, Debug)]
#[command(
    name = "agentleman",
    version,
    subcommand_negates_reqs = false,
    args_conflicts_with_subcommands = false,
    about = "Keep your laptop awake with the lid closed for background agents, with thermal, battery, and lock-screen guards."
)]
struct Cli {
    #[command(subcommand)]
    subcommand: Option<SubCmd>,

    /// Maximum CPU temperature in Celsius before releasing guards and suspending (0 = disabled)
    #[arg(long, default_value_t = 85.0)]
    max_temp: f32,

    /// Seconds the CPU must stay at or above max-temp before suspending
    #[arg(long, default_value_t = 15)]
    temp_grace: u64,

    /// Minimum battery percentage while discharging before suspending (0 = disabled)
    #[arg(long, default_value_t = 5)]
    min_battery: u8,

    /// Automatic time limit (examples: 30m, 2h, 1h30m)
    #[arg(long = "for", value_name = "DURATION")]
    duration: Option<String>,

    /// Do not switch to the power-saver profile when the lid closes
    #[arg(long)]
    no_power_saver: bool,

    /// Do not turn off idle Bluetooth (when no device is connected) on lid close
    #[arg(long)]
    no_bluetooth_off: bool,

    /// Do not turn off the keyboard backlight on lid close
    #[arg(long)]
    no_kbd_off: bool,

    /// Do not disable idle Wi-Fi on lid close when routed via WWAN or Ethernet
    #[arg(long)]
    no_wifi_off: bool,

    /// Do not lock the screen automatically when the lid closes
    #[arg(long)]
    no_lock_on_lid: bool,

    /// Do not wake the lock-screen login/fingerprint prompt when the lid opens
    #[arg(long)]
    no_wake_prompt: bool,

    /// Do not suspend after a safety trip, timeout, or finished command (only release inhibitors)
    #[arg(long)]
    no_suspend: bool,

    /// Do not play audible sounds (lid-close chime and pre-suspend beeps)
    #[arg(long)]
    no_beep: bool,

    /// Do not fade out and pause playing media (Spotify, browsers, etc.) on lid close
    #[arg(long)]
    no_pause_media: bool,

    /// Do not mute audio while the lid is closed (agentleman chimes still play)
    #[arg(long)]
    no_mute: bool,

    /// ThinkPad lid logo dot LED mode while closed (ignored if hardware is absent)
    #[arg(long, value_enum, default_value_t = CliLidLedMode::Heartbeat)]
    lid_led: CliLidLedMode,

    /// ThinkPad USB-C side LED mode while closed (requires writable /proc/acpi/call or sudo -n blinkpad)
    #[arg(long, value_enum, default_value_t = CliSideLedMode::White)]
    side_led: CliSideLedMode,

    /// Host to ping while the lid is closed to instrument network connectivity
    #[arg(long, default_value = "1.1.1.1")]
    ping_host: String,

    /// Seconds between closed-lid network pings (0 = disabled)
    #[arg(long, default_value_t = 30)]
    ping_interval: u64,

    /// Print current sensor readings and exit
    #[arg(long)]
    status: bool,

    /// Interactive lid-close test: enable guards, wait for close and reopen, then print a report
    #[arg(long)]
    test: bool,

    /// Quiet mode (suppress live status bar)
    #[arg(short, long)]
    quiet: bool,

    /// Optional command to run while awake (separate with `--`)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

impl Cli {
    fn wake_config(&self) -> WakeConfig {
        WakeConfig {
            power_saver: !self.no_power_saver,
            lid_led: self.lid_led.into(),
            side_led: self.side_led.into(),
            bluetooth_off_if_idle: !self.no_bluetooth_off,
            kbd_backlight_off: !self.no_kbd_off,
            wifi_off_if_idle: !self.no_wifi_off,
            mute_on_lid: !self.no_mute,
        }
    }

    fn guard_config(&self, max_duration: Option<Duration>) -> GuardConfig {
        GuardConfig {
            max_temp_c: if self.max_temp > 0.0 {
                Some(self.max_temp)
            } else {
                None
            },
            temp_grace: Duration::from_secs(self.temp_grace),
            min_battery_pct: if self.min_battery > 0 {
                Some(self.min_battery)
            } else {
                None
            },
            max_duration,
            lock_on_lid: !self.no_lock_on_lid,
            wake_prompt_on_open: !self.no_wake_prompt,
            suspend_on_exit: !self.no_suspend,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Some(ref sub) = cli.subcommand {
        return dispatch_subcommand(&cli, sub);
    }

    if cli.status {
        print_status();
        return ExitCode::SUCCESS;
    }

    if cli.test {
        return run_lid_test(&cli);
    }

    let _manual_hold = ipc::ManualHoldGuard::try_acquire();

    let max_duration = match cli.duration.as_deref() {
        Some(raw) => match parse_duration(raw) {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("agentleman: invalid --for value: {e}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let has_child = !cli.command.is_empty();
    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let stop_flag = Arc::clone(&stop_flag);
        let _ = ctrlc::set_handler(move || {
            // When wrapping a child command, let the child process receive and handle Ctrl+C
            // (interactive agents use Ctrl+C to cancel a turn rather than exit).
            if !has_child {
                stop_flag.store(true, Ordering::SeqCst);
            }
        });
    }

    let why = if has_child {
        format!("agentleman running command: {}", cli.command[0])
    } else {
        "agentleman keeping laptop awake with lid closed".to_string()
    };

    let wake_cfg = cli.wake_config();

    let (mut guard, mut protection) = match WakeGuard::acquire(wake_cfg, &why) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("agentleman: failed to acquire wake guard: {e}");
            return ExitCode::FAILURE;
        }
    };

    let initial_lid = platform::read_lid_closed();
    let mut state = GuardState::new(cli.guard_config(max_duration), initial_lid);
    let mut net_probe: Option<NetProbeGuard> = None;
    let mut session_counter: u32 = 0;
    let mut active_session: Option<ClosedSessionTracker> = None;

    if state.is_closed_lid_engaged() {
        let closed_prot = guard.engage_closed_lid();
        protection.summary.extend(closed_prot.summary);
        protection.warnings.extend(closed_prot.warnings);
        if cli.ping_interval > 0 {
            net_probe = Some(NetProbeGuard::start(
                cli.ping_host.clone(),
                Duration::from_secs(cli.ping_interval),
            ));
        }
        session_counter += 1;
        let initial_reading = platform::read_sensors();
        active_session = Some(ClosedSessionTracker::new(
            session_counter,
            Duration::ZERO,
            &initial_reading,
        ));
    }

    let show_live = !cli.quiet && !has_child;
    let style = Style::stdout();

    if has_child {
        if !cli.quiet {
            eprintln!(
                "[agentleman] {} ({}) | on close: max {}°C, min battery {}%, power-saver {}, lock {}",
                if state.is_closed_lid_engaged() {
                    "closed"
                } else {
                    "armed"
                },
                protection,
                if cli.max_temp > 0.0 {
                    format!("{:.0}", cli.max_temp)
                } else {
                    "off".to_string()
                },
                if cli.min_battery > 0 {
                    cli.min_battery.to_string()
                } else {
                    "off".to_string()
                },
                if cli.no_power_saver { "off" } else { "on" },
                if cli.no_lock_on_lid { "off" } else { "on" }
            );
            for w in &protection.warnings {
                eprintln!("[agentleman] warning: {w}");
            }
        }
    } else if !cli.quiet {
        let mode_badge = if state.is_closed_lid_engaged() {
            style.cyan("closed")
        } else {
            style.green("armed")
        };
        let duration_hint = max_duration
            .map(|d| format!(", limit {}", format_duration(d)))
            .unwrap_or_default();
        println!(
            "{}  {mode_badge}  {}",
            style.bold("agentleman"),
            style.dim(&format!("(Ctrl+C to stop{duration_hint})"))
        );
        println!("  {}  {protection}", style.dim("inhibits"));

        let mut on_close = Vec::new();
        if !cli.no_lock_on_lid {
            on_close.push("lock".to_string());
        }
        if !cli.no_power_saver {
            on_close.push("power-saver".to_string());
        }
        if !cli.no_bluetooth_off {
            on_close.push("bt-off (idle)".to_string());
        }
        if !cli.no_kbd_off {
            on_close.push("kbd-off".to_string());
        }
        if !cli.no_wifi_off {
            on_close.push("wifi-off (idle)".to_string());
        }
        if !cli.no_mute {
            on_close.push("mute".to_string());
        }
        let led_mode = LidLedMode::from(cli.lid_led);
        if led_mode != LidLedMode::Off {
            on_close.push(format!("lid-led {}", led_mode.as_str()));
        }
        let side_mode = SideLedMode::from(cli.side_led);
        if side_mode != SideLedMode::Off {
            on_close.push(format!("side-led {}", side_mode.as_str()));
        }
        if cli.ping_interval > 0 {
            on_close.push(format!("ping {}/{}s", cli.ping_host, cli.ping_interval));
        }
        if !on_close.is_empty() {
            println!("  {}  {}", style.dim("on close"), on_close.join(", "));
        }

        let mut safety = Vec::new();
        if cli.max_temp > 0.0 {
            safety.push(format!("<= {:.0}°C ({}s)", cli.max_temp, cli.temp_grace));
        }
        if cli.min_battery > 0 {
            safety.push(format!(">= {}% battery", cli.min_battery));
        }
        if !safety.is_empty() {
            println!("  {}  {}", style.dim("safety  "), safety.join(" | "));
        }
        for w in &protection.warnings {
            println!("  {}  {w}", style.yellow("warning "));
        }
        println!("{}", style.divider());
    }

    let mut child = if has_child {
        let prog = &cli.command[0];
        let args = &cli.command[1..];
        match Command::new(prog).args(args).spawn() {
            Ok(c) => Some(c),
            Err(e) => {
                guard.release();
                eprintln!("agentleman: failed to start '{prog}': {e}");
                return ExitCode::from(127);
            }
        }
    } else {
        None
    };

    let started = Instant::now();
    let mut last_sensor_check = Instant::now() - Duration::from_secs(10);
    let mut printed_status_line = false;

    let stop_reason = loop {
        // 1. Check Ctrl+C (standalone mode)
        if stop_flag.load(Ordering::SeqCst) {
            break StopReason::Interrupted;
        }

        // 2. Check child command exit
        if let Some(ref mut ch) = child {
            match ch.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code().unwrap_or(1);
                    break StopReason::CommandFinished(code);
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("[agentleman] error monitoring command: {e}");
                    break StopReason::CommandFinished(1);
                }
            }
        }

        let elapsed = started.elapsed();

        // 3. Check duration limit
        if state.check_timeout(elapsed) {
            break StopReason::Timeout;
        }

        // 4. Fast lid check (~250ms cadence):
        //    open -> closed: engage power-saver + lid LED + thermal/battery guards, lock screen
        //    closed -> open: restore power profile + lid LED, wake lock-screen unlock prompt
        match state.on_lid_reading(platform::read_lid_closed()) {
            LidAction::EnteredClosed { lock_screen } => {
                let closed_prot =
                    guard.engage_closed_lid_on_transition(!cli.no_pause_media, !cli.no_beep);
                if cli.ping_interval > 0 && net_probe.is_none() {
                    net_probe = Some(NetProbeGuard::start(
                        cli.ping_host.clone(),
                        Duration::from_secs(cli.ping_interval),
                    ));
                }
                let lock_res = if lock_screen {
                    Some(platform::lock_screen())
                } else {
                    None
                };

                session_counter += 1;
                let snap = platform::read_sensors();
                let mut sess = ClosedSessionTracker::new(session_counter, elapsed, &snap);
                if let Some(Err(e)) = lock_res {
                    sess.warnings.push(format!("screen lock failed: {e}"));
                }
                sess.warnings.extend(closed_prot.warnings);
                active_session = Some(sess);
            }
            LidAction::EnteredOpen { wake_prompt } => {
                if wake_prompt {
                    thread::spawn(|| {
                        let _ = platform::wake_unlock_prompt();
                    });
                }
                guard.disengage_closed_lid();
                let net_snap = net_probe.take().map(NetProbeGuard::finish);

                let end_reading = platform::read_sensors();
                let session_summary = active_session
                    .take()
                    .map(|s| s.finish(elapsed, &end_reading));

                if show_live {
                    if printed_status_line {
                        print!("\r\x1b[2K");
                        printed_status_line = false;
                    }
                    if let Some(ref summary) = session_summary {
                        print_closed_session_block(
                            style,
                            summary,
                            net_snap.as_ref().map(|(_, t)| t),
                        );
                    }
                } else if has_child && !cli.quiet {
                    if let Some(ref summary) = session_summary {
                        let mut parts = vec![format!(
                            "closed #{} ({})",
                            summary.index,
                            format_duration(summary.duration)
                        )];
                        if let Some((_, ref tracker)) = net_snap {
                            if let Some(net_s) = tracker.format_summary(&cli.ping_host) {
                                parts.push(net_s);
                            }
                        }
                        if let Some(pow) = summary.format_power_line() {
                            parts.push(pow);
                        }
                        eprintln!("[agentleman] {}", parts.join(" | "));
                    }
                }
            }
            LidAction::None => {}
        }

        // 5. Sensor check: every 5s when closed (skipping redundant D-Bus profile query),
        //    every 2s when open for responsive live display
        let lid_closed = state.is_closed_lid_engaged();
        let sensor_interval = if lid_closed {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(2)
        };
        if last_sensor_check.elapsed() >= sensor_interval {
            let mut reading = platform::read_sensors_ex(!lid_closed);
            if lid_closed && reading.power_profile.is_none() && !cli.no_power_saver {
                reading.power_profile = Some("power-saver".to_string());
            }
            last_sensor_check = Instant::now();

            if let Some(ref mut sess) = active_session {
                sess.record_sample(&reading);
            }

            let eval = state.on_sensor_sample(elapsed, &reading);
            if let Some(reason) = eval.stop {
                break reason;
            }

            if lid_closed {
                let net_down = net_probe
                    .as_ref()
                    .map(NetProbeGuard::is_down)
                    .unwrap_or(false);
                let low_batt_warn = cli.min_battery > 0
                    && reading.is_discharging()
                    && reading
                        .battery_pct
                        .is_some_and(|pct| pct <= cli.min_battery.saturating_add(10));
                guard.update_side_led(net_down, eval.overheat_warning, low_batt_warn);
            }

            if show_live {
                let net_short = net_probe.as_ref().and_then(NetProbeGuard::latest_short);
                let active_agents = ipc::query_status(Duration::from_millis(80))
                    .ok()
                    .and_then(|v| v.get("active").and_then(|a| a.as_array()).map(Vec::len));
                let line = format_live_status(
                    style,
                    elapsed,
                    max_duration,
                    active_session.as_ref().map(|s| s.started_at),
                    &reading,
                    net_short.as_deref(),
                    eval.overheat_warning,
                    active_agents,
                );
                print!("\r\x1b[2K{line}");
                let _ = io::stdout().flush();
                printed_status_line = true;
            }
        }

        thread::sleep(if lid_closed {
            Duration::from_millis(500)
        } else {
            Duration::from_millis(250)
        });
    };

    if show_live && printed_status_line {
        print!("\r\x1b[2K");
        let _ = io::stdout().flush();
    }

    if let Some(sess) = active_session.take() {
        let net_snap = net_probe.take().map(NetProbeGuard::finish);
        let end_reading = platform::read_sensors();
        let summary = sess.finish(started.elapsed(), &end_reading);
        if !cli.quiet {
            if has_child {
                let mut parts = vec![format!(
                    "closed #{} ({})",
                    summary.index,
                    format_duration(summary.duration)
                )];
                if let Some((_, ref tracker)) = net_snap {
                    if let Some(net_s) = tracker.format_summary(&cli.ping_host) {
                        parts.push(net_s);
                    }
                }
                if let Some(pow) = summary.format_power_line() {
                    parts.push(pow);
                }
                eprintln!("[agentleman] {}", parts.join(" | "));
            } else {
                print_closed_session_block(style, &summary, net_snap.as_ref().map(|(_, t)| t));
            }
        }
    } else {
        drop(net_probe.take());
    }

    let clock_before = platform::suspend_clock_snapshot();
    let lid_closed_now = platform::read_lid_closed().unwrap_or(false);
    let should_suspend = state.should_suspend_on_exit(&stop_reason, lid_closed_now);
    let held_mute = if should_suspend {
        guard.take_closed_mute()
    } else {
        None
    };

    match &stop_reason {
        StopReason::Interrupted => {
            if !cli.quiet {
                println!(
                    "agentleman stopped ({}): guards released and power profile restored.",
                    format_duration(started.elapsed())
                );
            }
        }
        StopReason::Timeout => {
            if !cli.quiet {
                println!(
                    "agentleman: duration limit reached ({}), guards released.",
                    format_duration(started.elapsed())
                );
            }
            if should_suspend {
                platform::notify(
                    "agentleman: time limit reached",
                    "Lid is closed, suspending system.",
                    false,
                );
                if !cli.no_beep {
                    platform::play_sound(SoundKind::Sleep);
                }
            }
        }
        StopReason::CommandFinished(code) => {
            if !cli.quiet {
                eprintln!(
                    "[agentleman] command finished (exit {code}, duration {}), guards released.",
                    format_duration(started.elapsed())
                );
            }
            if should_suspend {
                platform::notify(
                    "agentleman: command finished",
                    &format!("Command exited with {code}. Lid is closed, suspending system."),
                    false,
                );
                if !cli.no_beep {
                    platform::play_sound(SoundKind::Sleep);
                }
            }
        }
        StopReason::Overheat(temp) => {
            let body = format!(
                "CPU reached {temp:.1} °C (limit {:.0} °C). Guards released for safety.",
                cli.max_temp
            );
            eprintln!("agentleman: THERMAL GUARD TRIPPED! {body}");
            platform::notify("agentleman: thermal guard!", &body, true);
            if should_suspend && !cli.no_beep {
                platform::play_sound(SoundKind::UrgentSleep);
            }
        }
        StopReason::LowBattery(pct) => {
            let body = format!(
                "Battery dropped to {pct}% (limit {}%). Guards released for safety.",
                cli.min_battery
            );
            eprintln!("agentleman: BATTERY GUARD TRIPPED! {body}");
            platform::notify("agentleman: battery guard!", &body, true);
            if should_suspend && !cli.no_beep {
                platform::play_sound(SoundKind::UrgentSleep);
            }
        }
    }

    // Always release inhibitors and restore power profile BEFORE suspending
    guard.release();
    drop(held_mute);

    if should_suspend {
        let is_safety_trip = matches!(
            stop_reason,
            StopReason::Overheat(_) | StopReason::LowBattery(_)
        );
        let sleep_elapsed_since_start = clock_before
            .zip(platform::suspend_clock_snapshot())
            .map_or(Duration::ZERO, |(before, now)| {
                now.sleep_elapsed_since(before)
            });
        let decision = evaluate_suspend_gate(SuspendGateInput {
            suspend_allowed: true,
            is_safety_trip,
            lid_closed_now: platform::read_lid_closed(),
            preparing_for_sleep: platform::is_preparing_for_sleep().unwrap_or(false),
            sleep_elapsed_since_start,
        });
        match decision {
            SuspendDecision::Suspend => {
                if let Err(e) = platform::suspend_system()
                    && !e.contains("OperationInProgress")
                {
                    let prefix =
                        if has_child && matches!(stop_reason, StopReason::CommandFinished(_)) {
                            "[agentleman]"
                        } else {
                            "agentleman:"
                        };
                    eprintln!("{prefix} suspend failed: {e}");
                }
            }
            SuspendDecision::SkipDisabled => {}
            other => {
                if let Some(reason) = other.skip_reason() {
                    eprintln!("[agentleman] skipping suspend ({reason})");
                }
            }
        }
    }

    ExitCode::from(stop_reason.exit_code())
}

fn print_status() {
    let style = Style::stdout();
    let reading = platform::read_sensors();
    println!("{}", style.bold("agentleman status"));
    println!("{}", style.divider());
    if let Some(t) = reading.temp_c {
        let src = reading.temp_source.as_deref().unwrap_or("?");
        println!(
            "  {}  {t:.1} °C {}",
            style.dim("temp   "),
            style.dim(&format!("({src})"))
        );
    } else {
        println!("  {}  unavailable", style.dim("temp   "));
    }
    if let Some(pct) = reading.battery_pct {
        let st = reading.battery_status.as_deref().unwrap_or("?");
        if let Some(w) = reading.power_watts {
            println!(
                "  {}  {pct}% {}",
                style.dim("battery"),
                style.dim(&format!("({st}, {w:.1} W)"))
            );
        } else {
            println!(
                "  {}  {pct}% {}",
                style.dim("battery"),
                style.dim(&format!("({st})"))
            );
        }
    } else {
        println!("  {}  unavailable", style.dim("battery"));
    }
    match reading.lid_closed {
        Some(true) => println!("  {}  {}", style.dim("lid    "), style.cyan("closed")),
        Some(false) => println!("  {}  {}", style.dim("lid    "), style.green("open")),
        None => println!("  {}  unavailable", style.dim("lid    ")),
    }
    match reading.display_on {
        Some(true) => {
            let det = reading.display_detail.as_deref().unwrap_or("");
            println!(
                "  {}  on {}",
                style.dim("display"),
                style.dim(&format!("({det})"))
            );
        }
        Some(false) => {
            let det = reading.display_detail.as_deref().unwrap_or("");
            println!(
                "  {}  off {}",
                style.dim("display"),
                style.dim(&format!("({det})"))
            );
        }
        None => println!("  {}  unavailable", style.dim("display")),
    }
    if let Some(ref prof) = reading.power_profile {
        println!("  {}  {prof}", style.dim("profile"));
    }
    if let Some(on) = reading.lid_led_on {
        println!(
            "  {}  {} {}",
            style.dim("lid led"),
            if on { "on" } else { "off" },
            style.dim("(tpacpi::lid_logo_dot)")
        );
    }
    if let Some(ref side) = reading.side_led_status {
        println!("  {}  {side}", style.dim("sideled"));
    }
    if let Some(ref iface) = reading.net_iface {
        println!("  {}  {iface}", style.dim("network"));
    }

    if let Ok(st) = ipc::query_status(Duration::from_millis(200)) {
        println!("{}", style.divider());
        print_daemon_summary(style, &st, true);
    } else {
        println!("{}", style.divider());
        println!(
            "  {}  {}",
            style.dim("daemon "),
            style.dim("not running (start with `agentleman install` or `agentleman daemon`)")
        );
    }
}

fn run_lid_test(cli: &Cli) -> ExitCode {
    let _manual_hold = ipc::ManualHoldGuard::try_acquire();
    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let stop_flag = Arc::clone(&stop_flag);
        let _ = ctrlc::set_handler(move || {
            stop_flag.store(true, Ordering::SeqCst);
        });
    }

    let wake_cfg = cli.wake_config();

    let (mut guard, protection) =
        match WakeGuard::acquire(wake_cfg, "agentleman --test: lid-close test") {
            Ok(res) => res,
            Err(e) => {
                eprintln!("agentleman --test: failed to acquire wake guard: {e}");
                return ExitCode::FAILURE;
            }
        };

    println!("agentleman --test armed");
    println!("  Inhibits: {protection}");
    println!(
        "  On close: power-saver {}, lid-led {}, lock {}, mute {}",
        if cli.no_power_saver { "off" } else { "on" },
        LidLedMode::from(cli.lid_led).as_str(),
        if cli.no_lock_on_lid { "no" } else { "yes" },
        if cli.no_mute { "off" } else { "on" }
    );
    for w in &protection.warnings {
        println!("  Warning : {w}");
    }

    let initial_lid = platform::read_lid_closed();
    if initial_lid.is_none() {
        guard.release();
        eprintln!("agentleman --test: unable to read lid state on this machine.");
        return ExitCode::FAILURE;
    }

    println!();
    if initial_lid == Some(true) {
        println!("Lid already appears closed, waiting for it to open (Ctrl+C to abort)...");
    } else {
        println!("Close your laptop lid now (keep it closed for 10-30s), then open it again.");
        println!("(Press Ctrl+C to cancel the test)");
    }

    // Phase 1: wait for lid to close (unless already closed), measuring open baseline power
    let open_baseline = platform::read_sensors();
    let mut open_watts = open_baseline.power_watts;
    let mut locked_ok: Option<Result<(), String>> = None;

    if initial_lid != Some(true) {
        let mut last_baseline_sample = Instant::now();
        loop {
            if stop_flag.load(Ordering::SeqCst) {
                guard.release();
                println!("\nTest cancelled before lid closed, guards released.");
                return ExitCode::SUCCESS;
            }
            if platform::read_lid_closed() == Some(true) {
                let _ = guard.engage_closed_lid_on_transition(!cli.no_pause_media, !cli.no_beep);
                if !cli.no_lock_on_lid {
                    locked_ok = Some(platform::lock_screen());
                }
                break;
            }
            if last_baseline_sample.elapsed() >= Duration::from_secs(2) {
                if let Some(w) = platform::read_sensors().power_watts {
                    open_watts = Some(w);
                }
                last_baseline_sample = Instant::now();
            }
            thread::sleep(Duration::from_millis(200));
        }
    } else {
        let _ = guard.engage_closed_lid();
    }

    // Phase 2: measure while lid is closed until it opens again
    let closed_wall = SystemTime::now();
    let closed_mono = Instant::now();
    let mut last_tick_wall = closed_wall;

    let start_reading = platform::read_sensors();
    let mut tracker = LidTestTracker::new(cli.guard_config(None), &start_reading);
    let mut net_probe = if cli.ping_interval > 0 {
        Some(NetProbeGuard::start(
            cli.ping_host.clone(),
            Duration::from_secs(cli.ping_interval),
        ))
    } else {
        None
    };
    let mut last_sensor_sample = Instant::now() - Duration::from_secs(2);
    let mut safety_abort: Option<StopReason> = None;
    let mut wake_handle = None;

    loop {
        if stop_flag.load(Ordering::SeqCst) {
            drop(net_probe.take());
            guard.release();
            println!("\nTest cancelled, guards released.");
            return ExitCode::SUCCESS;
        }

        let now_wall = SystemTime::now();
        let wall_gap = now_wall
            .duration_since(last_tick_wall)
            .unwrap_or(Duration::ZERO);
        last_tick_wall = now_wall;
        tracker.record_heartbeat(wall_gap);

        if platform::read_lid_closed() == Some(false) {
            guard.disengage_closed_lid();
            if !cli.no_wake_prompt {
                wake_handle = Some(thread::spawn(|| {
                    let _ = platform::wake_unlock_prompt();
                }));
            }
            break;
        }

        let closed_elapsed = closed_mono.elapsed();
        let (disp_on, disp_detail) = platform::read_internal_display();
        tracker.record_display(closed_elapsed, disp_on, disp_detail);

        if last_sensor_sample.elapsed() >= Duration::from_secs(1) {
            let r = platform::read_sensors();
            last_sensor_sample = Instant::now();
            if let Some(reason) = tracker.record_sensor(closed_elapsed, &r) {
                safety_abort = Some(reason);
                break;
            }
        }

        thread::sleep(Duration::from_millis(250));
    }

    let awake_elapsed = closed_mono.elapsed();
    let wall_elapsed = SystemTime::now()
        .duration_since(closed_wall)
        .unwrap_or(awake_elapsed);
    let net_summary = net_probe
        .take()
        .and_then(|p| p.finish().1.format_summary(&cli.ping_host));
    let end_reading = platform::read_sensors();

    let held_mute = if safety_abort.is_some() && !cli.no_suspend {
        guard.take_closed_mute()
    } else {
        None
    };

    guard.release();

    if let Some(reason) = safety_abort {
        let msg = match reason {
            StopReason::Overheat(t) => {
                format!(
                    "Thermal guard tripped ({t:.1} °C >= {:.0} °C)",
                    cli.max_temp
                )
            }
            StopReason::LowBattery(pct) => {
                format!("Battery guard tripped ({pct}% <= {}%)", cli.min_battery)
            }
            _ => "Safety guard tripped".to_string(),
        };
        eprintln!("\n⚠ agentleman --test aborted by safety guard: {msg}");
        platform::notify("agentleman --test: safety guard!", &msg, true);
        if !cli.no_suspend {
            if !cli.no_beep {
                platform::play_sound(SoundKind::UrgentSleep);
            }
            drop(held_mute);
            let _ = platform::suspend_system();
        }
        return ExitCode::from(reason.exit_code());
    }

    let report = tracker.finish(
        awake_elapsed,
        wall_elapsed,
        end_reading.battery_pct,
        open_watts,
    );

    println!();
    if report.slept {
        println!("FAIL: laptop appears to have suspended while the lid was closed.");
    } else {
        println!("PASS: laptop stayed awake the entire time the lid was closed.");
    }
    println!(
        "  Lid closed : {:.1} s (awake {:.1} s, heartbeats {}, max gap {:.2} s)",
        report.wall_elapsed.as_secs_f64(),
        report.awake_elapsed.as_secs_f64(),
        report.heartbeats,
        report.max_tick_gap.as_secs_f64()
    );
    match locked_ok {
        Some(Ok(())) => println!("  Screen lock: yes (locked when lid closed)"),
        Some(Err(e)) => println!("  Screen lock: failed ({e})"),
        None if cli.no_lock_on_lid => println!("  Screen lock: disabled (--no-lock-on-lid)"),
        None => println!("  Screen lock: lid was already closed"),
    }
    if report.display_total_ticks > 0 {
        let off_pct = (report.display_off_ticks * 100) / report.display_total_ticks;
        let det = report
            .closed_display_detail
            .as_deref()
            .map(|d| format!("; {d}"))
            .unwrap_or_default();
        if report.display_off_ticks == 0 {
            let det_clean = report.closed_display_detail.as_deref().unwrap_or("?");
            println!("  Panel      : WARNING stayed ON the entire time ({det_clean})");
        } else if let Some(delay) = report.first_display_off_after {
            println!(
                "  Panel      : turned off {:.1} s after close (off {off_pct}% of time{det})",
                delay.as_secs_f64()
            );
        } else {
            println!("  Panel      : off {off_pct}% of time{det}");
        }
    } else {
        println!("  Panel      : unable to read panel state");
    }
    if let Some(w) = report.closed_watts {
        if let Some(open_w) = report.open_watts {
            let diff = w.avg - open_w;
            println!(
                "  Power draw : open {open_w:.1} W -> closed avg {:.1} W (min {:.1} W, max {:.1} W, delta {diff:+.1} W)",
                w.avg, w.min, w.max
            );
        } else {
            println!(
                "  Power draw : closed avg {:.1} W (min {:.1} W, max {:.1} W)",
                w.avg, w.min, w.max
            );
        }
    }
    if let (Some((lo, hi)),) = (report.temp_range,) {
        println!("  CPU temp   : min {lo:.1} °C / max {hi:.1} °C");
    }
    if let Some((b0, b1)) = report.battery_change {
        let diff = b1 as i16 - b0 as i16;
        println!("  Battery    : {b0}% -> {b1}% ({diff:+}%)");
    }
    if let Some(prof) = report.profile_during {
        let after_prof = platform::read_sensors()
            .power_profile
            .unwrap_or_else(|| "?".to_string());
        println!("  Profile    : {prof} (restored -> {after_prof})");
    }
    if let Some(net) = net_summary {
        println!("  Network    : {net}");
    }
    println!("  Guards     : released.");

    if let Some(handle) = wake_handle {
        let _ = handle.join();
    }

    if report.slept {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn dispatch_subcommand(cli: &Cli, sub: &SubCmd) -> ExitCode {
    match sub {
        SubCmd::Daemon {
            idle_grace,
            agent_ttl,
            background_ttl,
        } => {
            let cfg = DaemonConfig {
                wake: cli.wake_config(),
                guard: cli.guard_config(None),
                bookkeeping: BookkeeperConfig {
                    idle_grace: Duration::from_secs(*idle_grace),
                    agent_ttl: Duration::from_secs(*agent_ttl),
                    background_ttl: Duration::from_secs(*background_ttl),
                    auto_suspend_when_idle: !cli.no_suspend,
                    max_recent: 20,
                },
                min_battery: cli.min_battery,
                max_temp: cli.max_temp,
                no_beep: cli.no_beep,
                no_pause_media: cli.no_pause_media,
                no_suspend: cli.no_suspend,
                ping_host: cli.ping_host.clone(),
                ping_interval: cli.ping_interval,
            };
            daemon::run_daemon(cfg)
        }
        SubCmd::Start {
            id,
            label,
            source,
            pid,
        } => {
            let lbl = label.as_deref().unwrap_or(id.as_str());
            let pane = detect_pytty_pane();
            match ipc::send_start(
                &AgentTurn::new(id, lbl, source),
                pane,
                *pid,
                false,
                Duration::from_millis(500),
            ) {
                Ok(resp) => {
                    if !cli.quiet {
                        let active = resp.get("active").and_then(|v| v.as_u64()).unwrap_or(0);
                        println!("agentleman: started '{lbl}' ({id}) - {active} active");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    if !cli.quiet {
                        eprintln!("agentleman start: {e}");
                    }
                    ExitCode::FAILURE
                }
            }
        }
        SubCmd::Stop {
            id,
            label,
            source,
            outcome,
        } => {
            let lbl = label.as_deref().unwrap_or(id.as_str());
            let out = AgentOutcome::from(*outcome);
            let pane = detect_pytty_pane();
            match ipc::send_stop(
                &AgentTurn::new(id, lbl, source),
                None,
                pane,
                out,
                false,
                Duration::from_millis(500),
            ) {
                Ok(resp) => {
                    if !cli.quiet {
                        let active = resp.get("active").and_then(|v| v.as_u64()).unwrap_or(0);
                        println!(
                            "agentleman: stopped '{lbl}' ({id}, {}) - {active} active",
                            out.as_str()
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    // Fallback: still play the stop chime even if the daemon is not running
                    if !cli.no_beep && out != AgentOutcome::Canceled {
                        let sound = if out == AgentOutcome::Error {
                            SoundKind::AgentError
                        } else {
                            SoundKind::AgentDone
                        };
                        let lid_closed = platform::read_lid_closed().unwrap_or(false);
                        platform::play_sound_ex(sound, lid_closed);
                    }
                    if !cli.quiet {
                        eprintln!("agentleman stop: {e}");
                    }
                    ExitCode::FAILURE
                }
            }
        }
        SubCmd::Hook { event, source } => run_hook(cli, HookEvent::from(*event), source),
        SubCmd::Launch { no_koppi, command } => launch::run_launch(command, *no_koppi),
        SubCmd::SyncRestore {
            source,
            id,
            parent_pid,
            stamp_file,
        } => run_sync_restore(source, id, *parent_pid, stamp_file.as_deref()),
        SubCmd::SyncTitle {
            source: _,
            title,
            parent_pid,
            stamp_file,
        } => run_sync_title(title, *parent_pid, stamp_file.as_deref()),
        SubCmd::Agents => print_agents(),
        SubCmd::Clear => match ipc::send_clear(Duration::from_millis(500)) {
            Ok(resp) => {
                let n = resp.get("cleared").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("agentleman: cleared {n} active agent(s).");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("agentleman clear: {e}");
                ExitCode::FAILURE
            }
        },
        SubCmd::Sound { kind, force_unmute } => {
            platform::play_sound_ex(SoundKind::from(*kind), *force_unmute);
            ExitCode::SUCCESS
        }
        SubCmd::Install {
            no_service,
            no_hooks,
            binary,
        } => run_install(!no_service, !no_hooks, binary.as_deref()),
        SubCmd::Uninstall {
            no_service,
            no_hooks,
        } => run_uninstall(!no_service, !no_hooks),
    }
}

fn detect_pytty_pane() -> Option<u64> {
    env::var("PYTTY_PANE")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

fn write_stamp_atomically(stamp_path: &Path, contents: &str) {
    if let Some(parent) = stamp_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = stamp_path.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, contents).is_ok() {
        let _ = fs::rename(&tmp, stamp_path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

struct SyncHostTarget {
    host_pid: u32,
    pane_id: u64,
    pytty_socket: Option<PathBuf>,
    owner_pid: u32,
    args: Vec<String>,
    agents_proxy: Option<PathBuf>,
    is_without_koppi: bool,
}

fn inspect_sync_host_target(parent_pid: Option<u32>) -> Option<SyncHostTarget> {
    let start_pid = parent_pid.unwrap_or_else(std::os::unix::process::parent_id);
    let host = platform::inspect_koppi_host()
        .unwrap_or_else(|| platform::inspect_hook_host_process_from(start_pid));
    let host_pid = host.pid?;
    if host.has_agent_ancestor
        || host.host_nested_delegate_env
        || host.host_ignore_env
        || host.has_tty == Some(false)
        || is_non_interactive_agent_args_for(host.name.as_deref(), &host.args)
    {
        return None;
    }

    let pane_id = detect_pytty_pane().or(host.pytty_pane)?;
    let pytty_socket = env::var("PYTTY_SOCKET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or(host.pytty_socket);
    let owner_pid = host
        .outer_owner_pid
        .unwrap_or_else(|| pytty_restore_owner_pid(host_pid, host.pgrp, host.tpgid));

    Some(SyncHostTarget {
        host_pid,
        pane_id,
        pytty_socket,
        owner_pid,
        args: host.args,
        agents_proxy: host.agents_proxy,
        is_without_koppi: host.is_without_koppi,
    })
}

fn run_sync_restore(
    source: &str,
    id: &str,
    parent_pid: Option<u32>,
    stamp_file: Option<&Path>,
) -> ExitCode {
    let Some(target) = inspect_sync_host_target(parent_pid) else {
        return ExitCode::SUCCESS;
    };

    let trimmed_id = id.trim();
    let restore_cmd = if trimmed_id.is_empty() {
        build_agent_base_command(source, &target.args)
    } else {
        build_agent_restore_command(source, trimmed_id, &target.args)
    };
    let Some(mut restore_cmd) = restore_cmd else {
        return ExitCode::SUCCESS;
    };

    if let Some(ref agents_path) = target.agents_proxy {
        restore_cmd = wrap_codex_restore_with_agents(agents_path, restore_cmd);
    }
    let wrapped_cmd = keep_koppi_choice(
        wrap_restore_command_with_launcher(&launch::stable_agentleman_path(), restore_cmd),
        target.is_without_koppi,
    );
    if ipc::send_pytty_set_restore_command(
        target.pytty_socket.as_deref(),
        target.pane_id,
        Some(target.owner_pid),
        &wrapped_cmd,
        Duration::from_millis(250),
    )
    .is_ok()
        && let Some(stamp_path) = stamp_file
    {
        write_stamp_atomically(stamp_path, &format!("{}:{trimmed_id}", target.host_pid));
    }

    ExitCode::SUCCESS
}

fn run_sync_title(title: &str, parent_pid: Option<u32>, stamp_file: Option<&Path>) -> ExitCode {
    let Some(target) = inspect_sync_host_target(parent_pid) else {
        return ExitCode::SUCCESS;
    };

    let cleaned = ipc::sanitize_pytty_pane_title(title);
    if ipc::send_pytty_set_pane_title(
        target.pytty_socket.as_deref(),
        target.pane_id,
        Some(target.owner_pid),
        cleaned.as_deref(),
        Duration::from_millis(250),
    )
    .is_ok()
        && let Some(stamp_path) = stamp_file
    {
        let stamp_val = cleaned.as_deref().unwrap_or("");
        write_stamp_atomically(stamp_path, &format!("{}:{stamp_val}", target.host_pid));
    }

    ExitCode::SUCCESS
}

fn collect_hook_env_context(raw_stdin: &str) -> HookEnvContext {
    let env_truthy = |key: &str| parse_env_truthy(env::var(key).ok().as_deref());
    HookEnvContext {
        ignore: env_truthy("AGENTLEMAN_IGNORE") || env_truthy("AGENTLEMAN_DISABLE"),
        force: env_truthy("AGENTLEMAN_FORCE") || env_truthy("AGENTLEMAN_TRACK"),
        agy_nested_delegate: env_truthy("AGY_NESTED_DELEGATE"),
        is_subagent: payload_is_subagent(raw_stdin),
        host: platform::inspect_hook_host_process(),
    }
}

fn run_hook(cli: &Cli, event: HookEvent, source: &str) -> ExitCode {
    let mut raw = String::new();
    if !io::stdin().is_terminal() {
        let _ = io::stdin().read_to_string(&mut raw);
    }

    let action = parse_hook_payload(&raw, event, Some(source));
    let resolved_source = match &action {
        HookAction::Start(turn) | HookAction::KeepAlive(turn) | HookAction::Stop { turn, .. } => {
            turn.source.clone()
        }
        HookAction::NeedsInput { source, .. } => source.clone(),
    };

    let hook_ctx = collect_hook_env_context(&raw);
    if let HookFilterDecision::Ignore(reason) = should_track_hook(&hook_ctx) {
        if parse_env_truthy(env::var("AGENTLEMAN_DEBUG").ok().as_deref()) {
            eprintln!(
                "[agentleman-hook] ignored ({reason}): host={:?} pid={:?} tty={:?}",
                hook_ctx.host.name, hook_ctx.host.pid, hook_ctx.host.has_tty
            );
        }
        println!("{}", hook_stdout_response(event, &resolved_source));
        return ExitCode::SUCCESS;
    }

    let is_codex_app_server = hook_ctx.host.name.as_deref() == Some("codex")
        && is_codex_app_server_args(&hook_ctx.host.args);
    let codex_tui = is_codex_app_server
        .then(|| extract_hook_cwd(&raw).map(|cwd| platform::inspect_codex_tui_for_cwd(&cwd)))
        .flatten();
    let pane = if is_codex_app_server {
        codex_tui.as_ref().and_then(|t| t.pytty_pane)
    } else {
        detect_pytty_pane().or(hook_ctx.host.pytty_pane)
    };
    let pytty_socket = if is_codex_app_server {
        codex_tui.as_ref().and_then(|t| t.pytty_socket.clone())
    } else {
        env::var("PYTTY_SOCKET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| hook_ctx.host.pytty_socket.clone())
    };
    let host_pid = hook_ctx.host.pid;
    let restore_owner_pid = if is_codex_app_server {
        codex_tui.as_ref().and_then(|t| t.owner_pid)
    } else {
        hook_ctx.host.outer_owner_pid.or_else(|| {
            hook_ctx
                .host
                .pid
                .map(|pid| pytty_restore_owner_pid(pid, hook_ctx.host.pgrp, hook_ctx.host.tpgid))
        })
    };
    let restore_host_args: &[String] = if is_codex_app_server {
        codex_tui.as_ref().map_or(&[], |t| t.args.as_slice())
    } else {
        &hook_ctx.host.args
    };
    let agents_proxy: Option<&Path> = if is_codex_app_server {
        codex_tui.as_ref().and_then(|t| t.agents_proxy.as_deref())
    } else {
        hook_ctx.host.agents_proxy.as_deref()
    };

    let (action_id, action_source) = match &action {
        HookAction::Start(turn) | HookAction::KeepAlive(turn) | HookAction::Stop { turn, .. } => {
            (turn.id.as_str(), turn.source.as_str())
        }
        HookAction::NeedsInput { id, source, .. } => (id.as_str(), source.as_str()),
    };
    let can_set_restore = if is_codex_app_server {
        codex_tui
            .as_ref()
            .is_some_and(|t| !t.all_ignored && t.owner_pid.is_some())
    } else {
        true
    };
    if can_set_restore
        && let Some(pane_id) = pane
        && let Some(mut restore_cmd) =
            build_agent_restore_command(action_source, action_id, restore_host_args)
    {
        if let Some(agents_path) = agents_proxy {
            restore_cmd = wrap_codex_restore_with_agents(agents_path, restore_cmd);
        }
        let wrapped_cmd = keep_koppi_choice(
            wrap_restore_command_with_launcher(&launch::stable_agentleman_path(), restore_cmd),
            hook_ctx.host.is_without_koppi,
        );
        if let Err(err) = ipc::send_pytty_set_restore_command(
            pytty_socket.as_deref(),
            pane_id,
            restore_owner_pid,
            &wrapped_cmd,
            Duration::from_millis(150),
        ) && parse_env_truthy(env::var("AGENTLEMAN_DEBUG").ok().as_deref())
        {
            eprintln!("[agentleman-hook] pytty set-restore-command skipped: {err}");
        }
    }

    let keep_alive = matches!(action, HookAction::KeepAlive(_));
    match action {
        HookAction::Start(turn) | HookAction::KeepAlive(turn) => {
            let _ = ipc::send_start(
                &turn,
                pane,
                host_pid,
                keep_alive,
                Duration::from_millis(250),
            );
        }
        HookAction::Stop {
            turn,
            outcome,
            last_message,
            background_work,
        } => {
            let res = ipc::send_stop(
                &turn,
                last_message.as_deref(),
                pane,
                outcome,
                background_work,
                Duration::from_millis(250),
            );
            // Without a daemon (as in a container) nobody else sees that the turn ended.
            if res.is_err()
                && turn.source == "codex"
                && outcome == AgentOutcome::Done
                && let Some(rollout) = extract_hook_transcript(&raw)
                && let Some(started) = platform::start_codex_auto_title(
                    turn.id.clone(),
                    extract_hook_cwd(&raw),
                    rollout,
                )
            {
                let _ = started.join();
            }
            if res.is_err() && !cli.no_beep && outcome != AgentOutcome::Canceled {
                spawn_detached_sound(match outcome {
                    AgentOutcome::Error => "agent-error",
                    _ => "agent-done",
                });
            }
        }
        HookAction::NeedsInput {
            id,
            label,
            source,
            message,
        } => {
            let res = ipc::send_needs_input(
                &id,
                &label,
                &source,
                message.as_deref(),
                pane,
                Duration::from_millis(250),
            );
            if res.is_err() && !cli.no_beep {
                spawn_detached_sound("needs-input");
            }
        }
    }

    println!("{}", hook_stdout_response(event, &resolved_source));
    ExitCode::SUCCESS
}

/// Spawns `agentleman sound <kind>` completely detached from stdout/stderr/stdin so a
/// synchronous agent hook never blocks waiting for audio playback to finish.
fn spawn_detached_sound(sound_arg: &str) {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.args(["sound", sound_arg]);
    if platform::read_lid_closed() == Some(true) {
        cmd.arg("--force-unmute");
    }
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn print_agents() -> ExitCode {
    let style = Style::stdout();
    let st = match ipc::query_status(Duration::from_millis(300)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("agentleman agents: {e}");
            eprintln!("hint: run `agentleman install` or `agentleman daemon` to start the daemon.");
            return ExitCode::FAILURE;
        }
    };

    println!("{}", style.bold("agentleman agents"));
    println!("{}", style.divider());
    print_daemon_summary(style, &st, false);
    ExitCode::SUCCESS
}

fn print_daemon_summary(style: Style, st: &serde_json::Value, compact: bool) {
    let armed = st.get("armed").and_then(|v| v.as_bool()).unwrap_or(false);
    let closed_engaged = st
        .get("closed_lid_engaged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let manual_holders = st
        .get("manual_holders")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let safety_tripped = st
        .get("safety_tripped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let idle_rem = st.get("idle_remaining_secs").and_then(|v| v.as_u64());

    let state_text = if safety_tripped {
        style.red("safety-tripped (waiting for lid open)")
    } else if manual_holders > 0 {
        style.yellow(&format!("yielded to manual session ({manual_holders})"))
    } else if let Some(rem) = idle_rem {
        style.yellow(&format!("all done, suspending in {rem}s"))
    } else if closed_engaged {
        style.cyan("closed-lid active")
    } else if armed {
        style.green("armed")
    } else {
        style.dim("idle")
    };

    println!("  {}  {state_text}", style.dim("daemon "));

    let active = st
        .get("active")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if active.is_empty() {
        println!("  {}  {}", style.dim("active "), style.dim("none"));
    } else {
        println!(
            "  {}  {}",
            style.dim("active "),
            style.bold(&format!("{}", active.len()))
        );
        for item in &active {
            let src = item.get("source").and_then(|v| v.as_str()).unwrap_or("?");
            let lbl = item.get("label").and_then(|v| v.as_str()).unwrap_or("?");
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            let secs = item
                .get("elapsed_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let short_id = if id.len() > 12 { &id[..12] } else { id };
            let detail_suffix = item
                .get("detail")
                .and_then(|v| v.as_str())
                .map(|d| format!("  \"{}\"", d))
                .unwrap_or_default();
            println!(
                "           {}  {}  {}  {}{}",
                style.cyan(&format!("[{src}]")),
                lbl,
                format_duration(Duration::from_secs(secs)),
                style.dim(short_id),
                style.dim(&detail_suffix)
            );
        }
    }

    let background = st
        .get("background")
        .and_then(|v| v.as_array())
        .map_or(0, Vec::len);
    if background > 0 {
        println!(
            "  {}  {background} finished session(s) with running commands",
            style.dim("backgr.")
        );
    }

    let recent = st
        .get("recent")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let max_show = if compact { 3 } else { 10 };
    if !recent.is_empty() {
        println!("  {}", style.dim("recent "));
        for item in recent.iter().take(max_show) {
            let src = item.get("source").and_then(|v| v.as_str()).unwrap_or("?");
            let lbl = item.get("label").and_then(|v| v.as_str()).unwrap_or("?");
            let outcome = item
                .get("outcome")
                .and_then(|v| v.as_str())
                .unwrap_or("done");
            let dur = item
                .get("duration_secs")
                .and_then(|v| v.as_u64())
                .map(|s| format_duration(Duration::from_secs(s)))
                .unwrap_or_else(|| "-".to_string());
            let ago = item.get("ago_secs").and_then(|v| v.as_u64()).unwrap_or(0);
            let outcome_styled = match outcome {
                "error" => style.red(outcome),
                "canceled" => style.yellow(outcome),
                _ => style.green(outcome),
            };
            let detail_suffix = item
                .get("detail")
                .and_then(|v| v.as_str())
                .map(|d| format!("  \"{}\"", d))
                .unwrap_or_default();
            println!(
                "           {}  {}  {}  {}  {}{}",
                style.dim(&format!("[{src}]")),
                lbl,
                outcome_styled,
                dur,
                style.dim(&format!(
                    "({} ago)",
                    format_duration(Duration::from_secs(ago))
                )),
                style.dim(&detail_suffix)
            );
        }
    }
}

fn home_dir() -> Result<PathBuf, String> {
    env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| "HOME environment variable is not set".to_string())
}

fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        format!(
            "failed to rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        )
    })
}

fn resolve_binary_path(explicit: Option<&str>) -> Result<String, String> {
    if let Some(p) = explicit {
        return Ok(p.to_string());
    }
    let exe = env::current_exe().map_err(|e| format!("failed to resolve current exe: {e}"))?;
    let canon = fs::canonicalize(&exe).unwrap_or(exe);
    Ok(canon.to_string_lossy().into_owned())
}

fn run_install(
    install_service: bool,
    install_hooks: bool,
    explicit_binary: Option<&str>,
) -> ExitCode {
    let home = match home_dir() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("agentleman install: {e}");
            return ExitCode::FAILURE;
        }
    };
    let binary = match resolve_binary_path(explicit_binary) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("agentleman install: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut had_error = false;

    if install_service {
        #[cfg(target_os = "linux")]
        {
            let unit_path = home.join(".config/systemd/user/agentleman.service");
            let unit_content = render_systemd_unit(&binary);
            match write_atomic(&unit_path, &unit_content) {
                Ok(()) => {
                    println!("  service  wrote {}", unit_path.display());
                    let reload = Command::new("systemctl")
                        .args(["--user", "daemon-reload"])
                        .status();
                    let _ = Command::new("systemctl")
                        .args(["--user", "disable", "agentleman.service"])
                        .status();
                    let enable = Command::new("systemctl")
                        .args(["--user", "enable", "agentleman.service"])
                        .status();
                    let restart = Command::new("systemctl")
                        .args(["--user", "restart", "agentleman.service"])
                        .status();
                    match (reload, enable, restart) {
                        (Ok(r), Ok(e), Ok(s)) if r.success() && e.success() && s.success() => {
                            println!("  service  enabled and started agentleman.service");
                        }
                        _ => {
                            eprintln!(
                                "  service  warning: systemctl --user enable/restart failed (check `systemctl --user status agentleman.service`)"
                            );
                            had_error = true;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("  service  error: {e}");
                    had_error = true;
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            println!("  service  skipped (systemd user service is Linux-only)");
        }
    }

    if install_hooks {
        let mut any_hook = false;

        // Antigravity CLI (~/.gemini/config/hooks.json)
        let gemini_dir = home.join(".gemini");
        if gemini_dir.exists() {
            any_hook = true;
            let hooks_path = gemini_dir.join("config/hooks.json");
            let existing = fs::read_to_string(&hooks_path).ok();
            match merge_agy_hooks_json(existing.as_deref(), &binary)
                .and_then(|out| write_atomic(&hooks_path, &out))
            {
                Ok(()) => println!("  hooks    configured agy ({})", hooks_path.display()),
                Err(e) => {
                    eprintln!("  hooks    agy error: {e}");
                    had_error = true;
                }
            }
        }

        // Claude Code (~/.claude/settings.json)
        let claude_dir = env::var("CLAUDE_CONFIG_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        if claude_dir.exists() {
            any_hook = true;
            let settings_path = claude_dir.join("settings.json");
            let existing = fs::read_to_string(&settings_path).ok();
            match merge_claude_settings_json(existing.as_deref(), &binary)
                .and_then(|out| write_atomic(&settings_path, &out))
            {
                Ok(()) => println!("  hooks    configured claude ({})", settings_path.display()),
                Err(e) => {
                    eprintln!("  hooks    claude error: {e}");
                    had_error = true;
                }
            }
        }

        // Codex CLI (~/.codex/hooks.json)
        let codex_dir = env::var("CODEX_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        if codex_dir.exists() {
            any_hook = true;
            let hooks_path = codex_dir.join("hooks.json");
            let existing = fs::read_to_string(&hooks_path).ok();
            match merge_codex_hooks_json(existing.as_deref(), &binary)
                .and_then(|out| write_atomic(&hooks_path, &out).map(|()| out))
            {
                Ok(out) => {
                    println!("  hooks    configured codex ({})", hooks_path.display());
                    let changed = existing.as_deref() != Some(out.as_str());
                    let config_toml =
                        fs::read_to_string(codex_dir.join("config.toml")).unwrap_or_default();
                    if changed || !codex_config_has_trusted_hooks(&config_toml, &hooks_path) {
                        println!(
                            "  hooks    note: approve Codex hooks once in Codex TUI (/hooks or startup prompt)"
                        );
                    }
                }
                Err(e) => {
                    eprintln!("  hooks    codex error: {e}");
                    had_error = true;
                }
            }
        }

        if !any_hook {
            println!(
                "  hooks    no supported agent config directory found (~/.gemini, ~/.claude, or ~/.codex)"
            );
        }
    }

    if had_error {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn run_uninstall(remove_service: bool, remove_hooks: bool) -> ExitCode {
    let home = match home_dir() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("agentleman uninstall: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut had_error = false;

    if remove_hooks {
        let agy_hooks = home.join(".gemini/config/hooks.json");
        if agy_hooks.exists() {
            match fs::read_to_string(&agy_hooks)
                .map_err(|e| format!("read failed: {e}"))
                .and_then(|raw| remove_agy_hooks_json(&raw))
            {
                Ok(Some(updated)) => {
                    if let Err(e) = write_atomic(&agy_hooks, &updated) {
                        eprintln!("  hooks    agy error: {e}");
                        had_error = true;
                    } else {
                        println!("  hooks    removed agentleman from {}", agy_hooks.display());
                    }
                }
                Ok(None) => {
                    let _ = fs::remove_file(&agy_hooks);
                    println!("  hooks    removed {}", agy_hooks.display());
                }
                Err(e) => {
                    eprintln!("  hooks    agy error: {e}");
                    had_error = true;
                }
            }
        }

        let claude_dir = env::var("CLAUDE_CONFIG_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let claude_settings = claude_dir.join("settings.json");
        if claude_settings.exists() {
            match fs::read_to_string(&claude_settings)
                .map_err(|e| format!("read failed: {e}"))
                .and_then(|raw| remove_claude_settings_json(&raw))
                .and_then(|updated| write_atomic(&claude_settings, &updated))
            {
                Ok(()) => println!(
                    "  hooks    removed agentleman from {}",
                    claude_settings.display()
                ),
                Err(e) => {
                    eprintln!("  hooks    claude error: {e}");
                    had_error = true;
                }
            }
        }

        let codex_dir = env::var("CODEX_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        let codex_hooks = codex_dir.join("hooks.json");
        if codex_hooks.exists() {
            match fs::read_to_string(&codex_hooks)
                .map_err(|e| format!("read failed: {e}"))
                .and_then(|raw| remove_codex_hooks_json(&raw))
            {
                Ok(Some(updated)) => {
                    if let Err(e) = write_atomic(&codex_hooks, &updated) {
                        eprintln!("  hooks    codex error: {e}");
                        had_error = true;
                    } else {
                        println!(
                            "  hooks    removed agentleman from {}",
                            codex_hooks.display()
                        );
                    }
                }
                Ok(None) => {
                    let _ = fs::remove_file(&codex_hooks);
                    println!("  hooks    removed {}", codex_hooks.display());
                }
                Err(e) => {
                    eprintln!("  hooks    codex error: {e}");
                    had_error = true;
                }
            }
        }
    }

    if remove_service {
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", "agentleman.service"])
                .status();
            let unit_path = home.join(".config/systemd/user/agentleman.service");
            if unit_path.exists() {
                if let Err(e) = fs::remove_file(&unit_path) {
                    eprintln!("  service  error removing {}: {e}", unit_path.display());
                    had_error = true;
                } else {
                    println!("  service  removed {}", unit_path.display());
                }
            }
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status();
        }
    }

    if had_error {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_legacy_flags_wrapped_commands_and_subcommands() {
        let c = Cli::try_parse_from(["agentleman"]).unwrap();
        assert!(c.subcommand.is_none());
        assert!(c.command.is_empty());

        let c = Cli::try_parse_from(["agentleman", "--for", "2h"]).unwrap();
        assert!(c.subcommand.is_none());
        assert_eq!(c.duration.as_deref(), Some("2h"));

        let c = Cli::try_parse_from(["agentleman", "--", "claude", "--help"]).unwrap();
        assert!(c.subcommand.is_none());
        assert_eq!(c.command, vec!["claude", "--help"]);

        // Wrapped command whose name matches a subcommand still parses as command after `--`
        let c = Cli::try_parse_from(["agentleman", "--", "start", "foo"]).unwrap();
        assert!(c.subcommand.is_none());
        assert_eq!(c.command, vec!["start", "foo"]);

        let c = Cli::try_parse_from(["agentleman", "daemon", "--idle-grace", "45"]).unwrap();
        match c.subcommand {
            Some(SubCmd::Daemon { idle_grace, .. }) => assert_eq!(idle_grace, 45),
            other => panic!("expected Daemon, got {other:?}"),
        }

        let c = Cli::try_parse_from(["agentleman", "hook", "stop", "--source", "agy"]).unwrap();
        match c.subcommand {
            Some(SubCmd::Hook {
                event: CliHookEvent::Stop,
                source,
            }) => assert_eq!(source, "agy"),
            other => panic!("expected Hook Stop, got {other:?}"),
        }

        let c = Cli::try_parse_from(["agentleman", "hook", "needs-input", "--source", "claude"])
            .unwrap();
        assert!(matches!(
            c.subcommand,
            Some(SubCmd::Hook {
                event: CliHookEvent::NeedsInput,
                ..
            })
        ));

        // spawn_detached_sound("needs-input") depends on this value name
        let c = Cli::try_parse_from(["agentleman", "sound", "needs-input"]).unwrap();
        assert!(matches!(
            c.subcommand,
            Some(SubCmd::Sound {
                kind: CliSoundKind::NeedsInput,
                ..
            })
        ));

        let c = Cli::try_parse_from(["agentleman", "start", "job1", "--label", "build"]).unwrap();
        match c.subcommand {
            Some(SubCmd::Start { id, label, .. }) => {
                assert_eq!(id, "job1");
                assert_eq!(label.as_deref(), Some("build"));
            }
            other => panic!("expected Start, got {other:?}"),
        }

        let c = Cli::try_parse_from(["agentleman"]).unwrap();
        assert!(c.wake_config().mute_on_lid);

        let c = Cli::try_parse_from(["agentleman", "--no-mute"]).unwrap();
        assert!(!c.wake_config().mute_on_lid);

        let c = Cli::try_parse_from([
            "agentleman",
            "sync-title",
            "--source",
            "agy",
            "--title",
            "Session title",
        ])
        .unwrap();
        match c.subcommand {
            Some(SubCmd::SyncTitle { source, title, .. }) => {
                assert_eq!(source, "agy");
                assert_eq!(title, "Session title");
            }
            other => panic!("expected SyncTitle, got {other:?}"),
        }

        assert_eq!(
            ipc::sanitize_pytty_pane_title("  Hello\tworld\n\x07 ").as_deref(),
            Some("Hello world")
        );
        assert_eq!(ipc::sanitize_pytty_pane_title(" \n\t "), None);
    }
}
