use std::f64::consts::PI;
use std::time::Duration;

use crate::common::{SensorReading, SideLedMode};

pub const DEFAULT_EC_PATH: &str = r"\_SB.PC00.LPCB.EC";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SideLedColor {
    Off = 0,
    White = 1,
    Orange = 2,
    Amber = 3,
    Cycle = 4,
}

impl SideLedColor {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::White,
            2 => Self::Orange,
            3 => Self::Amber,
            4 => Self::Cycle,
            _ => Self::Off,
        }
    }
}

/// Resolves the side LED color for a given 2.0s cycle index (`0, 1, 2, ...`):
/// `Cycle` rotates White -> Orange -> Amber -> White -> ...
pub fn resolve_side_led_color(color: SideLedColor, cycle_index: u64) -> SideLedColor {
    match color {
        SideLedColor::Cycle => match cycle_index % 3 {
            0 => SideLedColor::White,
            1 => SideLedColor::Orange,
            _ => SideLedColor::Amber,
        },
        other => other,
    }
}

/// Pure policy mapping closed-lid health signals to the dual-color ThinkPad USB-C side LED:
/// - `Cycle`: rotates white -> orange -> amber every heartbeat cycle.
/// - `Auto`: white when healthy, orange when network is down, CPU is hot, or battery is low.
pub fn select_side_led_color(
    mode: SideLedMode,
    net_down: bool,
    overheat_warn: bool,
    low_battery_warn: bool,
) -> SideLedColor {
    match mode {
        SideLedMode::Off => SideLedColor::Off,
        SideLedMode::Cycle => SideLedColor::Cycle,
        SideLedMode::White => SideLedColor::White,
        SideLedMode::Orange => SideLedColor::Orange,
        SideLedMode::Amber => SideLedColor::Amber,
        SideLedMode::Auto => {
            if net_down || overheat_warn || low_battery_warn {
                SideLedColor::Orange
            } else {
                SideLedColor::White
            }
        }
    }
}

/// Normalizes an ACPI EC path read from sysfs (e.g. `\_SB_.PC00.LPCB.EC__`)
/// into the clean form `\_SB.PC00.LPCB.EC`.
pub fn normalize_acpi_ec_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DEFAULT_EC_PATH.to_string();
    }
    let has_leading_slash = trimmed.starts_with('\\');
    let body = trimmed.trim_start_matches('\\');
    let segments: Vec<&str> = body
        .split('.')
        .filter(|seg| !seg.is_empty())
        .map(|seg| {
            let stripped = seg.trim_end_matches('_');
            if stripped.is_empty() { seg } else { stripped }
        })
        .collect();
    if segments.is_empty() {
        return DEFAULT_EC_PATH.to_string();
    }
    if has_leading_slash {
        format!(r"\{}", segments.join("."))
    } else {
        segments.join(".")
    }
}

/// Formats a `/proc/acpi/call` command for the ThinkPad EC `LED` method
/// (`0x00` = off, `0x80` = on, `0xc0` = hardware blink).
pub fn format_acpi_led_cmd(ec_path: &str, index: u8, mode_byte: u8) -> String {
    format!("{ec_path}.LED {index} 0x{mode_byte:02x}\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwmStep {
    HoldOff(Duration),
    HoldOn(Duration),
    Pulse { on: Duration, off: Duration },
}

/// Computes a single gamma-corrected software PWM slice for a smooth breathing LED.
/// Uses `sin^4(pi * phase)` so perceived brightness rises and fades smoothly while
/// minimizing toggles near full-off and full-on.
pub fn compute_breathe_step(
    elapsed: Duration,
    breath_period: Duration,
    pwm_period: Duration,
    min_pulse: Duration,
) -> PwmStep {
    let period_s = breath_period.as_secs_f64();
    if period_s <= 0.0 || pwm_period.is_zero() {
        return PwmStep::HoldOff(pwm_period);
    }

    let phase = (elapsed.as_secs_f64() % period_s) / period_s;
    let wave = 0.5 - 0.5 * (2.0 * PI * phase).cos();
    let duty = (wave * wave).clamp(0.0, 1.0);

    let on = Duration::from_secs_f64(pwm_period.as_secs_f64() * duty);
    let off = pwm_period.saturating_sub(on);

    if on < min_pulse {
        PwmStep::HoldOff(pwm_period)
    } else if off < min_pulse {
        PwmStep::HoldOn(pwm_period)
    } else {
        PwmStep::Pulse { on, off }
    }
}

/// Computes whether a simple blinking LED should be on at `elapsed` within `cycle`,
/// plus the exact remaining duration until the next state edge (eliminates polling wakeups).
pub fn next_blink_state(elapsed: Duration, cycle: Duration) -> (bool, Duration) {
    let half_ms = (cycle.as_millis() / 2).max(1);
    let cycle_ms = half_ms * 2;
    let pos = elapsed.as_millis() % cycle_ms;
    if pos < half_ms {
        (true, Duration::from_millis((half_ms - pos) as u64))
    } else {
        (false, Duration::from_millis((cycle_ms - pos) as u64))
    }
}

/// Computes a calm double-pulse heartbeat pattern (lub-dub ... pause) over a 2.0s cycle,
/// plus the exact remaining duration until the next edge so the thread sleeps cleanly:
///   0..160ms   : ON  (lub)
///   160..320ms : OFF
///   320..480ms : ON  (dub)
///   480..2000ms: OFF (pause)
pub fn next_heartbeat_state(elapsed: Duration) -> (bool, Duration) {
    let ms = (elapsed.as_millis() % 2000) as u64;
    if ms < 160 {
        (true, Duration::from_millis(160 - ms))
    } else if ms < 320 {
        (false, Duration::from_millis(320 - ms))
    } else if ms < 480 {
        (true, Duration::from_millis(480 - ms))
    } else {
        (false, Duration::from_millis(2000 - ms))
    }
}

/// Pure decision helper: should we turn off Bluetooth while the lid is closed?
pub fn should_disable_bluetooth(any_adapter_powered: bool, any_device_connected: bool) -> bool {
    any_adapter_powered && !any_device_connected
}

/// Pure decision helper: should we turn off Wi-Fi while the lid is closed?
/// Only turns off Wi-Fi if radio is enabled, no Wi-Fi device is connected,
/// and traffic is already routed over another interface (e.g. WWAN or Ethernet).
pub fn should_disable_idle_wifi(
    wireless_enabled: bool,
    any_wifi_connected: bool,
    default_iface: Option<&str>,
) -> bool {
    if !wireless_enabled || any_wifi_connected {
        return false;
    }
    match default_iface {
        Some(iface) => !iface.starts_with("wl"),
        None => false,
    }
}

/// Generates a smooth ease-out volume ramp from `start_vol` down to `0.0` over `steps` ticks
/// for fading out playing media before pausing.
pub fn compute_fade_volumes(start_vol: f32, steps: usize) -> Vec<f32> {
    if steps == 0 || start_vol <= 0.0 {
        return Vec::new();
    }
    (1..=steps)
        .map(|i| {
            let frac = 1.0 - (i as f32 / steps as f32);
            // Quadratic curve matches human loudness perception better than linear
            (start_vol * frac * frac).max(0.0)
        })
        .collect()
}

/// Parses `wpctl get-volume @DEFAULT_AUDIO_SINK@` output into `(volume_linear, muted)`.
/// Examples:
///   "Volume: 0.00 [MUTED]" -> Some((0.0, true))
///   "Volume: 0.45"         -> Some((0.45, false))
pub fn parse_wpctl_volume(output: &str) -> Option<(f32, bool)> {
    let trimmed = output.trim();
    let rest = trimmed.strip_prefix("Volume:")?.trim();
    let vol_str = rest.split_whitespace().next()?;
    let vol = vol_str.parse::<f32>().ok()?;
    let muted = rest.contains("[MUTED]");
    Some((vol, muted))
}

/// Parses `pactl list sink-inputs` output and returns IDs of currently unmuted sink inputs.
pub fn parse_unmuted_sink_inputs(output: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current_id: Option<String> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Sink Input #") {
            current_id = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("Mute:") {
            if rest.trim().eq_ignore_ascii_case("no") {
                if let Some(id) = current_id.take() {
                    result.push(id);
                }
            } else {
                current_id = None;
            }
        }
    }

    result
}

