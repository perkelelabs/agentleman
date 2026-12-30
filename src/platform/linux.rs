use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};

use crate::bookkeeping::{
    AgentOutcome, CodexRolloutEvent, CodexRolloutParser, CodexTuiMatch, HookHostProcess,
    classify_agent_cli_process, codex_effective_cwd, is_agents_codex_proxy,
    is_codex_app_server_args, is_non_interactive_agent_args_for, lookup_proc_environ,
    parse_env_truthy, parse_proc_cmdline, parse_proc_stat_ids, pytty_restore_owner_pid,
    select_unique_pytty_pane,
};
use crate::common::{ActiveProtection, LidLedMode, SensorReading, SideLedMode, WakeConfig};
use crate::ipc::IpcRequest;
use crate::state::{
    ClosedMuteSnapshot, DEFAULT_EC_PATH, NetSample, PwmStep, SideLedColor, SoundKind,
    compute_breathe_step, compute_fade_volumes, format_acpi_led_cmd, generate_sound_pcm,
    next_blink_state, next_heartbeat_state, normalize_acpi_ec_path, parse_ip_route_dev,
    parse_ping_rtt_ms, parse_proc_net_route_default, parse_unmuted_sink_inputs,
    parse_unmuted_sinks, parse_wpctl_volume, plan_lid_close_audio_mute, resolve_side_led_color,
    select_side_led_color, should_disable_bluetooth, should_disable_idle_wifi,
};

const LID_LED_NAME: &str = "tpacpi::lid_logo_dot";
const LID_LED_DIR: &str = "/sys/class/leds/tpacpi::lid_logo_dot";
const IBM_LED_PROC: &str = "/proc/acpi/ibm/led";
const ACPI_CALL_PATH: &str = "/proc/acpi/call";
const SIDE_ORANGE_EC_IDX: u8 = 1;
const SIDE_WHITE_EC_IDX: u8 = 2;
const EC_LED_OFF: u8 = 0x00;
const EC_LED_ON: u8 = 0x80;

struct PowerProfileHold {
    dest: &'static str,
    path: &'static str,
    iface: &'static str,
    cookie: u32,
}

enum LidLedGuard {
    HardwareBlink {
        initial_on: bool,
    },
    Thread {
        stop: Arc<(Mutex<bool>, Condvar)>,
        handle: Option<JoinHandle<()>>,
    },
}

