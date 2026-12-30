use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};

use crate::bookkeeping::{CodexTuiMatch, HookHostProcess};
use crate::common::{ActiveProtection, SensorReading, WakeConfig, applescript_string};
use crate::ipc::IpcRequest;
use crate::state::{NetSample, SoundKind, parse_ping_rtt_ms};

pub struct ClosedMuteHold;

impl ClosedMuteHold {
    #[allow(dead_code)]
    pub fn release(self) {}
}

pub struct WakeGuard {
    caffeinate: Option<Child>,
}

impl WakeGuard {
    pub fn acquire(cfg: WakeConfig, _why: &str) -> Result<(Self, ActiveProtection), String> {
        let mut summary = Vec::new();
        let mut warnings = Vec::new();

        // caffeinate -i -m -s prevents idle, disk, and system sleep (AC);
        // note: macOS lid-close sleep on battery requires `sudo pmset -b disablesleep 1`.
        let child = Command::new("caffeinate")
            .args(["-i", "-m", "-s"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to start caffeinate: {e}"))?;

        summary.push("caffeinate (-i -m -s)".to_string());
        warnings.push(
            "macOS: closing the lid on battery may also require `sudo pmset -b disablesleep 1`"
                .to_string(),
        );
        if cfg.power_saver {
            warnings.push(
                "macOS: switching to Low Power Mode requires System Settings or sudo pmset"
                    .to_string(),
            );
        }

        Ok((
            Self {
                caffeinate: Some(child),
            },
            ActiveProtection { summary, warnings },
        ))
    }

    pub fn adopt_closed_mute(&mut self, _hold: Option<ClosedMuteHold>) {}

    pub fn take_closed_mute(&mut self) -> Option<ClosedMuteHold> {
        None
    }

    pub fn engage_closed_lid(&mut self) -> ActiveProtection {
        ActiveProtection {
            summary: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn engage_closed_lid_on_transition(
        &mut self,
        _pause_media: bool,
        play_chime: bool,
    ) -> ActiveProtection {
        if play_chime {
            thread::spawn(|| {
                play_sound(SoundKind::LidClose);
            });
        }
        ActiveProtection {
            summary: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn update_side_led(
        &mut self,
        _net_down: bool,
        _overheat_warn: bool,
        _low_battery_warn: bool,
    ) {
    }

    pub fn disengage_closed_lid(&mut self) {}

    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if let Some(mut child) = self.caffeinate.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

pub fn read_sensors() -> SensorReading {
    read_sensors_ex(true)
}

pub fn read_sensors_ex(_include_dbus_profile: bool) -> SensorReading {
    let (battery_pct, battery_status) = read_battery_macos();
    let lid_closed = read_lid_closed();

    SensorReading {
        temp_c: None,
        temp_source: None,
        battery_pct,
        battery_status,
        power_watts: None,
        lid_closed,
        display_on: None,
        display_detail: None,
        power_profile: None,
        lid_led_on: None,
        side_led_status: None,
        net_iface: read_route_iface("1.1.1.1"),
    }
}

fn read_route_iface(host: &str) -> Option<String> {
    let out = Command::new("route")
        .args(["-n", "get", host])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("interface:") {
            let iface = rest.trim();
            if !iface.is_empty() {
                return Some(iface.to_string());
            }
        }
    }
    None
}

pub fn ping_once(host: &str) -> NetSample {
    let iface = read_route_iface(host);
    let Ok(out) = Command::new("ping")
        .args(["-n", "-c", "1", "-t", "3", host])
        .output()
    else {
        return NetSample {
            ok: false,
            rtt_ms: None,
            iface,
        };
    };

    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout);
        NetSample {
            ok: true,
            rtt_ms: parse_ping_rtt_ms(&text),
            iface,
        }
    } else {
        NetSample {
            ok: false,
            rtt_ms: None,
            iface,
        }
    }
}

pub fn read_internal_display() -> (Option<bool>, Option<String>) {
    (None, None)
}

fn read_battery_macos() -> (Option<u8>, Option<String>) {
    let Ok(out) = Command::new("pmset").args(["-g", "batt"]).output() else {
        return (None, None);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pct = None;
    let mut status = None;
    for line in text.lines() {
        if let Some(pos) = line.find('%') {
            let start = line[..pos]
                .rfind(|c: char| !c.is_ascii_digit())
                .map(|i| i + 1)
                .unwrap_or(0);
            if let Ok(v) = line[start..pos].parse::<u8>() {
                pct = Some(v);
            }
            let lower = line.to_ascii_lowercase();
            if lower.contains("discharging") {
                status = Some("Discharging".to_string());
            } else if lower.contains("charging") {
                status = Some("Charging".to_string());
            } else if lower.contains("charged") {
                status = Some("Full".to_string());
            }
            break;
        }
    }
    (pct, status)
}

pub fn read_lid_closed() -> Option<bool> {
    let out = Command::new("ioreg")
        .args(["-r", "-k", "AppleClamshellState", "-d", "4"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if line.contains("AppleClamshellState") {
            if line.contains("Yes") {
                return Some(true);
            } else if line.contains("No") {
                return Some(false);
            }
        }
    }
    None
}

pub fn lock_screen() -> Result<(), String> {
    let status = Command::new("pmset")
        .arg("displaysleepnow")
        .status()
        .map_err(|e| format!("pmset displaysleepnow failed: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("pmset displaysleepnow exited with: {status}"))
    }
}

pub fn wake_unlock_prompt() -> Result<(), String> {
    Ok(())
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn inspect_hook_host_process() -> HookHostProcess {
    HookHostProcess::default()
}

pub fn inspect_koppi_host() -> Option<HookHostProcess> {
    None
}

pub fn inspect_hook_host_process_from(_start_pid: u32) -> HookHostProcess {
    HookHostProcess::default()
}

pub fn inspect_codex_tui_for_cwd(_target_cwd: &str) -> CodexTuiMatch {
    CodexTuiMatch::default()
}

pub fn start_codex_auto_title(
    _id: String,
    _cwd: Option<String>,
    _rollout: std::path::PathBuf,
) -> Option<JoinHandle<()>> {
    None
}

pub fn start_codex_rollout_watcher(
    _tx: Sender<IpcRequest>,
    _stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    None
}

pub fn play_sound(kind: SoundKind) {
    play_sound_ex(kind, true);
}

pub fn play_sound_ex(kind: SoundKind, _force_unmute: bool) {
    let (sound, count) = match kind {
        SoundKind::LidClose => ("/System/Library/Sounds/Glass.aiff", 1),
        SoundKind::AgentDone => ("/System/Library/Sounds/Pop.aiff", 1),
        SoundKind::AllAgentsDone => ("/System/Library/Sounds/Hero.aiff", 1),
        SoundKind::AgentError => ("/System/Library/Sounds/Basso.aiff", 1),
        SoundKind::NeedsInput => ("/System/Library/Sounds/Submarine.aiff", 1),
        SoundKind::Sleep => ("/System/Library/Sounds/Ping.aiff", 2),
        SoundKind::UrgentSleep => ("/System/Library/Sounds/Ping.aiff", 3),
    };
    for _ in 0..count {
        let _ = Command::new("afplay")
            .arg(sound)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn suspend_clock_snapshot() -> Option<crate::state::SuspendClockSnapshot> {
    None
}

pub fn is_preparing_for_sleep() -> Option<bool> {
    None
}

pub fn suspend_system() -> Result<(), String> {
    let status = Command::new("pmset")
        .arg("sleepnow")
        .status()
        .map_err(|e| format!("pmset sleepnow failed: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("pmset sleepnow exited with: {status}"))
    }
}

pub fn notify(summary: &str, body: &str, _critical: bool) {
    let script = format!(
        "display notification {} with title {}",
        applescript_string(body),
        applescript_string(summary)
    );
    let _ = Command::new("osascript").args(["-e", &script]).status();
}

pub fn notify_pytty_pane(
    _notif_id: &str,
    _pane_id: u64,
    _title: &str,
    _body: &str,
) -> Result<(), String> {
    Err("org.gtk.Notifications is Linux-only".to_string())
}

pub fn dismiss_pytty_notification(_notif_id: &str) {}
