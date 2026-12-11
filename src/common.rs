use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct SensorReading {
    pub temp_c: Option<f32>,
    pub temp_source: Option<String>,
    pub battery_pct: Option<u8>,
    pub battery_status: Option<String>,
    pub power_watts: Option<f32>,
    pub lid_closed: Option<bool>,
    pub display_on: Option<bool>,
    pub display_detail: Option<String>,
    pub power_profile: Option<String>,
    pub lid_led_on: Option<bool>,
    pub side_led_status: Option<String>,
    pub net_iface: Option<String>,
}

impl SensorReading {
    pub fn is_discharging(&self) -> bool {
        self.battery_status
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("discharging"))
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidLedMode {
    Heartbeat,
    Blink,
    Breathe,
    Off,
}

impl LidLedMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            LidLedMode::Heartbeat => "heartbeat",
            LidLedMode::Blink => "blink",
            LidLedMode::Breathe => "breathe",
            LidLedMode::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideLedMode {
    Cycle,
    Auto,
    White,
    Orange,
    Amber,
    Off,
}

impl SideLedMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SideLedMode::Cycle => "cycle",
            SideLedMode::Auto => "auto",
            SideLedMode::White => "white",
            SideLedMode::Orange => "orange",
            SideLedMode::Amber => "amber",
            SideLedMode::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WakeConfig {
    pub power_saver: bool,
    pub lid_led: LidLedMode,
    pub side_led: SideLedMode,
    pub bluetooth_off_if_idle: bool,
    pub kbd_backlight_off: bool,
    pub wifi_off_if_idle: bool,
    pub mute_on_lid: bool,
}

#[derive(Debug)]
pub struct ActiveProtection {
    pub summary: Vec<String>,
    pub warnings: Vec<String>,
}

impl fmt::Display for ActiveProtection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.summary.join(", "))
    }
}

pub fn parse_duration(input: &str) -> Result<Duration, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Empty duration".to_string());
    }

    // Plain number means minutes
    if let Ok(mins) = s.parse::<u64>() {
        if mins == 0 {
            return Err("Duration must be greater than 0".to_string());
        }
        return Ok(Duration::from_secs(mins * 60));
    }

    let mut total_secs: u64 = 0;
    let mut num_buf = String::new();
    let mut parsed_any = false;

    for ch in s.chars() {
        if ch.is_ascii_digit() {
            num_buf.push(ch);
        } else if ch.is_whitespace() {
            continue;
        } else {
            if num_buf.is_empty() {
                return Err(format!(
                    "Invalid duration '{input}' (examples: 30m, 2h, 1h30m)"
                ));
            }
            let val: u64 = num_buf
                .parse()
                .map_err(|_| format!("Invalid number in duration '{input}'"))?;
            num_buf.clear();
            let mult = match ch.to_ascii_lowercase() {
                's' => 1,
                'm' => 60,
                'h' => 3600,
                'd' => 86400,
                _ => {
                    return Err(format!(
                        "Unknown time unit '{ch}' in duration '{input}' (use s, m, h, or d)"
                    ));
                }
            };
            total_secs = total_secs
                .checked_add(val.saturating_mul(mult))
                .ok_or_else(|| "Duration is too large".to_string())?;
            parsed_any = true;
        }
    }

    if !num_buf.is_empty() {
        return Err(format!(
            "Missing time unit in duration '{input}' (examples: 30m, 2h, 1h30m)"
        ));
    }
    if !parsed_any || total_secs == 0 {
        return Err("Duration must be greater than 0".to_string());
    }

    Ok(Duration::from_secs(total_secs))
}

pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Writes `text` as an AppleScript string literal. Only a backslash and a double quote need an
/// escape. Rust `{:?}` also writes escapes such as `\u{fe0f}` (in "⚠️"), which AppleScript does
/// not know, so it rejects the script. A line break becomes a space.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn applescript_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        match c {
            '\\' | '"' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '\n' | '\r' => quoted.push(' '),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_duration() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("45m").unwrap(), Duration::from_secs(45 * 60));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("15").unwrap(), Duration::from_secs(900));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("0").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("10x").is_err());
        assert!(parse_duration("1h30").is_err());
    }

    #[test]
    fn applescript_string_escapes_only_quote_and_backslash() {
        assert_eq!(applescript_string("⚠️ Done"), "\"⚠️ Done\"");
        assert_eq!(
            applescript_string(r#"say "hi" in C:\tmp"#),
            r#""say \"hi\" in C:\\tmp""#
        );
        assert_eq!(applescript_string("one\ntwo\r"), "\"one two \"");
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(Duration::from_secs(5)), "00:05");
        assert_eq!(format_duration(Duration::from_secs(125)), "02:05");
        assert_eq!(format_duration(Duration::from_secs(3661)), "01:01:01");
    }
}