impl LidLedGuard {
    fn stop(&mut self) {
        match self {
            LidLedGuard::HardwareBlink { initial_on } => {
                let cmd = if *initial_on { "10 on\n" } else { "10 off\n" };
                let _ = fs::write(IBM_LED_PROC, cmd);
            }
            LidLedGuard::Thread { stop, handle } => {
                if let Ok(mut flag) = stop.0.lock() {
                    *flag = true;
                    stop.1.notify_all();
                }
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
        }
    }
}

enum SideLedBackend {
    AcpiCall { ec_path: String },
    SudoBlinkpad,
}

struct SideLedWriter {
    backend: SideLedBackend,
    lit_white: bool,
    lit_orange: bool,
}

impl SideLedWriter {
    fn probe() -> Option<Self> {
        if !Path::new(ACPI_CALL_PATH).exists() {
            return None;
        }
        if OpenOptions::new().write(true).open(ACPI_CALL_PATH).is_ok() {
            let ec_path = discover_ec_path().unwrap_or_else(|| DEFAULT_EC_PATH.to_string());
            return Some(Self {
                backend: SideLedBackend::AcpiCall { ec_path },
                lit_white: false,
                lit_orange: false,
            });
        }
        // Fallback: passwordless sudo for blinkpad if configured by user
        let ok = Command::new("sudo")
            .args(["-n", "blinkpad", "list"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some(Self {
                backend: SideLedBackend::SudoBlinkpad,
                lit_white: false,
                lit_orange: false,
            });
        }
        None
    }

    fn set(&mut self, color: SideLedColor, on: bool) {
        let want_white = on && matches!(color, SideLedColor::White | SideLedColor::Amber);
        let want_orange = on && matches!(color, SideLedColor::Orange | SideLedColor::Amber);

        if self.lit_orange != want_orange {
            self.write_channel(SideLedColor::Orange, want_orange);
            self.lit_orange = want_orange;
        }
        if self.lit_white != want_white {
            self.write_channel(SideLedColor::White, want_white);
            self.lit_white = want_white;
        }
    }

    fn off_all(&mut self) {
        self.write_channel(SideLedColor::Orange, false);
        self.write_channel(SideLedColor::White, false);
        self.lit_orange = false;
        self.lit_white = false;
    }

    fn write_channel(&self, color: SideLedColor, on: bool) {
        match &self.backend {
            SideLedBackend::AcpiCall { ec_path } => {
                let idx = match color {
                    SideLedColor::Orange => SIDE_ORANGE_EC_IDX,
                    SideLedColor::White => SIDE_WHITE_EC_IDX,
                    _ => return,
                };
                let byte = if on { EC_LED_ON } else { EC_LED_OFF };
                let _ = fs::write(ACPI_CALL_PATH, format_acpi_led_cmd(ec_path, idx, byte));
            }
            SideLedBackend::SudoBlinkpad => {
                let name = match color {
                    SideLedColor::Orange => "side-orange",
                    SideLedColor::White => "side-white",
                    _ => return,
                };
                let verb = if on { "on" } else { "off" };
                run_sudo_blinkpad(&[verb, name]);
            }
        }
    }
}

fn run_sudo_blinkpad(args: &[&str]) {
    let _ = Command::new("sudo")
        .arg("-n")
        .arg("blinkpad")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn discover_ec_path() -> Option<String> {
    fn walk(dir: &Path, depth: usize) -> Option<String> {
        if depth == 0 {
            return None;
        }
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("PNP0C09:") {
                if let Ok(raw) = fs::read_to_string(path.join("path")) {
                    return Some(normalize_acpi_ec_path(&raw));
                }
            } else if (name_str.starts_with("LNXSYBUS")
                || name_str.starts_with("PNP0A08")
                || name_str.starts_with("device:"))
                && path.is_dir()
            {
                if let Some(found) = walk(&path, depth - 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(Path::new("/sys/devices/LNXSYSTM:00"), 5)
}

fn read_side_led_status() -> Option<String> {
    if !Path::new(ACPI_CALL_PATH).exists() {
        return None;
    }
    if OpenOptions::new().write(true).open(ACPI_CALL_PATH).is_ok() {
        Some("ready (/proc/acpi/call, white/orange)".to_string())
    } else {
        Some("needs write access to /proc/acpi/call".to_string())
    }
}

pub struct WakeGuard {
    cfg: WakeConfig,
    why: String,
    system_conn: Option<Connection>,
    session_conn: Option<Connection>,
    _login_inhibit_fd: Option<OwnedFd>,
    gnome_inhibit_cookie: Option<u32>,
    power_profile_hold: Option<PowerProfileHold>,
    lid_led_guard: Option<LidLedGuard>,
    side_led_color: Arc<AtomicU8>,
    disabled_bt_adapters: Vec<String>,
    saved_kbd_backlight: Option<i32>,
    disabled_wifi: bool,
    closed_mute_hold: Option<ClosedMuteHold>,
    closed_lid_engaged: bool,
    released: bool,
}

impl WakeGuard {
    pub fn acquire(cfg: WakeConfig, why: &str) -> Result<(Self, ActiveProtection), String> {
        let mut summary = Vec::new();
        let warnings = Vec::new();

        let system_conn =
            Connection::system().map_err(|e| format!("Failed to connect to system D-Bus: {e}"))?;

        // 1. systemd-logind block inhibitor for lid-switch + sleep + idle
        let inhibit_reply = system_conn
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &("handle-lid-switch:sleep:idle", "agentleman", why, "block"),
            )
            .map_err(|e| format!("systemd-logind Inhibit failed: {e}"))?;

        let login_fd: OwnedFd = inhibit_reply
            .body()
            .deserialize()
            .map_err(|e| format!("Failed to read inhibit file descriptor: {e}"))?;
        summary.push("systemd-logind (lid+sleep+idle)".to_string());

        // 2. GNOME SessionManager suspend inhibitor (best-effort; prevents GNOME's idle auto-suspend)
        let session_conn = Connection::session().ok();
        let mut gnome_cookie = None;
        if let Some(ref sconn) = session_conn {
            // Flag 4 = GSM_INHIBITOR_FLAG_SUSPEND (allows display dim/off while blocking suspend)
            match sconn.call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Inhibit",
                &("agentleman", 0u32, why, 4u32),
            ) {
                Ok(reply) => {
                    if let Ok(cookie) = reply.body().deserialize::<u32>() {
                        gnome_cookie = Some(cookie);
                        summary.push("GNOME SessionManager (suspend)".to_string());
                    }
                }
                Err(_) => {
                    // Not running GNOME or session manager unavailable; login1 inhibitor still applies
                }
            }
        }

        let guard = Self {
            cfg,
            why: why.to_string(),
            system_conn: Some(system_conn),
            session_conn,
            _login_inhibit_fd: Some(login_fd),
            gnome_inhibit_cookie: gnome_cookie,
            power_profile_hold: None,
            lid_led_guard: None,
            side_led_color: Arc::new(AtomicU8::new(SideLedColor::Off as u8)),
            disabled_bt_adapters: Vec::new(),
            saved_kbd_backlight: None,
            disabled_wifi: false,
            closed_mute_hold: None,
            closed_lid_engaged: false,
            released: false,
        };

        Ok((guard, ActiveProtection { summary, warnings }))
    }

    /// Adopts a previously deferred closed-lid mute hold (e.g. transferred across
    /// daemon disarm/re-arm cycles while the lid stayed closed).
    pub fn adopt_closed_mute(&mut self, hold: Option<ClosedMuteHold>) {
        if let Some(h) = hold {
            if self.closed_mute_hold.is_none() {
                self.closed_mute_hold = Some(h);
            } else {
                h.release();
            }
        }
    }

    /// Transfers ownership of the active closed-lid mute hold out of this guard
    /// so the caller can keep audio muted until the lid reopens (e.g. across suspend).
    pub fn take_closed_mute(&mut self) -> Option<ClosedMuteHold> {
        self.closed_mute_hold.take()
    }

    /// Engages closed-lid protections (power-saver, idle Bluetooth off, keyboard backlight off,
    /// idle Wi-Fi off when on WWAN/Ethernet, closed-lid audio mute, and ThinkPad lid LED pulse).
    /// Idempotent.
    pub fn engage_closed_lid(&mut self) -> ActiveProtection {
        self.engage_closed_lid_ex(None)
    }

    /// Engages closed-lid protections on an open -> closed lid transition, coordinating
    /// media fade-out / pause and the lid-close chime with closed-lid audio muting on a
    /// background thread so screen locking and power-saver are not delayed.
    pub fn engage_closed_lid_on_transition(
        &mut self,
        pause_media: bool,
        play_chime: bool,
    ) -> ActiveProtection {
        self.engage_closed_lid_ex(Some((pause_media, play_chime)))
    }

    fn engage_closed_lid_ex(&mut self, transition_audio: Option<(bool, bool)>) -> ActiveProtection {
        let mut summary = Vec::new();
        let mut warnings = Vec::new();
        if self.released || self.closed_lid_engaged {
            return ActiveProtection { summary, warnings };
        }
        self.closed_lid_engaged = true;

        match transition_audio {
            Some((pause_media, play_chime)) if pause_media || play_chime => {
                let mute_target = if self.cfg.mute_on_lid {
                    if let Some(ref hold) = self.closed_mute_hold {
                        Some((hold.id, Arc::clone(&hold.active)))
                    } else {
                        let id = NEXT_MUTE_ID.fetch_add(1, Ordering::Relaxed);
                        let active = Arc::new(AtomicBool::new(true));
                        self.closed_mute_hold = Some(ClosedMuteHold {
                            id,
                            active: Arc::clone(&active),
                        });
                        Some((id, active))
                    }
                } else {
                    None
                };
                if self.cfg.mute_on_lid {
                    summary.push("audio muted".to_string());
                }
                thread::spawn(move || {
                    run_lid_close_audio(pause_media, play_chime, mute_target);
                });
            }
            _ => {
                if self.cfg.mute_on_lid {
                    if self.closed_mute_hold.is_none() {
                        self.closed_mute_hold = Some(acquire_closed_mute_now());
                    }
                    summary.push("audio muted".to_string());
                }
            }
        }

        if let Some(ref conn) = self.system_conn {
            if self.cfg.power_saver {
                match hold_power_saver(conn, &self.why) {
                    Ok(hold) => {
                        self.power_profile_hold = Some(hold);
                        summary.push("power-saver".to_string());
                    }
                    Err(e) => {
                        warnings.push(format!("Could not enable power-saver profile: {e}"));
                    }
                }
            }

            if self.cfg.bluetooth_off_if_idle {
                let adapters = disable_idle_bluetooth(conn);
                if !adapters.is_empty() {
                    self.disabled_bt_adapters = adapters;
                    summary.push("bluetooth off".to_string());
                }
            }

            if self.cfg.kbd_backlight_off {
                if let Some(prev) = disable_kbd_backlight(conn) {
                    self.saved_kbd_backlight = Some(prev);
                    summary.push("kbd-backlight off".to_string());
                }
            }

            if self.cfg.wifi_off_if_idle {
                if disable_idle_wifi(conn) {
                    self.disabled_wifi = true;
                    summary.push("idle wifi off".to_string());
                }
            }
        }

        let side_writer = if self.cfg.side_led != SideLedMode::Off {
            let initial_color = select_side_led_color(self.cfg.side_led, false, false, false);
            self.side_led_color
                .store(initial_color as u8, Ordering::Relaxed);
            SideLedWriter::probe()
        } else {
            self.side_led_color
                .store(SideLedColor::Off as u8, Ordering::Relaxed);
            None
        };

        let want_lid = self.cfg.lid_led != LidLedMode::Off && Path::new(LID_LED_DIR).is_dir();
        if want_lid || side_writer.is_some() {
            let effective_pattern = if want_lid {
                self.cfg.lid_led
            } else {
                LidLedMode::Heartbeat
            };
            match start_synced_leds(
                want_lid,
                effective_pattern,
                side_writer,
                Arc::clone(&self.side_led_color),
            ) {
                Ok((led_guard, labels, note)) => {
                    self.lid_led_guard = Some(led_guard);
                    summary.extend(labels);
                    if let Some(w) = note {
                        warnings.push(w);
                    }
                }
                Err(e) => {
                    warnings.push(format!("Could not pulse ThinkPad LEDs: {e}"));
                }
            }
        }

        ActiveProtection { summary, warnings }
    }

    /// Updates the ThinkPad dual-color USB-C side LED color while closed (white = healthy,
    /// orange = network down / hot / low battery). Synced in lockstep with the lid heartbeat.
    pub fn update_side_led(&mut self, net_down: bool, overheat_warn: bool, low_battery_warn: bool) {
        if !self.closed_lid_engaged {
            return;
        }
        let desired =
            select_side_led_color(self.cfg.side_led, net_down, overheat_warn, low_battery_warn);
        self.side_led_color.store(desired as u8, Ordering::Relaxed);
    }

    /// Disengages closed-lid protections (restores audio mute state, power profile, Bluetooth,
    /// keyboard backlight, Wi-Fi, lid LED, and side LED). Idempotent if not currently engaged.
    pub fn disengage_closed_lid(&mut self) {
        if !self.closed_lid_engaged {
            return;
        }
        self.closed_lid_engaged = false;

        if let Some(hold) = self.closed_mute_hold.take() {
            hold.release();
        }

        if let Some(mut led) = self.lid_led_guard.take() {
            led.stop();
        }
        self.side_led_color
            .store(SideLedColor::Off as u8, Ordering::Relaxed);

        if let Some(conn) = self.system_conn.as_ref() {
            if let Some(hold) = self.power_profile_hold.take() {
                let _ = conn.call_method(
                    Some(hold.dest),
                    hold.path,
                    Some(hold.iface),
                    "ReleaseProfile",
                    &(hold.cookie,),
                );
            }

            if !self.disabled_bt_adapters.is_empty() {
                let adapters = std::mem::take(&mut self.disabled_bt_adapters);
                restore_bluetooth(conn, &adapters);
            }

            if let Some(prev) = self.saved_kbd_backlight.take() {
                restore_kbd_backlight(conn, prev);
            }

            if self.disabled_wifi {
                self.disabled_wifi = false;
                restore_wifi(conn);
            }
        }
    }

    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.disengage_closed_lid();
        self.released = true;

        if let (Some(sconn), Some(cookie)) =
            (self.session_conn.as_ref(), self.gnome_inhibit_cookie.take())
        {
            let _ = sconn.call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Uninhibit",
                &(cookie,),
            );
        }

        // Explicitly close login1 inhibitor FD and D-Bus connections before returning
        self._login_inhibit_fd.take();
        self.session_conn.take();
        self.system_conn.take();
    }
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

fn hold_power_saver(conn: &Connection, reason: &str) -> Result<PowerProfileHold, String> {
    let candidates = [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        ),
        (
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        ),
    ];

    let mut last_err = String::new();
    for (dest, path, iface) in candidates {
        match conn.call_method(
            Some(dest),
            path,
            Some(iface),
            "HoldProfile",
            &("power-saver", reason, "agentleman"),
        ) {
            Ok(reply) => {
                let cookie: u32 = reply
                    .body()
                    .deserialize()
                    .map_err(|e| format!("Failed to read HoldProfile reply: {e}"))?;
                return Ok(PowerProfileHold {
                    dest,
                    path,
                    iface,
                    cookie,
                });
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }

    Err(last_err)
}

type BluezManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

/// Powers off BlueZ adapters if and only if no Bluetooth device is currently connected.
/// Returns the object paths of adapters that were powered off so they can be restored on lid open.
fn disable_idle_bluetooth(conn: &Connection) -> Vec<String> {
    let Ok(reply) = conn.call_method(
        Some("org.bluez"),
        "/",
        Some("org.freedesktop.DBus.ObjectManager"),
        "GetManagedObjects",
        &(),
    ) else {
        return Vec::new();
    };
    let Ok(objects) = reply.body().deserialize::<BluezManagedObjects>() else {
        return Vec::new();
    };

    let mut powered_adapters = Vec::new();
    let mut any_connected = false;

    for (path, ifaces) in &objects {
        if let Some(props) = ifaces.get("org.bluez.Adapter1") {
            let powered = props
                .get("Powered")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            if powered {
                powered_adapters.push(path.as_str().to_string());
            }
        }
        if let Some(props) = ifaces.get("org.bluez.Device1") {
            let connected = props
                .get("Connected")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            if connected {
                any_connected = true;
            }
        }
    }

    if !should_disable_bluetooth(!powered_adapters.is_empty(), any_connected) {
        return Vec::new();
    }

    let mut disabled = Vec::new();
    for path in powered_adapters {
        if conn
            .call_method(
                Some("org.bluez"),
                path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &("org.bluez.Adapter1", "Powered", Value::Bool(false)),
            )
            .is_ok()
        {
            disabled.push(path);
        }
    }
    disabled
}

fn restore_bluetooth(conn: &Connection, adapters: &[String]) {
    for path in adapters {
        let _ = conn.call_method(
            Some("org.bluez"),
            path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.bluez.Adapter1", "Powered", Value::Bool(true)),
        );
    }
}

/// Turns off keyboard backlight via UPower D-Bus if currently lit, returning its previous level.
fn disable_kbd_backlight(conn: &Connection) -> Option<i32> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.UPower"),
            "/org/freedesktop/UPower/KbdBacklight",
            Some("org.freedesktop.UPower.KbdBacklight"),
            "GetBrightness",
            &(),
        )
        .ok()?;
    let current: i32 = reply.body().deserialize().ok()?;
    if current <= 0 {
        return None;
    }
    conn.call_method(
        Some("org.freedesktop.UPower"),
        "/org/freedesktop/UPower/KbdBacklight",
        Some("org.freedesktop.UPower.KbdBacklight"),
        "SetBrightness",
        &(0i32,),
    )
    .ok()?;
    Some(current)
}

fn restore_kbd_backlight(conn: &Connection, level: i32) {
    let _ = conn.call_method(
        Some("org.freedesktop.UPower"),
        "/org/freedesktop/UPower/KbdBacklight",
        Some("org.freedesktop.UPower.KbdBacklight"),
        "SetBrightness",
        &(level,),
    );
}

/// Disables NetworkManager Wi-Fi radio if enabled, disconnected, and traffic already uses a
/// non-Wi-Fi default route (e.g. WWAN or Ethernet), preventing idle SSID scan power drain.
fn disable_idle_wifi(conn: &Connection) -> bool {
    let Ok(reply) = conn.call_method(
        Some("org.freedesktop.NetworkManager"),
        "/org/freedesktop/NetworkManager",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.NetworkManager", "WirelessEnabled"),
    ) else {
        return false;
    };
    let wireless_enabled = reply
        .body()
        .deserialize::<OwnedValue>()
        .ok()
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);

    if !wireless_enabled {
        return false;
    }