/// Snapshot of which sinks were unmuted before closed-lid muting took effect,
/// so reopening the lid restores the exact pre-close mute state without unmuting
/// sinks the user had already muted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosedMuteSnapshot {
    Sinks(Vec<String>),
    DefaultSink { was_unmuted: bool },
}

/// Parses `pactl list sinks` output and returns the names of currently unmuted sinks.
pub fn parse_unmuted_sinks(output: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current_name: Option<String> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Sink #") {
            current_name = None;
        } else if let Some(rest) = trimmed.strip_prefix("Name:") {
            if current_name.is_none() {
                let name = rest.trim();
                if !name.is_empty() {
                    current_name = Some(name.to_string());
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("Mute:") {
            if rest.trim().eq_ignore_ascii_case("no") {
                if let Some(name) = current_name.take() {
                    result.push(name);
                }
            } else {
                current_name = None;
            }
        }
    }

    result
}

/// Pure decision helper: determines whether the default sink should end up muted
/// after lid-close transition audio finishes (or is aborted by lid reopen).
pub fn plan_lid_close_audio_mute(orig_muted: bool, mute_on_lid: bool, still_closed: bool) -> bool {
    if mute_on_lid && still_closed {
        true
    } else {
        orig_muted
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundKind {
    /// Short low rising fifth tone (F3 -> C4) confirming closed-lid mode engaged
    LidClose,
    /// Short low descending fifth tone (C4 -> F3) before scheduled/command-end suspend
    Sleep,
    /// Three short low alert pulses (D4 -> D4 -> A3) before thermal/battery safety suspend
    UrgentSleep,
    /// Subtle short low single-note tone (A3) when an agent stops
    AgentDone,
    /// Subtle short low rising third (A3 -> C#4) when the last active agent finishes
    AllAgentsDone,
    /// Subtle short low descending third (A3 -> F3) when an agent stops with an error
    AgentError,
    /// Two short low taps (B3, B3) when an agent waits for input from the user
    NeedsInput,
}

/// Generates a clean mono 16-bit signed little-endian PCM buffer for audio feedback.
/// - `LidClose`: short low rising-fifth tone (F3 -> C4)
/// - `Sleep`: short low descending-fifth tone (C4 -> F3)
/// - `UrgentSleep`: three short low warning pulses (D4 -> D4 -> A3) for safety trips
/// - `AgentDone`: subtle short low single-note tone (A3) when an agent stops
/// - `AllAgentsDone`: subtle short low rising third (A3 -> C#4) when all agents finish
/// - `AgentError`: subtle short low descending third (A3 -> F3) when an agent stops with an error
/// - `NeedsInput`: two short low taps (B3, B3) when an agent waits for input from the user
pub fn generate_sound_pcm(sample_rate: u32, kind: SoundKind) -> Vec<u8> {
    match kind {
        SoundKind::LidClose => {
            // Warm low rising fifth (F3 = 174.61 Hz -> C4 = 261.63 Hz)
            synthesize_chime(
                sample_rate,
                230,
                &[(10, 174.61, 100, 0.28), (75, 261.63, 135, 0.30)],
            )
        }
        SoundKind::Sleep => {
            // Warm low descending fifth (C4 = 261.63 Hz -> F3 = 174.61 Hz)
            synthesize_chime(
                sample_rate,
                260,
                &[(10, 261.63, 105, 0.28), (85, 174.61, 155, 0.30)],
            )
        }
        SoundKind::UrgentSleep => {
            // Three tight low-mid warning pulses (D4 = 293.66 Hz -> D4 -> A3 = 220.00 Hz)
            synthesize_chime(
                sample_rate,
                360,
                &[
                    (10, 293.66, 85, 0.36),
                    (110, 293.66, 85, 0.36),
                    (210, 220.00, 130, 0.38),
                ],
            )
        }
        SoundKind::AgentDone => {
            // Subtle, very short, low single note (A3 = 220.00 Hz)
            synthesize_chime(sample_rate, 130, &[(10, 220.00, 105, 0.32)])
        }
        SoundKind::AllAgentsDone => {
            // Subtle low rising third (A3 = 220.00 Hz -> C#4 = 277.18 Hz)
            synthesize_chime(
                sample_rate,
                220,
                &[(10, 220.00, 90, 0.28), (75, 277.18, 125, 0.30)],
            )
        }
        SoundKind::AgentError => {
            // Subtle low descending third (A3 = 220.00 Hz -> F3 = 174.61 Hz)
            synthesize_chime(
                sample_rate,
                230,
                &[(10, 220.00, 90, 0.28), (80, 174.61, 130, 0.30)],
            )
        }
        SoundKind::NeedsInput => {
            // Two soft short low taps on one note (B3 = 246.94 Hz), like a knock
            synthesize_chime(
                sample_rate,
                240,
                &[(10, 246.94, 85, 0.28), (115, 246.94, 110, 0.30)],
            )
        }
    }
}

/// Mixes overlapping warm bell-like notes `(start_ms, freq_hz, dur_ms, gain)` with
/// soft 2nd/3rd harmonics, smooth 8ms attack, and natural exponential decay.
fn synthesize_chime(sample_rate: u32, total_ms: u32, notes: &[(u32, f64, u32, f64)]) -> Vec<u8> {
    let total_samples = ((sample_rate as u64 * total_ms as u64) / 1000) as usize;
    let mut mix = vec![0.0_f64; total_samples];
    let sr = sample_rate as f64;
    let attack_s = 0.008;

    for &(start_ms, freq, dur_ms, gain) in notes {
        let start_idx = ((sample_rate as u64 * start_ms as u64) / 1000) as usize;
        let count = ((sample_rate as u64 * dur_ms as u64) / 1000) as usize;
        let dur_s = dur_ms as f64 / 1000.0;
        let tau = dur_s * 0.38;

        for i in 0..count {
            let idx = start_idx + i;
            if idx >= total_samples {
                break;
            }
            let t = i as f64 / sr;
            let attack = (t / attack_s).min(1.0);
            let decay = (-t / tau).exp();
            // Smooth tail taper over final 12ms to guarantee zero click
            let rem_s = (count - 1 - i) as f64 / sr;
            let tail = (rem_s / 0.012).min(1.0);
            let env = attack * decay * tail;

            // Fundamental + soft 2nd & 3rd harmonics (harmonics decay slightly faster)
            let w = 2.0 * PI * freq * t;
            let h2_decay = (-t / (tau * 0.6)).exp();
            let h3_decay = (-t / (tau * 0.35)).exp();
            let tone = 0.84 * w.sin()
                + 0.14 * (2.0 * w).sin() * h2_decay
                + 0.02 * (3.0 * w).sin() * h3_decay;

            mix[idx] += tone * gain * env;
        }
    }

    let mut out = Vec::with_capacity(total_samples * 2);
    for s in mix {
        let clamped = (s * i16::MAX as f64)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct NetSample {
    pub ok: bool,
    pub rtt_ms: Option<f32>,
    pub iface: Option<String>,
}

/// Pure, hardware-free network quality accumulator for closed-lid sessions.
#[derive(Debug, Clone, Default)]
pub struct NetTracker {
    pub sent: u64,
    pub ok: u64,
    pub lost: u64,
    current_loss_streak: u64,
    pub max_loss_streak: u64,
    pub min_rtt_ms: Option<f32>,
    pub max_rtt_ms: Option<f32>,
    rtt_sum_ms: f64,
    rtt_count: u64,
    pub ifaces: Vec<String>,
    pub last_sample: Option<NetSample>,
}

impl NetTracker {
    pub fn record(&mut self, sample: NetSample) {
        self.sent += 1;
        if sample.ok {
            self.ok += 1;
            self.current_loss_streak = 0;
            if let Some(rtt) = sample.rtt_ms {
                self.min_rtt_ms = Some(self.min_rtt_ms.map_or(rtt, |m| m.min(rtt)));
                self.max_rtt_ms = Some(self.max_rtt_ms.map_or(rtt, |m| m.max(rtt)));
                self.rtt_sum_ms += rtt as f64;
                self.rtt_count += 1;
            }
        } else {
            self.lost += 1;
            self.current_loss_streak += 1;
            if self.current_loss_streak > self.max_loss_streak {
                self.max_loss_streak = self.current_loss_streak;
            }
        }

        if let Some(ref iface) = sample.iface {
            if self.ifaces.last().map(String::as_str) != Some(iface.as_str()) {
                self.ifaces.push(iface.clone());
            }
        }

        self.last_sample = Some(sample);
    }

    pub fn avg_rtt_ms(&self) -> Option<f32> {
        if self.rtt_count > 0 {
            Some((self.rtt_sum_ms / self.rtt_count as f64) as f32)
        } else {
            None
        }
    }

    pub fn loss_pct(&self) -> f32 {
        if self.sent == 0 {
            0.0
        } else {
            (self.lost as f32 * 100.0) / self.sent as f32
        }
    }

    pub fn is_latest_down(&self) -> bool {
        self.last_sample.as_ref().is_some_and(|s| !s.ok)
    }

    pub fn format_short(&self) -> Option<String> {
        let last = self.last_sample.as_ref()?;
        let via = last
            .iface
            .as_deref()
            .map(|i| format!(" {i}"))
            .unwrap_or_default();
        if last.ok {
            if let Some(rtt) = last.rtt_ms {
                Some(format!("Net: {rtt:.1}ms{via}"))
            } else {
                Some(format!("Net: ok{via}"))
            }
        } else {
            Some(format!(
                "Net: down ({} lost){via}",
                self.current_loss_streak
            ))
        }
    }

    pub fn format_metrics(&self) -> Option<String> {
        if self.sent == 0 {
            return None;
        }
        let loss = self.loss_pct();
        let mut parts = Vec::new();
        if self.lost > 0 {
            parts.push(format!(
                "{}/{} ok ({loss:.1}% loss, max streak {})",
                self.ok, self.sent, self.max_loss_streak
            ));
        } else {
            parts.push(format!("{}/{} ok (0% loss)", self.ok, self.sent));
        }

        if let (Some(lo), Some(avg), Some(hi)) =
            (self.min_rtt_ms, self.avg_rtt_ms(), self.max_rtt_ms)
        {
            parts.push(format!("{lo:.1} / {avg:.1} / {hi:.1} ms"));
        }

        if !self.ifaces.is_empty() {
            parts.push(format!("via {}", self.ifaces.join(" -> ")));
        }

        Some(parts.join("  "))
    }

    pub fn format_summary(&self, host: &str) -> Option<String> {
        let metrics = self.format_metrics()?;
        Some(format!("Net ({host}): {metrics}"))
    }
}

/// Pure, hardware-free accumulator for a single closed-lid interval (battery, watts, peak temp).
#[derive(Debug, Clone)]
pub struct ClosedSessionTracker {
    pub index: u32,
    pub started_at: Duration,
    start_battery_pct: Option<u8>,
    end_battery_pct: Option<u8>,
    watts_sum: f64,
    watts_count: u64,
    peak_temp_c: Option<f32>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ClosedSessionSummary {
    pub index: u32,
    pub started_at: Duration,
    pub ended_at: Duration,
    pub duration: Duration,
    pub battery_change: Option<(u8, u8)>,
    pub avg_watts: Option<f32>,
    pub peak_temp_c: Option<f32>,
    pub warnings: Vec<String>,
}

impl ClosedSessionSummary {
    pub fn format_power_line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some((b0, b1)) = self.battery_change {
            let diff = b1 as i16 - b0 as i16;
            parts.push(format!("{b0}% -> {b1}% ({diff:+}%)"));
        }
        if let Some(w) = self.avg_watts {
            parts.push(format!("avg {w:.1} W"));
        }
        if let Some(t) = self.peak_temp_c {
            parts.push(format!("peak {t:.0}°C"));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("  "))
        }
    }
}

impl ClosedSessionTracker {
    pub fn new(index: u32, started_at: Duration, initial: &SensorReading) -> Self {
        let mut tracker = Self {
            index,
            started_at,
            start_battery_pct: initial.battery_pct,
            end_battery_pct: initial.battery_pct,
            watts_sum: 0.0,
            watts_count: 0,
            peak_temp_c: initial.temp_c,
            warnings: Vec::new(),
        };
        if let Some(w) = initial.power_watts {
            tracker.watts_sum += w as f64;
            tracker.watts_count += 1;
        }
        tracker
    }

    pub fn record_sample(&mut self, reading: &SensorReading) {
        if let Some(b) = reading.battery_pct {
            if self.start_battery_pct.is_none() {
                self.start_battery_pct = Some(b);
            }
            self.end_battery_pct = Some(b);
        }
        if let Some(w) = reading.power_watts {
            self.watts_sum += w as f64;
            self.watts_count += 1;
        }
        if let Some(t) = reading.temp_c {
            self.peak_temp_c = Some(self.peak_temp_c.map_or(t, |m| m.max(t)));
        }
    }

    pub fn finish(
        mut self,
        ended_at: Duration,
        end_reading: &SensorReading,
    ) -> ClosedSessionSummary {
        self.record_sample(end_reading);
        let battery_change = match (self.start_battery_pct, self.end_battery_pct) {
            (Some(b0), Some(b1)) => Some((b0, b1)),
            _ => None,
        };
        let avg_watts = if self.watts_count > 0 {
            Some((self.watts_sum / self.watts_count as f64) as f32)
        } else {
            None
        };
        ClosedSessionSummary {
            index: self.index,
            started_at: self.started_at,
            ended_at,
            duration: ended_at.saturating_sub(self.started_at),
            battery_change,
            avg_watts,
            peak_temp_c: self.peak_temp_c,
            warnings: self.warnings,
        }
    }
}

/// Parses ping RTT in milliseconds from standard Linux `iputils-ping` or macOS `ping` output.
pub fn parse_ping_rtt_ms(stdout: &str) -> Option<f32> {
    for line in stdout.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(pos) = lower.find("time=") {
            let rest = &line[pos + 5..];
            let num_str = rest.split_whitespace().next()?;
            let cleaned = num_str.trim_end_matches("ms");
            if let Ok(v) = cleaned.parse::<f32>() {
                return Some(v);
            }
        } else if let Some(pos) = lower.find("time<") {
            let rest = &line[pos + 5..];
            let num_str = rest.split_whitespace().next()?;
            let cleaned = num_str.trim_end_matches("ms");
            if let Ok(v) = cleaned.parse::<f32>() {
                return Some(v);
            }
        }
    }
    None
}

/// Parses the outgoing interface name from `ip -o route get <host>` output.
pub fn parse_ip_route_dev(stdout: &str) -> Option<String> {
    let mut tokens = stdout.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "dev" {
            return tokens.next().map(str::to_string);
        }
    }
    None
}

/// Parses the default route interface (lowest metric) from `/proc/net/route`.
pub fn parse_proc_net_route_default(content: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 7 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
        // RTF_UP = 0x1, default route destination = 00000000
        if dest == "00000000" && (flags & 0x1) != 0 {
            if best.as_ref().map_or(true, |(m, _)| metric < *m) {
                best = Some((metric, iface.to_string()));
            }
        }
    }
    best.map(|(_, iface)| iface)
}

#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    Interrupted,
    Timeout,
    CommandFinished(i32),
    Overheat(f32),
    LowBattery(u8),
}

