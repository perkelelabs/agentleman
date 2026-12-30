use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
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

/// One turn of an agent session, as its hooks report it. `id` identifies the session,
/// `label` is the name of the working directory and `detail` is the prompt of the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTurn {
    pub id: String,
    pub label: String,
    pub source: String,
    pub detail: Option<String>,
    pub prompt_id: Option<String>,
}

impl AgentTurn {
    pub fn new(id: &str, label: &str, source: &str) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            source: source.to_string(),
            detail: None,
            prompt_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEntry {
    pub id: String,
    pub label: String,
    pub source: String,
    pub detail: Option<String>,
    pub prompt_id: Option<String>,
    /// A prompt that the user queued during the turn (Claude Code).
    pub queued_detail: Option<String>,
    pub pytty_pane: Option<u64>,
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
    pub prompt_id: Option<String>,
    pub queued_detail: Option<String>,
    pub pytty_pane: Option<u64>,
    pub duration: Option<Duration>,
    pub outcome: AgentOutcome,
    pub finished_at: Duration,
}

#[derive(Debug, Clone, Copy)]
pub struct BookkeeperConfig {
    pub idle_grace: Duration,
    pub agent_ttl: Duration,
    /// Longest time that background commands keep the laptop awake after a turn (0 = never).
    pub background_ttl: Duration,
    pub auto_suspend_when_idle: bool,
    pub max_recent: usize,
}

impl Default for BookkeeperConfig {
    fn default() -> Self {
        Self {
            idle_grace: Duration::from_secs(30),
            agent_ttl: Duration::from_secs(3600),
            background_ttl: Duration::from_secs(7200),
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopEffects {
    pub was_tracked: bool,
    pub label: String,
    pub source: String,
    pub detail: Option<String>,
    pub pytty_pane: Option<u64>,
    pub pid: Option<u32>,
    pub remaining_active: usize,
    pub duration: Option<Duration>,
    pub sound: Option<SoundKind>,
    pub started_idle_countdown: bool,
    pub should_release_guard_now: bool,
}

/// A session whose turn finished while its background commands still run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BackgroundHold {
    pid: Option<u32>,
    since: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickEffects {
    pub pruned: Vec<AgentEntry>,
    /// Sessions whose background commands no longer keep the laptop awake.
    pub expired_background: Vec<String>,
    pub suspend_idle: bool,
    pub started_idle_countdown: bool,
    pub should_release_guard_now: bool,
}

/// Pure, hardware-free start/stop bookkeeping state machine for active AI agents.
#[derive(Debug, Clone)]
pub struct Bookkeeper {
    config: BookkeeperConfig,
    active: BTreeMap<String, AgentEntry>,
    background: BTreeMap<String, BackgroundHold>,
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
            background: BTreeMap::new(),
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

    /// Finished sessions that keep the laptop awake for their background commands.
    pub fn background_ids(&self) -> Vec<&str> {
        self.background.keys().map(String::as_str).collect()
    }

    fn has_work(&self) -> bool {
        !self.active.is_empty() || !self.background.is_empty()
    }

    pub fn is_active(&self, id: &str) -> bool {
        self.active.contains_key(id)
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
        self.has_work() || (lid_closed && self.idle_since.is_some())
    }

    pub fn on_start(
        &mut self,
        now: Duration,
        turn: AgentTurn,
        pytty_pane: Option<u64>,
        pid: Option<u32>,
        keep_alive: bool,
        lid_closed: bool,
    ) -> StartEffects {
        let AgentTurn {
            id,
            label,
            source,
            detail,
            prompt_id,
        } = turn;
        let canceled_idle_countdown = self.idle_since.take().is_some();
        self.background.remove(&id);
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
                if prompt_id.is_some() && prompt_id == entry.prompt_id {
                    // Claude Code runs UserPromptSubmit at once for a prompt that the user queues
                    // during a turn, with the prompt_id of that turn.
                    entry.queued_detail = detail;
                } else {
                    entry.detail = detail;
                    entry.queued_detail = None;
                }
            }
            if prompt_id.is_some() {
                entry.prompt_id = prompt_id;
            }
            if pytty_pane.is_some() {
                entry.pytty_pane = pytty_pane;
            }
            if pid.is_some() {
                entry.pid = pid;
            }
            false
        } else {
            let (queued, previous_stop) = if keep_alive {
                self.take_queued_prompt(&id, prompt_id.as_deref()).unzip()
            } else {
                if detail.is_some() {
                    self.drop_queued_prompt(&id);
                }
                (None, None)
            };
            self.active.insert(
                id.clone(),
                AgentEntry {
                    id,
                    label,
                    source,
                    detail: detail.or(queued),
                    prompt_id,
                    queued_detail: None,
                    pytty_pane,
                    pid,
                    started_at: previous_stop.unwrap_or(now),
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
        turn: AgentTurn,
        pytty_pane: Option<u64>,
        outcome: AgentOutcome,
        lid_closed: bool,
    ) -> StopEffects {
        self.on_stop_with_background(now, turn, pytty_pane, outcome, false, lid_closed)
    }

    /// Stops a turn. With `background_work` the turn is finished for the user, but the session
    /// keeps the laptop awake until its next turn, its exit, or `background_ttl`.
    pub fn on_stop_with_background(
        &mut self,
        now: Duration,
        turn: AgentTurn,
        pytty_pane: Option<u64>,
        outcome: AgentOutcome,
        background_work: bool,
        lid_closed: bool,
    ) -> StopEffects {
        // The label and source of the turn are used only when the session has no entry.
        let AgentTurn {
            id,
            label: fallback_label,
            source: fallback_source,
            detail,
            prompt_id,
        } = turn;
        let removed = self.active.remove(&id);
        let was_tracked = removed.is_some();
        let remaining_active = self.active.len();
        let previous_hold = self.background.remove(&id);
        let was_holding = was_tracked || previous_hold.is_some();
        if background_work && !self.config.background_ttl.is_zero() {
            let pid = removed
                .as_ref()
                .and_then(|entry| entry.pid)
                .or(previous_hold.and_then(|hold| hold.pid));
            self.background
                .insert(id.clone(), BackgroundHold { pid, since: now });
        }

        let (label, source, resolved_detail, resolved_pane, resolved_pid, duration, queued_detail) =
            match removed {
                Some(entry) => (
                    entry.label,
                    entry.source,
                    detail.or(entry.detail),
                    pytty_pane.or(entry.pytty_pane),
                    entry.pid,
                    Some(now.saturating_sub(entry.started_at)),
                    entry.queued_detail,
                ),
                None => {
                    let (queued, previous_stop) =
                        self.take_queued_prompt(&id, prompt_id.as_deref()).unzip();
                    (
                        fallback_label,
                        fallback_source,
                        detail.or(queued),
                        pytty_pane,
                        None,
                        previous_stop.map(|since| now.saturating_sub(since)),
                        None,
                    )
                }
            };

        if was_tracked || outcome != AgentOutcome::Canceled {
            self.recent.push_front(FinishedAgent {
                id,
                label: label.clone(),
                source: source.clone(),
                detail: resolved_detail.clone(),
                prompt_id,
                queued_detail,
                pytty_pane: resolved_pane,
                duration,
                outcome,
                finished_at: now,
            });
            while self.recent.len() > self.config.max_recent {
                self.recent.pop_back();
            }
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
            was_holding && !self.has_work() && lid_closed && self.config.auto_suspend_when_idle;
        if started_idle_countdown {
            self.idle_since = Some(now);
        } else if remaining_active == 0 && !lid_closed {
            self.idle_since = None;
        }

        let should_release_guard_now = !self.has_work() && !lid_closed;

        StopEffects {
            was_tracked,
            label,
            source,
            detail: resolved_detail,
            pytty_pane: resolved_pane,
            pid: resolved_pid,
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
        !self.has_work()
    }

    pub fn on_safety_trip(&mut self) {
        self.safety_tripped = true;
        self.idle_since = None;
    }

    pub fn on_clear(&mut self, lid_closed: bool) -> (usize, bool) {
        let count = self.active.len();
        self.active.clear();
        self.background.clear();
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

        let had_work = self.has_work();
        let mut pruned = Vec::new();
        for id in stale_ids {
            if let Some(entry) = self.active.remove(&id) {
                pruned.push(entry);
            }
        }

        let background_ttl = self.config.background_ttl;
        let mut expired_background = Vec::new();
        self.background.retain(|id, hold| {
            let keep = hold.pid.is_none_or(&is_pid_alive)
                && now.saturating_sub(hold.since) < background_ttl;
            if !keep {
                expired_background.push(id.clone());
            }
            keep
        });

        let mut started_idle_countdown = false;
        let mut should_release_guard_now = false;

        if had_work && !self.has_work() {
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
            if !lid_closed || self.has_work() {
                self.idle_since = None;
                if !self.has_work() && !lid_closed {
                    should_release_guard_now = true;
                }
            } else if now.saturating_sub(since) >= self.config.idle_grace {
                self.idle_since = None;
                suspend_idle = true;
            }
        }

        TickEffects {
            pruned,
            expired_background,
            suspend_idle,
            started_idle_countdown,
            should_release_guard_now,
        }
    }

    /// Claude Code runs no Start hook when it gives a queued prompt to a separate turn, so the
    /// first hook of that turn (a keep-alive or a Stop) finds no entry and has a new prompt_id.
    /// Returns the queued prompt and the time of the previous Stop, once.
    fn take_queued_prompt(
        &mut self,
        id: &str,
        prompt_id: Option<&str>,
    ) -> Option<(String, Duration)> {
        let prompt_id = prompt_id?;
        let previous = self.recent.iter_mut().find(|turn| turn.id == id)?;
        if previous.prompt_id.as_deref() == Some(prompt_id) {
            return None;
        }
        Some((previous.queued_detail.take()?, previous.finished_at))
    }

    /// A new user prompt shows that the previous turn took the queued prompt.
    fn drop_queued_prompt(&mut self, id: &str) {
        if let Some(previous) = self.recent.iter_mut().find(|turn| turn.id == id) {
            previous.queued_detail = None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    Start,
    Stop,
    NeedsInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    Start(AgentTurn),
    KeepAlive(AgentTurn),
    Stop {
        turn: AgentTurn,
        outcome: AgentOutcome,
        /// The start of the last message of the agent in the turn.
        last_message: Option<String>,
        /// Shell commands or monitors of the session still run in the background.
        background_work: bool,
    },
    NeedsInput {
        id: String,
        label: String,
        source: String,
        message: Option<String>,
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

/// Claude Code wraps subagent hand-backs and other machine messages in these elements and
/// submits them as a prompt. They are not text from the user.
fn is_agent_envelope(prompt: &str) -> bool {
    [
        "<agent-message",
        "<task-notification",
        "<cross-session-message",
    ]
    .iter()
    .any(|prefix| prompt.starts_with(prefix))
}

/// Looks for a running task of one of the `types` in the Claude Code `Stop` payload.
fn has_running_task(payload: &Map<String, Value>, types: &[&str]) -> bool {
    payload
        .get("background_tasks")
        .and_then(Value::as_array)
        .is_some_and(|tasks| {
            tasks.iter().any(|task| {
                task.get("status").and_then(Value::as_str) == Some("running")
                    && task
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| types.contains(&kind))
            })
        })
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

/// The name of the agent that the user knows, for the notification title.
fn agent_name(source: &str) -> &str {
    match source {
        "claude" => "Claude",
        "codex" => "Codex",
        "agy" => "Antigravity",
        "" | "agent" => "Agent",
        other => other,
    }
}

/// `<Agent> <event> in <dir>`. The label is the name of the working directory. With no `cwd`,
/// the hook uses the source as the label, so the title does not repeat it. A manual
/// `agentleman start` (source `cli`) names a task, not an agent: `<label> <event>`.
fn notification_title(label: &str, source: &str, event: &str) -> String {
    if source == "cli" && !label.is_empty() {
        return format!("{label} {event}");
    }
    let agent = agent_name(source);
    if label.is_empty() || label == source {
        format!("{agent} {event}")
    } else {
        format!("{agent} {event} in {label}")
    }
}

/// Formats the desktop notification `(summary, body)` when an agent stops. The body shows the
/// start of the last message of the agent, or else the prompt of the user.
pub fn format_stop_notification(
    stop: &StopEffects,
    outcome: AgentOutcome,
    last_message: Option<&str>,
    idle_suspend_secs: Option<u64>,
) -> (String, String) {
    let verb = match outcome {
        AgentOutcome::Error => "stopped with error",
        AgentOutcome::Canceled => "canceled",
        AgentOutcome::Done => "finished",
    };
    let mut summary = notification_title(&stop.label, &stop.source, verb);
    if let Some(duration) = stop.duration {
        summary.push_str(&format!(" ({})", crate::common::format_duration(duration)));
    }

    let text = last_message
        .and_then(|s| truncate_snippet(s, 90))
        .or_else(|| stop.detail.as_deref().and_then(|s| truncate_snippet(s, 90)));
    let state = if let Some(secs) = idle_suspend_secs {
        Some(format!("All agents done, suspending in {secs}s."))
    } else {
        match stop.remaining_active {
            0 => None,
            1 => Some("1 other agent still running.".to_string()),
            n => Some(format!("{n} other agents still running.")),
        }
    };
    let body = [text, state]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");

    (summary, body)
}

/// Formats the desktop notification `(summary, body)` when an agent waits for the user.
pub fn format_needs_input_notification(
    label: &str,
    source: &str,
    message: Option<&str>,
) -> (String, String) {
    (
        notification_title(label, source, "needs input"),
        message.unwrap_or_default().to_string(),
    )
}

/// Parses a hook JSON payload (Antigravity CLI `agy`, Claude Code, or Codex CLI) from stdin
/// into a normalized `HookAction`. Never fails on empty or malformed JSON.
pub fn parse_hook_payload(
    raw_stdin: &str,
    event: HookEvent,
    source_hint: Option<&str>,
) -> HookAction {
    let parsed: Option<Value> = serde_json::from_str(raw_stdin.trim()).ok();
    let obj = parsed.as_ref().and_then(Value::as_object);

    let hook_event_name = obj
        .and_then(|m| m.get("hook_event_name").and_then(Value::as_str))
        .map(str::trim);

    let inferred_source = if let Some(s) = source_hint.filter(|s| !s.is_empty() && *s != "auto") {
        s.to_string()
    } else if obj
        .is_some_and(|m| m.contains_key("conversationId") || m.contains_key("hookEventName"))
    {
        "agy".to_string()
    } else if obj.is_some_and(|m| m.contains_key("session_id") || m.contains_key("hook_event_name"))
    {
        let is_codex = obj.is_some_and(|m| m.contains_key("turn_id"))
            || hook_event_name.is_some_and(|e| e.eq_ignore_ascii_case("interrupt"));
        if is_codex {
            "codex".to_string()
        } else {
            "claude".to_string()
        }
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
        .and_then(|s| truncate_snippet(s, 90))
        .filter(|s| !is_agent_envelope(s));

    let prompt_id = obj
        .and_then(|m| m.get("prompt_id").and_then(Value::as_str))
        .map(sanitize_field)
        .filter(|s| !s.is_empty());

    let turn = AgentTurn {
        id,
        label,
        source: inferred_source,
        detail,
        prompt_id,
    };
    match event {
        HookEvent::Start => HookAction::Start(turn),
        HookEvent::Stop => {
            let outcome = if hook_event_name.is_some_and(|e| e.eq_ignore_ascii_case("interrupt")) {
                AgentOutcome::Canceled
            } else {
                obj.and_then(|m| m.get("terminationReason").and_then(Value::as_str))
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
                    })
            };

            let fully_idle = obj
                .and_then(|m| m.get("fullyIdle").and_then(Value::as_bool))
                .unwrap_or(true);

            // If agy or Claude Code ends a turn while a subagent still runs in the background,
            // keep the agent active instead of stopping and suspending prematurely.
            if (!fully_idle || obj.is_some_and(|m| has_running_task(m, &["subagent", "workflow"])))
                && outcome == AgentOutcome::Done
            {
                HookAction::KeepAlive(turn)
            } else {
                let last_message = obj
                    .and_then(|m| m.get("last_assistant_message").and_then(Value::as_str))
                    .and_then(|s| truncate_snippet(s, 90));
                // Shell commands and monitors can run without end (a dev server), so the turn
                // finishes and they keep only the laptop awake, for a limited time.
                let background_work = outcome == AgentOutcome::Done
                    && obj.is_some_and(|m| has_running_task(m, &["shell", "monitor"]));
                HookAction::Stop {
                    turn,
                    outcome,
                    last_message,
                    background_work,
                }
            }
        }
        HookEvent::NeedsInput => HookAction::NeedsInput {
            id: turn.id,
            label: turn.label,
            source: turn.source,
            message: obj
                .and_then(|m| m.get("message").and_then(Value::as_str))
                .and_then(|s| truncate_snippet(s, 90)),
        },
    }
}

/// Extracts the `cwd` field from a hook JSON payload, if present and non-empty.
pub fn extract_hook_cwd(raw_stdin: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw_stdin.trim()).ok()?;
    parsed
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extracts the `transcript_path` of a hook JSON payload.
pub fn extract_hook_transcript(raw_stdin: &str) -> Option<PathBuf> {
    let parsed: Value = serde_json::from_str(raw_stdin.trim()).ok()?;
    parsed
        .get("transcript_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Returns `true` if the hook JSON payload indicates a subagent event (non-empty `agent_id`).
pub fn payload_is_subagent(raw_stdin: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(raw_stdin.trim()) else {
        return false;
    };
    parsed
        .get("agent_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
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
    /// Process ID of the hosting agent process (`agy`, `claude`, `codex`), if found.
    pub pid: Option<u32>,
    /// Process group ID of the hosting agent process (Linux `/proc/<pid>/stat`), if found.
    pub pgrp: Option<u32>,
    /// Controlling terminal foreground process group ID (Linux `/proc/<pid>/stat`), if found.
    pub tpgid: Option<i32>,
    /// Canonical agent CLI name (`"agy"`, `"claude"`, or `"codex"`), if found.
    pub name: Option<String>,
    /// Full argv of the hosting agent process.
    pub args: Vec<String>,
    /// `PYTTY_PANE` from the hosting agent process environment, if present.
    pub pytty_pane: Option<u64>,
    /// `PYTTY_SOCKET` from the hosting agent process environment, if present.
    pub pytty_socket: Option<PathBuf>,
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
    /// The agent runs without a koppi because the user said so.
    pub is_without_koppi: bool,
    /// Stable path to `agents` when the hosting `codex` process runs inside `agents codex` / `ai`.
    pub agents_proxy: Option<PathBuf>,
    /// Foreground owner PID of the outer `agents`/`ai` PTY proxy when present.
    pub outer_owner_pid: Option<u32>,
}

/// Matched interactive Codex TUI metadata for a workspace directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexTuiMatch {
    /// Unique PyTTY pane ID when every matching interactive Codex TUI agrees on one pane.
    pub pytty_pane: Option<u64>,
    /// `PYTTY_SOCKET` read from the matched Codex TUI process environment, if present.
    pub pytty_socket: Option<PathBuf>,
    /// PID of the matched TUI process itself.
    pub pid: Option<u32>,
    /// Process / foreground pgrp ID to bind PyTTY's restore override to.
    pub owner_pid: Option<u32>,
    /// Full argv of the matched interactive Codex TUI process.
    pub args: Vec<String>,
    /// `true` when at least one matching interactive Codex TUI existed and all were ignored.
    pub all_ignored: bool,
    /// Stable path to `agents` when the matched `codex` TUI runs inside `agents codex` / `ai`.
    pub agents_proxy: Option<PathBuf>,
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
    /// Hook payload explicitly identifies a subagent (`agent_id` present and non-empty).
    pub is_subagent: bool,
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
#[cfg(test)]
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

/// Parses `(ppid, pgrp, tty_nr, tpgid)` from Linux `/proc/<pid>/stat`, safely handling
/// process names that contain spaces or parentheses.
pub fn parse_proc_stat_ids(stat: &str) -> Option<(u32, u32, i32, i32)> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    let mut fields = rest.split_ascii_whitespace();
    let _state = fields.next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    let pgrp: u32 = fields.next()?.parse().ok()?;
    let _session = fields.next()?;
    let tty_nr: i32 = fields.next()?.parse().ok()?;
    let tpgid: i32 = fields.next()?.parse().ok()?;
    Some((ppid, pgrp, tty_nr, tpgid))
}

/// Chooses the process ID to pass as `--pid` to PyTTY's `set-restore-command`.
/// When the process belongs to the controlling terminal's foreground process group,
/// its `pgrp` matches `tcgetpgrp` (handling both direct launches and shell wrapper scripts);
/// otherwise falls back to `pid`.
pub fn pytty_restore_owner_pid(pid: u32, pgrp: Option<u32>, tpgid: Option<i32>) -> u32 {
    match (pgrp, tpgid) {
        (Some(pg), Some(tpg)) if pg > 0 && tpg > 0 && i64::from(pg) == i64::from(tpg) => pg,
        _ => pid,
    }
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

/// Identifies whether a process is an `agy`, `claude`, or `codex` CLI binary (including
/// Node/Bun/Deno-wrapped invocations).
pub fn classify_agent_cli_process(comm: &str, args: &[String]) -> Option<&'static str> {
    let argv0_base = args.first().and_then(|a| path_basename(a));
    for candidate in [argv0_base, Some(comm.trim())].into_iter().flatten() {
        match candidate {
            "agy" => return Some("agy"),
            "claude" => return Some("claude"),
            "codex" => return Some("codex"),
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
                Some("codex" | "codex.js" | "codex.mjs" | "codex.cjs") => {
                    return Some("codex");
                }
                Some("agy") => return Some("agy"),
                Some("cli.js" | "cli.mjs" | "cli.cjs")
                    if script.contains("claude-code") || script.contains("claude_code") =>
                {
                    return Some("claude");
                }
                Some("cli.js" | "cli.mjs" | "cli.cjs")
                    if script.contains("@openai/codex") || script.contains("openai-codex") =>
                {
                    return Some("codex");
                }
                _ => {}
            }
        }
    }
    None
}

fn cli_args_start_index(args: &[String]) -> usize {
    if matches!(
        args.first().and_then(|a| path_basename(a)),
        Some("node" | "nodejs" | "bun" | "deno")
    ) {
        if let Some(script_idx) = first_js_script_arg_index(args) {
            return script_idx + 1;
        }
    }
    1
}

fn codex_flag_takes_required_value(arg: &str) -> bool {
    matches!(
        arg,
        "-c" | "--config"
            | "--enable"
            | "--disable"
            | "--remote"
            | "--remote-auth-token-env"
            | "--env"
            | "-i"
            | "--image"
            | "-m"
            | "--model"
            | "--local-provider"
            | "-p"
            | "--profile"
            | "-s"
            | "--sandbox"
            | "-C"
            | "--cd"
            | "--add-dir"
            | "-a"
            | "--ask-for-approval"
    )
}

/// Extracts the first positional subcommand (if any) from a `codex` CLI argv, skipping global
/// Codex flags and their values (including `-p`/`--profile`, which is interactive in Codex).
pub fn codex_subcommand(args: &[String]) -> Option<&str> {
    if args.len() <= 1 {
        return None;
    }
    let mut i = cli_args_start_index(args);
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            return None;
        }
        if codex_flag_takes_required_value(arg) {
            i += 2;
            continue;
        }
        if !arg.starts_with('-') {
            return Some(arg);
        }
        i += 1;
    }
    None
}

/// Returns `true` when `args` are a `codex app-server` invocation (Codex's shared background
/// daemon that executes hooks on behalf of interactive TUI/IDE clients without its own TTY).
pub fn is_codex_app_server_args(args: &[String]) -> bool {
    codex_subcommand(args) == Some("app-server")
}

/// Resolves the effective workspace directory for an interactive `codex` TUI process, taking
/// `-C` / `--cd` overrides into account on top of `/proc/<pid>/cwd`.
pub fn codex_effective_cwd(args: &[String], proc_cwd: Option<&Path>) -> Option<PathBuf> {
    let mut cd_arg: Option<&str> = None;
    let mut i = cli_args_start_index(args);
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if arg == "-C" || arg == "--cd" {
            if let Some(val) = args.get(i + 1) {
                cd_arg = Some(val.as_str());
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg
            .strip_prefix("--cd=")
            .or_else(|| arg.strip_prefix("-C").filter(|v| !v.is_empty()))
        {
            cd_arg = Some(val);
            i += 1;
            continue;
        }
        if codex_flag_takes_required_value(arg) {
            i += 2;
            continue;
        }
        i += 1;
    }

    match cd_arg {
        Some(raw) if !raw.trim().is_empty() => {
            let p = Path::new(raw.trim());
            if p.is_absolute() {
                Some(p.to_path_buf())
            } else {
                Some(
                    proc_cwd
                        .map(|base| base.join(p))
                        .unwrap_or_else(|| p.to_path_buf()),
                )
            }
        }
        _ => proc_cwd.map(Path::to_path_buf),
    }
}

/// Picks a PyTTY pane ID only when every matching interactive Codex TUI agrees on the same pane
/// (returning `None` if no TUI matched or if another matching TUI has a different/missing pane).
pub fn select_unique_pytty_pane(candidates: &[Option<u64>]) -> Option<u64> {
    let first = (*candidates.first()?)?;
    if candidates.iter().all(|&p| p == Some(first)) {
        Some(first)
    } else {
        None
    }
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
/// or `acp` stdio server for `agy`/`claude`; `exec`/`e`/`review`/`exec-server` for `codex`),
/// while allowing interactive modes such as `agy -i` or `codex -p <profile>`.
pub fn is_non_interactive_agent_args_for(agent_name: Option<&str>, args: &[String]) -> bool {
    if args.len() <= 1 {
        return false;
    }

    let effective_agent = agent_name.or_else(|| classify_agent_cli_process("", args));
    if effective_agent == Some("codex") {
        return matches!(
            codex_subcommand(args),
            Some("exec" | "e" | "review" | "exec-server")
        );
    }

    // Skip argv[0] (and runtime flags + script path if invoked via node/bun/deno)
    let mut i = cli_args_start_index(args);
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

fn is_valid_resume_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && !session_id.starts_with('-')
        && !session_id.ends_with("-default")
        && !session_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

fn preserved_program_name(host_args: &[String], expected_base: &str) -> String {
    let start = cli_args_start_index(host_args);
    if start == 1
        && let Some(first) = host_args.first()
        && path_basename(first) == Some(expected_base)
        && (!first.contains('/') || first.starts_with('/'))
    {
        return first.clone();
    }
    expected_base.to_string()
}

fn is_known_claude_boolean_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--dangerously-skip-permissions"
            | "--allow-dangerously-skip-permissions"
            | "--verbose"
            | "--debug"
            | "--ide"
            | "--chrome"
            | "--no-chrome"
            | "--bare"
            | "--strict-mcp-config"
            | "--no-session-persistence"
            | "--disable-slash-commands"
            | "--allow-remote"
            | "--remote-control"
    )
}

fn is_claude_variadic_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--add-dir"
            | "--allowedTools"
            | "--allowed-tools"
            | "--disallowedTools"
            | "--disallowed-tools"
            | "--mcp-config"
            | "--plugin-dir"
            | "--betas"
    )
}

/// Strips leading `[<*agentleman>, "launch", "--"]` prefixes (and repeats if nested).
pub fn strip_agentleman_launch_prefix(mut argv: &[String]) -> &[String] {
    while let Some(rest) = strip_one_launch_prefix(argv) {
        argv = rest;
    }
    argv
}

fn strip_one_launch_prefix(argv: &[String]) -> Option<&[String]> {
    let [program, launch, rest @ ..] = argv else {
        return None;
    };
    if path_basename(program) != Some("agentleman") || launch != "launch" {
        return None;
    }
    let rest = match rest {
        [flag, rest @ ..] if flag == NO_KOPPI_FLAG || flag == "--no-box" => rest,
        all => all,
    };
    match rest {
        [dashes, rest @ ..] if dashes == "--" => Some(rest),
        _ => None,
    }
}

/// The flag of `agentleman launch` for an agent that is not in a koppi. `--no-box` is its older name.
pub const NO_KOPPI_FLAG: &str = "--no-koppi";
/// The same for `koppi --default`, and how a running agent shows it. The second one is the older name.
pub const NO_KOPPI_ENV: [&str; 2] = ["NO_KOPPI", "KOPPI_NO_BOX"];

/// Keeps the choice of a session without a koppi in its restore command.
pub fn keep_koppi_choice(mut command: Vec<String>, is_without: bool) -> Vec<String> {
    let is_launch = command.get(1).is_some_and(|word| word == "launch")
        && command.get(2).is_some_and(|word| word == "--");
    if is_without && is_launch {
        command.insert(2, NO_KOPPI_FLAG.to_string());
    }
    command
}

/// `AGENTLEMAN_KOPPI_PID` and `AGENTLEMAN_KOPPI_ARGS`: koppi runs the hooks of an agent outside of it, where
/// the process of the koppi stands for the agent. The command is JSON.
pub fn parse_koppi_host(
    pid: Option<&str>,
    command: Option<&str>,
) -> Option<(u32, String, Vec<String>)> {
    let pid = pid?.trim().parse::<u32>().ok().filter(|pid| *pid > 1)?;
    let args: Vec<String> = serde_json::from_str(command?).ok()?;
    let name = match unwrap_agents_codex_args(&args) {
        Some(_) => "codex",
        None => path_basename(args.first()?)
            .filter(|name| matches!(*name, "agy" | "claude" | "codex"))?,
    };
    Some((pid, name.to_string(), args))
}

/// Returns `true` when `comm`/`args` represent an interactive `agents codex` or `ai` PTY proxy
/// wrapping a child `codex` TUI process.
pub fn is_agents_codex_proxy(comm: &str, args: &[String]) -> bool {
    let argv0_base = args.first().and_then(|a| path_basename(a));
    if argv0_base == Some("ai") || comm.trim() == "ai" {
        return true;
    }
    (argv0_base == Some("agents") || comm.trim() == "agents")
        && args.get(1).map(String::as_str) == Some("codex")
}

/// Extracts `(agents_program, inner_codex_args)` from `[<*agents>, "codex", ...]`.
pub fn unwrap_agents_codex_args(args: &[String]) -> Option<(&str, &[String])> {
    if args.len() >= 2 && path_basename(&args[0]) == Some("agents") && args[1] == "codex" {
        Some((args[0].as_str(), &args[1..]))
    } else {
        None
    }
}

/// Extracts `(provider, inner_args)` from `[<*tokenhub>, "run", <provider>, <opts...>, "--", <inner...>]`
/// (or without `--`, trailing non-option args) when `<provider>` is `agy`, `claude`, or `codex`.
pub fn unwrap_tokenhub_run_args(args: &[String]) -> Option<(&str, &[String])> {
    if args.len() < 3 || path_basename(&args[0]) != Some("tokenhub") || args[1] != "run" {
        return None;
    }
    let provider = args[2].as_str();
    if !matches!(provider, "agy" | "claude" | "codex") {
        return None;
    }
    let mut i = 3;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            return Some((provider, &args[i + 1..]));
        }
        if matches!(arg, "-a" | "--account" | "--only" | "--bin") {
            i += 2;
            continue;
        }
        if arg.starts_with("-a=")
            || arg.starts_with("--account=")
            || arg.starts_with("--only=")
            || arg.starts_with("--bin=")
        {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return Some((provider, &args[i..]));
    }
    Some((provider, &[]))
}

/// Idempotently wraps a `codex` restore command with `[<agents_path>, "codex", ...]`.
pub fn wrap_codex_restore_with_agents(agents_path: &Path, command: Vec<String>) -> Vec<String> {
    let stripped = strip_agentleman_launch_prefix(&command);
    if unwrap_agents_codex_args(stripped).is_some() {
        return stripped.to_vec();
    }
    let Some(first) = stripped.first() else {
        return command;
    };
    if path_basename(first) != Some("codex") {
        return command;
    }
    let agents_str = agents_path
        .to_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("agents");
    let mut out = Vec::with_capacity(stripped.len() + 2);
    out.push(agents_str.to_string());
    out.push("codex".to_string());
    out.extend(stripped[1..].iter().cloned());
    out
}

/// Idempotently wraps an interactive `agy`, `claude`, `codex`, or `agents codex` restore
/// command with `<launcher> launch -- <command...>` so reboots wait for network and stagger
/// startups.
pub fn wrap_restore_command_with_launcher(launcher: &Path, command: Vec<String>) -> Vec<String> {
    let stripped = strip_agentleman_launch_prefix(&command);
    let Some(first) = stripped.first() else {
        return command;
    };
    if !matches!(path_basename(first), Some("agy" | "claude" | "codex"))
        && unwrap_agents_codex_args(stripped).is_none()
        && unwrap_tokenhub_run_args(stripped).is_none()
    {
        return command;
    }
    let launcher_str = launcher
        .to_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("agentleman");
    let mut out = Vec::with_capacity(stripped.len() + 3);
    out.push(launcher_str.to_string());
    out.push("launch".to_string());
    out.push("--".to_string());
    out.extend(stripped.iter().cloned());
    out
}

/// Builds the argv that PyTTY should run after a reboot/crash to resume an interactive
/// `agy`, `claude`, or `codex` session in its pane, preserving user flags while replacing
/// any prior `--resume` / `resume` target and stripping one-shot initial prompts.
pub fn build_agent_restore_command(
    source: &str,
    session_id: &str,
    host_args: &[String],
) -> Option<Vec<String>> {
    let sid = session_id.trim();
    if !is_valid_resume_session_id(sid) {
        return None;
    }
    build_agent_command_inner(source, Some(sid), host_args)
}

/// Builds the base argv (without `--resume <id>`) for an interactive agent session when no
/// saved session ID exists yet (e.g. right after `/new`).
pub fn build_agent_base_command(source: &str, host_args: &[String]) -> Option<Vec<String>> {
    build_agent_command_inner(source, None, host_args)
}

fn build_agent_command_inner(
    source: &str,
    session_id: Option<&str>,
    host_args: &[String],
) -> Option<Vec<String>> {
    let host_args = strip_agentleman_launch_prefix(host_args);

    match source {
        "agy" => {
            if is_non_interactive_agent_args_for(Some("agy"), host_args) {
                return None;
            }
            let start = cli_args_start_index(host_args);
            let mut out = vec![preserved_program_name(host_args, "agy")];
            let mut i = start;
            while i < host_args.len() {
                let arg = host_args[i].as_str();
                if arg == "--" {
                    break;
                }
                if matches!(arg, "-c" | "--continue" | "--new-project") {
                    i += 1;
                    continue;
                }
                if matches!(arg, "-r" | "--resume" | "--conversation") {
                    if host_args
                        .get(i + 1)
                        .is_some_and(|next| !next.starts_with('-'))
                    {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if arg.starts_with("-r=")
                    || arg.starts_with("--resume=")
                    || arg.starts_with("--conversation=")
                {
                    i += 1;
                    continue;
                }
                if matches!(arg, "-i" | "--prompt-interactive") {
                    i += 2;
                    continue;
                }
                if arg.starts_with("-i=") || arg.starts_with("--prompt-interactive=") {
                    i += 1;
                    continue;
                }
                out.push(host_args[i].clone());
                i += 1;
            }
            if let Some(sid) = session_id {
                out.push("--resume".to_string());
                out.push(sid.to_string());
            }
            Some(out)
        }
        "claude" => {
            if is_non_interactive_agent_args_for(Some("claude"), host_args) {
                return None;
            }
            let start = cli_args_start_index(host_args);
            let mut out = vec![preserved_program_name(host_args, "claude")];
            let mut i = start;
            let mut expect_flag_value = false;
            let mut in_variadic_flag = false;
            while i < host_args.len() {
                let arg = host_args[i].as_str();
                if arg == "--" {
                    break;
                }
                if matches!(arg, "-c" | "--continue" | "--fork-session") {
                    expect_flag_value = false;
                    in_variadic_flag = false;
                    i += 1;
                    continue;
                }
                if matches!(arg, "-r" | "--resume") {
                    expect_flag_value = false;
                    in_variadic_flag = false;
                    if host_args
                        .get(i + 1)
                        .is_some_and(|next| !next.starts_with('-'))
                    {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if arg == "--session-id" {
                    expect_flag_value = false;
                    in_variadic_flag = false;
                    i += 2;
                    continue;
                }
                if arg.starts_with("-r=")
                    || arg.starts_with("--resume=")
                    || arg.starts_with("--session-id=")
                {
                    expect_flag_value = false;
                    in_variadic_flag = false;
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') {
                    out.push(host_args[i].clone());
                    in_variadic_flag = is_claude_variadic_flag(arg);
                    expect_flag_value = !in_variadic_flag
                        && !arg.contains('=')
                        && !is_known_claude_boolean_flag(arg);
                    i += 1;
                    continue;
                }
                if expect_flag_value {
                    out.push(host_args[i].clone());
                    expect_flag_value = false;
                    i += 1;
                    continue;
                }
                if in_variadic_flag {
                    out.push(host_args[i].clone());
                    i += 1;
                    continue;
                }
                // Drop bare positional initial prompt so reboot does not re-send it.
                i += 1;
            }
            if let Some(sid) = session_id {
                out.push("--resume".to_string());
                out.push(sid.to_string());
            }
            Some(out)
        }
        "codex" => {
            if is_codex_app_server_args(host_args)
                || is_non_interactive_agent_args_for(Some("codex"), host_args)
            {
                return None;
            }
            let start = cli_args_start_index(host_args);
            let mut out = vec![preserved_program_name(host_args, "codex")];
            let mut i = start;
            let mut in_resume_subcmd = false;
            let mut expect_flag_value = false;
            while i < host_args.len() {
                let arg = host_args[i].as_str();
                if arg == "--" {
                    break;
                }
                if codex_flag_takes_required_value(arg) {
                    out.push(host_args[i].clone());
                    if let Some(val) = host_args.get(i + 1) {
                        out.push(val.clone());
                    }
                    expect_flag_value = false;
                    i += 2;
                    continue;
                }
                if in_resume_subcmd && matches!(arg, "--last" | "--all") {
                    expect_flag_value = false;
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') {
                    out.push(host_args[i].clone());
                    let is_bool = matches!(
                        arg,
                        "--dangerously-bypass-approvals-and-sandbox"
                            | "--full-auto"
                            | "--search"
                            | "--oss"
                            | "--no-alt-screen"
                            | "--skip-git-repo-check"
                    ) || arg.contains('=');
                    expect_flag_value = !is_bool;
                    i += 1;
                    continue;
                }
                if expect_flag_value {
                    out.push(host_args[i].clone());
                    expect_flag_value = false;
                    i += 1;
                    continue;
                }
                if !in_resume_subcmd && matches!(arg, "resume" | "fork") {
                    in_resume_subcmd = true;
                    i += 1;
                    continue;
                }
                // Skip old session id or positional initial prompt.
                i += 1;
            }
            if let Some(sid) = session_id {
                out.push("resume".to_string());
                out.push(sid.to_string());
            }
            Some(out)
        }
        _ => None,
    }
}

/// Convenience wrapper over `is_non_interactive_agent_args_for` inferring agent name from `args`.
#[cfg(test)]
pub fn is_non_interactive_agent_args(args: &[String]) -> bool {
    is_non_interactive_agent_args_for(None, args)
}

/// Decides whether a lifecycle hook event belongs to an interactive user session that
/// `agentleman` should track and notify on, or an automated/background/nested invocation
/// that should be ignored silently.
pub fn should_track_hook(ctx: &HookEnvContext) -> HookFilterDecision {
    if ctx.ignore || ctx.host.host_ignore_env {
        return HookFilterDecision::Ignore("AGENTLEMAN_IGNORE");
    }
    // Nested delegations, subagents, and child agents spawned inside an outer agent stay ignored
    // even if the parent interactive session happened to set AGENTLEMAN_FORCE=1.
    if ctx.agy_nested_delegate || ctx.host.host_nested_delegate_env {
        return HookFilterDecision::Ignore("nested delegate");
    }
    if ctx.is_subagent {
        return HookFilterDecision::Ignore("subagent hook event");
    }
    if ctx.host.has_agent_ancestor {
        return HookFilterDecision::Ignore("nested inside another agent");
    }
    if ctx.force || ctx.host.host_force_env {
        return HookFilterDecision::Track;
    }
    if is_non_interactive_agent_args_for(ctx.host.name.as_deref(), &ctx.host.args) {
        return HookFilterDecision::Ignore("non-interactive print/batch CLI mode");
    }
    // Codex runs interactive TUI turns through its shared background `codex app-server` daemon,
    // which has no controlling terminal of its own (`tty_nr == 0`).
    let is_codex_app_server =
        ctx.host.name.as_deref() == Some("codex") && is_codex_app_server_args(&ctx.host.args);
    if ctx.host.name.is_some() && ctx.host.has_tty == Some(false) && !is_codex_app_server {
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

/// Idempotently merges `UserPromptSubmit`, `Stop` and `Notification` hooks into Claude Code
/// `settings.json`.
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
    let needs_input_cmd = format!("{binary_path} hook needs-input --source claude");

    // `idle_prompt` is left out: Claude Code sends it about 60 s after each finished turn.
    for (event_name, matcher, cmd) in [
        ("UserPromptSubmit", None, start_cmd),
        ("Stop", None, stop_cmd),
        (
            "Notification",
            Some("permission_prompt|elicitation_dialog"),
            needs_input_cmd,
        ),
    ] {
        let arr_val = hooks_obj
            .entry(event_name.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let arr = arr_val
            .as_array_mut()
            .ok_or_else(|| format!("Claude hooks.{event_name} must be an array"))?;
        arr.retain(|entry| !is_agentleman_claude_hook_group(entry));
        let mut group = json!({
            "hooks": [
                {
                    "type": "command",
                    "command": cmd
                }
            ]
        });
        if let Some(matcher) = matcher {
            group["matcher"] = json!(matcher);
        }
        arr.push(group);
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
        for event_name in ["UserPromptSubmit", "Stop", "Notification"] {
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

/// Position-stable upsert of an `agentleman` hook matcher group into a Codex `hooks.json`
/// event array. Updating an existing entry in place (and only appending when absent) avoids
/// shifting indices of other trusted hooks in Codex's `hooks.state` table.
fn upsert_agentleman_hook_group(arr: &mut Vec<Value>, new_group: Value) {
    if let Some(first_idx) = arr.iter().position(is_agentleman_claude_hook_group) {
        arr[first_idx] = new_group;
        let mut idx = 0usize;
        arr.retain(|entry| {
            let keep = idx == first_idx || !is_agentleman_claude_hook_group(entry);
            idx += 1;
            keep
        });
    } else {
        arr.push(new_group);
    }
}

/// Idempotently merges `UserPromptSubmit`, `Stop`, and `Interrupt` hooks into Codex CLI
/// `hooks.json` (`{"hooks": { ... }}`) while preserving existing hooks and array positions.
pub fn merge_codex_hooks_json(existing: Option<&str>, binary_path: &str) -> Result<String, String> {
    let mut root: Map<String, Value> = match existing {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(raw)
            .map_err(|e| format!("failed to parse existing Codex hooks.json: {e}"))?
            .as_object()
            .cloned()
            .ok_or_else(|| "existing Codex hooks.json root must be a JSON object".to_string())?,
        _ => Map::new(),
    };

    let hooks_val = root
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks_obj = hooks_val
        .as_object_mut()
        .ok_or_else(|| "Codex hooks.json 'hooks' field must be an object".to_string())?;

    let start_cmd = format!("{binary_path} hook start --source codex");
    let stop_cmd = format!("{binary_path} hook stop --source codex");

    // Codex clamps Interrupt hook timeouts to 3s, so keep Interrupt at 3s to avoid warnings.
    for (event_name, cmd, timeout) in [
        ("UserPromptSubmit", start_cmd, 5u64),
        ("Stop", stop_cmd.clone(), 5u64),
        ("Interrupt", stop_cmd, 3u64),
    ] {
        let arr_val = hooks_obj
            .entry(event_name.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let arr = arr_val
            .as_array_mut()
            .ok_or_else(|| format!("Codex hooks.{event_name} must be an array"))?;
        let group = json!({
            "hooks": [
                {
                    "type": "command",
                    "command": cmd,
                    "timeout": timeout
                }
            ]
        });
        upsert_agentleman_hook_group(arr, group);
    }

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("failed to serialize Codex hooks.json: {e}"))?;
    rendered.push('\n');
    Ok(rendered)
}

/// Removes `agentleman` hooks from Codex CLI `hooks.json`. Returns `Ok(None)` if the root
/// JSON object becomes empty so the caller can delete the file cleanly.
pub fn remove_codex_hooks_json(existing: &str) -> Result<Option<String>, String> {
    let mut root = serde_json::from_str::<Value>(existing)
        .map_err(|e| format!("failed to parse existing Codex hooks.json: {e}"))?
        .as_object()
        .cloned()
        .ok_or_else(|| "existing Codex hooks.json root must be a JSON object".to_string())?;

    if let Some(hooks_obj) = root.get_mut("hooks").and_then(Value::as_object_mut) {
        for event_name in ["UserPromptSubmit", "Stop", "Interrupt"] {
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

    if root.is_empty() {
        return Ok(None);
    }

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("failed to serialize Codex hooks.json: {e}"))?;
    rendered.push('\n');
    Ok(Some(rendered))
}

/// Heuristic check for whether Codex `config.toml` already contains persisted `trusted_hash`
/// entries referencing `hooks_path`, used only to decide whether to show the `/hooks` reminder.
pub fn codex_config_has_trusted_hooks(config_toml: &str, hooks_path: &Path) -> bool {
    let path_str = hooks_path.to_string_lossy();
    config_toml.contains("trusted_hash") && config_toml.contains(path_str.as_ref())
}

/// Metadata parsed from line 0 (`session_meta`) of a Codex rollout JSONL file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRolloutMeta {
    pub session_id: String,
    pub cwd: Option<String>,
    pub label: String,
    pub is_interactive_root: bool,
}

/// Lifecycle signals extracted from Codex rollout JSONL lines so `agentleman` can arm
/// wake protection immediately on `task_started` (~20ms after Enter, before Codex's first-turn
/// plugin/context initialization delays `UserPromptSubmit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexRolloutEvent {
    Start {
        id: String,
        label: String,
        cwd: Option<String>,
    },
    StopIfActive {
        id: String,
        label: String,
        outcome: AgentOutcome,
    },
}

/// Parses a Codex rollout `session_meta` line into `CodexRolloutMeta`, filtering out
/// non-interactive `codex exec` runs, subagent threads, and internal helper threads.
pub fn parse_codex_rollout_meta(line: &str) -> Option<CodexRolloutMeta> {
    let parsed: Value = serde_json::from_str(line.trim()).ok()?;
    if parsed.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let payload = parsed.get("payload")?.as_object()?;
    let session_id = payload
        .get("session_id")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .map(sanitize_field)
        .filter(|s| !s.is_empty())?;
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let label = cwd
        .as_deref()
        .and_then(short_label_from_path)
        .unwrap_or_else(|| "codex".to_string());

    let thread_source_ok = match payload.get("thread_source").and_then(Value::as_str) {
        Some(s) => s.eq_ignore_ascii_case("user"),
        None => true,
    };
    let source_ok = match payload.get("source") {
        Some(Value::String(s)) => !s.eq_ignore_ascii_case("exec") && !s.eq_ignore_ascii_case("mcp"),
        Some(Value::Object(_)) => false,
        _ => true,
    };
    let originator_ok = match payload.get("originator").and_then(Value::as_str) {
        Some(s) => !s.to_ascii_lowercase().starts_with("codex_exec"),
        None => true,
    };

    Some(CodexRolloutMeta {
        session_id,
        cwd,
        label,
        is_interactive_root: thread_source_ok && source_ok && originator_ok,
    })
}

/// Stateful per-file parser for Codex rollout JSONL lines.
#[derive(Debug, Default, Clone)]
pub struct CodexRolloutParser {
    pub meta: Option<CodexRolloutMeta>,
}

impl CodexRolloutParser {
    /// Feeds a single complete JSONL line from a rollout file and returns any lifecycle event.
    pub fn feed_line(&mut self, line: &str) -> Option<CodexRolloutEvent> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        if self.meta.is_none() && trimmed.contains("\"session_meta\"") {
            if let Some(meta) = parse_codex_rollout_meta(trimmed) {
                self.meta = Some(meta);
                return None;
            }
        }
        let meta = self.meta.as_ref()?;
        if !meta.is_interactive_root {
            return None;
        }

        // Fast-path filter before JSON parsing to avoid deserializing high-volume token/item lines.
        if !trimmed.contains("\"event_msg\"") {
            return None;
        }
        if !trimmed.contains("\"task_started\"")
            && !trimmed.contains("\"task_complete\"")
            && !trimmed.contains("\"turn_aborted\"")
        {
            return None;
        }

        let parsed: Value = serde_json::from_str(trimmed).ok()?;
        if parsed.get("type").and_then(Value::as_str) != Some("event_msg") {
            return None;
        }
        let payload = parsed.get("payload")?.as_object()?;
        let event_type = payload.get("type").and_then(Value::as_str)?;

        match event_type {
            "task_started" => {
                if let Some(attr) = payload.get("turn_attribution").and_then(Value::as_object) {
                    if attr.get("parent_turn_id").is_some_and(|v| !v.is_null()) {
                        return None;
                    }
                    if let Some(trigger) = attr.get("turn_trigger").and_then(Value::as_str) {
                        if !trigger.eq_ignore_ascii_case("user") {
                            return None;
                        }
                    }
                }
                Some(CodexRolloutEvent::Start {
                    id: meta.session_id.clone(),
                    label: meta.label.clone(),
                    cwd: meta.cwd.clone(),
                })
            }
            "task_complete" => Some(CodexRolloutEvent::StopIfActive {
                id: meta.session_id.clone(),
                label: meta.label.clone(),
                outcome: AgentOutcome::Done,
            }),
            "turn_aborted" => Some(CodexRolloutEvent::StopIfActive {
                id: meta.session_id.clone(),
                label: meta.label.clone(),
                outcome: AgentOutcome::Canceled,
            }),
            _ => None,
        }
    }
}

/// Generates the systemd user service unit file for `agentleman daemon`.
pub fn render_systemd_unit(binary_path: &str) -> String {
    format!(
        "[Unit]\n\
Description=agentleman - Keep laptop awake with lid closed while AI agents run\n\
After=dbus.socket\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={binary_path} daemon\n\
Restart=on-failure\n\
RestartSec=2\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_bookkeeper() -> Bookkeeper {
        Bookkeeper::new(BookkeeperConfig {
            idle_grace: Duration::from_secs(30),
            agent_ttl: Duration::from_secs(600),
            background_ttl: Duration::from_secs(7200),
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
            AgentTurn {
                detail: Some("Fix tests".into()),
                ..AgentTurn::new("conv-1", "agentleman", "agy")
            },
            Some(80),
            None,
            false,
            false,
        );
        assert!(s1.is_new);
        assert_eq!(s1.active_count, 1);
        assert!(bk.should_hold_guard(false, 0));

        // Repeated PreInvocation refreshes last_seen without duplicating
        let s2 = bk.on_start(
            Duration::from_secs(25),
            AgentTurn::new("conv-1", "agentleman", "agy"),
            None,
            None,
            false,
            false,
        );
        assert!(!s2.is_new);
        assert_eq!(s2.active_count, 1);
        assert_eq!(bk.active_agents()[0].started_at, Duration::from_secs(10));
        assert_eq!(bk.active_agents()[0].last_seen, Duration::from_secs(25));
        assert_eq!(bk.active_agents()[0].detail.as_deref(), Some("Fix tests"));
        assert_eq!(bk.active_agents()[0].pytty_pane, Some(80));
    }

    #[test]
    fn stop_plays_agent_done_while_others_run_and_all_done_on_last_when_closed() {
        let mut bk = test_bookkeeper();
        bk.on_start(
            Duration::from_secs(0),
            AgentTurn::new("a", "repo-a", "agy"),
            Some(12),
            None,
            false,
            false,
        );
        bk.on_start(
            Duration::from_secs(5),
            AgentTurn::new("b", "repo-b", "agy"),
            Some(34),
            None,
            false,
            false,
        );

        // Lid closes, agent a finishes -> AgentDone, stays awake, no idle countdown yet
        let eff1 = bk.on_stop(
            Duration::from_secs(40),
            AgentTurn::new("a", "repo-a", "agy"),
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(eff1.was_tracked);
        assert_eq!(eff1.pytty_pane, Some(12));
        assert_eq!(eff1.remaining_active, 1);
        assert_eq!(eff1.duration, Some(Duration::from_secs(40)));
        assert_eq!(eff1.sound, Some(SoundKind::AgentDone));
        assert!(!eff1.started_idle_countdown);
        assert!(bk.should_hold_guard(true, 0));

        // Agent b finishes -> AllAgentsDone + starts 30s idle countdown
        let eff2 = bk.on_stop(
            Duration::from_secs(50),
            AgentTurn::new("b", "repo-b", "agy"),
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(eff2.was_tracked);
        assert_eq!(eff2.pytty_pane, Some(34));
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
            AgentTurn::new("a", "repo", "agy"),
            None,
            None,
            false,
            true,
        );
        let eff = bk.on_stop(
            Duration::from_secs(10),
            AgentTurn::new("a", "repo", "agy"),
            None,
            AgentOutcome::Done,
            true,
        );
        assert!(eff.started_idle_countdown);

        // New agent arrives during grace window -> cancels countdown
        let s = bk.on_start(
            Duration::from_secs(20),
            AgentTurn::new("b", "repo", "agy"),
            None,
            None,
            false,
            true,
        );
        assert!(s.canceled_idle_countdown);
        assert_eq!(bk.idle_remaining(Duration::from_secs(25)), None);

        // Stop b -> restarts countdown, then user opens lid -> cancels and releases guard
        bk.on_stop(
            Duration::from_secs(30),
            AgentTurn::new("b", "repo", "agy"),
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
            AgentTurn::new("unknown-id", "proj", "agy"),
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
            AgentTurn::new("a", "x", "agy"),
            None,
            None,
            false,
            false,
        );
        let eff = bk.on_stop(
            Duration::from_secs(5),
            AgentTurn::new("a", "x", "agy"),
            None,
            AgentOutcome::Canceled,
            false,
        );
        assert_eq!(eff.sound, None);
        assert!(eff.should_release_guard_now);

        bk.on_start(
            Duration::from_secs(10),
            AgentTurn::new("b", "x", "agy"),
            None,
            None,
            false,
            false,
        );
        let eff_err = bk.on_stop(
            Duration::from_secs(15),
            AgentTurn::new("b", "x", "agy"),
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
            AgentTurn::new("a", "x", "agy"),
            None,
            None,
            false,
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
            AgentTurn::new("with-pid", "build", "cli"),
            None,
            Some(9999),
            false,
            false,
        );
        bk.on_start(
            Duration::from_secs(10),
            AgentTurn::new("no-pid", "agy-job", "agy"),
            None,
            None,
            false,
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
            HookAction::Start(AgentTurn {
                id: "bfa1bf62-aa1b-42c4-aed8-067650ee423d".into(),
                label: "agentleman".into(),
                source: "agy".into(),
                detail: Some("Fix the failing unit test".into()),
                prompt_id: None,
            })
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
            HookAction::KeepAlive(AgentTurn {
                id: "c1".into(),
                label: "agentleman".into(),
                source: "agy".into(),
                detail: None,
                prompt_id: None,
            })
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
                turn: AgentTurn {
                    id: "c1".into(),
                    label: "agentleman".into(),
                    source: "agy".into(),
                    detail: Some("Add desktop notification".into()),
                    prompt_id: None,
                },
                outcome: AgentOutcome::Done,
                last_message: None,
                background_work: false,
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
                turn: AgentTurn {
                    id: "sess-42".into(),
                    label: "lapmode".into(),
                    source: "claude".into(),
                    detail: None,
                    prompt_id: None,
                },
                outcome: AgentOutcome::Done,
                last_message: None,
                background_work: false,
            }
        );
    }

    fn stop_effects(label: &str, source: &str, detail: Option<&str>) -> StopEffects {
        StopEffects {
            label: label.into(),
            source: source.into(),
            detail: detail.map(str::to_string),
            ..StopEffects::default()
        }
    }

    #[test]
    fn stop_notification_title_names_the_agent_and_the_directory() {
        let finished = StopEffects {
            duration: Some(Duration::from_secs(27)),
            ..stop_effects("pytty", "claude", None)
        };
        let (title, _) = format_stop_notification(&finished, AgentOutcome::Done, None, None);
        assert_eq!(title, "Claude finished in pytty (00:27)");

        let failed = stop_effects("agentleman", "codex", None);
        let (title, _) = format_stop_notification(&failed, AgentOutcome::Error, None, None);
        assert_eq!(title, "Codex stopped with error in agentleman");

        let canceled = stop_effects("lapmode", "agy", None);
        let (title, _) = format_stop_notification(&canceled, AgentOutcome::Canceled, None, None);
        assert_eq!(title, "Antigravity canceled in lapmode");

        // A manual `agentleman stop` (source cli) names a task, not an agent. A hook with no cwd
        // uses the source as the label: then the title does not repeat it.
        for (label, source, expected) in [
            ("build", "cli", "build finished"),
            ("claude", "claude", "Claude finished"),
            ("", "claude", "Claude finished"),
            ("build", "", "Agent finished in build"),
            ("build", "agent", "Agent finished in build"),
        ] {
            let stop = stop_effects(label, source, None);
            let (title, _) = format_stop_notification(&stop, AgentOutcome::Done, None, None);
            assert_eq!(title, expected, "label {label:?}, source {source:?}");
        }
    }

    #[test]
    fn stop_notification_body_shows_the_last_message_of_the_agent() {
        let stop = stop_effects("pytty", "claude", Some("Fix the failing test"));
        let (_, body) = format_stop_notification(
            &stop,
            AgentOutcome::Done,
            Some("The test passes now."),
            None,
        );
        assert_eq!(body, "The test passes now.");
    }

    #[test]
    fn stop_notification_body_falls_back_to_the_prompt() {
        let stop = stop_effects("pytty", "claude", Some("Fix the failing test"));
        for last_message in [None, Some(""), Some(" \n ")] {
            let (_, body) = format_stop_notification(&stop, AgentOutcome::Done, last_message, None);
            assert_eq!(
                body, "Fix the failing test",
                "last message {last_message:?}"
            );
        }
    }

    #[test]
    fn stop_notification_body_has_no_source_tag() {
        let stop = StopEffects {
            remaining_active: 1,
            ..stop_effects(
                "lapmode",
                "agy",
                Some("lisää ilmoitus kun agentti valmistuu"),
            )
        };
        let (_, body) = format_stop_notification(&stop, AgentOutcome::Done, None, None);
        assert_eq!(
            body,
            "lisää ilmoitus kun agentti valmistuu\n1 other agent still running."
        );

        let (_, body) = format_stop_notification(
            &stop_effects("agentleman", "agy", None),
            AgentOutcome::Error,
            None,
            Some(30),
        );
        assert_eq!(body, "All agents done, suspending in 30s.");
    }

    #[test]
    fn stop_notification_body_is_empty_without_message_and_prompt() {
        let stop = stop_effects("pytty", "claude", None);
        let (_, body) = format_stop_notification(&stop, AgentOutcome::Done, None, None);
        assert_eq!(body, "");
    }

    #[test]
    fn truncate_snippet_counts_characters_not_bytes() {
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
    fn claude_install_adds_and_removes_the_needs_input_hook() {
        let existing = r#"{
            "hooks": {
                "Notification": [{"hooks": [{"type": "command", "command": "notify-waiting.sh"}]}]
            }
        }"#;
        let m1 =
            merge_claude_settings_json(Some(existing), "/home/u/.local/bin/agentleman").unwrap();
        let m2 = merge_claude_settings_json(Some(&m1), "/home/u/.local/bin/agentleman").unwrap();
        assert_eq!(m1, m2);
        let merged: Value = serde_json::from_str(&m2).unwrap();
        assert_eq!(
            merged["hooks"]["Notification"],
            json!([
                {"hooks": [{"type": "command", "command": "notify-waiting.sh"}]},
                {
                    "matcher": "permission_prompt|elicitation_dialog",
                    "hooks": [{
                        "type": "command",
                        "command": "/home/u/.local/bin/agentleman hook needs-input --source claude"
                    }]
                }
            ])
        );
        assert!(merged["hooks"]["Stop"][0].get("matcher").is_none());

        let removed: Value =
            serde_json::from_str(&remove_claude_settings_json(&m2).unwrap()).unwrap();
        assert_eq!(
            removed["hooks"]["Notification"],
            json!([{"hooks": [{"type": "command", "command": "notify-waiting.sh"}]}])
        );

        let only_agentleman: Value = serde_json::from_str(
            &remove_claude_settings_json(
                &merge_claude_settings_json(None, "/home/u/.local/bin/agentleman").unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(only_agentleman.get("hooks").is_none());
    }

    const CLAUDE_NOTIFICATION: &str =
        include_str!("../testdata/claude-code-2.1.340/notification-permission-prompt.json");

    #[test]
    fn notification_payload_gives_needs_input_with_the_message() {
        assert_eq!(
            parse_hook_payload(CLAUDE_NOTIFICATION, HookEvent::NeedsInput, Some("claude")),
            HookAction::NeedsInput {
                id: "08042131-5d52-41de-88bc-a4eaf5ece362".into(),
                label: "hooktest".into(),
                source: "claude".into(),
                message: Some("Claude needs your permission".into()),
            }
        );
        assert_eq!(
            format_needs_input_notification(
                "hooktest",
                "claude",
                Some("Claude needs your permission")
            ),
            (
                "Claude needs input in hooktest".to_string(),
                "Claude needs your permission".to_string()
            )
        );
    }

    const CLAUDE_USER_PROMPT: &str =
        include_str!("../testdata/claude-code-2.1.340/user-prompt-submit.json");
    const CLAUDE_HAND_BACK_PROMPT: &str =
        include_str!("../testdata/claude-code-2.1.340/user-prompt-hand-back.json");
    const CLAUDE_STOP_RUNNING_SUBAGENT: &str =
        include_str!("../testdata/claude-code-2.1.340/stop-running-subagent.json");
    const CLAUDE_STOP_NO_BACKGROUND_TASKS: &str =
        include_str!("../testdata/claude-code-2.1.340/stop-no-background-tasks.json");

    fn claude_prompt_payload(prompt: &str) -> String {
        json!({
            "session_id": "sess-1",
            "cwd": "/home/user/hooktest",
            "hook_event_name": "UserPromptSubmit",
            "prompt": prompt,
        })
        .to_string()
    }

    fn claude_stop_payload(background_tasks: Value) -> String {
        json!({
            "session_id": "sess-1",
            "cwd": "/home/user/hooktest",
            "hook_event_name": "Stop",
            "background_tasks": background_tasks,
        })
        .to_string()
    }

    fn parsed_detail(action: HookAction) -> Option<String> {
        match action {
            HookAction::Start(turn)
            | HookAction::KeepAlive(turn)
            | HookAction::Stop { turn, .. } => turn.detail,
            HookAction::NeedsInput { .. } => panic!("a needs-input action has no detail"),
        }
    }

    #[test]
    fn agent_envelope_prompt_gives_no_detail() {
        let hand_back = parse_hook_payload(CLAUDE_HAND_BACK_PROMPT, HookEvent::Start, None);
        assert_eq!(
            hand_back,
            HookAction::Start(AgentTurn {
                id: "08042131-5d52-41de-88bc-a4eaf5ece362".into(),
                label: "hooktest".into(),
                source: "claude".into(),
                detail: None,
                prompt_id: Some("bcc452fa-978c-41a6-ad65-053dec897afa".into()),
            })
        );

        for prompt in [
            r#"<agent-message from="a48e023a102feb3d0"> [Subagent hand-back] done"#,
            "<task-notification>\n<task-id>b1</task-id>\n</task-notification>",
            r#"<cross-session-message from="other"> hello"#,
            "  \n\t<agent-message from=\"a1\"> done",
        ] {
            let action = parse_hook_payload(&claude_prompt_payload(prompt), HookEvent::Start, None);
            assert_eq!(parsed_detail(action), None, "prompt: {prompt:?}");
        }
    }

    #[test]
    fn usual_prompt_keeps_its_detail() {
        let raw: Value = serde_json::from_str(CLAUDE_USER_PROMPT).unwrap();
        let prompt = raw["prompt"].as_str().unwrap();
        let action = parse_hook_payload(CLAUDE_USER_PROMPT, HookEvent::Start, None);
        assert_eq!(parsed_detail(action), truncate_snippet(prompt, 90));

        let quoted = r#"Explain why <agent-message from="a1"> shows in the body"#;
        let action = parse_hook_payload(&claude_prompt_payload(quoted), HookEvent::Start, None);
        assert_eq!(parsed_detail(action).as_deref(), Some(quoted));
    }

    #[test]
    fn stop_with_running_subagent_or_workflow_keeps_the_session_active() {
        assert_eq!(
            parse_hook_payload(CLAUDE_STOP_RUNNING_SUBAGENT, HookEvent::Stop, None),
            HookAction::KeepAlive(AgentTurn {
                id: "08042131-5d52-41de-88bc-a4eaf5ece362".into(),
                label: "hooktest".into(),
                source: "claude".into(),
                detail: None,
                prompt_id: Some("795cb1fc-c338-465a-a576-06376e491b98".into()),
            })
        );

        let workflow = claude_stop_payload(json!([
            {"id": "w1", "type": "shell", "status": "running"},
            {"id": "w2", "type": "workflow", "status": "running"}
        ]));
        assert!(matches!(
            parse_hook_payload(&workflow, HookEvent::Stop, None),
            HookAction::KeepAlive(_)
        ));
    }

    #[test]
    fn stop_without_running_subagent_stops_the_session() {
        assert_eq!(
            parse_hook_payload(CLAUDE_STOP_NO_BACKGROUND_TASKS, HookEvent::Stop, None),
            HookAction::Stop {
                turn: AgentTurn {
                    id: "08042131-5d52-41de-88bc-a4eaf5ece362".into(),
                    label: "hooktest".into(),
                    source: "claude".into(),
                    detail: None,
                    prompt_id: Some("bcc452fa-978c-41a6-ad65-053dec897afa".into()),
                },
                outcome: AgentOutcome::Done,
                last_message: None,
                background_work: false,
            }
        );

        let payloads = [
            claude_stop_payload(json!([{"id": "s1", "type": "shell", "status": "running"}])),
            claude_stop_payload(json!([{"id": "m1", "type": "monitor", "status": "running"}])),
            claude_stop_payload(json!([{"id": "a1", "type": "subagent", "status": "completed"}])),
            json!({"session_id": "sess-1", "hook_event_name": "Stop"}).to_string(),
        ];
        for raw in payloads {
            assert!(
                matches!(
                    parse_hook_payload(&raw, HookEvent::Stop, None),
                    HookAction::Stop {
                        outcome: AgentOutcome::Done,
                        ..
                    }
                ),
                "payload: {raw}"
            );
        }
    }

    fn parsed_last_message(raw: &str) -> Option<String> {
        match parse_hook_payload(raw, HookEvent::Stop, None) {
            HookAction::Stop { last_message, .. } => last_message,
            other => panic!("expected a stop, got {other:?}"),
        }
    }

    #[test]
    fn stop_payload_gives_the_start_of_the_last_assistant_message() {
        let with_message = |message: Value| {
            let mut raw: Value = serde_json::from_str(CLAUDE_STOP_NO_BACKGROUND_TASKS).unwrap();
            raw["last_assistant_message"] = message;
            raw.to_string()
        };

        assert_eq!(
            parsed_last_message(&with_message(json!("Done.\n\nThe test passes now."))).as_deref(),
            Some("Done. The test passes now.")
        );

        let long = "The change is ready. ".repeat(10);
        let cut = parsed_last_message(&with_message(json!(long))).unwrap();
        assert_eq!(cut.chars().count(), 90);
        assert!(cut.ends_with("..."));

        for empty in [json!(""), json!(" \n "), Value::Null] {
            assert_eq!(
                parsed_last_message(&with_message(empty.clone())),
                None,
                "{empty}"
            );
        }
        assert_eq!(parsed_last_message(CLAUDE_STOP_NO_BACKGROUND_TASKS), None);
    }

    #[test]
    fn stop_with_error_stops_the_session_also_with_running_subagent() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "Stop",
            "error": "API error",
            "background_tasks": [{"id": "a1", "type": "subagent", "status": "running"}],
        })
        .to_string();
        assert!(matches!(
            parse_hook_payload(&raw, HookEvent::Stop, None),
            HookAction::Stop {
                outcome: AgentOutcome::Error,
                ..
            }
        ));
    }

    /// Gives a hook payload to the bookkeeper as the daemon does. Returns the effects of a stop.
    fn deliver_hook(
        bk: &mut Bookkeeper,
        secs: u64,
        raw: &str,
        event: HookEvent,
        lid_closed: bool,
    ) -> Option<StopEffects> {
        let now = Duration::from_secs(secs);
        let action = parse_hook_payload(raw, event, None);
        let keep_alive = matches!(action, HookAction::KeepAlive(_));
        match action {
            HookAction::Start(turn) | HookAction::KeepAlive(turn) => {
                bk.on_start(now, turn, None, None, keep_alive, lid_closed);
                None
            }
            HookAction::Stop {
                turn,
                outcome,
                background_work,
                ..
            } => Some(bk.on_stop_with_background(
                now,
                turn,
                None,
                outcome,
                background_work,
                lid_closed,
            )),
            HookAction::NeedsInput { .. } => panic!("the sequence has no needs-input event"),
        }
    }

    #[test]
    fn background_subagent_hand_back_gives_one_stop_with_the_user_prompt() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw, event| deliver_hook(&mut bk, secs, raw, event, false);

        assert!(deliver(0, CLAUDE_USER_PROMPT, HookEvent::Start).is_none());
        assert!(deliver(5, CLAUDE_STOP_RUNNING_SUBAGENT, HookEvent::Stop).is_none());
        assert!(deliver(40, CLAUDE_HAND_BACK_PROMPT, HookEvent::Start).is_none());
        let stop = deliver(52, CLAUDE_STOP_NO_BACKGROUND_TASKS, HookEvent::Stop)
            .expect("the turn after the hand-back stops the session");

        let raw: Value = serde_json::from_str(CLAUDE_USER_PROMPT).unwrap();
        let user_prompt = truncate_snippet(raw["prompt"].as_str().unwrap(), 90);
        assert!(stop.was_tracked);
        assert_eq!(stop.detail, user_prompt);
        assert_eq!(stop.duration, Some(Duration::from_secs(52)));
        assert_eq!(stop.remaining_active, 0);
        assert_eq!(bk.recent_finished().len(), 1);
    }

    #[test]
    fn background_subagent_keeps_the_guard_with_the_lid_closed() {
        let mut bk = test_bookkeeper();
        deliver_hook(&mut bk, 0, CLAUDE_USER_PROMPT, HookEvent::Start, true);
        deliver_hook(
            &mut bk,
            5,
            CLAUDE_STOP_RUNNING_SUBAGENT,
            HookEvent::Stop,
            true,
        );

        assert!(bk.should_hold_guard(true, 0));
        let tick = bk.tick(Duration::from_secs(5 + 30), true, |_| true);
        assert!(!tick.suspend_idle);
        assert!(bk.is_active("08042131-5d52-41de-88bc-a4eaf5ece362"));

        deliver_hook(&mut bk, 40, CLAUDE_HAND_BACK_PROMPT, HookEvent::Start, true);
        let stop = deliver_hook(
            &mut bk,
            52,
            CLAUDE_STOP_NO_BACKGROUND_TASKS,
            HookEvent::Stop,
            true,
        )
        .expect("the turn after the hand-back stops the session");
        assert!(stop.started_idle_countdown);
    }

    #[test]
    fn background_command_finishes_the_turn_but_keeps_the_laptop_awake() {
        for kind in ["shell", "monitor"] {
            let mut bk = test_bookkeeper();
            let running =
                claude_stop_payload(json!([{"id": "b1", "type": kind, "status": "running"}]));
            let prompt = claude_prompt_payload("Build it");
            deliver_hook(&mut bk, 0, &prompt, HookEvent::Start, true);
            let stop = deliver_hook(&mut bk, 5, &running, HookEvent::Stop, true).unwrap();
            assert_eq!(stop.remaining_active, 0);
            assert_eq!(stop.sound, Some(SoundKind::AllAgentsDone));
            assert!(!stop.started_idle_countdown);
            assert_eq!(bk.background_ids(), ["sess-1"]);

            let tick = bk.tick(Duration::from_secs(3600), true, |_| true);
            assert!(!tick.suspend_idle && !tick.started_idle_countdown);
            assert!(bk.should_hold_guard(true, 0));

            // The result of the command starts a turn, and that turn leaves nothing behind.
            let result = claude_prompt_payload("<task-notification>done");
            deliver_hook(&mut bk, 3700, &result, HookEvent::Start, true);
            let idle = claude_stop_payload(json!([]));
            let stop = deliver_hook(&mut bk, 3710, &idle, HookEvent::Stop, true).unwrap();
            assert!(stop.started_idle_countdown);
            assert!(
                bk.tick(Duration::from_secs(3740), true, |_| true)
                    .suspend_idle
            );
        }
    }

    #[test]
    fn background_hold_ends_at_its_time_limit() {
        let mut bk = test_bookkeeper();
        let running =
            claude_stop_payload(json!([{"id": "b1", "type": "shell", "status": "running"}]));
        let prompt = claude_prompt_payload("Start a server");
        deliver_hook(&mut bk, 0, &prompt, HookEvent::Start, true);
        deliver_hook(&mut bk, 10, &running, HookEvent::Stop, true);

        let before = bk.tick(Duration::from_secs(7209), true, |_| true);
        assert!(before.expired_background.is_empty());
        let limit = bk.tick(Duration::from_secs(7210), true, |_| true);
        assert_eq!(limit.expired_background, ["sess-1"]);
        assert!(limit.started_idle_countdown && !limit.suspend_idle);
        assert!(
            bk.tick(Duration::from_secs(7240), true, |_| true)
                .suspend_idle
        );
    }

    #[test]
    fn background_hold_ends_when_the_session_exits() {
        let mut bk = test_bookkeeper();
        let turn = AgentTurn::new("s", "proj", "claude");
        bk.on_start(Duration::ZERO, turn.clone(), None, Some(42), false, false);
        let now = Duration::from_secs(1);
        let stop = bk.on_stop_with_background(now, turn, None, AgentOutcome::Done, true, false);
        assert!(!stop.should_release_guard_now);
        assert!(!bk.on_lid_opened());

        let tick = bk.tick(Duration::from_secs(2), false, |_| false);
        assert_eq!(tick.expired_background, ["s"]);
        assert!(tick.should_release_guard_now);
        assert!(!bk.should_hold_guard(false, 0));
    }

    const QUEUED_SESSION: &str = "0372dca6-bf86-4585-b53a-d40b1ec43fd6";
    // The running turn takes the queued prompt: one Stop.
    const ABSORBED_PROMPT: &str =
        include_str!("../testdata/claude-code-2.1.340/queued-absorbed-prompt.json");
    const ABSORBED_QUEUED_PROMPT: &str =
        include_str!("../testdata/claude-code-2.1.340/queued-absorbed-queued-prompt.json");
    const ABSORBED_STOP: &str =
        include_str!("../testdata/claude-code-2.1.340/queued-absorbed-stop.json");
    // The queued prompt starts a separate turn: two Stops, no second UserPromptSubmit.
    const SEPARATE_PROMPT: &str =
        include_str!("../testdata/claude-code-2.1.340/queued-separate-prompt.json");
    const SEPARATE_QUEUED_PROMPT: &str =
        include_str!("../testdata/claude-code-2.1.340/queued-separate-queued-prompt.json");
    const SEPARATE_STOP: &str =
        include_str!("../testdata/claude-code-2.1.340/queued-separate-stop.json");
    const SEPARATE_QUEUED_STOP: &str =
        include_str!("../testdata/claude-code-2.1.340/queued-separate-queued-stop.json");

    /// A Claude Code hook payload of the session of the queued-prompt fixtures.
    fn queued_session_payload(prompt_id: &str, fields: Value) -> String {
        let mut payload = json!({
            "session_id": QUEUED_SESSION,
            "cwd": "/home/user/tmp/hooktest",
            "prompt_id": prompt_id,
        });
        let payload_fields = payload.as_object_mut().unwrap();
        payload_fields.extend(fields.as_object().unwrap().clone());
        payload.to_string()
    }

    fn user_prompt(prompt_id: &str, prompt: &str) -> String {
        queued_session_payload(
            prompt_id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}),
        )
    }

    fn turn_stop(prompt_id: &str, background_tasks: Value) -> String {
        queued_session_payload(
            prompt_id,
            json!({"hook_event_name": "Stop", "background_tasks": background_tasks}),
        )
    }

    fn running_subagent() -> Value {
        json!([{"id": "a1", "type": "subagent", "status": "running"}])
    }

    fn parsed_prompt_id(action: HookAction) -> Option<String> {
        match action {
            HookAction::Start(turn)
            | HookAction::KeepAlive(turn)
            | HookAction::Stop { turn, .. } => turn.prompt_id,
            HookAction::NeedsInput { .. } => panic!("a needs-input action has no prompt_id"),
        }
    }

    #[test]
    fn claude_payload_gives_the_prompt_id() {
        let start = parse_hook_payload(SEPARATE_QUEUED_PROMPT, HookEvent::Start, None);
        assert!(matches!(start, HookAction::Start(_)));
        assert_eq!(
            parsed_prompt_id(start).as_deref(),
            Some("78c3f88b-7f7b-4285-9c05-2bfb6d8b6d17")
        );

        let keep_alive = parse_hook_payload(CLAUDE_STOP_RUNNING_SUBAGENT, HookEvent::Stop, None);
        assert!(matches!(keep_alive, HookAction::KeepAlive(_)));
        assert_eq!(
            parsed_prompt_id(keep_alive).as_deref(),
            Some("795cb1fc-c338-465a-a576-06376e491b98")
        );

        let stop = parse_hook_payload(SEPARATE_QUEUED_STOP, HookEvent::Stop, None);
        assert!(matches!(stop, HookAction::Stop { .. }));
        assert_eq!(
            parsed_prompt_id(stop).as_deref(),
            Some("8da8aef3-a02d-4719-9176-098f13b3ca65")
        );
    }

    #[test]
    fn queued_prompt_of_a_separate_turn_goes_to_the_stop_of_that_turn() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw, event| deliver_hook(&mut bk, secs, raw, event, false);

        assert!(deliver(0, SEPARATE_PROMPT, HookEvent::Start).is_none());
        assert!(deliver(1, SEPARATE_QUEUED_PROMPT, HookEvent::Start).is_none());
        let first = deliver(16, SEPARATE_STOP, HookEvent::Stop).unwrap();
        let second = deliver(17, SEPARATE_QUEUED_STOP, HookEvent::Stop).unwrap();

        assert_eq!(
            first.detail.as_deref(),
            Some("Write a 600-word story about a lighthouse. No tools.")
        );
        assert_eq!(first.duration, Some(Duration::from_secs(16)));
        assert_eq!(second.detail.as_deref(), Some("Reply only QUEUED-3."));
        assert_eq!(second.duration, Some(Duration::from_secs(1)));
    }

    #[test]
    fn queued_prompt_that_the_running_turn_takes_keeps_the_turn_prompt_and_duration() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw: &str, event| deliver_hook(&mut bk, secs, raw, event, false);

        assert!(deliver(0, ABSORBED_PROMPT, HookEvent::Start).is_none());
        assert!(deliver(5, ABSORBED_QUEUED_PROMPT, HookEvent::Start).is_none());
        let first = deliver(33, ABSORBED_STOP, HookEvent::Stop).unwrap();
        assert!(deliver(100, &user_prompt("n1", "New prompt"), HookEvent::Start).is_none());
        let last = deliver(110, &turn_stop("n1", json!([])), HookEvent::Stop).unwrap();

        assert_eq!(
            first.detail.as_deref(),
            Some("Run ping -c 30 127.0.0.1 with the Bash tool, then reply only DONE-1.")
        );
        assert_eq!(first.duration, Some(Duration::from_secs(33)));
        assert_eq!(last.detail.as_deref(), Some("New prompt"));
        assert_eq!(last.duration, Some(Duration::from_secs(10)));
    }

    #[test]
    fn new_user_prompt_drops_the_queued_prompt() {
        let mut bk = test_bookkeeper();
        deliver_hook(&mut bk, 0, ABSORBED_PROMPT, HookEvent::Start, false);
        deliver_hook(&mut bk, 5, ABSORBED_QUEUED_PROMPT, HookEvent::Start, false);
        deliver_hook(&mut bk, 33, ABSORBED_STOP, HookEvent::Stop, false);
        deliver_hook(
            &mut bk,
            100,
            &user_prompt("n1", "New prompt"),
            HookEvent::Start,
            false,
        );
        // The agent TTL removes the entry of the new turn before its Stop comes.
        assert_eq!(
            bk.tick(Duration::from_secs(700), false, |_| true)
                .pruned
                .len(),
            1
        );

        let stop = deliver_hook(
            &mut bk,
            710,
            &turn_stop("n1", json!([])),
            HookEvent::Stop,
            false,
        )
        .unwrap();
        assert_eq!(stop.detail, None);
    }

    #[test]
    fn keep_alive_of_a_separate_queued_turn_gets_the_queued_prompt() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw: &str, event| deliver_hook(&mut bk, secs, raw, event, false);

        deliver(0, SEPARATE_PROMPT, HookEvent::Start);
        deliver(1, SEPARATE_QUEUED_PROMPT, HookEvent::Start);
        deliver(16, SEPARATE_STOP, HookEvent::Stop);
        assert!(deliver(17, &turn_stop("b1", running_subagent()), HookEvent::Stop).is_none());
        let stop = deliver(50, &turn_stop("b1", json!([])), HookEvent::Stop).unwrap();

        assert_eq!(stop.detail.as_deref(), Some("Reply only QUEUED-3."));
        assert_eq!(stop.duration, Some(Duration::from_secs(34)));
    }

    #[test]
    fn start_with_a_new_prompt_id_replaces_the_detail_of_an_active_entry() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw: &str, event| deliver_hook(&mut bk, secs, raw, event, false);

        deliver(0, &user_prompt("a1", "First prompt"), HookEvent::Start);
        deliver(5, &user_prompt("a1", "Queued prompt"), HookEvent::Start);
        assert!(deliver(10, &turn_stop("a1", running_subagent()), HookEvent::Stop).is_none());
        deliver(20, &user_prompt("n1", "New prompt"), HookEvent::Start);
        let stop = deliver(30, &turn_stop("n1", json!([])), HookEvent::Stop).unwrap();
        // The new prompt dropped the queued prompt, so a later turn without a Start gets none.
        let later = deliver(40, &turn_stop("x1", json!([])), HookEvent::Stop).unwrap();

        assert_eq!(stop.detail.as_deref(), Some("New prompt"));
        assert_eq!(stop.duration, Some(Duration::from_secs(30)));
        assert_eq!(later.detail, None);
    }

    #[test]
    fn second_stop_of_the_same_turn_does_not_take_the_queued_prompt() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw, event| deliver_hook(&mut bk, secs, raw, event, false);

        deliver(0, SEPARATE_PROMPT, HookEvent::Start);
        deliver(1, SEPARATE_QUEUED_PROMPT, HookEvent::Start);
        deliver(16, SEPARATE_STOP, HookEvent::Stop);
        let again = deliver(17, SEPARATE_STOP, HookEvent::Stop).unwrap();

        assert_eq!(again.detail, None);
    }

    #[test]
    fn start_without_a_prompt_does_not_take_the_queued_prompt() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw: &str, event| deliver_hook(&mut bk, secs, raw, event, false);
        let envelope = "<task-notification>\n<task-id>b1</task-id>\n</task-notification>";

        deliver(0, ABSORBED_PROMPT, HookEvent::Start);
        deliver(5, ABSORBED_QUEUED_PROMPT, HookEvent::Start);
        deliver(33, ABSORBED_STOP, HookEvent::Stop);
        deliver(60, &user_prompt("h1", envelope), HookEvent::Start);
        let stop = deliver(70, &turn_stop("h1", json!([])), HookEvent::Stop).unwrap();

        assert_eq!(stop.detail, None);
    }

    #[test]
    fn prompt_queued_during_a_hand_back_turn_is_a_queued_prompt() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw: &str, event| deliver_hook(&mut bk, secs, raw, event, false);
        let envelope = "<task-notification>\n<task-id>b1</task-id>\n</task-notification>";

        deliver(0, &user_prompt("a1", "First prompt"), HookEvent::Start);
        assert!(deliver(10, &turn_stop("a1", running_subagent()), HookEvent::Stop).is_none());
        deliver(40, &user_prompt("h1", envelope), HookEvent::Start);
        deliver(45, &user_prompt("h1", "Queued prompt"), HookEvent::Start);
        let hand_back = deliver(50, &turn_stop("h1", json!([])), HookEvent::Stop).unwrap();
        let queued = deliver(51, &turn_stop("k1", json!([])), HookEvent::Stop).unwrap();

        assert_eq!(hand_back.detail.as_deref(), Some("First prompt"));
        assert_eq!(hand_back.duration, Some(Duration::from_secs(50)));
        assert_eq!(queued.detail.as_deref(), Some("Queued prompt"));
        assert_eq!(queued.duration, Some(Duration::from_secs(1)));
    }

    #[test]
    fn queued_turn_after_a_keep_alive_stops_with_the_first_prompt() {
        let mut bk = test_bookkeeper();
        let mut deliver = |secs, raw: &str, event| deliver_hook(&mut bk, secs, raw, event, false);

        deliver(0, &user_prompt("a1", "First prompt"), HookEvent::Start);
        deliver(5, &user_prompt("a1", "Queued prompt"), HookEvent::Start);
        assert!(deliver(10, &turn_stop("a1", running_subagent()), HookEvent::Stop).is_none());
        let stop = deliver(12, &turn_stop("q1", json!([])), HookEvent::Stop).unwrap();

        assert_eq!(stop.detail.as_deref(), Some("First prompt"));
        assert_eq!(stop.duration, Some(Duration::from_secs(12)));
    }

    #[test]
    fn start_without_prompt_id_replaces_the_detail_as_before() {
        let mut bk = test_bookkeeper();
        for (secs, detail) in [(0, "First prompt"), (10, "Second prompt")] {
            bk.on_start(
                Duration::from_secs(secs),
                AgentTurn {
                    detail: Some(detail.into()),
                    ..AgentTurn::new("conv-1", "agentleman", "agy")
                },
                None,
                None,
                false,
                false,
            );
        }
        let stop = bk.on_stop(
            Duration::from_secs(20),
            AgentTurn::new("conv-1", "agentleman", "agy"),
            None,
            AgentOutcome::Done,
            false,
        );

        assert_eq!(stop.detail.as_deref(), Some("Second prompt"));
        assert_eq!(stop.duration, Some(Duration::from_secs(20)));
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

        let env = b"PATH=/usr/bin\0AGY_NESTED_DELEGATE=1\0PYTTY_PANE=70\0";
        assert_eq!(lookup_proc_environ(env, "PYTTY_PANE"), Some("70"));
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
        assert!(is_non_interactive_agent_args(
            &["agy".into(), "acp".into(),]
        ));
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

    #[test]
    fn parse_codex_hook_payloads_and_interrupt_outcome() {
        let codex_start = r#"{
            "session_id": "01a24e24-17ee-7442-8d34-029a8faf1a8f",
            "turn_id": "01a24e24-1e18-7a72-920e-7890eb5a524a",
            "transcript_path": "/home/mpa/.codex/sessions/2026/12/07/rollout.jsonl",
            "cwd": "/home/mpa/Projects/agentleman",
            "hook_event_name": "UserPromptSubmit",
            "model": "gpt-6.2-sol",
            "permission_mode": "default",
            "prompt": "add codex hook support"
        }"#;
        assert_eq!(
            parse_hook_payload(codex_start, HookEvent::Start, Some("auto")),
            HookAction::Start(AgentTurn {
                id: "01a24e24-17ee-7442-8d34-029a8faf1a8f".into(),
                label: "agentleman".into(),
                source: "codex".into(),
                detail: Some("add codex hook support".into()),
                prompt_id: None,
            })
        );
        assert_eq!(
            extract_hook_cwd(codex_start).as_deref(),
            Some("/home/mpa/Projects/agentleman")
        );
        assert!(!payload_is_subagent(codex_start));

        let codex_subagent_start = r#"{
            "session_id": "sub-1",
            "turn_id": "turn-1",
            "agent_id": "agent-42",
            "agent_type": "explorer",
            "cwd": "/home/mpa/Projects/agentleman",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "inspect files"
        }"#;
        assert!(payload_is_subagent(codex_subagent_start));

        let codex_stop = r#"{
            "session_id": "01a24e24-17ee-7442-8d34-029a8faf1a8f",
            "turn_id": "01a24e24-1e18-7a72-920e-7890eb5a524a",
            "cwd": "/home/mpa/Projects/agentleman",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
            "last_assistant_message": "done"
        }"#;
        assert_eq!(
            parse_hook_payload(codex_stop, HookEvent::Stop, Some("codex")),
            HookAction::Stop {
                turn: AgentTurn {
                    id: "01a24e24-17ee-7442-8d34-029a8faf1a8f".into(),
                    label: "agentleman".into(),
                    source: "codex".into(),
                    detail: None,
                    prompt_id: None,
                },
                outcome: AgentOutcome::Done,
                last_message: Some("done".into()),
                background_work: false,
            }
        );

        let codex_interrupt = r#"{
            "session_id": "01a24e24-17ee-7442-8d34-029a8faf1a8f",
            "turn_id": "01a24e24-1e18-7a72-920e-7890eb5a524a",
            "cwd": "/home/mpa/Projects/agentleman",
            "hook_event_name": "Interrupt"
        }"#;
        assert_eq!(
            parse_hook_payload(codex_interrupt, HookEvent::Stop, None),
            HookAction::Stop {
                turn: AgentTurn {
                    id: "01a24e24-17ee-7442-8d34-029a8faf1a8f".into(),
                    label: "agentleman".into(),
                    source: "codex".into(),
                    detail: None,
                    prompt_id: None,
                },
                outcome: AgentOutcome::Canceled,
                last_message: None,
                background_work: false,
            }
        );
        assert_eq!(hook_stdout_response(HookEvent::Start, "codex"), "{}");
        assert_eq!(hook_stdout_response(HookEvent::Stop, "codex"), "{}");
    }

