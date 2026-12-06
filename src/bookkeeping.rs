use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::state::SoundKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentOutcome {
    Done,
    Error,
    Canceled,
}

impl AgentOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentOutcome::Done => "done",
            AgentOutcome::Error => "error",
            AgentOutcome::Canceled => "canceled",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" | "err" | "failed" | "fail" => AgentOutcome::Error,
            "canceled" | "cancelled" | "cancel" => AgentOutcome::Canceled,
            _ => AgentOutcome::Done,
        }
    }

    pub fn from_termination_reason(reason: &str) -> Self {
        let upper = reason.trim().to_ascii_uppercase();
        if upper.contains("CANCEL") {
            AgentOutcome::Canceled
        } else if upper.contains("ERROR") || upper.starts_with("MAX_") || upper.contains("FAILED") {
            AgentOutcome::Error
        } else {
            AgentOutcome::Done
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEntry {
    pub id: String,
    pub label: String,
    pub source: String,
    pub detail: Option<String>,
    pub kukka_pane: Option<u64>,
    pub pid: Option<u32>,
    pub started_at: Duration,
    pub last_seen: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedAgent {
    pub id: String,
    pub label: String,
    pub source: String,
    pub detail: Option<String>,
    pub kukka_pane: Option<u64>,
    pub duration: Option<Duration>,
    pub outcome: AgentOutcome,
    pub finished_at: Duration,
}

#[derive(Debug, Clone, Copy)]
pub struct BookkeeperConfig {
    pub idle_grace: Duration,
    pub agent_ttl: Duration,
    pub auto_suspend_when_idle: bool,
    pub max_recent: usize,
}

impl Default for BookkeeperConfig {
    fn default() -> Self {
        Self {
            idle_grace: Duration::from_secs(30),
            agent_ttl: Duration::from_secs(3600),
            auto_suspend_when_idle: true,
            max_recent: 20,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartEffects {
    pub is_new: bool,
    pub active_count: usize,
    pub canceled_idle_countdown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopEffects {
    pub was_tracked: bool,
    pub label: String,
    pub source: String,
    pub detail: Option<String>,
    pub kukka_pane: Option<u64>,
    pub remaining_active: usize,
    pub duration: Option<Duration>,
    pub sound: Option<SoundKind>,
    pub started_idle_countdown: bool,
    pub should_release_guard_now: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickEffects {
    pub pruned: Vec<AgentEntry>,
    pub suspend_idle: bool,
    pub started_idle_countdown: bool,
    pub should_release_guard_now: bool,
}

/// Pure, hardware-free start/stop bookkeeping state machine for active AI agents.
#[derive(Debug, Clone)]
pub struct Bookkeeper {
    config: BookkeeperConfig,
    active: BTreeMap<String, AgentEntry>,
    recent: VecDeque<FinishedAgent>,
    peak_active_since_idle: usize,
    idle_since: Option<Duration>,
    safety_tripped: bool,
}

impl Bookkeeper {
    pub fn new(config: BookkeeperConfig) -> Self {
        Self {
            config,
            active: BTreeMap::new(),
            recent: VecDeque::new(),
            peak_active_since_idle: 0,
            idle_since: None,
            safety_tripped: false,
        }
    }

    pub fn active_agents(&self) -> Vec<&AgentEntry> {
        self.active.values().collect()
    }

    pub fn recent_finished(&self) -> Vec<&FinishedAgent> {
        self.recent.iter().collect()
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    pub fn is_safety_tripped(&self) -> bool {
        self.safety_tripped
    }

    pub fn idle_remaining(&self, now: Duration) -> Option<Duration> {
        let since = self.idle_since?;
        let elapsed = now.saturating_sub(since);
        Some(self.config.idle_grace.saturating_sub(elapsed))
    }

    pub fn should_hold_guard(&self, lid_closed: bool, manual_holders: usize) -> bool {
        if manual_holders > 0 || self.safety_tripped {
            return false;
        }
        !self.active.is_empty() || (lid_closed && self.idle_since.is_some())
    }

    pub fn on_start(
        &mut self,
        now: Duration,
        id: String,
        label: String,
        source: String,
        detail: Option<String>,
        kukka_pane: Option<u64>,
        pid: Option<u32>,
        lid_closed: bool,
    ) -> StartEffects {
        let canceled_idle_countdown = self.idle_since.take().is_some();
        if !lid_closed {
            self.safety_tripped = false;
        }

        let is_new = if let Some(entry) = self.active.get_mut(&id) {
            entry.last_seen = now;
            if !label.is_empty() {
                entry.label = label;
            }
            if !source.is_empty() {
                entry.source = source;
            }
            if detail.is_some() {
                entry.detail = detail;
            }
            if kukka_pane.is_some() {
                entry.kukka_pane = kukka_pane;
            }
            if pid.is_some() {
                entry.pid = pid;
            }
            false
        } else {
            self.active.insert(
                id.clone(),
                AgentEntry {
                    id,
                    label,
                    source,
                    detail,
                    kukka_pane,
                    pid,
                    started_at: now,
                    last_seen: now,
                },
            );
            true
        };

        let active_count = self.active.len();
        if active_count > self.peak_active_since_idle {
            self.peak_active_since_idle = active_count;
        }

        StartEffects {
            is_new,
            active_count,
            canceled_idle_countdown,
        }
    }

    pub fn on_stop(
        &mut self,
        now: Duration,
        id: &str,
        fallback_label: &str,
        fallback_source: &str,
        detail: Option<String>,
        kukka_pane: Option<u64>,
        outcome: AgentOutcome,
        lid_closed: bool,
    ) -> StopEffects {
        let removed = self.active.remove(id);
        let was_tracked = removed.is_some();
        let remaining_active = self.active.len();

        let (label, source, resolved_detail, resolved_pane, duration) = match removed {
            Some(entry) => (
                entry.label,
                entry.source,
                detail.or(entry.detail),
                kukka_pane.or(entry.kukka_pane),
                Some(now.saturating_sub(entry.started_at)),
            ),
            None => (
                fallback_label.to_string(),
                fallback_source.to_string(),
                detail,
                kukka_pane,
                None,
            ),
        };

        self.recent.push_front(FinishedAgent {
            id: id.to_string(),
            label: label.clone(),
            source: source.clone(),
            detail: resolved_detail.clone(),
            kukka_pane: resolved_pane,
            duration,
            outcome,
            finished_at: now,
        });
        while self.recent.len() > self.config.max_recent {
            self.recent.pop_back();
        }

        let all_done_transition = was_tracked && remaining_active == 0;
        let had_multiple = self.peak_active_since_idle > 1;
        if remaining_active == 0 {
            self.peak_active_since_idle = 0;
        }

        let sound = match outcome {
            AgentOutcome::Canceled => None,
            AgentOutcome::Error => Some(SoundKind::AgentError),
            AgentOutcome::Done => {
                if all_done_transition && (lid_closed || had_multiple) {
                    Some(SoundKind::AllAgentsDone)
                } else {
                    Some(SoundKind::AgentDone)
                }
            }
        };

        let started_idle_countdown =
            all_done_transition && lid_closed && self.config.auto_suspend_when_idle;
        if started_idle_countdown {
            self.idle_since = Some(now);
        } else if remaining_active == 0 && !lid_closed {
            self.idle_since = None;
        }

        let should_release_guard_now = remaining_active == 0 && !lid_closed;

        StopEffects {
            was_tracked,
            label,
            source,
            detail: resolved_detail,
            kukka_pane: resolved_pane,
            remaining_active,
            duration,
            sound,
            started_idle_countdown,
            should_release_guard_now,
        }
    }

    /// Called when the lid opens. Cancels any pending idle-suspend countdown and clears
    /// safety-trip lockouts. Returns `true` if no agents remain and the wake guard can be released.
    pub fn on_lid_opened(&mut self) -> bool {
        self.idle_since = None;
        self.safety_tripped = false;
        self.active.is_empty()
    }

    pub fn on_safety_trip(&mut self) {
        self.safety_tripped = true;
        self.idle_since = None;
    }

    pub fn on_clear(&mut self, lid_closed: bool) -> (usize, bool) {
        let count = self.active.len();
        self.active.clear();
        self.peak_active_since_idle = 0;
        self.idle_since = None;
        self.safety_tripped = false;
        (count, !lid_closed || count > 0)
    }

    pub fn tick<F>(&mut self, now: Duration, lid_closed: bool, is_pid_alive: F) -> TickEffects
    where
        F: Fn(u32) -> bool,
    {
        let mut stale_ids = Vec::new();
        for (id, entry) in &self.active {
            let pid_dead = entry.pid.is_some_and(|pid| !is_pid_alive(pid));
            let ttl_expired = !self.config.agent_ttl.is_zero()
                && now.saturating_sub(entry.last_seen) >= self.config.agent_ttl;
            if pid_dead || ttl_expired {
                stale_ids.push(id.clone());
            }
        }

        let had_active = !self.active.is_empty();
        let mut pruned = Vec::new();
        for id in stale_ids {
            if let Some(entry) = self.active.remove(&id) {
                pruned.push(entry);
            }
        }

        let mut started_idle_countdown = false;
        let mut should_release_guard_now = false;

        if had_active && self.active.is_empty() {
            self.peak_active_since_idle = 0;
            if lid_closed && self.config.auto_suspend_when_idle {
                if self.idle_since.is_none() {
                    self.idle_since = Some(now);
                    started_idle_countdown = true;
                }
            } else {
                self.idle_since = None;
                should_release_guard_now = true;
            }
        }

        let mut suspend_idle = false;
        if let Some(since) = self.idle_since {
            if !lid_closed || !self.active.is_empty() {
                self.idle_since = None;
                if self.active.is_empty() && !lid_closed {
                    should_release_guard_now = true;
                }
            } else if now.saturating_sub(since) >= self.config.idle_grace {
                self.idle_since = None;
                suspend_idle = true;
            }
        }

        TickEffects {
            pruned,
            suspend_idle,
            started_idle_countdown,
            should_release_guard_now,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    Start,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    Start {
        id: String,
        label: String,
        source: String,
        detail: Option<String>,
    },
    KeepAlive {
        id: String,
        label: String,
        source: String,
        detail: Option<String>,
    },
    Stop {
        id: String,
        label: String,
        source: String,
        detail: Option<String>,
        outcome: AgentOutcome,
    },
}

fn short_label_from_path(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(sanitize_field(name))
}

pub fn sanitize_field(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '\t' | '\r' | '\n' => ' ',
            other => other,
        })
        .collect();
    cleaned.trim().to_string()
}

pub fn truncate_snippet(raw: &str, max_chars: usize) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let count = collapsed.chars().count();
    if count <= max_chars {
        Some(collapsed)
    } else {
        let keep = max_chars.saturating_sub(3);
        let prefix: String = collapsed.chars().take(keep).collect();
        Some(format!("{}...", prefix.trim_end()))
    }
}

pub fn notification_id(agent_id: &str) -> String {
    format!("agentleman-{}", sanitize_field(agent_id))
}

/// Formats a concise desktop notification `(summary, body)` when an agent stops.
pub fn format_stop_notification(
    label: &str,
    source: &str,
    outcome: AgentOutcome,
    duration: Option<Duration>,
    detail: Option<&str>,
    remaining_active: usize,
    idle_suspend_secs: Option<u64>,
) -> (String, String) {
    let dur_suffix = duration
        .map(|d| format!(" ({})", crate::common::format_duration(d)))
        .unwrap_or_default();
    let verb = match outcome {
        AgentOutcome::Error => "stopped with error",
        AgentOutcome::Canceled => "canceled",
        AgentOutcome::Done => "finished",
    };
    let summary = format!("{label} {verb}{dur_suffix}");

    let mut lines = Vec::new();
    if let Some(d) = detail.and_then(|s| truncate_snippet(s, 90)) {
        lines.push(d);
    }

    let mut meta = Vec::new();
    if !source.is_empty() {
        meta.push(format!("[{source}]"));
    }
    if let Some(secs) = idle_suspend_secs {
        meta.push(format!("All agents done, suspending in {secs}s."));
    } else if remaining_active == 1 {
        meta.push("1 other agent still running.".to_string());
    } else if remaining_active > 1 {
        meta.push(format!("{remaining_active} other agents still running."));
    }

    if !meta.is_empty() {
        lines.push(meta.join(" "));
    }

    let body = if lines.is_empty() {
        format!("{label} ({}).", outcome.as_str())
    } else {
        lines.join("\n")
    };

    (summary, body)
}

/// Parses a hook JSON payload (Antigravity CLI `agy` or Claude Code) from stdin into a
/// normalized `HookAction`. Never fails on empty or malformed JSON.
pub fn parse_hook_payload(
    raw_stdin: &str,
    event: HookEvent,
    source_hint: Option<&str>,
) -> HookAction {
    let parsed: Option<Value> = serde_json::from_str(raw_stdin.trim()).ok();
    let obj = parsed.as_ref().and_then(Value::as_object);

    let inferred_source = if let Some(s) = source_hint.filter(|s| !s.is_empty() && *s != "auto") {
        s.to_string()
    } else if obj
        .is_some_and(|m| m.contains_key("conversationId") || m.contains_key("hookEventName"))
    {
        "agy".to_string()
    } else if obj.is_some_and(|m| m.contains_key("session_id") || m.contains_key("hook_event_name"))
    {
        "claude".to_string()
    } else {
        "agent".to_string()
    };

    let id = obj
        .and_then(|m| {
            m.get("conversationId")
                .or_else(|| m.get("session_id"))
                .or_else(|| m.get("sessionId"))
                .and_then(Value::as_str)
        })
        .map(sanitize_field)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{inferred_source}-default"));

    let label = obj
        .and_then(|m| {
            m.get("cwd")
                .and_then(Value::as_str)
                .and_then(short_label_from_path)
                .or_else(|| {
                    m.get("workspacePaths")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(Value::as_str)
                        .and_then(short_label_from_path)
                })
        })
        .unwrap_or_else(|| inferred_source.clone());

    let detail = obj
        .and_then(|m| {
            m.get("lastUserInput")
                .or_else(|| m.get("prompt"))
                .and_then(Value::as_str)
        })
        .and_then(|s| truncate_snippet(s, 90));

    match event {
        HookEvent::Start => HookAction::Start {
            id,
            label,
            source: inferred_source,
            detail,
        },
        HookEvent::Stop => {
            let outcome = obj
                .and_then(|m| m.get("terminationReason").and_then(Value::as_str))
                .map(AgentOutcome::from_termination_reason)
                .unwrap_or_else(|| {
                    let has_err = obj
                        .and_then(|m| m.get("error").and_then(Value::as_str))
                        .is_some_and(|s| !s.trim().is_empty());
                    if has_err {
                        AgentOutcome::Error
                    } else {
                        AgentOutcome::Done
                    }
                });

            let fully_idle = obj
                .and_then(|m| m.get("fullyIdle").and_then(Value::as_bool))
                .unwrap_or(true);

            // If agy pauses a turn while background tasks/subagents are still running,
            // keep the agent active instead of stopping and suspending prematurely.
            if !fully_idle && outcome == AgentOutcome::Done {
                HookAction::KeepAlive {
                    id,
                    label,
                    source: inferred_source,
                    detail,
                }
            } else {
                HookAction::Stop {
                    id,
                    label,
                    source: inferred_source,
                    detail,
                    outcome,
                }
            }
        }
    }
}

/// Returns the JSON response stdout expected by the hook host so it never blocks.
pub fn hook_stdout_response(event: HookEvent, source: &str) -> &'static str {
    match (event, source) {
        (HookEvent::Stop, "agy") => r#"{"decision":"stop"}"#,
        _ => "{}",
    }
}

/// Inspected metadata about the agent CLI process hosting a lifecycle hook.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookHostProcess {
    /// Process ID of the hosting agent process (`agy`, `claude`), if found.
    pub pid: Option<u32>,
    /// Canonical agent CLI name (`"agy"` or `"claude"`), if found.
    pub name: Option<String>,
    /// Full argv of the hosting agent process.
    pub args: Vec<String>,
    /// Whether the hosting agent process has a controlling terminal (`tty_nr != 0`).
    pub has_tty: Option<bool>,
    /// Whether another agent CLI process exists higher up in the ancestor chain
    /// (separated by a non-agent process or using a different agent binary, so
    /// direct same-name shims/wrappers like Volta/asdf/mise do not false-positive).
    pub has_agent_ancestor: bool,
    /// Whether the hosting agent process itself had `AGY_NESTED_DELEGATE` set.
    pub host_nested_delegate_env: bool,
    /// Explicit opt-out/opt-in found in the hosting process environ (fallback if hook env was scrubbed).
    pub host_ignore_env: bool,
    pub host_force_env: bool,
}

/// Pure environment + ancestor-process inputs used to distinguish interactive user agent
/// sessions from background daemons, nested delegations, and one-shot `-p` automations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookEnvContext {
    /// `AGENTLEMAN_IGNORE` or `AGENTLEMAN_DISABLE` is truthy in hook env.
    pub ignore: bool,
    /// `AGENTLEMAN_FORCE` or `AGENTLEMAN_TRACK` is truthy in hook env.
    pub force: bool,
    /// `AGY_NESTED_DELEGATE` is truthy in hook env.
    pub agy_nested_delegate: bool,
    /// Inspected hosting agent CLI process (if found in `/proc` ancestors).
    pub host: HookHostProcess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookFilterDecision {
    Track,
    Ignore(&'static str),
}

pub fn parse_env_truthy(val: Option<&str>) -> bool {
    matches!(
        val.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Parses `(ppid, tty_nr)` from Linux `/proc/<pid>/stat`, safely handling process names
/// that contain spaces or parentheses.
pub fn parse_proc_stat_ppid_tty(stat: &str) -> Option<(u32, i32)> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    let mut fields = rest.split_ascii_whitespace();
    let _state = fields.next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    let _pgrp = fields.next()?;
    let _session = fields.next()?;
    let tty_nr: i32 = fields.next()?.parse().ok()?;
    Some((ppid, tty_nr))
}

/// Parses NUL-separated `/proc/<pid>/cmdline` bytes into argv strings, trimming all
/// trailing NUL padding (e.g. when a runtime rewrites `process.title`).
pub fn parse_proc_cmdline(bytes: &[u8]) -> Vec<String> {
    let mut trimmed = bytes;
    while let Some(rest) = trimmed.strip_suffix(b"\0") {
        trimmed = rest;
    }
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Looks up `KEY` in NUL-separated `/proc/<pid>/environ` bytes.
pub fn lookup_proc_environ<'a>(bytes: &'a [u8], key: &str) -> Option<&'a str> {
    let prefix = key.as_bytes();
    for entry in bytes.split(|&b| b == 0) {
        if entry.len() > prefix.len()
            && entry[..prefix.len()] == *prefix
            && entry[prefix.len()] == b'='
        {
            return std::str::from_utf8(&entry[prefix.len() + 1..]).ok();
        }
    }
    None
}

fn path_basename(raw: &str) -> Option<&str> {
    Path::new(raw.trim()).file_name().and_then(|s| s.to_str())
}

fn first_js_script_arg_index(args: &[String]) -> Option<usize> {
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return args.get(i + 1).map(|_| i + 1);
        }
        if !a.starts_with('-') {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Identifies whether a process is an `agy` or `claude` CLI binary (including Node/Bun-wrapped
/// `claude` / `claude-code/cli.js` invocations).
pub fn classify_agent_cli_process(comm: &str, args: &[String]) -> Option<&'static str> {
    let argv0_base = args.first().and_then(|a| path_basename(a));
    for candidate in [argv0_base, Some(comm.trim())].into_iter().flatten() {
        match candidate {
            "agy" => return Some("agy"),
            "claude" => return Some("claude"),
            _ => {}
        }
    }
    if matches!(argv0_base, Some("node" | "nodejs" | "bun" | "deno")) {
        if let Some(idx) = first_js_script_arg_index(args) {
            let script = args[idx].as_str();
            let script_base = path_basename(script);
            match script_base {
                Some("claude" | "claude.js" | "claude.mjs" | "claude.cjs") => {
                    return Some("claude");
                }
                Some("agy") => return Some("agy"),
                Some("cli.js" | "cli.mjs" | "cli.cjs")
                    if script.contains("claude-code") || script.contains("claude_code") =>
                {
                    return Some("claude");
                }
                _ => {}
            }
        }
    }
    None
}

fn flag_takes_required_value(arg: &str) -> bool {
    matches!(
        arg,
        "-i" | "--prompt-interactive"
            | "--model"
            | "--mode"
            | "--effort"
            | "--project"
            | "--agent"
            | "--add-dir"
            | "--log-file"
            | "--settings"
            | "--print-timeout"
            | "--permission-mode"
            | "--append-system-prompt"
            | "--system-prompt"
            | "--max-turns"
            | "--allowedTools"
            | "--disallowedTools"
            | "--fallback-model"
            | "--mcp-config"
            | "--session-id"
    )
}

fn flag_takes_optional_value(arg: &str) -> bool {
    matches!(arg, "-r" | "--resume" | "--conversation")
}

/// Returns `true` if `args` represent a non-interactive / programmatic CLI invocation
/// (`-p`, `--print`, `--prompt`, `--output-format`, `--input-format`, `--json-schema`,
/// or `acp` stdio server), while allowing interactive modes such as `-i` / `--prompt-interactive`.
pub fn is_non_interactive_agent_args(args: &[String]) -> bool {
    if args.len() <= 1 {
        return false;
    }

    // Skip argv[0] (and runtime flags + script path if invoked via node/bun/deno)
    let mut start_idx = 1;
    if matches!(
        args.first().and_then(|a| path_basename(a)),
        Some("node" | "nodejs" | "bun" | "deno")
    ) {
        if let Some(script_idx) = first_js_script_arg_index(args) {
            start_idx = script_idx + 1;
        }
    }

    let mut i = start_idx;
    let mut saw_positional = false;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if arg == "-p"
            || arg == "-cp"
            || arg == "-pc"
            || arg == "--print"
            || arg == "--prompt"
            || arg == "--output-format"
            || arg == "--input-format"
            || arg == "--json-schema"
            || arg.starts_with("-p=")
            || arg.starts_with("--print=")
            || arg.starts_with("--prompt=")
            || arg.starts_with("--output-format=")
            || arg.starts_with("--input-format=")
            || arg.starts_with("--json-schema=")
        {
            return true;
        }
        if flag_takes_required_value(arg) {
            i += 2;
            continue;
        }
        if flag_takes_optional_value(arg) {
            if args.get(i + 1).is_some_and(|next| !next.starts_with('-')) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if !arg.starts_with('-') && !saw_positional {
            saw_positional = true;
            if arg == "acp" {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Decides whether a lifecycle hook event belongs to an interactive user session that
/// `agentleman` should track and notify on, or an automated/background/nested invocation
/// that should be ignored silently.
pub fn should_track_hook(ctx: &HookEnvContext) -> HookFilterDecision {
    if ctx.ignore || ctx.host.host_ignore_env {
        return HookFilterDecision::Ignore("AGENTLEMAN_IGNORE");
    }
    // Nested delegations and child agents spawned inside an outer agent stay ignored even if
    // the parent interactive session happened to set AGENTLEMAN_FORCE=1.
    if ctx.agy_nested_delegate || ctx.host.host_nested_delegate_env {
        return HookFilterDecision::Ignore("nested delegate");
    }
    if ctx.host.has_agent_ancestor {
        return HookFilterDecision::Ignore("nested inside another agent");
    }
    if ctx.force || ctx.host.host_force_env {
        return HookFilterDecision::Track;
    }
    if is_non_interactive_agent_args(&ctx.host.args) {
        return HookFilterDecision::Ignore("non-interactive print/batch CLI mode");
    }
    if ctx.host.name.is_some() && ctx.host.has_tty == Some(false) {
        return HookFilterDecision::Ignore("headless background process (no TTY)");
    }
    HookFilterDecision::Track
}

/// Merges the `agentleman` lifecycle hook entry into an Antigravity CLI `hooks.json` document
/// without disturbing any other user hooks.
pub fn merge_agy_hooks_json(existing: Option<&str>, binary_path: &str) -> Result<String, String> {
    let mut root: Map<String, Value> = match existing {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(raw)
            .map_err(|e| format!("failed to parse existing hooks.json: {e}"))?
            .as_object()
            .cloned()
            .ok_or_else(|| "existing hooks.json root must be a JSON object".to_string())?,
        _ => Map::new(),
    };

    let start_cmd = format!("{binary_path} hook start --source agy");
    let stop_cmd = format!("{binary_path} hook stop --source agy");

    root.insert(
        "agentleman".to_string(),
        json!({
            "PreInvocation": [
                {
                    "type": "command",
                    "command": start_cmd,
                    "timeout": 5
                }
            ],
            "Stop": [
                {
                    "type": "command",
                    "command": stop_cmd,
                    "timeout": 5
                }
            ]
        }),
    );

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("failed to serialize hooks.json: {e}"))?;
    rendered.push('\n');
    Ok(rendered)
}

/// Removes the `agentleman` key from `hooks.json`. Returns `Ok(None)` if the object becomes empty.
pub fn remove_agy_hooks_json(existing: &str) -> Result<Option<String>, String> {
    let mut root = serde_json::from_str::<Value>(existing)
        .map_err(|e| format!("failed to parse existing hooks.json: {e}"))?
        .as_object()
        .cloned()
        .ok_or_else(|| "existing hooks.json root must be a JSON object".to_string())?;

    root.remove("agentleman");
    if root.is_empty() {
        return Ok(None);
    }
    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("failed to serialize hooks.json: {e}"))?;
    rendered.push('\n');
    Ok(Some(rendered))
}

fn is_agentleman_claude_hook_group(entry: &Value) -> bool {
    entry
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().any(|h| {
                h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|cmd| cmd.contains("agentleman hook "))
            })
        })
}

/// Idempotently merges `UserPromptSubmit` and `Stop` hooks into Claude Code `settings.json`.
pub fn merge_claude_settings_json(
    existing: Option<&str>,
    binary_path: &str,
) -> Result<String, String> {
    let mut root: Map<String, Value> = match existing {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(raw)
            .map_err(|e| format!("failed to parse existing Claude settings.json: {e}"))?
            .as_object()
            .cloned()
            .ok_or_else(|| {
                "existing Claude settings.json root must be a JSON object".to_string()
            })?,
        _ => Map::new(),
    };

    let hooks_val = root
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks_obj = hooks_val
        .as_object_mut()
        .ok_or_else(|| "Claude settings.json 'hooks' field must be an object".to_string())?;

    let start_cmd = format!("{binary_path} hook start --source claude");
    let stop_cmd = format!("{binary_path} hook stop --source claude");

    for (event_name, cmd) in [("UserPromptSubmit", start_cmd), ("Stop", stop_cmd)] {
        let arr_val = hooks_obj
            .entry(event_name.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let arr = arr_val
            .as_array_mut()
            .ok_or_else(|| format!("Claude hooks.{event_name} must be an array"))?;
        arr.retain(|entry| !is_agentleman_claude_hook_group(entry));
        arr.push(json!({
            "hooks": [
                {
                    "type": "command",
                    "command": cmd
                }
            ]
        }));
    }

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("failed to serialize Claude settings.json: {e}"))?;
    rendered.push('\n');
    Ok(rendered)
}

/// Removes `agentleman` hooks from Claude Code `settings.json` while preserving all other settings.
pub fn remove_claude_settings_json(existing: &str) -> Result<String, String> {
    let mut root = serde_json::from_str::<Value>(existing)
        .map_err(|e| format!("failed to parse existing Claude settings.json: {e}"))?
        .as_object()
        .cloned()
        .ok_or_else(|| "existing Claude settings.json root must be a JSON object".to_string())?;

    if let Some(hooks_obj) = root.get_mut("hooks").and_then(Value::as_object_mut) {
        for event_name in ["UserPromptSubmit", "Stop"] {
            if let Some(arr) = hooks_obj.get_mut(event_name).and_then(Value::as_array_mut) {
                arr.retain(|entry| !is_agentleman_claude_hook_group(entry));
            }
            if hooks_obj
                .get(event_name)
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            {
                hooks_obj.remove(event_name);
            }
        }
        if hooks_obj.is_empty() {
            root.remove("hooks");
        }
    }

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("failed to serialize Claude settings.json: {e}"))?;
    rendered.push('\n');
    Ok(rendered)
}

/// Generates the systemd user service unit file for `agentleman daemon`.
pub fn render_systemd_unit(binary_path: &str) -> String {
    format!(
        "[Unit]\n\
Description=agentleman - Keep laptop awake with lid closed while AI agents run\n\
PartOf=graphical-session.target\n\
After=graphical-session.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={binary_path} daemon\n\
Restart=on-failure\n\
RestartSec=2\n\
\n\
[Install]\n\
WantedBy=graphical-session.target\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_bookkeeper() -> Bookkeeper {
        Bookkeeper::new(BookkeeperConfig {
            idle_grace: Duration::from_secs(30),
            agent_ttl: Duration::from_secs(600),
            auto_suspend_when_idle: true,
            max_recent: 5,
        })
    }

    #[test]
    fn start_is_idempotent_and_tracks_active_agents() {
        let mut bk = test_bookkeeper();
        assert!(!bk.should_hold_guard(false, 0));

        let s1 = bk.on_start(
            Duration::from_secs(10),
            "conv-1".into(),
            "agentleman".into(),
            "agy".into(),
            Some("Fix tests".into()),
            Some(80),
            None,
            false,
        );
        assert!(s1.is_new);
        assert_eq!(s1.active_count, 1);
        assert!(bk.should_hold_guard(false, 0));

        // Repeated PreInvocation refreshes last_seen without duplicating
        let s2 = bk.on_start(
            Duration::from_secs(25),
            "conv-1".into(),
            "agentleman".into(),
            "agy".into(),
            None,
            None,
            None,
            false,
        );
        assert!(!s2.is_new);
        assert_eq!(s2.active_count, 1);
        assert_eq!(bk.active_agents()[0].started_at, Duration::from_secs(10));
        assert_eq!(bk.active_agents()[0].last_seen, Duration::from_secs(25));
        assert_eq!(bk.active_agents()[0].detail.as_deref(), Some("Fix tests"));
        assert_eq!(bk.active_agents()[0].kukka_pane, Some(80));
    }

    #[test]
    fn stop_plays_agent_done_while_others_run_and_all_done_on_last_when_closed() {
        let mut bk = test_bookkeeper();
        bk.on_start(
            Duration::from_secs(0),
            "a".into(),
            "repo-a".into(),
            "agy".into(),
            None,
            Some(12),
            None,
            false,
        );
        bk.on_start(
            Duration::from_secs(5),
            "b".into(),
            "repo-b".into(),
            "agy".into(),
            None,
            Some(34),
            None,
            false,
        );

        // Lid closes, agent a finishes -> AgentDone, stays awake, no idle countdown yet
        let eff1 = bk.on_stop(
            Duration::from_secs(40),
            "a",
            "repo-a",
            "agy",
            None,
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(eff1.was_tracked);
        assert_eq!(eff1.kukka_pane, Some(12));
        assert_eq!(eff1.remaining_active, 1);
        assert_eq!(eff1.duration, Some(Duration::from_secs(40)));
        assert_eq!(eff1.sound, Some(SoundKind::AgentDone));
        assert!(!eff1.started_idle_countdown);
        assert!(bk.should_hold_guard(true, 0));

        // Agent b finishes -> AllAgentsDone + starts 30s idle countdown
        let eff2 = bk.on_stop(
            Duration::from_secs(50),
            "b",
            "repo-b",
            "agy",
            None,
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(eff2.was_tracked);
        assert_eq!(eff2.kukka_pane, Some(34));
        assert_eq!(eff2.remaining_active, 0);
        assert_eq!(eff2.sound, Some(SoundKind::AllAgentsDone));
        assert!(eff2.started_idle_countdown);
        assert!(!eff2.should_release_guard_now);
        assert!(bk.should_hold_guard(true, 0));
        assert_eq!(
            bk.idle_remaining(Duration::from_secs(60)),
            Some(Duration::from_secs(20))
        );

        // At 79s (29s after finish) -> not yet suspending
        let t1 = bk.tick(Duration::from_secs(79), true, |_| true);
        assert!(!t1.suspend_idle);

        // At 80s (30s after finish) -> suspend!
        let t2 = bk.tick(Duration::from_secs(80), true, |_| true);
        assert!(t2.suspend_idle);
        assert!(!bk.should_hold_guard(true, 0));
    }

    #[test]
    fn new_agent_or_lid_open_cancels_idle_suspend_countdown() {
        let mut bk = test_bookkeeper();
        bk.on_start(
            Duration::from_secs(0),
            "a".into(),
            "repo".into(),
            "agy".into(),
            None,
            None,
            None,
            true,
        );
        let eff = bk.on_stop(
            Duration::from_secs(10),
            "a",
            "repo",
            "agy",
            None,
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(eff.started_idle_countdown);

        // New agent arrives during grace window -> cancels countdown
        let s = bk.on_start(
            Duration::from_secs(20),
            "b".into(),
            "repo".into(),
            "agy".into(),
            None,
            None,
            None,
            true,
        );
        assert!(s.canceled_idle_countdown);
        assert_eq!(bk.idle_remaining(Duration::from_secs(25)), None);

        // Stop b -> restarts countdown, then user opens lid -> cancels and releases guard
        bk.on_stop(
            Duration::from_secs(30),
            "b",
            "repo",
            "agy",
            None,
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(bk.idle_remaining(Duration::from_secs(35)).is_some());
        assert!(bk.on_lid_opened());
        assert_eq!(bk.idle_remaining(Duration::from_secs(36)), None);
        assert!(!bk.should_hold_guard(false, 0));
    }

    #[test]
    fn unknown_stop_still_plays_sound_without_triggering_suspend() {
        let mut bk = test_bookkeeper();
        let eff = bk.on_stop(
            Duration::from_secs(15),
            "unknown-id",
            "proj",
            "agy",
            None,
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(!eff.was_tracked);
        assert_eq!(eff.sound, Some(SoundKind::AgentDone));
        assert!(!eff.started_idle_countdown);
        assert!(!bk.should_hold_guard(true, 0));
    }

    #[test]
    fn canceled_stop_is_silent_and_error_plays_error_chime() {
        let mut bk = test_bookkeeper();
        bk.on_start(
            Duration::ZERO,
            "a".into(),
            "x".into(),
            "agy".into(),
            None,
            None,
            None,
            false,
        );
        let eff = bk.on_stop(
            Duration::from_secs(5),
            "a",
            "x",
            "agy",
            None,
            None,
            AgentOutcome::Canceled,
            false,
        );
        assert_eq!(eff.sound, None);
        assert!(eff.should_release_guard_now);

        bk.on_start(
            Duration::from_secs(10),
            "b".into(),
            "x".into(),
            "agy".into(),
            None,
            None,
            None,
            false,
        );
        let eff_err = bk.on_stop(
            Duration::from_secs(15),
            "b",
            "x",
            "agy",
            None,
            None,
            AgentOutcome::Error,
            false,
        );
        assert_eq!(eff_err.sound, Some(SoundKind::AgentError));
    }

    #[test]
    fn manual_holders_and_safety_trip_yield_guard_control() {
        let mut bk = test_bookkeeper();
        bk.on_start(
            Duration::ZERO,
            "a".into(),
            "x".into(),
            "agy".into(),
            None,
            None,
            None,
            true,
        );
        assert!(bk.should_hold_guard(true, 0));
        assert!(!bk.should_hold_guard(true, 1));

        bk.on_safety_trip();
        assert!(!bk.should_hold_guard(true, 0));
        // Opening lid clears safety trip lockout
        assert!(!bk.on_lid_opened());
        assert!(bk.should_hold_guard(false, 0));
    }

    #[test]
    fn stale_ttl_and_dead_pid_agents_are_pruned() {
        let mut bk = test_bookkeeper();
        bk.on_start(
            Duration::from_secs(0),
            "with-pid".into(),
            "build".into(),
            "cli".into(),
            None,
            None,
            Some(9999),
            false,
        );
        bk.on_start(
            Duration::from_secs(10),
            "no-pid".into(),
            "agy-job".into(),
            "agy".into(),
            None,
            None,
            None,
            false,
        );

        let t1 = bk.tick(Duration::from_secs(20), false, |pid| pid != 9999);
        assert_eq!(t1.pruned.len(), 1);
        assert_eq!(t1.pruned[0].id, "with-pid");
        assert_eq!(bk.active_count(), 1);

        // After TTL (600s since t=10s -> t=610s), second entry expires
        let t2 = bk.tick(Duration::from_secs(610), false, |_| true);
        assert_eq!(t2.pruned.len(), 1);
        assert_eq!(t2.pruned[0].id, "no-pid");
        assert!(t2.should_release_guard_now);
        assert_eq!(bk.active_count(), 0);
    }

    #[test]
    fn parse_agy_and_claude_hook_payloads() {
        let agy_start = r#"{
            "conversationId": "bfa1bf62-aa1b-42c4-aed8-067650ee423d",
            "cwd": "/home/mpa/Projects/agentleman",
            "lastUserInput": "Fix the failing\nunit test",
            "hookEventName": "PreInvocation",
            "invocationNum": 1
        }"#;
        assert_eq!(
            parse_hook_payload(agy_start, HookEvent::Start, Some("agy")),
            HookAction::Start {
                id: "bfa1bf62-aa1b-42c4-aed8-067650ee423d".into(),
                label: "agentleman".into(),
                source: "agy".into(),
                detail: Some("Fix the failing unit test".into()),
            }
        );

        // fullyIdle = false keeps agent active
        let agy_wait = r#"{
            "conversationId": "c1",
            "cwd": "/home/mpa/Projects/agentleman",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        }"#;
        assert_eq!(
            parse_hook_payload(agy_wait, HookEvent::Stop, Some("agy")),
            HookAction::KeepAlive {
                id: "c1".into(),
                label: "agentleman".into(),
                source: "agy".into(),
                detail: None,
            }
        );

        let agy_done = r#"{
            "conversationId": "c1",
            "cwd": "/home/mpa/Projects/agentleman",
            "lastUserInput": "Add desktop notification",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        }"#;
        assert_eq!(
            parse_hook_payload(agy_done, HookEvent::Stop, Some("agy")),
            HookAction::Stop {
                id: "c1".into(),
                label: "agentleman".into(),
                source: "agy".into(),
                detail: Some("Add desktop notification".into()),
                outcome: AgentOutcome::Done,
            }
        );

        let claude_stop = r#"{
            "session_id": "sess-42",
            "cwd": "/home/mpa/Projects/lapmode",
            "hook_event_name": "Stop"
        }"#;
        assert_eq!(
            parse_hook_payload(claude_stop, HookEvent::Stop, None),
            HookAction::Stop {
                id: "sess-42".into(),
                label: "lapmode".into(),
                source: "claude".into(),
                detail: None,
                outcome: AgentOutcome::Done,
            }
        );
    }

    #[test]
    fn format_stop_notification_includes_label_duration_snippet_and_state() {
        let (title, body) = format_stop_notification(
            "lapmode",
            "agy",
            AgentOutcome::Done,
            Some(Duration::from_secs(74)),
            Some("lisää ilmoitus kun agentti valmistuu"),
            1,
            None,
        );
        assert_eq!(title, "lapmode finished (01:14)");
        assert!(body.contains("lisää ilmoitus kun agentti valmistuu"));
        assert!(body.contains("[agy] 1 other agent still running."));

        let (title2, body2) = format_stop_notification(
            "agentleman",
            "agy",
            AgentOutcome::Error,
            None,
            None,
            0,
            Some(30),
        );
        assert_eq!(title2, "agentleman stopped with error");
        assert!(body2.contains("All agents done, suspending in 30s."));

        assert_eq!(
            truncate_snippet("ääkkösiä ja tosi pitkä teksti", 12).as_deref(),
            Some("ääkkösiä...")
        );
    }

    #[test]
    fn merge_and_remove_agy_and_claude_hook_configs() {
        let existing_agy =
            r#"{"other-hook": {"Stop": [{"type": "command", "command": "echo hi"}]}}"#;
        let merged =
            merge_agy_hooks_json(Some(existing_agy), "/home/u/.local/bin/agentleman").unwrap();
        let parsed: Value = serde_json::from_str(&merged).unwrap();
        assert!(parsed.get("other-hook").is_some());
        assert_eq!(
            parsed["agentleman"]["PreInvocation"][0]["command"],
            "/home/u/.local/bin/agentleman hook start --source agy"
        );
        assert_eq!(
            parsed["agentleman"]["Stop"][0]["command"],
            "/home/u/.local/bin/agentleman hook stop --source agy"
        );

        let removed = remove_agy_hooks_json(&merged).unwrap().unwrap();
        let parsed_after: Value = serde_json::from_str(&removed).unwrap();
        assert!(parsed_after.get("other-hook").is_some());
        assert!(parsed_after.get("agentleman").is_none());

        // Claude settings merge is idempotent and preserves existing settings + other hooks
        let existing_claude = r#"{
            "statusLine": {"command": "/home/u/.local/bin/agent-status"},
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "echo existing"}]}]
            }
        }"#;
        let m1 = merge_claude_settings_json(Some(existing_claude), "/home/u/.local/bin/agentleman")
            .unwrap();
        let m2 = merge_claude_settings_json(Some(&m1), "/home/u/.local/bin/agentleman").unwrap();
        assert_eq!(m1, m2);
        let c_val: Value = serde_json::from_str(&m2).unwrap();
        assert_eq!(c_val["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(
            c_val["hooks"]["UserPromptSubmit"].as_array().unwrap().len(),
            1
        );

        let c_rem = remove_claude_settings_json(&m2).unwrap();
        let c_after: Value = serde_json::from_str(&c_rem).unwrap();
        assert_eq!(c_after["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(c_after["hooks"].get("UserPromptSubmit").is_none());
        assert!(c_after.get("statusLine").is_some());
    }

    #[test]
    fn proc_parsers_handle_weird_comm_cmdline_and_environ() {
        let stat = "217852 (agy) S 217467 217852 217467 34831 217852 4194304 100 0";
        assert_eq!(parse_proc_stat_ppid_tty(stat), Some((217467, 34831)));

        let weird = "999 (my (weird) proc) S 123 999 123 0 -1 4194304";
        assert_eq!(parse_proc_stat_ppid_tty(weird), Some((123, 0)));

        let cmd = b"/home/mpa/.local/bin/agy\0--mode\0plan\0-p\0hello\0";
        assert_eq!(
            parse_proc_cmdline(cmd),
            vec!["/home/mpa/.local/bin/agy", "--mode", "plan", "-p", "hello"]
        );
        // Multiple trailing NULs (e.g. rewritten process.title) must be trimmed cleanly
        assert_eq!(parse_proc_cmdline(b"claude\0\0\0\0"), vec!["claude"]);
        assert!(parse_proc_cmdline(b"").is_empty());
        assert!(parse_proc_cmdline(b"\0\0").is_empty());

        let env = b"PATH=/usr/bin\0AGY_NESTED_DELEGATE=1\0KUKKA_PANE=70\0";
        assert_eq!(lookup_proc_environ(env, "KUKKA_PANE"), Some("70"));
        assert_eq!(lookup_proc_environ(env, "AGY_NESTED_DELEGATE"), Some("1"));
        assert_eq!(lookup_proc_environ(env, "MISSING"), None);
    }

    #[test]
    fn classify_agent_cli_and_non_interactive_flags() {
        assert_eq!(
            classify_agent_cli_process("agy", &["agy".into(), "--resume".into(), "abc".into()]),
            Some("agy")
        );
        assert_eq!(
            classify_agent_cli_process(
                "node",
                &[
                    "/usr/bin/node".into(),
                    "--max-old-space-size=4096".into(),
                    "/usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js".into(),
                    "-p".into()
                ]
            ),
            Some("claude")
        );
        assert_eq!(classify_agent_cli_process("zsh", &["-zsh".into()]), None);

        // Interactive user invocations must NOT be flagged as non-interactive
        assert!(!is_non_interactive_agent_args(&[
            "agy".into(),
            "--dangerously-skip-permissions".into(),
            "--resume".into(),
            "2a0377e7".into(),
        ]));
        assert!(!is_non_interactive_agent_args(&[
            "agy".into(),
            "-i".into(),
            "-p".into(),
        ]));
        assert!(!is_non_interactive_agent_args(&[
            "agy".into(),
            "--prompt-interactive".into(),
            "--print".into(),
        ]));
        assert!(!is_non_interactive_agent_args(&[
            "agy".into(),
            "--".into(),
            "-p".into(),
        ]));

        // Automated / programmatic invocations MUST be flagged
        assert!(is_non_interactive_agent_args(&[
            "agy".into(),
            "--mode".into(),
            "plan".into(),
            "--effort".into(),
            "high".into(),
            "--output-format".into(),
            "json".into(),
            "-p".into(),
            "=== HAL IDENTITY ===".into(),
        ]));
        assert!(is_non_interactive_agent_args(&[
            "agy".into(),
            "--model".into(),
            "claude-opus-5-5-high".into(),
            "--mode".into(),
            "plan".into(),
            "-p".into(),
            "Do NOT call any tools. Review this git diff".into(),
        ]));
        // Optional-value -r/--resume must NOT swallow a following -p flag
        assert!(is_non_interactive_agent_args(&[
            "claude".into(),
            "-r".into(),
            "-p".into(),
            "summarize".into(),
        ]));
        assert!(is_non_interactive_agent_args(&[
            "claude".into(),
            "-cp".into(),
            "summarize".into(),
        ]));
        assert!(is_non_interactive_agent_args(&[
            "node".into(),
            "--inspect".into(),
            "/usr/lib/@anthropic-ai/claude-code/cli.js".into(),
            "--output-format=json".into(),
            "summarize".into(),
        ]));
        assert!(is_non_interactive_agent_args(&[
            "agy".into(),
            "acp".into(),
        ]));
    }

    #[test]
    fn should_track_hook_separates_interactive_sessions_from_automations() {
        let interactive = HookEnvContext {
            host: HookHostProcess {
                pid: Some(217852),
                name: Some("agy".into()),
                args: vec!["agy".into(), "--dangerously-skip-permissions".into()],
                has_tty: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(should_track_hook(&interactive), HookFilterDecision::Track);

        // HAL background daemon: headless + -p + AGY_NESTED_DELEGATE=1
        let hal_run = HookEnvContext {
            agy_nested_delegate: true,
            host: HookHostProcess {
                pid: Some(300001),
                name: Some("agy".into()),
                args: vec![
                    "agy".into(),
                    "--mode".into(),
                    "plan".into(),
                    "--output-format".into(),
                    "json".into(),
                    "-p".into(),
                    "=== HAL IDENTITY ===".into(),
                ],
                has_tty: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            should_track_hook(&hal_run),
            HookFilterDecision::Ignore(_)
        ));

        // Nested review run (e.g. lapmode Opus review spawned from interactive agy)
        let nested_review = HookEnvContext {
            host: HookHostProcess {
                pid: Some(216534),
                name: Some("agy".into()),
                args: vec![
                    "agy".into(),
                    "--model".into(),
                    "claude-opus-5-5-high".into(),
                    "--mode".into(),
                    "plan".into(),
                    "-p".into(),
                    "Do NOT call any tools.".into(),
                ],
                has_tty: Some(true),
                has_agent_ancestor: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            should_track_hook(&nested_review),
            HookFilterDecision::Ignore(_)
        ));

        // Headless daemon without -p or AGY_NESTED_DELEGATE still ignored
        let headless_daemon = HookEnvContext {
            host: HookHostProcess {
                pid: Some(400001),
                name: Some("claude".into()),
                args: vec!["claude".into()],
                has_tty: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            should_track_hook(&headless_daemon),
            HookFilterDecision::Ignore(_)
        ));

        // Explicit opt-in overrides standalone -p / headless filters,
        // but does NOT leak into nested delegates or child agents
        let forced_headless = HookEnvContext {
            force: true,
            ..headless_daemon
        };
        assert_eq!(
            should_track_hook(&forced_headless),
            HookFilterDecision::Track
        );

        let forced_nested_still_ignored = HookEnvContext {
            force: true,
            ..nested_review
        };
        assert!(matches!(
            should_track_hook(&forced_nested_still_ignored),
            HookFilterDecision::Ignore(_)
        ));

        // Explicit opt-out always wins
        let ignored = HookEnvContext {
            ignore: true,
            force: true,
            ..interactive
        };
        assert!(matches!(
            should_track_hook(&ignored),
            HookFilterDecision::Ignore(_)
        ));
    }
}