    let mut any_wifi_connected = false;
    if let Ok(devs_reply) = conn.call_method(
        Some("org.freedesktop.NetworkManager"),
        "/org/freedesktop/NetworkManager",
        Some("org.freedesktop.NetworkManager"),
        "GetDevices",
        &(),
    ) {
        if let Ok(devs) = devs_reply.body().deserialize::<Vec<OwnedObjectPath>>() {
            for dev in devs {
                let dtype = conn
                    .call_method(
                        Some("org.freedesktop.NetworkManager"),
                        dev.as_str(),
                        Some("org.freedesktop.DBus.Properties"),
                        "Get",
                        &("org.freedesktop.NetworkManager.Device", "DeviceType"),
                    )
                    .ok()
                    .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
                    .and_then(|v| u32::try_from(v).ok());
                // NM_DEVICE_TYPE_WIFI = 2
                if dtype != Some(2) {
                    continue;
                }
                let state = conn
                    .call_method(
                        Some("org.freedesktop.NetworkManager"),
                        dev.as_str(),
                        Some("org.freedesktop.DBus.Properties"),
                        "Get",
                        &("org.freedesktop.NetworkManager.Device", "State"),
                    )
                    .ok()
                    .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
                    .and_then(|v| u32::try_from(v).ok());
                // NM_DEVICE_STATE_ACTIVATED = 100
                if state == Some(100) {
                    any_wifi_connected = true;
                    break;
                }
            }
        }
    }

    let default_iface = read_default_net_iface();
    if !should_disable_idle_wifi(
        wireless_enabled,
        any_wifi_connected,
        default_iface.as_deref(),
    ) {
        return false;
    }