impl StopReason {
    pub fn exit_code(&self) -> u8 {
        match self {
            StopReason::Interrupted | StopReason::Timeout => 0,
            StopReason::CommandFinished(code) => (code & 0xff) as u8,
            StopReason::Overheat(_) => 3,
            StopReason::LowBattery(_) => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidAction {
    None,
    /// Lid transitioned open -> closed: engage closed-lid protections and optionally lock screen.
    EnteredClosed {
        lock_screen: bool,
    },
    /// Lid transitioned closed -> open: disengage closed-lid protections and optionally wake prompt.
    EnteredOpen {
        wake_prompt: bool,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct GuardConfig {
    pub max_temp_c: Option<f32>,
    pub temp_grace: Duration,
    pub min_battery_pct: Option<u8>,
    pub max_duration: Option<Duration>,
    pub lock_on_lid: bool,
    pub wake_prompt_on_open: bool,
    pub suspend_on_exit: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GuardEvaluation {
    pub stop: Option<StopReason>,
    pub overheat_warning: bool,
}

/// Pure, hardware-free state machine that tracks lid transitions, thermal grace
/// periods, battery discharge guards, timeouts, and exit suspend policy.
#[derive(Debug, Clone)]
pub struct GuardState {
    config: GuardConfig,
    last_lid_closed: Option<bool>,
    overheat_since: Option<Duration>,
}

impl GuardState {
    pub fn new(config: GuardConfig, initial_lid_closed: Option<bool>) -> Self {
        Self {
            config,
            last_lid_closed: initial_lid_closed,
            overheat_since: None,
        }
    }

    /// Returns whether closed-lid protections (power-saver, lid LED, thermal/battery
    /// guards) should currently be engaged. Defaults to `true` if the lid sensor is
    /// unavailable (`None`) so safety guards still protect hardware without a lid switch.
    pub fn is_closed_lid_engaged(&self) -> bool {
        self.last_lid_closed.unwrap_or(true)
    }

    /// Processes a lid sensor reading and returns any closed/open transition action.
    pub fn on_lid_reading(&mut self, lid_closed: Option<bool>) -> LidAction {
        let action = match (self.last_lid_closed, lid_closed) {
            (Some(false), Some(true)) => LidAction::EnteredClosed {
                lock_screen: self.config.lock_on_lid,
            },
            (Some(true), Some(false)) => {
                // Reset overheat grace timer when the lid is opened again
                self.overheat_since = None;
                LidAction::EnteredOpen {
                    wake_prompt: self.config.wake_prompt_on_open,
                }
            }
            _ => LidAction::None,
        };
        if lid_closed.is_some() {
            self.last_lid_closed = lid_closed;
        }
        action
    }

    /// Checks whether the configured `--for` duration limit has elapsed.
    pub fn check_timeout(&self, elapsed: Duration) -> bool {
        self.config
            .max_duration
            .map(|limit| elapsed >= limit)
            .unwrap_or(false)
    }

    /// Evaluates thermal and battery safety thresholds for the latest sensor sample.
    /// Thermal and battery guards only trip while the lid is closed (or unknown),
    /// so starting or using the laptop with the lid open will not suspend unexpectedly.
    pub fn on_sensor_sample(
        &mut self,
        elapsed: Duration,
        reading: &SensorReading,
    ) -> GuardEvaluation {
        if self.check_timeout(elapsed) {
            return GuardEvaluation {
                stop: Some(StopReason::Timeout),
                overheat_warning: self.overheat_since.is_some(),
            };
        }

        // Thermal guard with grace period (only enforced while closed-lid mode is engaged)
        let engaged = reading.lid_closed.or(self.last_lid_closed).unwrap_or(true);
        if engaged {
            if let Some(max_temp) = self.config.max_temp_c {
                if let Some(temp) = reading.temp_c {
                    if temp >= max_temp {
                        let since = *self.overheat_since.get_or_insert(elapsed);
                        if elapsed.saturating_sub(since) >= self.config.temp_grace {
                            return GuardEvaluation {
                                stop: Some(StopReason::Overheat(temp)),
                                overheat_warning: true,
                            };
                        }
                    } else {
                        self.overheat_since = None;
                    }
                }
            }
        } else {
            self.overheat_since = None;
        }

        // Battery guard (enforced regardless of lid state while actively discharging)
        if let Some(min_batt) = self.config.min_battery_pct {
            if reading.is_discharging() {
                if let Some(pct) = reading.battery_pct {
                    if pct <= min_batt {
                        return GuardEvaluation {
                            stop: Some(StopReason::LowBattery(pct)),
                            overheat_warning: self.overheat_since.is_some(),
                        };
                    }
                }
            }
        }

        GuardEvaluation {
            stop: None,
            overheat_warning: self.overheat_since.is_some(),
        }
    }

    /// Decides whether the system should be suspended after releasing inhibitors.
    pub fn should_suspend_on_exit(&self, reason: &StopReason, lid_closed_now: bool) -> bool {
        if !self.config.suspend_on_exit {
            return false;
        }
        match reason {
            StopReason::Interrupted => false,
            StopReason::Timeout | StopReason::CommandFinished(_) => lid_closed_now,
            StopReason::Overheat(_) | StopReason::LowBattery(_) => true,
        }
    }
}

/// Paired monotonic and boot-time clock readings used to detect time spent suspended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuspendClockSnapshot {
    pub monotonic: Duration,
    pub boottime: Duration,
}

impl SuspendClockSnapshot {
    /// Returns how much time was spent suspended between `earlier` and `self`.
    pub fn sleep_elapsed_since(self, earlier: Self) -> Duration {
        let total_delta = self.boottime.saturating_sub(earlier.boottime);
        let awake_delta = self.monotonic.saturating_sub(earlier.monotonic);
        total_delta.saturating_sub(awake_delta)
    }
}

/// Minimum sleep duration treated as evidence that the system already suspended.
pub const SUSPEND_ELAPSED_THRESHOLD: Duration = Duration::from_secs(2);

/// Inputs for deciding whether to issue a suspend call after releasing inhibitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuspendGateInput {
    pub suspend_allowed: bool,
    pub is_safety_trip: bool,
    pub lid_was_closed: bool,
    pub lid_closed_now: Option<bool>,
    pub preparing_for_sleep: bool,
    pub sleep_elapsed_since_start: Duration,
}

/// Decision returned by `evaluate_suspend_gate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspendDecision {
    Suspend,
    SkipDisabled,
    SkipAlreadySuspending,
    SkipAlreadySlept,
    SkipLidOpened,
}

impl SuspendDecision {
    pub fn skip_reason(self) -> Option<&'static str> {
        match self {
            Self::Suspend => None,
            Self::SkipDisabled => Some("suspend disabled"),
            Self::SkipAlreadySuspending => Some("suspend already in progress"),
            Self::SkipAlreadySlept => Some("system already slept"),
            Self::SkipLidOpened => Some("lid opened"),
        }
    }
}

/// Evaluates whether a post-disarm suspend request should be issued.
///
/// Prevents double-suspend when releasing the lid/sleep inhibitor allows logind
/// to suspend the machine immediately, and the process resumes only after the
/// user reopens the lid.
pub fn evaluate_suspend_gate(input: SuspendGateInput) -> SuspendDecision {
    if !input.suspend_allowed {
        return SuspendDecision::SkipDisabled;
    }
    if input.preparing_for_sleep {
        return SuspendDecision::SkipAlreadySuspending;
    }
    if input.sleep_elapsed_since_start >= SUSPEND_ELAPSED_THRESHOLD {
        return SuspendDecision::SkipAlreadySlept;
    }
    if input.is_safety_trip {
        if input.lid_was_closed && input.lid_closed_now == Some(false) {
            return SuspendDecision::SkipLidOpened;
        }
    } else if input.lid_closed_now != Some(true) {
        return SuspendDecision::SkipLidOpened;
    }
    SuspendDecision::Suspend
}

/// Pure, hardware-free telemetry tracker for `agentleman --test`.
#[derive(Debug, Clone)]
pub struct LidTestTracker {
    guard: GuardState,
    max_tick_gap: Duration,
    heartbeats: u64,
    display_total_ticks: u64,
    display_off_ticks: u64,
    first_display_off_after: Option<Duration>,
    closed_display_detail: Option<String>,
    min_temp: Option<f32>,
    max_temp: Option<f32>,
    start_battery_pct: Option<u8>,
    profile_during: Option<String>,
    watts_sum: f64,
    watts_count: u64,
    min_watts: Option<f32>,
    max_watts: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct LidTestReport {
    pub slept: bool,
    pub wall_elapsed: Duration,
    pub awake_elapsed: Duration,
    pub heartbeats: u64,
    pub max_tick_gap: Duration,
    pub display_total_ticks: u64,
    pub display_off_ticks: u64,
    pub first_display_off_after: Option<Duration>,
    pub closed_display_detail: Option<String>,
    pub open_watts: Option<f32>,
    pub closed_watts: Option<WattsStats>,
    pub temp_range: Option<(f32, f32)>,
    pub battery_change: Option<(u8, u8)>,
    pub profile_during: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct WattsStats {
    pub avg: f32,
    pub min: f32,
    pub max: f32,
}

impl LidTestTracker {
    pub fn new(config: GuardConfig, start_reading: &SensorReading) -> Self {
        Self {
            guard: GuardState::new(config, Some(true)),
            max_tick_gap: Duration::ZERO,
            heartbeats: 0,
            display_total_ticks: 0,
            display_off_ticks: 0,
            first_display_off_after: None,
            closed_display_detail: None,
            min_temp: start_reading.temp_c,
            max_temp: start_reading.temp_c,
            start_battery_pct: start_reading.battery_pct,
            profile_during: start_reading.power_profile.clone(),
            watts_sum: 0.0,
            watts_count: 0,
            min_watts: None,
            max_watts: None,
        }
    }

    pub fn record_heartbeat(&mut self, wall_gap: Duration) {
        if wall_gap > self.max_tick_gap {
            self.max_tick_gap = wall_gap;
        }
        self.heartbeats += 1;
    }

    pub fn record_display(
        &mut self,
        closed_elapsed: Duration,
        display_on: Option<bool>,
        display_detail: Option<String>,
    ) {
        if let Some(is_on) = display_on {
            self.display_total_ticks += 1;
            if !is_on {
                self.display_off_ticks += 1;
                if self.first_display_off_after.is_none() {
                    self.first_display_off_after = Some(closed_elapsed);
                }
            }
            if display_detail.is_some() {
                self.closed_display_detail = display_detail;
            }
        }
    }

    pub fn record_sensor(
        &mut self,
        closed_elapsed: Duration,
        reading: &SensorReading,
    ) -> Option<StopReason> {
        if let Some(w) = reading.power_watts {
            self.watts_sum += w as f64;
            self.watts_count += 1;
            self.min_watts = Some(self.min_watts.map_or(w, |m| m.min(w)));
            self.max_watts = Some(self.max_watts.map_or(w, |m| m.max(w)));
        }

        if let Some(t) = reading.temp_c {
            self.min_temp = Some(self.min_temp.map_or(t, |m| m.min(t)));
            self.max_temp = Some(self.max_temp.map_or(t, |m| m.max(t)));
        }

        self.guard.on_sensor_sample(closed_elapsed, reading).stop
    }

    pub fn finish(
        &self,
        awake_elapsed: Duration,
        wall_elapsed: Duration,
        end_battery_pct: Option<u8>,
        open_watts: Option<f32>,
    ) -> LidTestReport {
        let clock_drift = wall_elapsed.saturating_sub(awake_elapsed);
        let slept =
            clock_drift > Duration::from_secs(3) || self.max_tick_gap > Duration::from_secs(3);

        let closed_watts = if self.watts_count > 0 {
            let avg = (self.watts_sum / self.watts_count as f64) as f32;
            Some(WattsStats {
                avg,
                min: self.min_watts.unwrap_or(avg),
                max: self.max_watts.unwrap_or(avg),
            })
        } else {
            None
        };

        let temp_range = match (self.min_temp, self.max_temp) {
            (Some(lo), Some(hi)) => Some((lo, hi)),
            _ => None,
        };

        let battery_change = match (self.start_battery_pct, end_battery_pct) {
            (Some(b0), Some(b1)) => Some((b0, b1)),
            _ => None,
        };

        LidTestReport {
            slept,
            wall_elapsed,
            awake_elapsed,
            heartbeats: self.heartbeats,
            max_tick_gap: self.max_tick_gap,
            display_total_ticks: self.display_total_ticks,
            display_off_ticks: self.display_off_ticks,
            first_display_off_after: self.first_display_off_after,
            closed_display_detail: self.closed_display_detail.clone(),
            open_watts,
            closed_watts,
            temp_range,
            battery_change,
            profile_during: self.profile_during.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_config() -> GuardConfig {
        GuardConfig {
            max_temp_c: Some(85.0),
            temp_grace: Duration::from_secs(15),
            min_battery_pct: Some(15),
            max_duration: None,
            lock_on_lid: true,
            wake_prompt_on_open: true,
            suspend_on_exit: true,
        }
    }

    fn reading(
        temp_c: Option<f32>,
        battery_pct: Option<u8>,
        status: Option<&str>,
    ) -> SensorReading {
        SensorReading {
            temp_c,
            battery_pct,
            battery_status: status.map(str::to_string),
            ..SensorReading::default()
        }
    }

    #[test]
    fn lid_transitions_trigger_closed_and_open_actions() {
        let mut state = GuardState::new(default_config(), Some(false));
        assert!(!state.is_closed_lid_engaged());
        assert_eq!(state.on_lid_reading(Some(false)), LidAction::None);
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: true }
        );
        assert!(state.is_closed_lid_engaged());
        // Staying closed does not re-trigger
        assert_eq!(state.on_lid_reading(Some(true)), LidAction::None);
        // Opening lid disengages closed-lid mode and wakes unlock prompt
        assert_eq!(
            state.on_lid_reading(Some(false)),
            LidAction::EnteredOpen { wake_prompt: true }
        );
        assert!(!state.is_closed_lid_engaged());
        // Staying open does not re-trigger
        assert_eq!(state.on_lid_reading(Some(false)), LidAction::None);
        // Closing again triggers EnteredClosed again
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: true }
        );
    }

    #[test]
    fn lid_lock_and_wake_prompt_flags_are_respected() {
        let mut cfg = default_config();
        cfg.lock_on_lid = false;
        cfg.wake_prompt_on_open = false;
        let mut state = GuardState::new(cfg, Some(false));
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: false }
        );
        assert_eq!(
            state.on_lid_reading(Some(false)),
            LidAction::EnteredOpen { wake_prompt: false }
        );
    }