    #[test]
    fn classify_and_filter_codex_interactive_app_server_and_exec() {
        assert_eq!(
            classify_agent_cli_process(
                "codex",
                &[
                    "/home/mpa/.codex/packages/app-server-daemon/bin/codex".into(),
                    "app-server".into(),
                    "--listen".into(),
                    "unix://".into(),
                    "--managed-daemon".into(),
                ]
            ),
            Some("codex")
        );
        assert_eq!(
            classify_agent_cli_process(
                "node",
                &[
                    "/usr/bin/node".into(),
                    "/usr/lib/node_modules/@openai/codex/bin/codex.js".into(),
                ]
            ),
            Some("codex")
        );

        // Codex -p is --profile (interactive!), NOT --print
        assert!(!is_non_interactive_agent_args(&[
            "codex".into(),
            "-p".into(),
            "work".into(),
        ]));
        assert!(!is_non_interactive_agent_args(&[
            "codex".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
        ]));
        assert!(!is_non_interactive_agent_args(&[
            "codex".into(),
            "resume".into(),
            "--last".into(),
        ]));
        assert!(!is_non_interactive_agent_args(&[
            "codex".into(),
            "app-server".into(),
            "--listen".into(),
            "unix://".into(),
            "--managed-daemon".into(),
        ]));
        assert!(is_codex_app_server_args(&[
            "codex".into(),
            "-c".into(),
            "model=\"o3\"".into(),
            "app-server".into(),
            "--managed-daemon".into(),
        ]));

        // Non-interactive Codex subcommands must be flagged
        assert!(is_non_interactive_agent_args(&[
            "codex".into(),
            "exec".into(),
            "fix tests".into(),
        ]));
        assert!(is_non_interactive_agent_args(&[
            "codex".into(),
            "-p".into(),
            "ci".into(),
            "e".into(),
            "fix tests".into(),
        ]));
        assert!(is_non_interactive_agent_args(&[
            "codex".into(),
            "--model".into(),
            "gpt-6.2-sol".into(),
            "review".into(),
            "--uncommitted".into(),
        ]));
        assert!(is_non_interactive_agent_args(&[
            "codex".into(),
            "exec-server".into(),
        ]));

        // Shared Codex app-server daemon has no TTY but serves interactive TUI sessions -> Track
        let codex_daemon = HookEnvContext {
            host: HookHostProcess {
                pid: Some(11474),
                name: Some("codex".into()),
                args: vec![
                    "/home/mpa/.codex/packages/app-server-daemon/bin/codex".into(),
                    "app-server".into(),
                    "--listen".into(),
                    "unix://".into(),
                    "--analytics-default-enabled".into(),
                    "--managed-daemon".into(),
                ],
                has_tty: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(should_track_hook(&codex_daemon), HookFilterDecision::Track);

        // Subagent hook inside Codex app-server -> Ignore (even with force)
        let codex_subagent = HookEnvContext {
            is_subagent: true,
            force: true,
            ..codex_daemon.clone()
        };
        assert!(matches!(
            should_track_hook(&codex_subagent),
            HookFilterDecision::Ignore(_)
        ));

        // Standalone headless codex --no-daemon (not app-server) -> Ignore
        let headless_codex = HookEnvContext {
            host: HookHostProcess {
                pid: Some(50001),
                name: Some("codex".into()),
                args: vec!["codex".into(), "--no-daemon".into()],
                has_tty: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            should_track_hook(&headless_codex),
            HookFilterDecision::Ignore(_)
        ));

        // Standalone codex exec even with TTY -> Ignore
        let codex_exec = HookEnvContext {
            host: HookHostProcess {
                pid: Some(50002),
                name: Some("codex".into()),
                args: vec!["codex".into(), "exec".into(), "say hi".into()],
                has_tty: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            should_track_hook(&codex_exec),
            HookFilterDecision::Ignore(_)
        ));

        // Effective cwd resolution & unique pane selection
        assert_eq!(
            codex_effective_cwd(
                &["codex".into(), "-C".into(), "/tmp/repo".into()],
                Some(Path::new("/home/mpa"))
            ),
            Some(PathBuf::from("/tmp/repo"))
        );
        assert_eq!(
            codex_effective_cwd(
                &["codex".into(), "--cd=sub".into()],
                Some(Path::new("/home/mpa/Projects"))
            ),
            Some(PathBuf::from("/home/mpa/Projects/sub"))
        );
        assert_eq!(
            codex_effective_cwd(
                &["codex".into(), "-C/tmp/attached".into()],
                Some(Path::new("/home/mpa"))
            ),
            Some(PathBuf::from("/tmp/attached"))
        );
        assert_eq!(
            codex_effective_cwd(&["codex".into()], Some(Path::new("/home/mpa/Projects/x"))),
            Some(PathBuf::from("/home/mpa/Projects/x"))
        );
        assert_eq!(select_unique_pytty_pane(&[]), None);
        assert_eq!(select_unique_pytty_pane(&[None]), None);
        assert_eq!(select_unique_pytty_pane(&[Some(51)]), Some(51));
        assert_eq!(select_unique_pytty_pane(&[Some(51), Some(51)]), Some(51));
        assert_eq!(select_unique_pytty_pane(&[Some(51), None]), None);
        assert_eq!(select_unique_pytty_pane(&[Some(51), Some(52)]), None);
    }

    #[test]
    fn merge_and_remove_codex_hooks_json_preserves_positions_and_cleans_up() {
        // Fresh creation
        let fresh = merge_codex_hooks_json(None, "/home/u/.local/bin/agentleman").unwrap();
        let fresh_val: Value = serde_json::from_str(&fresh).unwrap();
        assert_eq!(
            fresh_val["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"],
            "/home/u/.local/bin/agentleman hook start --source codex"
        );
        assert_eq!(
            fresh_val["hooks"]["Stop"][0]["hooks"][0]["command"],
            "/home/u/.local/bin/agentleman hook stop --source codex"
        );
        assert_eq!(
            fresh_val["hooks"]["Interrupt"][0]["hooks"][0]["command"],
            "/home/u/.local/bin/agentleman hook stop --source codex"
        );
        assert_eq!(fresh_val["hooks"]["Interrupt"][0]["hooks"][0]["timeout"], 3);
        // Removing from a file containing only agentleman returns None so the file can be deleted
        assert_eq!(remove_codex_hooks_json(&fresh).unwrap(), None);

        // Existing hooks before AND after agentleman keep their exact indices on re-install
        let existing = r#"{
            "description": "User hooks",
            "hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": "echo first"}]},
                    {"hooks": [{"type": "command", "command": "/old/agentleman hook stop --source codex"}]},
                    {"hooks": [{"type": "command", "command": "echo last"}]}
                ]
            }
        }"#;
        let m1 = merge_codex_hooks_json(Some(existing), "/home/u/.local/bin/agentleman").unwrap();
        let m2 = merge_codex_hooks_json(Some(&m1), "/home/u/.local/bin/agentleman").unwrap();
        assert_eq!(m1, m2);
        let parsed: Value = serde_json::from_str(&m2).unwrap();
        assert_eq!(parsed["description"], "User hooks");
        let stop_arr = parsed["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_arr.len(), 3);
        assert_eq!(stop_arr[0]["hooks"][0]["command"], "echo first");
        assert_eq!(
            stop_arr[1]["hooks"][0]["command"],
            "/home/u/.local/bin/agentleman hook stop --source codex"
        );
        assert_eq!(stop_arr[2]["hooks"][0]["command"], "echo last");

        let after_rem = remove_codex_hooks_json(&m2).unwrap().unwrap();
        let after_val: Value = serde_json::from_str(&after_rem).unwrap();
        assert_eq!(after_val["description"], "User hooks");
        assert_eq!(after_val["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert!(after_val["hooks"].get("UserPromptSubmit").is_none());
        assert!(after_val["hooks"].get("Interrupt").is_none());

        assert!(codex_config_has_trusted_hooks(
            "[hooks.state.'/home/u/.codex/hooks.json:Stop:0:0']\ntrusted_hash = \"abc\"\n",
            Path::new("/home/u/.codex/hooks.json")
        ));
        assert!(!codex_config_has_trusted_hooks(
            "model = \"gpt-6.2-astra\"\n",
            Path::new("/home/u/.codex/hooks.json")
        ));
    }

    #[test]
    fn codex_rollout_parser_arms_interactive_root_turns_and_ignores_exec_and_subagents() {
        // Interactive TUI session
        let mut p = CodexRolloutParser::default();
        let meta_line = r#"{"timestamp":"2026-12-07T07:00:09.075Z","type":"session_meta","payload":{"session_id":"01a24f4d-182e","cwd":"/home/mpa/Projects/agentleman","originator":"codex-tui","source":"vscode","thread_source":"user"}}"#;
        assert_eq!(p.feed_line(meta_line), None);
        assert!(p.meta.as_ref().unwrap().is_interactive_root);

        let task_start = r#"{"timestamp":"2026-12-07T07:00:09.076Z","type":"event_msg","payload":{"type":"task_started","turn_attribution":{"turn_id":"t1","turn_trigger":"user","parent_turn_id":null}}}"#;
        assert_eq!(
            p.feed_line(task_start),
            Some(CodexRolloutEvent::Start {
                id: "01a24f4d-182e".into(),
                label: "agentleman".into(),
                cwd: Some("/home/mpa/Projects/agentleman".into()),
            })
        );

        // High-volume non-lifecycle lines are ignored
        let token_line = r#"{"type":"event_msg","payload":{"type":"token_count","info":{}}}"#;
        assert_eq!(p.feed_line(token_line), None);

        let abort_line =
            r#"{"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#;
        assert_eq!(
            p.feed_line(abort_line),
            Some(CodexRolloutEvent::StopIfActive {
                id: "01a24f4d-182e".into(),
                label: "agentleman".into(),
                outcome: AgentOutcome::Canceled,
            })
        );

        let done_line = r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1"}}"#;
        assert_eq!(
            p.feed_line(done_line),
            Some(CodexRolloutEvent::StopIfActive {
                id: "01a24f4d-182e".into(),
                label: "agentleman".into(),
                outcome: AgentOutcome::Done,
            })
        );

        // Non-interactive codex exec must be ignored
        let mut p_exec = CodexRolloutParser::default();
        let exec_meta = r#"{"type":"session_meta","payload":{"session_id":"exec-1","cwd":"/home/mpa/ohtu","originator":"codex_exec","source":"exec","thread_source":"user"}}"#;
        p_exec.feed_line(exec_meta);
        assert!(!p_exec.meta.as_ref().unwrap().is_interactive_root);
        assert_eq!(p_exec.feed_line(task_start), None);

        // Codex subagent thread must be ignored
        let mut p_sub = CodexRolloutParser::default();
        let sub_meta = r#"{"type":"session_meta","payload":{"session_id":"sub-1","cwd":"/home/mpa/ohtu","originator":"codex-tui","source":{"subagent":{"thread_spawn":{"parent_thread_id":"p1"}}},"thread_source":"subagent"}}"#;
        p_sub.feed_line(sub_meta);
        assert!(!p_sub.meta.as_ref().unwrap().is_interactive_root);
        assert_eq!(p_sub.feed_line(task_start), None);

        // Child/non-user turn attribution inside root session must be ignored
        let child_start = r#"{"type":"event_msg","payload":{"type":"task_started","turn_attribution":{"turn_id":"t2","turn_trigger":"subagent","parent_turn_id":"t1"}}}"#;
        assert_eq!(p.feed_line(child_start), None);

        // Duplicate canceled stop when untracked must not pollute recent history
        let mut bk = test_bookkeeper();
        let eff = bk.on_stop(
            Duration::from_secs(5),
            AgentTurn::new("already-stopped", "agentleman", "codex"),
            None,
            AgentOutcome::Canceled,
            false,
        );
        assert!(!eff.was_tracked);
        assert_eq!(eff.sound, None);
        assert!(bk.recent_finished().is_empty());
    }

    #[test]
    fn build_agent_restore_command_formats_agy_claude_and_codex() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

        // agy preserves flags, replaces old --resume/-c, drops -i prompt
        assert_eq!(
            build_agent_restore_command(
                "agy",
                "1a701133-fb1d-41aa-be44-a6c4d4643dbf",
                &s(&[
                    "agy",
                    "--dangerously-skip-permissions",
                    "--model",
                    "gemini-3",
                    "-i",
                    "initial prompt",
                    "--resume",
                    "old-id",
                ]),
            ),
            Some(s(&[
                "agy",
                "--dangerously-skip-permissions",
                "--model",
                "gemini-3",
                "--resume",
                "1a701133-fb1d-41aa-be44-a6c4d4643dbf",
            ]))
        );

        // agy works with empty host_args (e.g. macOS fallback)
        assert_eq!(
            build_agent_restore_command("agy", "sess-1", &[]),
            Some(s(&["agy", "--resume", "sess-1"]))
        );

        // claude handles node-wrapped invocation, strips positional prompt, --continue, --fork-session,
        // and preserves unknown value-taking flags and variadic flags
        assert_eq!(
            build_agent_restore_command(
                "claude",
                "claude-uuid-1",
                &s(&[
                    "node",
                    "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
                    "--dangerously-skip-permissions",
                    "--fork-session",
                    "--future-opt",
                    "val1",
                    "--add-dir",
                    "/dir1",
                    "/dir2",
                    "--continue",
                    "refactor auth",
                ]),
            ),
            Some(s(&[
                "claude",
                "--dangerously-skip-permissions",
                "--future-opt",
                "val1",
                "--add-dir",
                "/dir1",
                "/dir2",
                "--resume",
                "claude-uuid-1",
            ]))
        );

        // Relative argv[0] falls back to bare binary name
        assert_eq!(
            build_agent_restore_command("agy", "sess-2", &s(&["./agy", "--sandbox"])),
            Some(s(&["agy", "--sandbox", "--resume", "sess-2"]))
        );

        // codex preserves global flags, replaces old resume/fork target and strips prompt
        assert_eq!(
            build_agent_restore_command(
                "codex",
                "01a24c51-b68e-7752-8be1-0e531a90d239",
                &s(&[
                    "codex",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "-m",
                    "o3",
                    "resume",
                    "old-thread",
                    "--last",
                ]),
            ),
            Some(s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-m",
                "o3",
                "resume",
                "01a24c51-b68e-7752-8be1-0e531a90d239",
            ]))
        );

        // Non-interactive commands and fallback/invalid session IDs return None
        assert_eq!(
            build_agent_restore_command("agy", "agy-default", &s(&["agy"])),
            None
        );
        assert_eq!(
            build_agent_restore_command("agy", "sess-1", &s(&["agy", "-p", "hi"])),
            None
        );
        assert_eq!(
            build_agent_restore_command("codex", "sess-1", &s(&["codex", "exec", "hi"])),
            None
        );
        assert_eq!(
            build_agent_restore_command("codex", "sess-1", &s(&["codex", "app-server"])),
            None
        );
        assert_eq!(
            build_agent_restore_command("agy", "-bad", &s(&["agy"])),
            None
        );
        assert_eq!(
            build_agent_restore_command("agent", "sess-1", &s(&["agy"])),
            None
        );
    }

    #[test]
    fn parse_proc_stat_ids_and_owner_pid_match_foreground_pgrp() {
        let stat = "101 (agy) S 100 100 50 34816 100 4194304 0";
        assert_eq!(parse_proc_stat_ids(stat), Some((100, 100, 34816, 100)));
        assert_eq!(pytty_restore_owner_pid(101, Some(100), Some(100)), 100);
        assert_eq!(pytty_restore_owner_pid(101, Some(100), Some(50)), 101);
        assert_eq!(pytty_restore_owner_pid(101, None, None), 101);
    }

    #[test]
    fn launcher_prefix_stripping_wrapping_and_base_command_are_idempotent() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let launcher = Path::new("/home/mpa/.local/bin/agentleman");

        let wrapped = wrap_restore_command_with_launcher(
            launcher,
            s(&["agy", "--dangerously-skip-permissions", "--resume", "abc"]),
        );
        assert_eq!(
            wrapped,
            s(&[
                "/home/mpa/.local/bin/agentleman",
                "launch",
                "--",
                "agy",
                "--dangerously-skip-permissions",
                "--resume",
                "abc",
            ])
        );

        // Wrapping twice is idempotent
        assert_eq!(
            wrap_restore_command_with_launcher(launcher, wrapped.clone()),
            wrapped
        );

        // Non-agent commands are untouched
        assert_eq!(
            wrap_restore_command_with_launcher(launcher, s(&["vim", "foo.rs"])),
            s(&["vim", "foo.rs"])
        );

        // build_agent_restore_command strips launcher prefixes in host_args
        assert_eq!(
            build_agent_restore_command("agy", "new-id", &wrapped),
            Some(s(&[
                "agy",
                "--dangerously-skip-permissions",
                "--resume",
                "new-id",
            ]))
        );

        let hub_agy = s(&[
            "/home/mpa/.local/bin/tokenhub",
            "run",
            "agy",
            "--",
            "--dangerously-skip-permissions",
        ]);
        assert_eq!(
            unwrap_tokenhub_run_args(&hub_agy),
            Some(("agy", &hub_agy[4..]))
        );
        let wrapped_hub = wrap_restore_command_with_launcher(launcher, hub_agy.clone());
        assert_eq!(wrapped_hub[0], "/home/mpa/.local/bin/agentleman");
        assert_eq!(&wrapped_hub[3..], hub_agy.as_slice());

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
            unwrap_tokenhub_run_args(&hub_codex),
            Some(("codex", &hub_codex[6..]))
        );
        assert_eq!(
            wrap_restore_command_with_launcher(launcher, hub_codex.clone())[3..],
            hub_codex[..]
        );
        assert_eq!(
            unwrap_tokenhub_run_args(&s(&["tokenhub", "run", "unknown", "--", "foo"])),
            None
        );

        // build_agent_base_command strips --resume for /new sessions
        assert_eq!(
            build_agent_base_command("agy", &wrapped),
            Some(s(&["agy", "--dangerously-skip-permissions"]))
        );
    }

    #[test]
    fn agents_codex_proxy_detection_and_wrapping_work() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        assert!(is_agents_codex_proxy("ai", &s(&["ai"])));
        assert!(is_agents_codex_proxy(
            "agents",
            &s(&[
                "/home/mpa/.local/bin/agents",
                "codex",
                "--dangerously-bypass-approvals-and-sandbox"
            ])
        ));
        assert!(!is_agents_codex_proxy("agents", &s(&["agents", "doctor"])));
        assert!(!is_agents_codex_proxy("bash", &s(&["bash"])));

        let raw_codex = s(&[
            "codex",
            "--dangerously-bypass-approvals-and-sandbox",
            "resume",
            "01a27540-134b-7341-9f68-b9edfeb9db6b",
        ]);
        let agents_bin = Path::new("/home/mpa/.local/bin/agents");
        let proxied = wrap_codex_restore_with_agents(agents_bin, raw_codex);
        assert_eq!(
            proxied,
            s(&[
                "/home/mpa/.local/bin/agents",
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "resume",
                "01a27540-134b-7341-9f68-b9edfeb9db6b",
            ])
        );
        assert_eq!(
            wrap_codex_restore_with_agents(agents_bin, proxied.clone()),
            proxied
        );

        let launcher = Path::new("/home/mpa/.local/bin/agentleman");
        let full = wrap_restore_command_with_launcher(launcher, proxied.clone());
        assert_eq!(
            full,
            s(&[
                "/home/mpa/.local/bin/agentleman",
                "launch",
                "--",
                "/home/mpa/.local/bin/agents",
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "resume",
                "01a27540-134b-7341-9f68-b9edfeb9db6b",
            ])
        );
        assert_eq!(
            unwrap_agents_codex_args(&proxied),
            Some(("/home/mpa/.local/bin/agents", &proxied[1..]))
        );
    }

    #[test]
    fn the_choice_of_no_koppi_stays_in_the_restore_command() {
        let s = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let launcher = Path::new("/b/agentleman");
        let plain = wrap_restore_command_with_launcher(launcher, s(&["claude", "--resume", "id"]));
        assert_eq!(keep_koppi_choice(plain.clone(), false), plain);
        let without = keep_koppi_choice(plain, true);
        assert_eq!(
            without,
            s(&[
                "/b/agentleman",
                "launch",
                "--no-koppi",
                "--",
                "claude",
                "--resume",
                "id"
            ])
        );
        assert_eq!(
            strip_agentleman_launch_prefix(&without),
            s(&["claude", "--resume", "id"])
        );
    }

    #[test]
    fn a_koppi_stands_for_its_agent() {
        let host = |command| parse_koppi_host(Some("42"), Some(command));
        assert_eq!(host(r#"["claude","-x"]"#).unwrap().1, "claude");
        assert_eq!(host(r#"["/b/agents","codex","-x"]"#).unwrap().1, "codex");
        assert_eq!(host(r#"["zsh"]"#), None);
        assert_eq!(parse_koppi_host(Some("1"), Some(r#"["claude"]"#)), None);
        assert_eq!(parse_koppi_host(None, None), None);
    }

    #[test]
    fn systemd_unit_survives_graphical_session_crash() {
        let unit = render_systemd_unit("/home/mpa/.local/bin/agentleman");
        assert!(unit.contains("After=dbus.socket\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert!(!unit.contains("graphical-session.target"));
    }
}