    conn.call_method(
        Some("org.freedesktop.NetworkManager"),
        "/org/freedesktop/NetworkManager",
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &(
            "org.freedesktop.NetworkManager",
            "WirelessEnabled",
            Value::Bool(false),
        ),
    )
    .is_ok()
}

fn restore_wifi(conn: &Connection) {
    let _ = conn.call_method(
        Some("org.freedesktop.NetworkManager"),
        "/org/freedesktop/NetworkManager",
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &(
            "org.freedesktop.NetworkManager",
            "WirelessEnabled",
            Value::Bool(true),
        ),
    );
}

enum LedWriter {
    Sysfs(File),
    Logind(Connection),
}

impl LedWriter {
    fn set(&self, value: u32) -> Result<(), String> {
        match self {
            LedWriter::Sysfs(file) => {
                let text = value.to_string();
                file.write_at(text.as_bytes(), 0)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            LedWriter::Logind(conn) => set_led_brightness_logind(conn, value),
        }
    }
}

fn set_led_brightness_logind(conn: &Connection, value: u32) -> Result<(), String> {
    conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1/session/auto",
        Some("org.freedesktop.login1.Session"),
        "SetBrightness",
        &("leds", LID_LED_NAME, value),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn start_synced_leds(
    want_lid: bool,
    mode: LidLedMode,
    mut side_writer: Option<SideLedWriter>,
    side_color: Arc<AtomicU8>,
) -> Result<(LidLedGuard, Vec<String>, Option<String>), String> {
    let mut effective_mode = mode;
    let mut note = None;
    let mut labels = Vec::new();

    // Hardware blink via /proc/acpi/ibm/led when Blink is requested without side LED
    if want_lid && side_writer.is_none() && mode == LidLedMode::Blink {
        let dir = Path::new(LID_LED_DIR);
        let initial_brightness = fs::read_to_string(dir.join("brightness"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(255);
        if fs::write(IBM_LED_PROC, "10 blink\n").is_ok() {
            return Ok((
                LidLedGuard::HardwareBlink {
                    initial_on: initial_brightness > 0,
                },
                vec!["lid-led (hw blink)".to_string()],
                None,
            ));
        }
    }

    let lid_state = if want_lid {
        let dir = Path::new(LID_LED_DIR);
        let max_brightness = fs::read_to_string(dir.join("max_brightness"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(255);
        let initial_brightness = fs::read_to_string(dir.join("brightness"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(max_brightness);

        let writer = match OpenOptions::new().write(true).open(dir.join("brightness")) {
            Ok(file) => LedWriter::Sysfs(file),
            Err(_) => {
                if mode == LidLedMode::Breathe {
                    effective_mode = LidLedMode::Heartbeat;
                    note = Some(format!(
                        "lid-led breathe requires direct write access to {LID_LED_DIR}/brightness; using heartbeat instead"
                    ));
                }
                let conn = Connection::system()
                    .map_err(|e| format!("system D-Bus connection failed: {e}"))?;
                set_led_brightness_logind(&conn, initial_brightness)
                    .map_err(|e| format!("logind SetBrightness failed: {e}"))?;
                LedWriter::Logind(conn)
            }
        };
        labels.push(format!("lid-led ({})", effective_mode.as_str()));
        Some((writer, max_brightness, initial_brightness))
    } else {
        None
    };

    if let Some(ref mut side) = side_writer {
        // Ensure both side LED channels start cleanly off before the first synced pulse
        side.off_all();
        labels.push(format!("side-led ({})", effective_mode.as_str()));
    }

    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_bg = Arc::clone(&stop);

    let handle = thread::Builder::new()
        .name("lid-led".to_string())
        .spawn(move || {
            run_synced_led_loop(lid_state, side_writer, side_color, effective_mode, stop_bg);
        })
        .map_err(|e| format!("failed to spawn lid-led thread: {e}"))?;

    Ok((
        LidLedGuard::Thread {
            stop,
            handle: Some(handle),
        },
        labels,
        note,
    ))
}

fn is_stopped(stop: &(Mutex<bool>, Condvar)) -> bool {
    stop.0.lock().map(|g| *g).unwrap_or(true)
}

fn wait_stop(stop: &(Mutex<bool>, Condvar), dur: Duration) -> bool {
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

fn run_synced_led_loop(
    lid_state: Option<(LedWriter, u32, u32)>,
    mut side_writer: Option<SideLedWriter>,
    side_color: Arc<AtomicU8>,
    mode: LidLedMode,
    stop: Arc<(Mutex<bool>, Condvar)>,
) {
    let started = Instant::now();
    let mut current_lid_on: Option<bool> = None;

    let set_both = |on: bool,
                    cycle_idx: u64,
                    lid_on_cache: &mut Option<bool>,
                    side: &mut Option<SideLedWriter>|
     -> bool {
        let mut lid_ok = true;
        if let Some((ref writer, max_br, _)) = lid_state {
            if *lid_on_cache != Some(on) {
                let val = if on { max_br } else { 0 };
                if writer.set(val).is_ok() {
                    *lid_on_cache = Some(on);
                } else {
                    lid_ok = false;
                }
            }
        }
        if let Some(sw) = side.as_mut() {
            let base = SideLedColor::from_u8(side_color.load(Ordering::Relaxed));
            let resolved = resolve_side_led_color(base, cycle_idx);
            sw.set(resolved, on);
        }
        lid_ok
    };

    match mode {
        LidLedMode::Heartbeat => {
            while !is_stopped(&stop) {
                let elapsed = started.elapsed();
                let cycle_idx = (elapsed.as_millis() / 2000) as u64;
                let (on, wait_dur) = next_heartbeat_state(elapsed);
                if !set_both(on, cycle_idx, &mut current_lid_on, &mut side_writer) {
                    if wait_stop(&stop, Duration::from_millis(500)) {
                        break;
                    }
                    continue;
                }
                if wait_stop(&stop, wait_dur) {
                    break;
                }
            }
        }
        LidLedMode::Blink => {
            let cycle = Duration::from_millis(2000);
            while !is_stopped(&stop) {
                let elapsed = started.elapsed();
                let cycle_idx = (elapsed.as_millis() / 2000) as u64;
                let (on, wait_dur) = next_blink_state(elapsed, cycle);
                if !set_both(on, cycle_idx, &mut current_lid_on, &mut side_writer) {
                    if wait_stop(&stop, Duration::from_millis(500)) {
                        break;
                    }
                    continue;
                }
                if wait_stop(&stop, wait_dur) {
                    break;
                }
            }
        }
        LidLedMode::Breathe => {
            // Measure actual direct sysfs write speed to pick a flicker-free PWM period
            let cal_start = Instant::now();
            let mut toggles: u32 = 0;
            while cal_start.elapsed() < Duration::from_millis(250) && !is_stopped(&stop) {
                if let Some((ref writer, max_br, _)) = lid_state {
                    let _ = writer.set(if (toggles & 1) == 0 { max_br } else { 0 });
                }
                toggles += 1;
            }
            let per_toggle = cal_start.elapsed() / toggles.max(1);
            let pwm_period = (per_toggle * 12).max(Duration::from_millis(10));
            let min_pulse = (per_toggle * 2).max(Duration::from_micros(500));
            let breath_period = Duration::from_millis(2400);

            while !is_stopped(&stop) {
                let elapsed = started.elapsed();
                let cycle_idx = (elapsed.as_millis() / 2400) as u64;
                match compute_breathe_step(elapsed, breath_period, pwm_period, min_pulse) {
                    PwmStep::HoldOff(d) => {
                        if !set_both(false, cycle_idx, &mut current_lid_on, &mut side_writer) {
                            if wait_stop(&stop, Duration::from_millis(500)) {
                                break;
                            }
                            continue;
                        }
                        if wait_stop(&stop, d) {
                            break;
                        }
                    }
                    PwmStep::HoldOn(d) => {
                        if !set_both(true, cycle_idx, &mut current_lid_on, &mut side_writer) {
                            if wait_stop(&stop, Duration::from_millis(500)) {
                                break;
                            }
                            continue;
                        }
                        if wait_stop(&stop, d) {
                            break;
                        }
                    }
                    PwmStep::Pulse { on, off } => {
                        if !set_both(true, cycle_idx, &mut current_lid_on, &mut side_writer) {
                            if wait_stop(&stop, Duration::from_millis(500)) {
                                break;
                            }
                            continue;
                        }
                        thread::sleep(on);
                        if is_stopped(&stop) {
                            break;
                        }
                        if !set_both(false, cycle_idx, &mut current_lid_on, &mut side_writer) {
                            if wait_stop(&stop, Duration::from_millis(500)) {
                                break;
                            }
                            continue;
                        }
                        thread::sleep(off);
                    }
                }
            }
        }
        LidLedMode::Off => {}
    }

    // Restore original lid LED brightness and turn off side LED channels cleanly
    if let Some((ref writer, _, initial_br)) = lid_state {
        let _ = writer.set(initial_br);
    }
    if let Some(ref mut side) = side_writer {
        side.off_all();
    }
}

fn read_lid_led_on() -> Option<bool> {
    let raw = fs::read_to_string(Path::new(LID_LED_DIR).join("brightness")).ok()?;
    let val = raw.trim().parse::<u32>().ok()?;
    Some(val > 0)
}

pub fn read_default_net_iface() -> Option<String> {
    let content = fs::read_to_string("/proc/net/route").ok()?;
    parse_proc_net_route_default(&content)
}

fn read_route_iface(host: &str) -> Option<String> {
    if let Ok(out) = Command::new("ip")
        .args(["-o", "route", "get", host])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(dev) = parse_ip_route_dev(&text) {
                return Some(dev);
            }
        }
    }
    read_default_net_iface()
}

pub fn ping_once(host: &str) -> NetSample {
    let iface = read_route_iface(host);
    let Ok(out) = Command::new("ping")
        .args(["-n", "-c", "1", "-W", "3", host])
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

pub fn read_sensors() -> SensorReading {
    read_sensors_ex(true)
}

/// Reads sysfs/proc sensors, optionally skipping D-Bus power-profile lookup to avoid
/// opening a D-Bus connection every tick while the lid is closed.
pub fn read_sensors_ex(include_dbus_profile: bool) -> SensorReading {
    let (temp_c, temp_source) = read_temperature();
    let (battery_pct, battery_status, power_watts) = read_battery();
    let lid_closed = read_lid_closed();
    let (display_on, display_detail) = read_internal_display();
    let power_profile = if include_dbus_profile {
        read_power_profile()
    } else {
        None
    };
    let lid_led_on = read_lid_led_on();
    let side_led_status = read_side_led_status();
    let net_iface = read_default_net_iface();

    SensorReading {
        temp_c,
        temp_source,
        battery_pct,
        battery_status,
        power_watts,
        lid_closed,
        display_on,
        display_detail,
        power_profile,
        lid_led_on,
        side_led_status,
        net_iface,
    }
}

fn read_temperature() -> (Option<f32>, Option<String>) {
    let thermal_dir = Path::new("/sys/class/thermal");
    let Ok(entries) = fs::read_dir(thermal_dir) else {
        return (None, None);
    };

    // Discover zone types first without reading `temp`, because ACPI EC-backed zones
    // (such as `acpitz` and `TCPU`) trigger multiple ACPI EC GPE interrupts per read,
    // whereas CPU MSR zones like `x86_pkg_temp` cost zero EC transactions.
    let mut zone_paths: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("thermal_zone") {
            continue;
        }
        let path = entry.path();
        let Ok(ztype) = fs::read_to_string(path.join("type")) else {
            continue;
        };
        zone_paths.push((ztype.trim().to_string(), path));
    }

    let read_valid_temp = |path: &Path| -> Option<f32> {
        let temp_raw = fs::read_to_string(path.join("temp")).ok()?;
        let millic = temp_raw.trim().parse::<i64>().ok()?;
        if millic <= 0 || millic > 150_000 {
            return None;
        }
        Some(millic as f32 / 1000.0)
    };

    // Priority order for CPU / package sensors (zero-EC sensors first)
    let preferred = [
        "x86_pkg_temp",
        "coretemp",
        "k10temp",
        "zenpower",
        "cpu-thermal",
        "TCPU",
        "acpitz",
    ];

    for want in preferred {
        if let Some((ztype, path)) = zone_paths
            .iter()
            .find(|(t, _)| t.eq_ignore_ascii_case(want))
            && let Some(temp) = read_valid_temp(path)
        {
            return (Some(temp), Some(ztype.clone()));
        }
    }

    // Fallback: hottest valid thermal zone (ignoring dummy INT3400 Thermal)
    zone_paths
        .into_iter()
        .filter(|(t, _)| !t.eq_ignore_ascii_case("INT3400 Thermal"))
        .filter_map(|(t, p)| read_valid_temp(&p).map(|v| (t, v)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(t, v)| (Some(v), Some(t)))
        .unwrap_or((None, None))
}

fn read_battery() -> (Option<u8>, Option<String>, Option<f32>) {
    let ps_dir = Path::new("/sys/class/power_supply");
    let Ok(entries) = fs::read_dir(ps_dir) else {
        return (None, None, None);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let is_battery = fs::read_to_string(path.join("type"))
            .map(|s| s.trim().eq_ignore_ascii_case("battery"))
            .unwrap_or(false);
        if !is_battery {
            continue;
        }
        let pct = fs::read_to_string(path.join("capacity"))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok());
        let status = fs::read_to_string(path.join("status"))
            .ok()
            .map(|s| s.trim().to_string());
        let power_watts = fs::read_to_string(path.join("power_now"))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|uw| (uw.abs() / 1_000_000.0) as f32)
            .or_else(|| {
                let ua = fs::read_to_string(path.join("current_now"))
                    .ok()?
                    .trim()
                    .parse::<f64>()
                    .ok()?;
                let uv = fs::read_to_string(path.join("voltage_now"))
                    .ok()?
                    .trim()
                    .parse::<f64>()
                    .ok()?;
                Some(((ua.abs() * uv.abs()) / 1_000_000_000_000.0) as f32)
            });
        if pct.is_some() || status.is_some() {
            return (pct, status, power_watts);
        }
    }

    (None, None, None)
}

pub fn read_internal_display() -> (Option<bool>, Option<String>) {
    let mut drm_on: Option<bool> = None;
    let mut details = Vec::new();

    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Internal laptop panel connectors: eDP-* or LVDS-* or DSI-*
            if !(name_str.contains("-eDP-")
                || name_str.contains("-LVDS-")
                || name_str.contains("-DSI-"))
            {
                continue;
            }
            let path = entry.path();
            let dpms = fs::read_to_string(path.join("dpms"))
                .ok()
                .map(|s| s.trim().to_string());
            let enabled = fs::read_to_string(path.join("enabled"))
                .ok()
                .map(|s| s.trim().to_string());

            let dpms_on = dpms.as_deref().map(|s| s.eq_ignore_ascii_case("on"));
            let enabled_on = enabled
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("enabled"));

            if dpms_on.is_some() || enabled_on.is_some() {
                let is_on = dpms_on.unwrap_or(true) && enabled_on.unwrap_or(true);
                drm_on = Some(is_on);
                if let Some(d) = dpms {
                    details.push(format!("dpms={d}"));
                }
                if let Some(e) = enabled {
                    details.push(format!("panel={e}"));
                }
                break;
            }
        }
    }

    let mut bl_on: Option<bool> = None;
    if let Ok(entries) = fs::read_dir("/sys/class/backlight") {
        if let Some(entry) = entries.flatten().next() {
            let path = entry.path();
            let actual = fs::read_to_string(path.join("actual_brightness"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let max = fs::read_to_string(path.join("max_brightness"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let bl_power = fs::read_to_string(path.join("bl_power"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());

            if actual.is_some() || bl_power.is_some() {
                let powered = bl_power.map(|p| p == 0).unwrap_or(true);
                let lit = actual.map(|b| b > 0).unwrap_or(true);
                bl_on = Some(powered && lit);
                if let (Some(a), Some(m)) = (actual, max) {
                    let pct = if m > 0 { (a * 100) / m } else { 0 };
                    details.push(format!("backlight={pct}%"));
                } else if let Some(a) = actual {
                    details.push(format!("backlight={a}"));
                }
                if let Some(p) = bl_power {
                    if p != 0 {
                        details.push(format!("bl_power={p}"));
                    }
                }
            }
        }
    }

    let is_on = match (drm_on, bl_on) {
        (Some(d), Some(b)) => Some(d && b),
        (Some(d), None) => Some(d),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let detail = if details.is_empty() {
        None
    } else {
        Some(details.join(", "))
    };

    (is_on, detail)
}

fn find_lid_evdev_path() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/input").ok()?;
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("event"))
        })
        .collect();
    paths.sort();

    for entry in paths {
        let Ok(name) = fs::read_to_string(entry.join("device/name")) else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("Lid Switch")
            && let Some(ev) = entry.file_name()
        {
            return Some(Path::new("/dev/input").join(ev));
        }
    }
    None
}

fn read_lid_closed_evdev() -> Option<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::OnceLock;

    // EVIOCGSW(8): _IOC(_IOC_READ, 'E', 0x1b, 8) -> queries kernel cached switch bitmask
    // without executing ACPI _LID or triggering EC GPE interrupts.
    const EVIOCGSW_8: libc::Ioctl = 0x8008_451b_u32 as libc::Ioctl;

    static LID_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    let path = LID_PATH.get_or_init(find_lid_evdev_path).as_ref()?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let mut bits = [0u8; 8];
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGSW_8, bits.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    // SW_LID is bit 0.
    Some((bits[0] & 1) != 0)
}

pub fn read_lid_closed() -> Option<bool> {
    // Zero-EC fast path: kernel cached SW_LID bit via evdev EVIOCGSW.
    if let Some(closed) = read_lid_closed_evdev() {
        return Some(closed);
    }

    // Fallback: /proc/acpi/button/lid/*/state
    if let Ok(entries) = fs::read_dir("/proc/acpi/button/lid") {
        for entry in entries.flatten() {
            if let Ok(content) = fs::read_to_string(entry.path().join("state")) {
                let lower = content.to_ascii_lowercase();
                if lower.contains("closed") {
                    return Some(true);
                } else if lower.contains("open") {
                    return Some(false);
                }
            }
        }
    }

    // Fallback: UPower D-Bus property LidIsClosed
    let conn = Connection::system().ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.UPower"),
            "/org/freedesktop/UPower",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.UPower", "LidIsClosed"),
        )
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    bool::try_from(val).ok()
}

fn read_power_profile() -> Option<String> {
    let conn = Connection::system().ok()?;
    let candidates = [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        ),
        (
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        ),
    ];

    for (dest, path, iface) in candidates {
        if let Ok(reply) = conn.call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, "ActiveProfile"),
        ) {
            if let Ok(val) = reply.body().deserialize::<OwnedValue>() {
                if let Ok(profile) = String::try_from(val) {
                    return Some(profile);
                }
            }
        }
    }
    None
}

pub fn lock_screen() -> Result<(), String> {
    if let Ok(sconn) = Connection::session() {
        if sconn
            .call_method(
                Some("org.gnome.ScreenSaver"),
                "/org/gnome/ScreenSaver",
                Some("org.gnome.ScreenSaver"),
                "Lock",
                &(),
            )
            .is_ok()
        {
            return Ok(());
        }
    }

    // Fallback: loginctl lock-session
    let status = Command::new("loginctl")
        .arg("lock-session")
        .status()
        .map_err(|e| format!("loginctl lock-session failed: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("loginctl lock-session exited with: {status}"))
    }
}

fn is_screen_locked() -> bool {
    let Ok(sconn) = Connection::session() else {
        return false;
    };
    let Ok(reply) = sconn.call_method(
        Some("org.gnome.ScreenSaver"),
        "/org/gnome/ScreenSaver",
        Some("org.gnome.ScreenSaver"),
        "GetActive",
        &(),
    ) else {
        return false;
    };
    reply.body().deserialize::<bool>().unwrap_or(false)
}

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

/// Dismisses GNOME's lock-screen clock curtain when the lid opens so the password
/// and fingerprint prompt are immediately active without an extra keypress.
/// Uses a temporary `/dev/uinput` keyboard to tap `KEY_LEFTCTRL` only while
/// `org.gnome.ScreenSaver.GetActive` is true. Silently skipped if `/dev/uinput`
/// is not writable.
pub fn wake_unlock_prompt() -> Result<(), String> {
    if !is_screen_locked() {
        return Ok(());
    }

    let mut file = match OpenOptions::new().write(true).open("/dev/uinput") {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };

    const UI_SET_EVBIT: libc::Ioctl = 0x4004_5564_u32 as libc::Ioctl;
    const UI_SET_KEYBIT: libc::Ioctl = 0x4004_5565_u32 as libc::Ioctl;
    const UI_DEV_SETUP: libc::Ioctl = 0x405c_5503_u32 as libc::Ioctl;
    const UI_DEV_CREATE: libc::Ioctl = 0x0000_5501_u32 as libc::Ioctl;
    const UI_DEV_DESTROY: libc::Ioctl = 0x0000_5502_u32 as libc::Ioctl;

    const EV_SYN: u16 = 0;
    const EV_KEY: u16 = 1;
    const SYN_REPORT: u16 = 0;
    const KEY_LEFTCTRL: u16 = 29;

    let fd = file.as_raw_fd();

    let mut name = [0u8; 80];
    let label = b"agentleman-wake";
    name[..label.len()].copy_from_slice(label);
    let setup = UinputSetup {
        id: InputId {
            bustype: 0x03, // BUS_USB
            vendor: 0x1234,
            product: 0x5678,
            version: 1,
        },
        name,
        ff_effects_max: 0,
    };

    unsafe {
        if libc::ioctl(fd, UI_SET_EVBIT, EV_KEY as libc::c_int) < 0 {
            return Err("uinput UI_SET_EVBIT failed".to_string());
        }
        if libc::ioctl(fd, UI_SET_KEYBIT, KEY_LEFTCTRL as libc::c_int) < 0 {
            return Err("uinput UI_SET_KEYBIT failed".to_string());
        }
        if libc::ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) < 0 {
            return Err("uinput UI_DEV_SETUP failed".to_string());
        }
        if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
            return Err("uinput UI_DEV_CREATE failed".to_string());
        }
    }