    #[test]
    fn safety_guards_do_not_trip_while_lid_is_open() {
        let mut state = GuardState::new(default_config(), Some(false));

        // High temp with adequate battery while lid is open should NOT trip or warn
        let hot_ok = SensorReading {
            temp_c: Some(95.0),
            battery_pct: Some(80),
            battery_status: Some("Discharging".to_string()),
            lid_closed: Some(false),
            ..SensorReading::default()
        };
        let ev = state.on_sensor_sample(Duration::from_secs(0), &hot_ok);
        assert_eq!(ev.stop, None);
        assert!(!ev.overheat_warning);
        let ev = state.on_sensor_sample(Duration::from_secs(30), &hot_ok);
        assert_eq!(ev.stop, None);
        assert!(!ev.overheat_warning);

        // Low battery while charging with lid open should NOT trip
        let low_charging = SensorReading {
            temp_c: Some(60.0),
            battery_pct: Some(10),
            battery_status: Some("Charging".to_string()),
            lid_closed: Some(false),
            ..SensorReading::default()
        };
        let ev = state.on_sensor_sample(Duration::from_secs(31), &low_charging);
        assert_eq!(ev.stop, None);

        // Low battery while actively discharging with lid open DOES trip
        let low_discharging = SensorReading {
            battery_status: Some("Discharging".to_string()),
            ..low_charging
        };
        let ev = state.on_sensor_sample(Duration::from_secs(32), &low_discharging);
        assert_eq!(ev.stop, Some(StopReason::LowBattery(10)));

        // Once the lid closes, thermal guard activates normally
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: true }
        );
        let closed_hot = SensorReading {
            lid_closed: Some(true),
            ..hot_ok
        };
        let ev = state.on_sensor_sample(Duration::from_secs(40), &closed_hot);
        assert_eq!(ev.stop, None);
        assert!(ev.overheat_warning);
        let ev = state.on_sensor_sample(Duration::from_secs(56), &closed_hot);
        assert_eq!(ev.stop, Some(StopReason::Overheat(95.0)));
    }

    #[test]
    fn thermal_guard_respects_grace_and_resets_when_cooled() {
        let mut state = GuardState::new(default_config(), Some(true));

        // Spike starts at t=10s
        let ev = state.on_sensor_sample(
            Duration::from_secs(10),
            &reading(Some(86.0), Some(80), Some("Discharging")),
        );
        assert_eq!(ev.stop, None);
        assert!(ev.overheat_warning);

        // Still hot at t=24s (14s elapsed < 15s grace)
        let ev = state.on_sensor_sample(
            Duration::from_secs(24),
            &reading(Some(88.0), Some(80), Some("Discharging")),
        );
        assert_eq!(ev.stop, None);
        assert!(ev.overheat_warning);

        // Cools down at t=25s -> resets grace timer
        let ev = state.on_sensor_sample(
            Duration::from_secs(25),
            &reading(Some(80.0), Some(80), Some("Discharging")),
        );
        assert_eq!(ev.stop, None);
        assert!(!ev.overheat_warning);

        // Heats up again at t=30s
        let ev = state.on_sensor_sample(
            Duration::from_secs(30),
            &reading(Some(90.0), Some(80), Some("Discharging")),
        );
        assert_eq!(ev.stop, None);
        assert!(ev.overheat_warning);

        // Sustained 15s later at t=45s -> trips thermal guard
        let ev = state.on_sensor_sample(
            Duration::from_secs(45),
            &reading(Some(91.5), Some(80), Some("Discharging")),
        );
        assert_eq!(ev.stop, Some(StopReason::Overheat(91.5)));
        assert_eq!(ev.stop.unwrap().exit_code(), 3);
    }

    #[test]
    fn battery_guard_only_trips_when_discharging() {
        let mut state = GuardState::new(default_config(), Some(true));

        // Low battery while charging should NOT trip
        let ev = state.on_sensor_sample(
            Duration::from_secs(2),
            &reading(Some(50.0), Some(10), Some("Charging")),
        );
        assert_eq!(ev.stop, None);

        // Low battery while discharging trips immediately
        let ev = state.on_sensor_sample(
            Duration::from_secs(4),
            &reading(Some(50.0), Some(15), Some("Discharging")),
        );
        assert_eq!(ev.stop, Some(StopReason::LowBattery(15)));
        assert_eq!(ev.stop.unwrap().exit_code(), 4);
    }

    #[test]
    fn timeout_triggers_stop() {
        let mut cfg = default_config();
        cfg.max_duration = Some(Duration::from_secs(120));
        let mut state = GuardState::new(cfg, Some(true));

        assert!(!state.check_timeout(Duration::from_secs(119)));
        assert!(state.check_timeout(Duration::from_secs(120)));

        let ev = state.on_sensor_sample(
            Duration::from_secs(120),
            &reading(Some(50.0), Some(80), Some("Charging")),
        );
        assert_eq!(ev.stop, Some(StopReason::Timeout));
    }

    #[test]
    fn suspend_policy_on_exit() {
        let state = GuardState::new(default_config(), Some(true));

        assert!(!state.should_suspend_on_exit(&StopReason::Interrupted, true));
        assert!(state.should_suspend_on_exit(&StopReason::Timeout, true));
        assert!(!state.should_suspend_on_exit(&StopReason::Timeout, false));
        assert!(state.should_suspend_on_exit(&StopReason::CommandFinished(0), true));
        assert!(!state.should_suspend_on_exit(&StopReason::CommandFinished(0), false));
        assert!(state.should_suspend_on_exit(&StopReason::Overheat(90.0), false));
        assert!(state.should_suspend_on_exit(&StopReason::LowBattery(10), false));

        let mut no_suspend = default_config();
        no_suspend.suspend_on_exit = false;
        let state_no_suspend = GuardState::new(no_suspend, Some(true));
        assert!(!state_no_suspend.should_suspend_on_exit(&StopReason::Overheat(90.0), true));
    }

    #[test]
    fn suspend_clock_snapshot_measures_sleep_time() {
        let earlier = SuspendClockSnapshot {
            monotonic: Duration::from_secs(1_000),
            boottime: Duration::from_secs(1_000),
        };
        let awake_later = SuspendClockSnapshot {
            monotonic: Duration::from_secs(1_003),
            boottime: Duration::from_secs(1_003),
        };
        assert_eq!(awake_later.sleep_elapsed_since(earlier), Duration::ZERO);

        let after_sleep = SuspendClockSnapshot {
            monotonic: Duration::from_secs(1_002),
            boottime: Duration::from_secs(7_662),
        };
        assert_eq!(
            after_sleep.sleep_elapsed_since(earlier),
            Duration::from_secs(6_660)
        );

        let reversed = SuspendClockSnapshot {
            monotonic: Duration::from_secs(900),
            boottime: Duration::from_secs(900),
        };
        assert_eq!(reversed.sleep_elapsed_since(earlier), Duration::ZERO);
    }

    #[test]
    fn suspend_gate_prevents_double_suspend_after_wake() {
        let base = SuspendGateInput {
            suspend_allowed: true,
            is_safety_trip: false,
            lid_was_closed: true,
            lid_closed_now: Some(true),
            preparing_for_sleep: false,
            sleep_elapsed_since_start: Duration::ZERO,
        };
        assert_eq!(evaluate_suspend_gate(base), SuspendDecision::Suspend);

        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                suspend_allowed: false,
                ..base
            }),
            SuspendDecision::SkipDisabled
        );
        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                preparing_for_sleep: true,
                ..base
            }),
            SuspendDecision::SkipAlreadySuspending
        );
        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                sleep_elapsed_since_start: SUSPEND_ELAPSED_THRESHOLD,
                is_safety_trip: true,
                ..base
            }),
            SuspendDecision::SkipAlreadySlept
        );
        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                sleep_elapsed_since_start: SUSPEND_ELAPSED_THRESHOLD,
                is_safety_trip: false,
                ..base
            }),
            SuspendDecision::SkipAlreadySlept
        );
        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                is_safety_trip: true,
                lid_was_closed: true,
                lid_closed_now: Some(false),
                ..base
            }),
            SuspendDecision::SkipLidOpened
        );
        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                is_safety_trip: true,
                lid_was_closed: false,
                lid_closed_now: Some(false),
                ..base
            }),
            SuspendDecision::Suspend
        );
        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                is_safety_trip: false,
                lid_was_closed: false,
                lid_closed_now: Some(false),
                ..base
            }),
            SuspendDecision::SkipLidOpened
        );
        assert_eq!(
            evaluate_suspend_gate(SuspendGateInput {
                is_safety_trip: false,
                lid_was_closed: true,
                lid_closed_now: None,
                ..base
            }),
            SuspendDecision::SkipLidOpened
        );
    }

    #[test]
    fn lid_test_tracker_detects_awake_and_sleep() {
        let start = SensorReading {
            temp_c: Some(52.0),
            battery_pct: Some(80),
            power_profile: Some("power-saver".to_string()),
            ..SensorReading::default()
        };
        let mut tracker = LidTestTracker::new(default_config(), &start);
        tracker.record_heartbeat(Duration::from_millis(250));
        tracker.record_display(
            Duration::from_millis(250),
            Some(true),
            Some("dpms=On".to_string()),
        );
        tracker.record_heartbeat(Duration::from_millis(260));
        tracker.record_display(
            Duration::from_millis(510),
            Some(false),
            Some("dpms=Off".to_string()),
        );

        let sample = SensorReading {
            temp_c: Some(56.0),
            battery_pct: Some(79),
            battery_status: Some("Discharging".to_string()),
            power_watts: Some(4.2),
            ..SensorReading::default()
        };
        assert_eq!(tracker.record_sensor(Duration::from_secs(2), &sample), None);

        let report_ok = tracker.finish(
            Duration::from_secs(15),
            Duration::from_secs(15),
            Some(79),
            Some(7.5),
        );
        assert!(!report_ok.slept);
        assert_eq!(report_ok.heartbeats, 2);
        assert_eq!(report_ok.display_off_ticks, 1);
        assert_eq!(
            report_ok.first_display_off_after,
            Some(Duration::from_millis(510))
        );
        assert_eq!(report_ok.temp_range, Some((52.0, 56.0)));
        assert_eq!(report_ok.battery_change, Some((80, 79)));

        // Wall clock jumping far ahead of monotonic clock indicates system slept
        let report_slept = tracker.finish(
            Duration::from_secs(15),
            Duration::from_secs(30),
            Some(79),
            Some(7.5),
        );
        assert!(report_slept.slept);
    }

    #[test]
    fn breathe_pwm_step_curves_from_off_to_on_and_back() {
        let breath = Duration::from_millis(2400);
        let pwm = Duration::from_millis(14);
        let min_pulse = Duration::from_micros(1400);

        // At t=0 (bottom of cosine), LED holds off
        assert_eq!(
            compute_breathe_step(Duration::ZERO, breath, pwm, min_pulse),
            PwmStep::HoldOff(pwm)
        );

        // At peak (t=1200ms), LED holds full on
        assert_eq!(
            compute_breathe_step(Duration::from_millis(1200), breath, pwm, min_pulse),
            PwmStep::HoldOn(pwm)
        );

        // At quarter period (t=600ms), wave = 0.5, gamma duty = 0.25 -> pulse ~3.5ms on / ~10.5ms off
        match compute_breathe_step(Duration::from_millis(600), breath, pwm, min_pulse) {
            PwmStep::Pulse { on, off } => {
                assert!(on >= Duration::from_millis(3) && on <= Duration::from_millis(4));
                assert_eq!(on + off, pwm);
            }
            other => panic!("expected Pulse at quarter period, got {other:?}"),
        }
    }

    #[test]
    fn blink_phase_toggles_cleanly() {
        let cycle = Duration::from_millis(2000);
        assert_eq!(
            next_blink_state(Duration::from_millis(0), cycle),
            (true, Duration::from_millis(1000))
        );
        assert_eq!(
            next_blink_state(Duration::from_millis(999), cycle),
            (true, Duration::from_millis(1))
        );
        assert_eq!(
            next_blink_state(Duration::from_millis(1000), cycle),
            (false, Duration::from_millis(1000))
        );
        assert_eq!(
            next_blink_state(Duration::from_millis(1999), cycle),
            (false, Duration::from_millis(1))
        );
        assert_eq!(
            next_blink_state(Duration::from_millis(2000), cycle),
            (true, Duration::from_millis(1000))
        );
    }

    #[test]
    fn heartbeat_pattern_produces_double_pulse_and_pause() {
        assert_eq!(
            next_heartbeat_state(Duration::from_millis(0)),
            (true, Duration::from_millis(160))
        );
        assert_eq!(
            next_heartbeat_state(Duration::from_millis(160)),
            (false, Duration::from_millis(160))
        );
        assert_eq!(
            next_heartbeat_state(Duration::from_millis(320)),
            (true, Duration::from_millis(160))
        );
        assert_eq!(
            next_heartbeat_state(Duration::from_millis(480)),
            (false, Duration::from_millis(1520))
        );
        assert_eq!(
            next_heartbeat_state(Duration::from_millis(2000)),
            (true, Duration::from_millis(160))
        );
    }

    #[test]
    fn bluetooth_and_idle_wifi_power_saving_policies() {
        // Bluetooth: disable only if powered and nothing connected
        assert!(should_disable_bluetooth(true, false));
        assert!(!should_disable_bluetooth(true, true));
        assert!(!should_disable_bluetooth(false, false));

        // Idle Wi-Fi: disable only if enabled, disconnected, and default route is non-Wi-Fi (e.g. wwan0)
        assert!(should_disable_idle_wifi(true, false, Some("wwan0")));
        assert!(should_disable_idle_wifi(true, false, Some("enp0s31f6")));
        assert!(!should_disable_idle_wifi(true, true, Some("wlp0s20f3")));
        assert!(!should_disable_idle_wifi(true, false, Some("wlp0s20f3")));
        assert!(!should_disable_idle_wifi(true, false, None));
        assert!(!should_disable_idle_wifi(false, false, Some("wwan0")));
    }

    #[test]
    fn sound_pcm_generates_valid_non_silent_audio_for_all_kinds() {
        for kind in [
            SoundKind::LidClose,
            SoundKind::Sleep,
            SoundKind::UrgentSleep,
            SoundKind::AgentDone,
            SoundKind::AllAgentsDone,
            SoundKind::AgentError,
            SoundKind::NeedsInput,
        ] {
            let pcm = generate_sound_pcm(44_100, kind);
            assert_eq!(pcm.len() % 2, 0);
            assert!(pcm.len() > 8_000);
            assert!(pcm.len() < 40_000);
            assert!(pcm.iter().any(|&b| b != 0));
        }
        assert!(
            generate_sound_pcm(44_100, SoundKind::AgentDone).len()
                < generate_sound_pcm(44_100, SoundKind::LidClose).len()
        );
    }

    #[test]
    fn needs_input_sound_differs_from_agent_done_sound() {
        assert_ne!(
            generate_sound_pcm(44_100, SoundKind::NeedsInput),
            generate_sound_pcm(44_100, SoundKind::AgentDone)
        );
    }

    #[test]
    fn parse_wpctl_and_sink_input_helpers() {
        assert_eq!(
            parse_wpctl_volume("Volume: 0.00 [MUTED]\n"),
            Some((0.0, true))
        );
        assert_eq!(parse_wpctl_volume("Volume: 0.45\n"), Some((0.45, false)));
        assert_eq!(parse_wpctl_volume("garbage"), None);

        let pactl = "\
Sink Input #807
\tDriver: PipeWire
\tMute: no
Sink Input #808
\tDriver: PipeWire
\tMute: yes
Sink Input #809
\tMute: no
";
        assert_eq!(parse_unmuted_sink_inputs(pactl), vec!["807", "809"]);

        let ramp = compute_fade_volumes(0.8, 10);
        assert_eq!(ramp.len(), 10);
        assert!(ramp[0] < 0.8 && ramp[0] > 0.5);
        assert_eq!(*ramp.last().unwrap(), 0.0);
        assert!(ramp.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn parse_unmuted_sinks_and_lid_close_mute_plan() {
        let pactl_sinks = "\
Sink #84
\tState: SUSPENDED
\tName: alsa_output.pci-0000_00_1f.3-platform-sof_sdw.HiFi__Speaker__sink
\tDescription: Speaker
\tMute: yes
\tProperties:
\t\tName: ignored-inside-properties
Sink #85
\tState: RUNNING
\tName: alsa_output.pci-0000_00_1f.3-platform-sof_sdw.HiFi__Headphones__sink
\tMute: no
\tProperties:
\t\tdevice.description = \"Headphones\"
Sink #86
\tState: SUSPENDED
\tName: bluez_output.AA_BB_CC_DD_EE_FF.1
\tMute: NO
Sink #87
\tState: SUSPENDED
\tMute: no
";
        assert_eq!(
            parse_unmuted_sinks(pactl_sinks),
            vec![
                "alsa_output.pci-0000_00_1f.3-platform-sof_sdw.HiFi__Headphones__sink",
                "bluez_output.AA_BB_CC_DD_EE_FF.1",
            ]
        );
        assert!(parse_unmuted_sinks("").is_empty());

        assert!(plan_lid_close_audio_mute(false, true, true));
        assert!(plan_lid_close_audio_mute(true, true, true));
        assert!(!plan_lid_close_audio_mute(false, true, false));
        assert!(plan_lid_close_audio_mute(true, true, false));
        assert!(!plan_lid_close_audio_mute(false, false, true));
        assert!(plan_lid_close_audio_mute(true, false, true));
        assert!(!plan_lid_close_audio_mute(false, false, false));
        assert!(plan_lid_close_audio_mute(true, false, false));
    }

    #[test]
    fn side_led_policy_and_acpi_helpers() {
        assert_eq!(
            select_side_led_color(SideLedMode::Auto, false, false, false),
            SideLedColor::White
        );
        assert_eq!(
            select_side_led_color(SideLedMode::Auto, true, false, false),
            SideLedColor::Orange
        );
        assert_eq!(
            select_side_led_color(SideLedMode::Auto, false, true, false),
            SideLedColor::Orange
        );
        assert_eq!(
            select_side_led_color(SideLedMode::Auto, false, false, true),
            SideLedColor::Orange
        );
        assert_eq!(
            select_side_led_color(SideLedMode::White, true, true, true),
            SideLedColor::White
        );
        assert_eq!(
            select_side_led_color(SideLedMode::Orange, false, false, false),
            SideLedColor::Orange
        );
        assert_eq!(
            select_side_led_color(SideLedMode::Amber, false, false, false),
            SideLedColor::Amber
        );
        assert_eq!(
            select_side_led_color(SideLedMode::Cycle, false, false, false),
            SideLedColor::Cycle
        );
        assert_eq!(
            select_side_led_color(SideLedMode::Off, true, true, true),
            SideLedColor::Off
        );

        assert_eq!(
            resolve_side_led_color(SideLedColor::Cycle, 0),
            SideLedColor::White
        );
        assert_eq!(
            resolve_side_led_color(SideLedColor::Cycle, 1),
            SideLedColor::Orange
        );
        assert_eq!(
            resolve_side_led_color(SideLedColor::Cycle, 2),
            SideLedColor::Amber
        );
        assert_eq!(
            resolve_side_led_color(SideLedColor::Cycle, 3),
            SideLedColor::White
        );

        assert_eq!(
            normalize_acpi_ec_path(r"\_SB_.PC00.LPCB.EC__"),
            r"\_SB.PC00.LPCB.EC"
        );
        assert_eq!(
            format_acpi_led_cmd(r"\_SB.PC00.LPCB.EC", 2, 0x80),
            "\\_SB.PC00.LPCB.EC.LED 2 0x80\n"
        );
    }

    #[test]
    fn parse_ping_and_route_helpers() {
        let linux_ping = "PING 1.1.1.1 (1.1.1.1) 56(84) bytes of data.\n64 bytes from 1.1.1.1: icmp_seq=1 ttl=58 time=13.7 ms\n";
        assert_eq!(parse_ping_rtt_ms(linux_ping), Some(13.7));

        let macos_ping = "64 bytes from 1.1.1.1: icmp_seq=0 ttl=58 time=22.456 ms\n";
        assert_eq!(parse_ping_rtt_ms(macos_ping), Some(22.456));

        let sub_ms = "64 bytes from 127.0.0.1: icmp_seq=1 ttl=64 time<1 ms\n";
        assert_eq!(parse_ping_rtt_ms(sub_ms), Some(1.0));
        assert_eq!(parse_ping_rtt_ms("100% packet loss"), None);

        let ip_route = "1.1.1.1 via 100.115.121.141 dev wwan0 src 100.115.121.140 uid 1000";
        assert_eq!(parse_ip_route_dev(ip_route).as_deref(), Some("wwan0"));

        let proc_route = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wwan0\t00000000\t8D797364\t0003\t0\t0\t700\t00000000\t0\t0\t0
wlp0s20f3\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
";
        assert_eq!(
            parse_proc_net_route_default(proc_route).as_deref(),
            Some("wlp0s20f3")
        );
    }

    #[test]
    fn net_tracker_accumulates_stats_streaks_and_handoffs() {
        let mut tracker = NetTracker::default();
        assert_eq!(tracker.format_summary("1.1.1.1"), None);

        tracker.record(NetSample {
            ok: true,
            rtt_ms: Some(15.0),
            iface: Some("wlp0s20f3".to_string()),
        });
        tracker.record(NetSample {
            ok: false,
            rtt_ms: None,
            iface: None,
        });
        tracker.record(NetSample {
            ok: false,
            rtt_ms: None,
            iface: None,
        });
        tracker.record(NetSample {
            ok: true,
            rtt_ms: Some(25.0),
            iface: Some("wwan0".to_string()),
        });
        tracker.record(NetSample {
            ok: true,
            rtt_ms: Some(20.0),
            iface: Some("wwan0".to_string()),
        });

        assert_eq!(tracker.sent, 5);
        assert_eq!(tracker.ok, 3);
        assert_eq!(tracker.lost, 2);
        assert_eq!(tracker.max_loss_streak, 2);
        assert_eq!(tracker.min_rtt_ms, Some(15.0));
        assert_eq!(tracker.max_rtt_ms, Some(25.0));
        assert_eq!(tracker.avg_rtt_ms(), Some(20.0));
        assert_eq!(tracker.ifaces, vec!["wlp0s20f3", "wwan0"]);

        let summary = tracker.format_summary("1.1.1.1").unwrap();
        assert!(summary.contains("3/5 ok (40.0% loss, max streak 2)"));
        assert!(summary.contains("15.0 / 20.0 / 25.0 ms"));
        assert!(summary.contains("via wlp0s20f3 -> wwan0"));
    }

    #[test]
    fn closed_session_tracker_summarizes_power_and_temp() {
        let start = SensorReading {
            temp_c: Some(55.0),
            battery_pct: Some(52),
            power_watts: Some(6.0),
            ..SensorReading::default()
        };
        let mut sess = ClosedSessionTracker::new(1, Duration::from_secs(10), &start);
        sess.record_sample(&SensorReading {
            temp_c: Some(64.0),
            battery_pct: Some(50),
            power_watts: Some(8.0),
            ..SensorReading::default()
        });
        let end = SensorReading {
            temp_c: Some(58.0),
            battery_pct: Some(49),
            power_watts: Some(4.0),
            ..SensorReading::default()
        };
        let summary = sess.finish(Duration::from_secs(130), &end);
        assert_eq!(summary.index, 1);
        assert_eq!(summary.duration, Duration::from_secs(120));
        assert_eq!(summary.battery_change, Some((52, 49)));
        assert_eq!(summary.avg_watts, Some(6.0));
        assert_eq!(summary.peak_temp_c, Some(64.0));
        assert_eq!(
            summary.format_power_line().as_deref(),
            Some("52% -> 49% (-3%)  avg 6.0 W  peak 64°C")
        );
    }
}