    let send_ev = |f: &mut File, type_: u16, code: u16, value: i32| {
        let ev = InputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const InputEvent) as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        let _ = f.write_all(bytes);
    };

    let tap_ctrl = |f: &mut File| {
        send_ev(f, EV_KEY, KEY_LEFTCTRL, 1);
        send_ev(f, EV_SYN, SYN_REPORT, 0);
        thread::sleep(Duration::from_millis(20));
        send_ev(f, EV_KEY, KEY_LEFTCTRL, 0);
        send_ev(f, EV_SYN, SYN_REPORT, 0);
    };

    // Wait briefly for libinput/Mutter to register the virtual device and the panel to wake up
    let wait_start = Instant::now();
    thread::sleep(Duration::from_millis(80));
    while wait_start.elapsed() < Duration::from_millis(900) {
        if read_internal_display().0 == Some(true) {
            thread::sleep(Duration::from_millis(50));
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    // Tap 1: wake lightbox / lift clock curtain; Tap 2: lift curtain if tap 1 only woke lightbox.
    // GNOME ignores KEY_LEFTCTRL when the unlock prompt is already open.
    if is_screen_locked() {
        tap_ctrl(&mut file);
        thread::sleep(Duration::from_millis(150));
        if is_screen_locked() {
            tap_ctrl(&mut file);
        }
    }

    thread::sleep(Duration::from_millis(40));
    unsafe {
        let _ = libc::ioctl(fd, UI_DEV_DESTROY);
    }

    Ok(())
}

fn get_default_sink_volume() -> Option<(f32, bool)> {
    let out = Command::new("wpctl")
        .env("LC_ALL", "C")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_wpctl_volume(&String::from_utf8_lossy(&out.stdout))
}

fn set_default_sink_volume(vol: f32) {
    let arg = format!("{vol:.2}");
    let _ = Command::new("wpctl")
        .env("LC_ALL", "C")
        .args(["set-volume", "@DEFAULT_AUDIO_SINK@", &arg])
        .status();
}

fn set_default_sink_mute(muted: bool) {
    let _ = Command::new("wpctl")
        .env("LC_ALL", "C")
        .args([
            "set-mute",
            "@DEFAULT_AUDIO_SINK@",
            if muted { "1" } else { "0" },
        ])
        .status();
}

fn list_unmuted_sinks() -> Option<Vec<String>> {
    let out = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "sinks"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_unmuted_sinks(&String::from_utf8_lossy(&out.stdout)))
}

fn set_sink_mute(sink_name: &str, muted: bool) -> bool {
    Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["set-sink-mute", sink_name, if muted { "1" } else { "0" }])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn mute_all_unmuted_sinks(
    unmuted_sinks: Option<Vec<String>>,
    orig_default_muted: Option<bool>,
) -> ClosedMuteSnapshot {
    if let Some(sinks) = unmuted_sinks {
        let mut actually_muted = Vec::new();
        for name in sinks {
            if set_sink_mute(&name, true) {
                actually_muted.push(name);
            }
        }
        set_default_sink_mute(true);
        ClosedMuteSnapshot::Sinks(actually_muted)
    } else {
        set_default_sink_mute(true);
        ClosedMuteSnapshot::DefaultSink {
            was_unmuted: orig_default_muted == Some(false),
        }
    }
}

fn restore_closed_mute_snapshot(snapshot: ClosedMuteSnapshot) {
    match snapshot {
        ClosedMuteSnapshot::Sinks(sinks) => {
            for name in sinks {
                let _ = set_sink_mute(&name, false);
            }
        }
        ClosedMuteSnapshot::DefaultSink { was_unmuted } => {
            if was_unmuted {
                set_default_sink_mute(false);
            }
        }
    }
}

/// Finds all MPRIS media players on the session bus whose PlaybackStatus is "Playing".
fn list_playing_mpris_players() -> Vec<String> {
    let Ok(sconn) = Connection::session() else {
        return Vec::new();
    };
    let Ok(reply) = sconn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListNames",
        &(),
    ) else {
        return Vec::new();
    };
    let Ok(names) = reply.body().deserialize::<Vec<String>>() else {
        return Vec::new();
    };

    let mut playing = Vec::new();
    for name in names {
        if !name.starts_with("org.mpris.MediaPlayer2.") {
            continue;
        }
        let status = sconn
            .call_method(
                Some(name.as_str()),
                "/org/mpris/MediaPlayer2",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.mpris.MediaPlayer2.Player", "PlaybackStatus"),
            )
            .ok()
            .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
            .and_then(|v| String::try_from(v).ok());
        if status.as_deref() == Some("Playing") {
            playing.push(name);
        }
    }
    playing
}

fn pause_mpris_players(players: &[String]) {
    let Ok(sconn) = Connection::session() else {
        return;
    };
    for name in players {
        let _ = sconn.call_method(
            Some(name.as_str()),
            "/org/mpris/MediaPlayer2",
            Some("org.mpris.MediaPlayer2.Player"),
            "Pause",
            &(),
        );
    }
}

fn mute_unmuted_sink_inputs(muted_inputs: &mut Vec<String>) {
    if let Ok(list) = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "sink-inputs"])
        .output()
        && list.status.success()
    {
        let ids = parse_unmuted_sink_inputs(&String::from_utf8_lossy(&list.stdout));
        for id in ids {
            if muted_inputs.contains(&id) {
                continue;
            }
            if Command::new("pactl")
                .env("LC_ALL", "C")
                .args(["set-sink-input-mute", &id, "1"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
            {
                muted_inputs.push(id);
            }
        }
    }
}

fn unmute_sink_inputs(muted_inputs: &[String]) {
    for id in muted_inputs {
        let _ = Command::new("pactl")
            .env("LC_ALL", "C")
            .args(["set-sink-input-mute", id, "0"])
            .status();
    }
}

struct SinkRestoreGuard {
    orig_vol: f32,
    orig_muted: bool,
    muted_inputs: Vec<String>,
}

impl SinkRestoreGuard {
    fn mute_other_inputs(&mut self) {
        mute_unmuted_sink_inputs(&mut self.muted_inputs);
    }
}

impl Drop for SinkRestoreGuard {
    fn drop(&mut self) {
        // Restore sink mute and volume FIRST so other streams cannot leak
        set_default_sink_mute(self.orig_muted);
        set_default_sink_volume(self.orig_vol);
        unmute_sink_inputs(&self.muted_inputs);
    }
}

fn play_pcm_raw(pcm: &[u8], stream_volume: &str) {
    let players: &[(&str, &[&str])] = &[
        (
            "pw-play",
            &[
                "--rate",
                "44100",
                "--channels",
                "1",
                "--format",
                "s16",
                "--volume",
                stream_volume,
                "-",
            ],
        ),
        (
            "paplay",
            &["--raw", "--rate=44100", "--format=s16le", "--channels=1"],
        ),
        (
            "aplay",
            &[
                "-q", "-t", "raw", "-f", "S16_LE", "-r", "44100", "-c", "1", "-",
            ],
        ),
    ];

    for &(bin, args) in players {
        let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(pcm);
        }
        if let Ok(status) = child.wait() {
            if status.success() {
                return;
            }
        }
    }
}

struct AudioLockState {
    active_mute: Option<(u64, ClosedMuteSnapshot)>,
}

static NEXT_MUTE_ID: AtomicU64 = AtomicU64::new(1);

fn audio_lock() -> &'static Mutex<AudioLockState> {
    static LOCK: OnceLock<Mutex<AudioLockState>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(AudioLockState { active_mute: None }))
}

/// Owns a closed-lid audio mute hold; releasing or dropping it restores the
/// exact pre-close mute state of every sink once any in-flight chime completes.
pub struct ClosedMuteHold {
    id: u64,
    active: Arc<AtomicBool>,
}

impl ClosedMuteHold {
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if !self.active.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut state = audio_lock().lock().unwrap_or_else(|e| e.into_inner());
        if state
            .active_mute
            .as_ref()
            .is_some_and(|(held_id, _)| *held_id == self.id)
            && let Some((_, snapshot)) = state.active_mute.take()
        {
            restore_closed_mute_snapshot(snapshot);
        }
    }
}

impl Drop for ClosedMuteHold {
    fn drop(&mut self) {
        self.release_inner();
    }
}

fn acquire_closed_mute_now() -> ClosedMuteHold {
    let id = NEXT_MUTE_ID.fetch_add(1, Ordering::Relaxed);
    let mut state = audio_lock().lock().unwrap_or_else(|e| e.into_inner());
    if state.active_mute.is_none() {
        let unmuted_sinks = list_unmuted_sinks();
        let orig_default_muted = get_default_sink_volume().map(|(_, m)| m);
        let snapshot = mute_all_unmuted_sinks(unmuted_sinks, orig_default_muted);
        state.active_mute = Some((id, snapshot));
    }
    ClosedMuteHold {
        id,
        active: Arc::new(AtomicBool::new(true)),
    }
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret == 0 {
        return true;
    }
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM)
    )
}

fn stable_agents_path_from(exe: Option<PathBuf>) -> PathBuf {
    if let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty()) {
        let local = PathBuf::from(home)
            .join(".local")
            .join("bin")
            .join("agents");
        if local.is_file() {
            return local;
        }
    }
    if let Some(path) = exe
        && !path.to_string_lossy().ends_with(" (deleted)")
        && path.file_name().and_then(|s| s.to_str()) == Some("agents")
    {
        return path;
    }
    PathBuf::from("agents")
}

fn inspect_agents_codex_parent(
    child_ppid: u32,
    child_pane: Option<u64>,
) -> Option<(u32, Option<u64>, Option<PathBuf>, PathBuf)> {
    if child_ppid <= 1 {
        return None;
    }
    let proc_dir = format!("/proc/{child_ppid}");
    let stat = fs::read_to_string(format!("{proc_dir}/stat")).ok()?;
    let (_, pgrp, tty_nr, tpgid) = parse_proc_stat_ids(&stat)?;
    if tty_nr == 0 {
        return None;
    }
    let comm = fs::read_to_string(format!("{proc_dir}/comm")).unwrap_or_default();
    let cmdline = fs::read(format!("{proc_dir}/cmdline")).ok()?;
    let args = parse_proc_cmdline(&cmdline);
    if !is_agents_codex_proxy(&comm, &args) {
        return None;
    }
    let env_bytes = fs::read(format!("{proc_dir}/environ")).unwrap_or_default();
    let parent_pane =
        lookup_proc_environ(&env_bytes, "PYTTY_PANE").and_then(|s| s.trim().parse::<u64>().ok());
    if child_pane.is_some() && parent_pane.is_some() && child_pane != parent_pane {
        return None;
    }
    let parent_socket = lookup_proc_environ(&env_bytes, "PYTTY_SOCKET")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let exe = fs::read_link(format!("{proc_dir}/exe")).ok();
    Some((
        pytty_restore_owner_pid(child_ppid, Some(pgrp), Some(tpgid)),
        parent_pane.or(child_pane),
        parent_socket,
        stable_agents_path_from(exe),
    ))
}

/// Walks Linux `/proc` ancestors starting from our parent PID to find the hosting agent CLI
/// process (`agy`, `claude`, or `codex`), inspect its argv/TTY/environ, and detect whether it is
/// nested inside another agent CLI process.
pub fn inspect_hook_host_process() -> HookHostProcess {
    if let Some(host) = inspect_koppi_host() {
        return host;
    }
    let ppid = unsafe { libc::getppid() as u32 };
    inspect_hook_host_process_from(ppid)
}

/// The koppi that this hook runs for, see `parse_koppi_host`.
pub fn inspect_koppi_host() -> Option<HookHostProcess> {
    let var = |name: &str| std::env::var(name).ok();
    let (pid, name, args) = crate::bookkeeping::parse_koppi_host(
        var("AGENTLEMAN_KOPPI_PID").as_deref(),
        var("AGENTLEMAN_KOPPI_ARGS").as_deref(),
    )?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, pgrp, tty_nr, tpgid) = parse_proc_stat_ids(&stat)?;
    let agents_proxy = crate::bookkeeping::unwrap_agents_codex_args(&args)
        .map(|(agents, _)| PathBuf::from(agents));
    // The restore command puts `agents` in front again.
    let args = if agents_proxy.is_some() {
        args[1..].to_vec()
    } else {
        args
    };
    Some(HookHostProcess {
        pid: Some(pid),
        pgrp: Some(pgrp),
        tpgid: Some(tpgid),
        name: Some(name),
        args,
        has_tty: Some(tty_nr != 0),
        agents_proxy,
        ..HookHostProcess::default()
    })
}

/// Same as [`inspect_hook_host_process`], starting the `/proc` ancestor walk at `start_pid`.
pub fn inspect_hook_host_process_from(start_pid: u32) -> HookHostProcess {
    let mut host = HookHostProcess::default();
    let mut saw_non_agent_above_host = false;
    let mut pid = start_pid;

    for _ in 0..32 {
        if pid <= 1 {
            break;
        }
        let proc_dir = format!("/proc/{pid}");
        let Ok(stat) = fs::read_to_string(format!("{proc_dir}/stat")) else {
            break;
        };
        let Some((ppid, pgrp, tty_nr, tpgid)) = parse_proc_stat_ids(&stat) else {
            break;
        };
        let comm = fs::read_to_string(format!("{proc_dir}/comm")).unwrap_or_default();
        let args = fs::read(format!("{proc_dir}/cmdline"))
            .map(|b| parse_proc_cmdline(&b))
            .unwrap_or_default();

        if let Some(agent_name) = classify_agent_cli_process(&comm, &args) {
            if host.pid.is_none() {
                let environ = fs::read(format!("{proc_dir}/environ")).unwrap_or_default();
                host.pid = Some(pid);
                host.pgrp = Some(pgrp);
                host.tpgid = Some(tpgid);
                host.name = Some(agent_name.to_string());
                host.args = args;
                host.pytty_pane = lookup_proc_environ(&environ, "PYTTY_PANE")
                    .and_then(|s| s.trim().parse::<u64>().ok());
                host.pytty_socket = lookup_proc_environ(&environ, "PYTTY_SOCKET")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                host.has_tty = Some(tty_nr != 0);
                host.is_without_koppi = crate::bookkeeping::NO_KOPPI_ENV
                    .iter()
                    .any(|name| parse_env_truthy(lookup_proc_environ(&environ, name)));
                host.host_nested_delegate_env =
                    parse_env_truthy(lookup_proc_environ(&environ, "AGY_NESTED_DELEGATE"));
                host.host_ignore_env =
                    parse_env_truthy(lookup_proc_environ(&environ, "AGENTLEMAN_IGNORE"))
                        || parse_env_truthy(lookup_proc_environ(&environ, "AGENTLEMAN_DISABLE"));
                host.host_force_env =
                    parse_env_truthy(lookup_proc_environ(&environ, "AGENTLEMAN_FORCE"))
                        || parse_env_truthy(lookup_proc_environ(&environ, "AGENTLEMAN_TRACK"));
            } else if saw_non_agent_above_host || host.name.as_deref() != Some(agent_name) {
                // Only count as nested if a non-agent process (e.g. bash/tool runner) sits in
                // between or it is a different agent binary; direct same-name shims/wrappers
                // (e.g. Volta/asdf/mise) are treated as part of the same host.
                host.has_agent_ancestor = true;
                break;
            }
        } else if host.pid.is_some() {
            if !saw_non_agent_above_host
                && host.name.as_deref() == Some("codex")
                && host.agents_proxy.is_none()
                && let Some((owner_pid, proxy_pane, proxy_socket, agents_path)) =
                    inspect_agents_codex_parent(pid, host.pytty_pane)
            {
                host.outer_owner_pid = Some(owner_pid);
                host.agents_proxy = Some(agents_path);
                if host.pytty_pane.is_none() {
                    host.pytty_pane = proxy_pane;
                }
                if host.pytty_socket.is_none() {
                    host.pytty_socket = proxy_socket;
                }
            }
            saw_non_agent_above_host = true;
        }

        if ppid == pid {
            break;
        }
        pid = ppid;
    }

    host
}

/// Inspects interactive `codex` TUI processes matching `target_cwd` and returns their
/// unique PyTTY pane, owning PID, argv, socket, and ignore state.
pub fn inspect_codex_tui_for_cwd(target_cwd: &str) -> CodexTuiMatch {
    let target_path = Path::new(target_cwd.trim());
    if target_path.as_os_str().is_empty() {
        return CodexTuiMatch::default();
    }
    let target_canon = fs::canonicalize(target_path).unwrap_or_else(|_| target_path.to_path_buf());
    let Ok(entries) = fs::read_dir("/proc") else {
        return CodexTuiMatch::default();
    };

    struct Candidate {
        pid: u32,
        pane: Option<u64>,
        socket: Option<PathBuf>,
        owner_pid: u32,
        args: Vec<String>,
        agents_proxy: Option<PathBuf>,
    }

    let mut candidates = Vec::new();
    let mut ignored_flags = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let proc_dir = entry.path();
        let Ok(comm) = fs::read_to_string(proc_dir.join("comm")) else {
            continue;
        };
        if !matches!(comm.trim(), "codex" | "node" | "nodejs" | "bun" | "deno") {
            continue;
        }
        let Ok(stat) = fs::read_to_string(proc_dir.join("stat")) else {
            continue;
        };
        let Some((ppid, pgrp, tty_nr, tpgid)) = parse_proc_stat_ids(&stat) else {
            continue;
        };
        if tty_nr == 0 {
            continue;
        }
        let Ok(cmdline_bytes) = fs::read(proc_dir.join("cmdline")) else {
            continue;
        };
        let args = parse_proc_cmdline(&cmdline_bytes);
        if classify_agent_cli_process(&comm, &args) != Some("codex") {
            continue;
        }
        if is_codex_app_server_args(&args)
            || is_non_interactive_agent_args_for(Some("codex"), &args)
        {
            continue;
        }
        let proc_cwd = fs::read_link(proc_dir.join("cwd")).ok();
        let Some(eff_cwd) = codex_effective_cwd(&args, proc_cwd.as_deref()) else {
            continue;
        };
        let eff_canon = fs::canonicalize(&eff_cwd).unwrap_or(eff_cwd);
        if eff_canon != target_canon {
            continue;
        }
        let env_bytes = fs::read(proc_dir.join("environ")).unwrap_or_default();
        let mut pane = lookup_proc_environ(&env_bytes, "PYTTY_PANE")
            .and_then(|s| s.trim().parse::<u64>().ok());
        let mut socket = lookup_proc_environ(&env_bytes, "PYTTY_SOCKET")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let ignored = parse_env_truthy(lookup_proc_environ(&env_bytes, "AGENTLEMAN_IGNORE"))
            || parse_env_truthy(lookup_proc_environ(&env_bytes, "AGENTLEMAN_DISABLE"));
        let mut owner_pid = pytty_restore_owner_pid(pid, Some(pgrp), Some(tpgid));
        let mut agents_proxy = None;
        if let Some((outer_owner, resolved_pane, parent_socket, agents_path)) =
            inspect_agents_codex_parent(ppid, pane)
        {
            pane = resolved_pane;
            if socket.is_none() {
                socket = parent_socket;
            }
            owner_pid = outer_owner;
            agents_proxy = Some(agents_path);
        }
        candidates.push(Candidate {
            pid,
            pane,
            socket,
            owner_pid,
            args,
            agents_proxy,
        });
        ignored_flags.push(ignored);
    }

    let all_ignored = !ignored_flags.is_empty() && ignored_flags.iter().all(|&v| v);
    let pane_candidates: Vec<Option<u64>> = candidates.iter().map(|c| c.pane).collect();
    let unique_pane = select_unique_pytty_pane(&pane_candidates);
    let matched = unique_pane.and_then(|_| (candidates.len() == 1).then(|| candidates.remove(0)));
    match matched {
        Some(c) => CodexTuiMatch {
            pytty_pane: unique_pane,
            pytty_socket: c.socket,
            pid: Some(c.pid),
            owner_pid: Some(c.owner_pid),
            args: c.args,
            all_ignored,
            agents_proxy: c.agents_proxy,
        },
        None => CodexTuiMatch {
            pytty_pane: unique_pane,
            all_ignored,
            ..CodexTuiMatch::default()
        },
    }
}

/// Lets `agents auto-title` (if installed) follow the topic of an interactive Codex session.
/// `claude` and `agy` start it from a hook of their own. Codex runs a hook only after the user
/// has trusted it, and a turn that ends is seen in the rollout file without one.
pub fn start_codex_auto_title(
    id: String,
    cwd: Option<String>,
    rollout: PathBuf,
) -> Option<JoinHandle<()>> {
    let agents = env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".local/bin/agents"))
        .filter(|path| path.is_file())?;
    thread::Builder::new()
        .name("codex-title".to_string())
        .spawn(move || {
            // Files of sessions on other computers arrive here too when they are synced.
            if !is_open_in_codex(&rollout) {
                return;
            }
            let tui = cwd
                .as_deref()
                .map(inspect_codex_tui_for_cwd)
                .unwrap_or_default();
            if tui.all_ignored {
                return;
            }
            let mut cmd = Command::new(agents);
            cmd.args(["auto-title", "hook", "--source", "codex"]);
            if let Some(pid) = tui.pid {
                cmd.args(["--host-pid", &pid.to_string()]);
            }
            if let Some(pane) = tui.pytty_pane {
                cmd.env("PYTTY_PANE", pane.to_string());
            }
            if let Some(socket) = tui.pytty_socket {
                cmd.env("PYTTY_SOCKET", socket);
            }
            let payload = serde_json::json!({
                "session_id": id,
                "transcript_path": rollout.to_string_lossy(),
                "cwd": cwd,
            });
            let Ok(mut child) = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(payload.to_string().as_bytes());
            }
            // It only starts a worker of its own and ends at once.
            let _ = child.wait();
        })
        .ok()
}

/// Whether a Codex process of this computer has the rollout file open.
fn is_open_in_codex(rollout: &Path) -> bool {
    let Ok(target) = fs::canonicalize(rollout) else {
        return false;
    };
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let dir = entry.path();
        fs::read_to_string(dir.join("comm")).is_ok_and(|comm| comm.starts_with("codex"))
            && fs::read_dir(dir.join("fd")).is_ok_and(|fds| {
                fds.flatten()
                    .any(|fd| fs::read_link(fd.path()).is_ok_and(|link| link == target))
            })
    })
}

struct InotifyFd(libc::c_int);

impl Drop for InotifyFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[derive(Default)]
struct RolloutFileState {
    offset: u64,
    parser: CodexRolloutParser,
}

struct CodexRolloutWatcher {
    fd: InotifyFd,
    codex_home: PathBuf,
    sessions_dir: PathBuf,
    wd_to_dir: HashMap<libc::c_int, PathBuf>,
    dir_to_wd: HashMap<PathBuf, libc::c_int>,
    files: HashMap<PathBuf, RolloutFileState>,
}

impl CodexRolloutWatcher {
    fn watch_dir(&mut self, dir: &Path, mask: u32) {
        if self.dir_to_wd.contains_key(dir) {
            return;
        }
        let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
            return;
        };
        let wd = unsafe { libc::inotify_add_watch(self.fd.0, cpath.as_ptr(), mask) };
        if wd >= 0 {
            self.wd_to_dir.insert(wd, dir.to_path_buf());
            self.dir_to_wd.insert(dir.to_path_buf(), wd);
        }
    }

    fn prime_existing_file(&mut self, path: &Path) {
        if self.files.contains_key(path) {
            return;
        }
        let Ok(file) = File::open(path) else {
            return;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut reader = BufReader::new(file);
        let mut first_line = Vec::new();
        let _ = reader.read_until(b'\n', &mut first_line);
        let mut parser = CodexRolloutParser::default();
        if first_line.last() == Some(&b'\n') {
            let line = String::from_utf8_lossy(&first_line);
            let _ = parser.feed_line(&line);
        }
        self.files.insert(
            path.to_path_buf(),
            RolloutFileState {
                offset: len,
                parser,
            },
        );
    }

    fn process_file_updates(&mut self, path: &Path, tx: &Sender<IpcRequest>) {
        let Ok(mut file) = File::open(path) else {
            return;
        };
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if self.files.len() > 512 && !self.files.contains_key(path) {
            let watched = &self.dir_to_wd;
            self.files
                .retain(|p, _| p.parent().is_some_and(|d| watched.contains_key(d)));
        }
        let state = self.files.entry(path.to_path_buf()).or_default();
        if file_len < state.offset {
            state.offset = 0;
            state.parser = CodexRolloutParser::default();
        }
        if file_len == state.offset {
            return;
        }
        if file.seek(SeekFrom::Start(state.offset)).is_err() {
            return;
        }

        let mut reader = BufReader::new(file);
        let mut raw_line = Vec::new();
        // A file can come with many turns at once; one title is enough.
        let mut done = None;
        loop {
            raw_line.clear();
            let Ok(n) = reader.read_until(b'\n', &mut raw_line) else {
                break;
            };
            if n == 0 || raw_line.last() != Some(&b'\n') {
                // EOF or partial write without newline; keep offset unchanged until complete.
                break;
            }
            state.offset += n as u64;
            if n > 512 * 1024 {
                continue;
            }
            let line = String::from_utf8_lossy(&raw_line);
            if let Some(ev) = state.parser.feed_line(&line) {
                match ev {
                    CodexRolloutEvent::Start { id, label, cwd } => {
                        let _ = tx.send(IpcRequest::RolloutStart {
                            id,
                            label,
                            source: "codex".to_string(),
                            cwd,
                        });
                    }
                    CodexRolloutEvent::StopIfActive { id, label, outcome } => {
                        if outcome == AgentOutcome::Done {
                            done = Some(id.clone());
                        }
                        let _ = tx.send(IpcRequest::RolloutStopIfActive {
                            id,
                            label,
                            source: "codex".to_string(),
                            outcome,
                        });
                    }
                }
            }
        }
        if let Some(id) = done {
            let cwd = state.parser.meta.as_ref().and_then(|m| m.cwd.clone());
            let _ = start_codex_auto_title(id, cwd, path.to_path_buf());
        }
    }

    fn scan_sessions_tree(&mut self, prime_only: bool, tx: &Sender<IpcRequest>) {
        const DIR_MASK: u32 = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ONLYDIR;
        const LEAF_MASK: u32 =
            libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_MODIFY | libc::IN_ONLYDIR;

        self.watch_dir(&self.codex_home.clone(), DIR_MASK);
        if !self.sessions_dir.is_dir() {
            return;
        }
        self.watch_dir(&self.sessions_dir.clone(), DIR_MASK);

        let mut day_dirs = Vec::new();
        let Ok(years) = fs::read_dir(&self.sessions_dir) else {
            return;
        };
        for year_entry in years.flatten() {
            let year_path = year_entry.path();
            if !year_path.is_dir() {
                continue;
            }
            self.watch_dir(&year_path, DIR_MASK);
            let Ok(months) = fs::read_dir(&year_path) else {
                continue;
            };
            for month_entry in months.flatten() {
                let month_path = month_entry.path();
                if !month_path.is_dir() {
                    continue;
                }
                self.watch_dir(&month_path, DIR_MASK);
                let Ok(days) = fs::read_dir(&month_path) else {
                    continue;
                };
                for day_entry in days.flatten() {
                    let day_path = day_entry.path();
                    if day_path.is_dir() {
                        day_dirs.push(day_path);
                    }
                }
            }
        }

        // Keep newest 64 day directories watched so inotify watch counts stay bounded.
        day_dirs.sort();
        for day_path in day_dirs.into_iter().rev().take(64) {
            self.watch_dir(&day_path, LEAF_MASK);
            let Ok(entries) = fs::read_dir(&day_path) else {
                continue;
            };
            for f in entries.flatten() {
                let fpath = f.path();
                if fpath.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    if prime_only {
                        self.prime_existing_file(&fpath);
                    } else {
                        self.process_file_updates(&fpath, tx);
                    }
                }
            }
        }
    }

    fn handle_new_subdir(&mut self, dir: &Path, tx: &Sender<IpcRequest>) {
        let Ok(rel) = dir.strip_prefix(&self.codex_home) else {
            return;
        };
        let depth = rel.components().count();
        if depth == 0 || depth > 4 {
            return;
        }
        if depth == 1 && dir != self.sessions_dir {
            return;
        }
        if depth > 1 && !dir.starts_with(&self.sessions_dir) {
            return;
        }

        let mask = if depth == 4 {
            libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_MODIFY | libc::IN_ONLYDIR
        } else {
            libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ONLYDIR
        };
        self.watch_dir(dir, mask);

        // Catch any children created in the race window between mkdir and inotify_add_watch.
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                self.handle_new_subdir(&p, tx);
            } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                self.process_file_updates(&p, tx);
            }
        }
    }
}

/// Starts a lightweight Linux `inotify` watcher on `$CODEX_HOME/sessions/` so `agentleman daemon`
/// arms wake protection immediately on Codex `task_started` (~20ms after Enter) rather than
/// losing the race against lid-close while Codex initializes Turn 1 before `UserPromptSubmit`.
pub fn start_codex_rollout_watcher(
    tx: Sender<IpcRequest>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    let codex_home = env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".codex"))
        })?;
    if !codex_home.is_dir() {
        return None;
    }

    let raw_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw_fd < 0 {
        return None;
    }
    let fd = InotifyFd(raw_fd);
    let sessions_dir = codex_home.join("sessions");

    thread::Builder::new()
        .name("codex-rollout".to_string())
        .spawn(move || {
            let mut watcher = CodexRolloutWatcher {
                fd,
                codex_home,
                sessions_dir,
                wd_to_dir: HashMap::new(),
                dir_to_wd: HashMap::new(),
                files: HashMap::new(),
            };
            watcher.scan_sessions_tree(true, &tx);

            let mut buf = [0u8; 16 * 1024];
            let ev_size = std::mem::size_of::<libc::inotify_event>();

            while !stop.load(Ordering::SeqCst) {
                let mut pfd = libc::pollfd {
                    fd: watcher.fd.0,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ret = unsafe { libc::poll(&mut pfd, 1, 500) };
                if ret <= 0 || (pfd.revents & libc::POLLIN) == 0 {
                    continue;
                }

                loop {
                    let n = unsafe {
                        libc::read(
                            watcher.fd.0,
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    let total = n as usize;
                    let mut pos = 0usize;
                    while pos + ev_size <= total {
                        let ev = unsafe {
                            std::ptr::read_unaligned(
                                buf.as_ptr().add(pos) as *const libc::inotify_event
                            )
                        };
                        let name_len = ev.len as usize;
                        let name_start = pos + ev_size;
                        let next_pos = name_start.saturating_add(name_len);
                        if next_pos > total {
                            break;
                        }
                        pos = next_pos;

                        if (ev.mask & libc::IN_Q_OVERFLOW) != 0 {
                            watcher.scan_sessions_tree(false, &tx);
                            continue;
                        }
                        if (ev.mask & libc::IN_IGNORED) != 0 {
                            if let Some(removed) = watcher.wd_to_dir.remove(&ev.wd) {
                                watcher.dir_to_wd.remove(&removed);
                            }
                            continue;
                        }

                        let name_bytes = &buf[name_start..name_start + name_len];
                        let nul = name_bytes
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(name_bytes.len());
                        if nul == 0 {
                            continue;
                        }
                        let Ok(name_str) = std::str::from_utf8(&name_bytes[..nul]) else {
                            continue;
                        };
                        let Some(parent_dir) = watcher.wd_to_dir.get(&ev.wd).cloned() else {
                            continue;
                        };
                        let full_path = parent_dir.join(name_str);

                        if (ev.mask & libc::IN_ISDIR) != 0 {
                            watcher.handle_new_subdir(&full_path, &tx);
                        } else if name_str.ends_with(".jsonl")
                            && parent_dir.starts_with(&watcher.sessions_dir)
                        {
                            watcher.process_file_updates(&full_path, &tx);
                        }
                    }
                }
            }
        })
        .ok()
}

/// Handles audio cleanly on lid close:
/// 1. If any MPRIS player (Spotify, browser, etc.) is playing and `pause_media` is true:
///    smoothly fades out (~450ms) and pauses all playing players permanently (so playback
///    does NOT auto-resume when the lid reopens).
/// 2. If `play_chime` is true: plays a quiet `LidClose` chime even if the sink was muted
///    or at 0%, while keeping all other audio streams muted so nothing leaks or spikes.
/// 3. If `mute_target` is `Some((id, active))` and the lid is still closed, mutes all
///    previously unmuted sinks (recording `id` + snapshot under `audio_lock`) before
///    restoring volume so no calls or app notifications leak while the lid is closed.
fn run_lid_close_audio(
    pause_media: bool,
    play_chime: bool,
    mute_target: Option<(u64, Arc<AtomicBool>)>,
) {
    let mut state = audio_lock().lock().unwrap_or_else(|e| e.into_inner());
    let is_still_closed = || {
        mute_target
            .as_ref()
            .is_none_or(|(_, a)| a.load(Ordering::SeqCst))
    };
    if !is_still_closed() {
        return;
    }

    let unmuted_sinks = if mute_target.is_some() && state.active_mute.is_none() {
        list_unmuted_sinks()
    } else {
        None
    };

    let playing = if pause_media {
        list_playing_mpris_players()
    } else {
        Vec::new()
    };

    let orig_sink = get_default_sink_volume();

    if !playing.is_empty() {
        // Smooth fade-out if audio is currently audible
        if let Some((orig_vol, orig_muted)) = orig_sink
            && !orig_muted
            && orig_vol > 0.01
        {
            for step_vol in compute_fade_volumes(orig_vol, 15) {
                if !is_still_closed() {
                    break;
                }
                set_default_sink_volume(step_vol);
                thread::sleep(Duration::from_millis(30));
            }
        }
        if is_still_closed() {
            pause_mpris_players(&playing);
        }
    }

    let mut muted_inputs = Vec::new();
    if play_chime && is_still_closed() {
        let target_vol = 0.22_f32;
        if orig_sink.is_some() {
            // Always isolate other streams before adjusting sink volume/mute so nothing spikes
            mute_unmuted_sink_inputs(&mut muted_inputs);
            set_default_sink_volume(target_vol);
            set_default_sink_mute(false);
            thread::sleep(Duration::from_millis(45));
        }

        let pcm = generate_sound_pcm(44_100, SoundKind::LidClose);
        play_pcm_raw(&pcm, "0.75");

        if orig_sink.is_some() {
            // Let PipeWire drain the chime tail before muting/restoring volume
            thread::sleep(Duration::from_millis(60));
        }
    }

    let still_closed = is_still_closed();
    let orig_muted = orig_sink.map(|(_, m)| m).unwrap_or(false);
    let should_be_muted =
        plan_lid_close_audio_mute(orig_muted, mute_target.is_some(), still_closed);

    if let Some((id, _)) = mute_target
        && still_closed
    {
        // Mute sinks FIRST, then restore volume, then unmute sink-inputs so nothing leaks
        if state.active_mute.is_none() {
            let snap = mute_all_unmuted_sinks(unmuted_sinks, orig_sink.map(|(_, m)| m));
            state.active_mute = Some((id, snap));
        } else {
            set_default_sink_mute(true);
        }
        if let Some((orig_vol, _)) = orig_sink {
            set_default_sink_volume(orig_vol);
        }
    } else {
        if orig_sink.is_some() {
            set_default_sink_mute(should_be_muted);
        }
        if let Some((orig_vol, _)) = orig_sink {
            set_default_sink_volume(orig_vol);
        }
    }

    unmute_sink_inputs(&muted_inputs);
}

pub fn play_sound(kind: SoundKind) {
    play_sound_ex(kind, true);
}

/// Plays a synthesized chime.
/// - `force_unmute = true`: temporarily mutes other streams and sets a quiet consistent sink
///   volume so the chime is audible even when the laptop is muted (used when lid is closed or
///   before suspend), then restores the exact original volume/mute state.
/// - `force_unmute = false`: respects the user's mute state (stays silent if muted or at 0%
///   volume) and mixes gently into PipeWire without disturbing playing audio.
pub fn play_sound_ex(kind: SoundKind, force_unmute: bool) {
    let _audio_guard = audio_lock().lock().unwrap_or_else(|e| e.into_inner());

    if !force_unmute {
        if let Some((vol, muted)) = get_default_sink_volume() {
            if muted || vol <= 0.005 {
                return;
            }
        }
        let pcm = generate_sound_pcm(44_100, kind);
        play_pcm_raw(&pcm, "0.60");
        return;
    }

    let target_vol = match kind {
        SoundKind::LidClose => 0.22,
        SoundKind::AgentDone
        | SoundKind::AllAgentsDone
        | SoundKind::AgentError
        | SoundKind::NeedsInput => 0.24,
        SoundKind::Sleep => 0.28,
        SoundKind::UrgentSleep => 0.36,
    };

    let mut guard = get_default_sink_volume().map(|(orig_vol, orig_muted)| SinkRestoreGuard {
        orig_vol,
        orig_muted,
        muted_inputs: Vec::new(),
    });

    if let Some(ref mut g) = guard {
        // Always mute other unmuted streams before setting a consistent quiet chime volume
        g.mute_other_inputs();
        set_default_sink_volume(target_vol);
        set_default_sink_mute(false);
        thread::sleep(Duration::from_millis(45));
    }

    let pcm = generate_sound_pcm(44_100, kind);
    play_pcm_raw(&pcm, "0.75");

    if guard.is_some() {
        thread::sleep(Duration::from_millis(60));
    }
    drop(guard);
}

fn read_clock_duration(clock_id: libc::clockid_t) -> Option<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts points to a valid mutable timespec struct.
    if unsafe { libc::clock_gettime(clock_id, &mut ts) } != 0 {
        return None;
    }
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return None;
    }
    Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

pub fn suspend_clock_snapshot() -> Option<crate::state::SuspendClockSnapshot> {
    Some(crate::state::SuspendClockSnapshot {
        monotonic: read_clock_duration(libc::CLOCK_MONOTONIC)?,
        boottime: read_clock_duration(libc::CLOCK_BOOTTIME)?,
    })
}

pub fn is_preparing_for_sleep() -> Option<bool> {
    let conn = Connection::system().ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Manager", "PreparingForSleep"),
        )
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    bool::try_from(&val).ok()
}

pub fn suspend_system() -> Result<(), String> {
    let conn =
        Connection::system().map_err(|e| format!("Failed to connect to system D-Bus: {e}"))?;
    conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "Suspend",
        &(false,),
    )
    .map_err(|e| format!("systemd-logind Suspend failed: {e}"))?;
    Ok(())
}

pub fn notify(summary: &str, body: &str, critical: bool) {
    let Ok(sconn) = Connection::session() else {
        return;
    };
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    let urgency: u8 = if critical { 2 } else { 1 };
    hints.insert("urgency", Value::U8(urgency));
    let actions: Vec<&str> = Vec::new();
    let _ = sconn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "agentleman",
            0u32,
            "computer",
            summary,
            body,
            actions,
            hints,
            -1i32,
        ),
    );
}

/// Sends a clickable GNOME desktop notification associated with PyTTY (`com.perkelelabs.PyTTY`)
/// whose default click action activates `app.show-pane(pane_id)` so clicking the banner
/// raises PyTTY and jumps straight to the exact tab and split pane where the agent ran.
pub fn notify_pytty_pane(
    notif_id: &str,
    pane_id: u64,
    title: &str,
    body: &str,
) -> Result<(), String> {
    let sconn =
        Connection::session().map_err(|e| format!("session D-Bus connection failed: {e}"))?;
    let mut props: HashMap<&str, Value<'_>> = HashMap::new();
    props.insert("title", Value::Str(title.into()));
    props.insert("body", Value::Str(body.into()));
    props.insert("priority", Value::Str("normal".into()));
    props.insert("default-action", Value::Str("app.show-pane".into()));
    props.insert("default-action-target", Value::U64(pane_id));
    sconn
        .call_method(
            Some("org.gtk.Notifications"),
            "/org/gtk/Notifications",
            Some("org.gtk.Notifications"),
            "AddNotification",
            &("com.perkelelabs.PyTTY", notif_id, props),
        )
        .map_err(|e| format!("org.gtk.Notifications AddNotification failed: {e}"))?;
    Ok(())
}

/// Dismisses a previously posted clickable PyTTY notification (e.g. when a new turn starts).
pub fn dismiss_pytty_notification(notif_id: &str) {
    let Ok(sconn) = Connection::session() else {
        return;
    };
    let _ = sconn.call_method(
        Some("org.gtk.Notifications"),
        "/org/gtk/Notifications",
        Some("org.gtk.Notifications"),
        "RemoveNotification",
        &("com.perkelelabs.PyTTY", notif_id),
    );
}
