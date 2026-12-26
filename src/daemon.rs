use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::NetProbeGuard;
use crate::bookkeeping::{
    AgentOutcome, AgentTurn, Bookkeeper, BookkeeperConfig, build_agent_restore_command,
    format_needs_input_notification, format_stop_notification, notification_id,
    wrap_codex_restore_with_agents, wrap_restore_command_with_launcher,
};
use crate::common::{WakeConfig, format_duration};
use crate::ipc::{IpcRequest, IpcServer, socket_path};
use crate::platform::{self, WakeGuard};
use crate::state::{
    ClosedSessionTracker, GuardConfig, GuardState, LidAction, SoundKind, StopReason,
    SuspendClockSnapshot, SuspendDecision, SuspendGateInput, evaluate_suspend_gate,
};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub wake: WakeConfig,
    pub guard: GuardConfig,
    pub bookkeeping: BookkeeperConfig,
    pub min_battery: u8,
    pub max_temp: f32,
    pub no_beep: bool,
    pub no_pause_media: bool,
    pub no_suspend: bool,
    pub ping_host: String,
    pub ping_interval: u64,
}

pub fn run_daemon(cfg: DaemonConfig) -> ExitCode {
    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let stop_flag = Arc::clone(&stop_flag);
        let _ = ctrlc::set_handler(move || {
            stop_flag.store(true, Ordering::SeqCst);
        });
    }

    let sock_path = socket_path();
    let server = match IpcServer::bind(sock_path.clone()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[agentleman-daemon] {e}");
            return ExitCode::FAILURE;
        }
    };

    eprintln!(
        "[agentleman-daemon] listening on {} (idle-grace {}s, agent-ttl {}s)",
        sock_path.display(),
        cfg.bookkeeping.idle_grace.as_secs(),
        cfg.bookkeeping.agent_ttl.as_secs()
    );

    let rollout_watcher =
        platform::start_codex_rollout_watcher(server.sender(), Arc::clone(&stop_flag));

    let started = Instant::now();
    let mut bookkeeper = Bookkeeper::new(cfg.bookkeeping);
    let mut guard: Option<WakeGuard> = None;
    let mut deferred_mute: Option<platform::ClosedMuteHold> = None;
    let mut guard_state = GuardState::new(cfg.guard, platform::read_lid_closed());
    let mut net_probe: Option<NetProbeGuard> = None;
    let mut active_session: Option<ClosedSessionTracker> = None;
    let mut session_counter: u32 = 0;
    let mut manual_holders: usize = 0;
    let mut last_sensor_check = Instant::now() - Duration::from_secs(10);
    let mut last_tick = Instant::now();

    let disarm = |guard: &mut Option<WakeGuard>,
                  deferred_mute: &mut Option<platform::ClosedMuteHold>,
                  net_probe: &mut Option<NetProbeGuard>,
                  active_session: &mut Option<ClosedSessionTracker>,
                  started: Instant,
                  ping_host: &str,
                  keep_mute_if_closed: bool| {
        if let Some(sess) = active_session.take() {
            let net_snap = net_probe.take().map(NetProbeGuard::finish);
            let end_reading = platform::read_sensors();
            let summary = sess.finish(started.elapsed(), &end_reading);
            log_closed_session(&summary, net_snap.as_ref().map(|(_, t)| t), ping_host);
        } else {
            drop(net_probe.take());
        }
        if let Some(mut g) = guard.take() {
            if keep_mute_if_closed && platform::read_lid_closed() == Some(true) {
                if let Some(hold) = g.take_closed_mute() {
                    *deferred_mute = Some(hold);
                }
            } else {
                deferred_mute.take();
            }
            g.release();
        } else if !keep_mute_if_closed {
            deferred_mute.take();
        }
    };

    let sync_guard = |bookkeeper: &Bookkeeper,
                      manual_holders: usize,
                      guard: &mut Option<WakeGuard>,
                      deferred_mute: &mut Option<platform::ClosedMuteHold>,
                      guard_state: &mut GuardState,
                      net_probe: &mut Option<NetProbeGuard>,
                      active_session: &mut Option<ClosedSessionTracker>,
                      session_counter: &mut u32,
                      last_sensor_check: &mut Instant| {
        let lid_closed = platform::read_lid_closed();
        let want = bookkeeper.should_hold_guard(lid_closed.unwrap_or(false), manual_holders);

        if want && guard.is_none() {
            match WakeGuard::acquire(
                cfg.wake,
                "agentleman daemon keeping laptop awake while AI agents run",
            ) {
                Ok((mut g, prot)) => {
                    *guard_state = GuardState::new(cfg.guard, lid_closed);
                    if guard_state.is_closed_lid_engaged() {
                        g.adopt_closed_mute(deferred_mute.take());
                        let closed_prot = g.engage_closed_lid();
                        if cfg.ping_interval > 0 && net_probe.is_none() {
                            *net_probe = Some(NetProbeGuard::start(
                                cfg.ping_host.clone(),
                                Duration::from_secs(cfg.ping_interval),
                            ));
                        }
                        *session_counter += 1;
                        let snap = platform::read_sensors();
                        let mut sess =
                            ClosedSessionTracker::new(*session_counter, started.elapsed(), &snap);
                        sess.warnings.extend(closed_prot.warnings);
                        *active_session = Some(sess);
                    } else {
                        deferred_mute.take();
                    }
                    *last_sensor_check = Instant::now() - Duration::from_secs(10);
                    eprintln!(
                        "[agentleman-daemon] armed ({}, {} active)",
                        prot,
                        bookkeeper.active_count()
                    );
                    *guard = Some(g);
                }
                Err(e) => {
                    eprintln!("[agentleman-daemon] failed to acquire wake guard: {e}");
                }
            }
        } else if !want && guard.is_some() {
            disarm(
                guard,
                deferred_mute,
                net_probe,
                active_session,
                started,
                &cfg.ping_host,
                false,
            );
            eprintln!("[agentleman-daemon] disarmed");
        }
    };

    while !stop_flag.load(Ordering::SeqCst) {
        let wait_dur = if guard.is_some() {
            if guard_state.is_closed_lid_engaged() {
                Duration::from_millis(500)
            } else {
                Duration::from_millis(250)
            }
        } else if deferred_mute.is_some() {
            Duration::from_millis(250)
        } else if bookkeeper.is_safety_tripped() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(2)
        };

        match server.rx.recv_timeout(wait_dur) {
            Ok(req) => {
                // Drain this request and any queued requests immediately
                let mut pending = vec![req];
                while let Ok(more) = server.rx.try_recv() {
                    pending.push(more);
                }

                for req in pending {
                    let now = started.elapsed();
                    match req {
                        IpcRequest::Start {
                            turn,
                            pytty_pane,
                            pid,
                            keep_alive,
                            reply,
                        } => {
                            let AgentTurn {
                                id, label, source, ..
                            } = turn.clone();
                            let lid_closed = platform::read_lid_closed().unwrap_or(false);
                            let eff = bookkeeper
                                .on_start(now, turn, pytty_pane, pid, keep_alive, lid_closed);
                            let _ = reply.send(
                                json!({
                                    "ok": true,
                                    "active": eff.active_count,
                                    "is_new": eff.is_new,
                                })
                                .to_string(),
                            );
                            if eff.is_new {
                                eprintln!(
                                    "[agentleman-daemon] start  [{source}] {label} ({id}) -> {} active",
                                    eff.active_count
                                );
                            }
                            if keep_alive {
                                eprintln!(
                                    "[agentleman-daemon] keep-alive [{source}] {label} ({id}): background work still runs"
                                );
                            } else {
                                // Clear a stale "finished" or "needs input" notification of this
                                // conversation, also when the entry exists: the entry stays
                                // active while the agent waits for input. A keep-alive does not
                                // clear, because a background subagent can still wait for input.
                                let nid = notification_id(&id);
                                thread::spawn(move || {
                                    platform::dismiss_pytty_notification(&nid);
                                });
                            }
                            if eff.canceled_idle_countdown {
                                eprintln!(
                                    "[agentleman-daemon] idle suspend countdown canceled by new agent"
                                );
                            }
                            sync_guard(
                                &bookkeeper,
                                manual_holders,
                                &mut guard,
                                &mut deferred_mute,
                                &mut guard_state,
                                &mut net_probe,
                                &mut active_session,
                                &mut session_counter,
                                &mut last_sensor_check,
                            );
                        }
                        IpcRequest::Stop {
                            turn,
                            last_message,
                            pytty_pane,
                            outcome,
                            background_work,
                            reply,
                        } => {
                            let id = turn.id.clone();
                            let lid_closed = platform::read_lid_closed().unwrap_or(false);
                            let eff = bookkeeper.on_stop_with_background(
                                now,
                                turn,
                                pytty_pane,
                                outcome,
                                background_work,
                                lid_closed,
                            );
                            let _ = reply.send(
                                json!({
                                    "ok": true,
                                    "active": eff.remaining_active,
                                    "was_tracked": eff.was_tracked,
                                })
                                .to_string(),
                            );

                            let dur_txt = eff
                                .duration
                                .map(|d| format!(" ({})", format_duration(d)))
                                .unwrap_or_default();
                            eprintln!(
                                "[agentleman-daemon] stop   [{}] {} ({id}) {}{dur_txt} -> {} active",
                                eff.source,
                                eff.label,
                                outcome.as_str(),
                                eff.remaining_active
                            );
                            if background_work && !cfg.bookkeeping.background_ttl.is_zero() {
                                eprintln!(
                                    "[agentleman-daemon] background [{}] {} ({id}): commands still run, staying awake for up to {}",
                                    eff.source,
                                    eff.label,
                                    format_duration(cfg.bookkeeping.background_ttl)
                                );
                            }

                            if !cfg.no_beep {
                                if let Some(sound) = eff.sound {
                                    let force_unmute = lid_closed;
                                    thread::spawn(move || {
                                        platform::play_sound_ex(sound, force_unmute);
                                    });
                                }
                            }

                            if outcome != AgentOutcome::Canceled {
                                let suspend_secs = if eff.started_idle_countdown {
                                    Some(cfg.bookkeeping.idle_grace.as_secs())
                                } else {
                                    None
                                };
                                let (title, body) = format_stop_notification(
                                    &eff,
                                    outcome,
                                    last_message.as_deref(),
                                    suspend_secs,
                                );
                                spawn_notification(
                                    notification_id(&id),
                                    eff.pytty_pane,
                                    eff.pid,
                                    title,
                                    body,
                                );
                            }

                            if eff.started_idle_countdown {
                                eprintln!(
                                    "[agentleman-daemon] all agents finished while lid is closed; suspending in {}s",
                                    cfg.bookkeeping.idle_grace.as_secs()
                                );
                            }

                            sync_guard(
                                &bookkeeper,
                                manual_holders,
                                &mut guard,
                                &mut deferred_mute,
                                &mut guard_state,
                                &mut net_probe,
                                &mut active_session,
                                &mut session_counter,
                                &mut last_sensor_check,
                            );
                        }
                        IpcRequest::NeedsInput {
                            id,
                            label,
                            source,
                            message,
                            pytty_pane,
                            reply,
                        } => {
                            let _ = reply.send(json!({"ok": true}).to_string());
                            eprintln!("[agentleman-daemon] input  [{source}] {label} ({id})");

                            if !cfg.no_beep {
                                let force_unmute = platform::read_lid_closed().unwrap_or(false);
                                thread::spawn(move || {
                                    platform::play_sound_ex(SoundKind::NeedsInput, force_unmute);
                                });
                            }

                            let (title, body) = format_needs_input_notification(
                                &label,
                                &source,
                                message.as_deref(),
                            );
                            let needs_input_pid = bookkeeper
                                .active_agents()
                                .into_iter()
                                .find(|a| a.id == id)
                                .and_then(|a| a.pid);
                            spawn_notification(
                                notification_id(&id),
                                pytty_pane,
                                needs_input_pid,
                                title,
                                body,
                            );
                        }
                        IpcRequest::Clear { reply } => {
                            let lid_closed = platform::read_lid_closed().unwrap_or(false);
                            let (cleared, _) = bookkeeper.on_clear(lid_closed);
                            let _ = reply.send(json!({"ok": true, "cleared": cleared}).to_string());
                            eprintln!("[agentleman-daemon] cleared {cleared} active agent(s)");
                            sync_guard(
                                &bookkeeper,
                                manual_holders,
                                &mut guard,
                                &mut deferred_mute,
                                &mut guard_state,
                                &mut net_probe,
                                &mut active_session,
                                &mut session_counter,
                                &mut last_sensor_check,
                            );
                        }
                        IpcRequest::Status { reply } => {
                            let lid_closed = platform::read_lid_closed();
                            let active_json: Vec<_> = bookkeeper
                                .active_agents()
                                .into_iter()
                                .map(|a| {
                                    json!({
                                        "id": a.id,
                                        "label": a.label,
                                        "source": a.source,
                                        "detail": a.detail,
                                        "pytty_pane": a.pytty_pane,
                                        "pid": a.pid,
                                        "elapsed_secs": now.saturating_sub(a.started_at).as_secs(),
                                        "last_seen_ago_secs": now.saturating_sub(a.last_seen).as_secs(),
                                    })
                                })
                                .collect();
                            let recent_json: Vec<_> = bookkeeper
                                .recent_finished()
                                .into_iter()
                                .map(|f| {
                                    json!({
                                        "id": f.id,
                                        "label": f.label,
                                        "source": f.source,
                                        "detail": f.detail,
                                        "pytty_pane": f.pytty_pane,
                                        "outcome": f.outcome.as_str(),
                                        "duration_secs": f.duration.map(|d| d.as_secs()),
                                        "ago_secs": now.saturating_sub(f.finished_at).as_secs(),
                                    })
                                })
                                .collect();
                            let status = json!({
                                "ok": true,
                                "armed": guard.is_some(),
                                "closed_lid_engaged": guard.is_some() && guard_state.is_closed_lid_engaged(),
                                "lid_closed": lid_closed,
                                "manual_holders": manual_holders,
                                "safety_tripped": bookkeeper.is_safety_tripped(),
                                "idle_remaining_secs": bookkeeper.idle_remaining(now).map(|d| d.as_secs()),
                                "idle_grace_secs": cfg.bookkeeping.idle_grace.as_secs(),
                                "active": active_json,
                                "background": bookkeeper.background_ids(),
                                "recent": recent_json,
                            });
                            let _ = reply.send(status.to_string());
                        }
                        IpcRequest::ManualHoldAcquired { pid, reply } => {
                            manual_holders += 1;
                            deferred_mute.take();
                            let _ = reply.send(json!({"ok": true}).to_string());
                            eprintln!(
                                "[agentleman-daemon] manual hold acquired (pid={pid:?}, holders={manual_holders})"
                            );
                            sync_guard(
                                &bookkeeper,
                                manual_holders,
                                &mut guard,
                                &mut deferred_mute,
                                &mut guard_state,
                                &mut net_probe,
                                &mut active_session,
                                &mut session_counter,
                                &mut last_sensor_check,
                            );
                        }
                        IpcRequest::ManualHoldReleased { pid } => {
                            manual_holders = manual_holders.saturating_sub(1);
                            eprintln!(
                                "[agentleman-daemon] manual hold released (pid={pid:?}, holders={manual_holders})"
                            );
                            sync_guard(
                                &bookkeeper,
                                manual_holders,
                                &mut guard,
                                &mut deferred_mute,
                                &mut guard_state,
                                &mut net_probe,
                                &mut active_session,
                                &mut session_counter,
                                &mut last_sensor_check,
                            );
                        }
                        IpcRequest::RolloutStart {
                            id,
                            label,
                            source,
                            cwd,
                        } => {
                            if bookkeeper.is_active(&id) {
                                continue;
                            }
                            let tui = cwd
                                .as_deref()
                                .map(platform::inspect_codex_tui_for_cwd)
                                .unwrap_or_default();
                            if tui.all_ignored {
                                continue;
                            }
                            if let Some(pane_id) = tui.pytty_pane
                                && let Some(owner_pid) = tui.owner_pid
                                && let Some(mut restore_cmd) =
                                    build_agent_restore_command(&source, &id, &tui.args)
                            {
                                if let Some(ref agents_path) = tui.agents_proxy {
                                    restore_cmd =
                                        wrap_codex_restore_with_agents(agents_path, restore_cmd);
                                }
                                let wrapped_cmd = wrap_restore_command_with_launcher(
                                    &crate::launch::stable_agentleman_path(),
                                    restore_cmd,
                                );
                                let sock = tui.pytty_socket.clone();
                                thread::spawn(move || {
                                    let _ = crate::ipc::send_pytty_set_restore_command(
                                        sock.as_deref(),
                                        pane_id,
                                        Some(owner_pid),
                                        &wrapped_cmd,
                                        Duration::from_millis(150),
                                    );
                                });
                            }
                            let pane = tui.pytty_pane;
                            let lid_closed = platform::read_lid_closed().unwrap_or(false);
                            let eff = bookkeeper.on_start(
                                now,
                                AgentTurn::new(&id, &label, &source),
                                pane,
                                tui.owner_pid,
                                false,
                                lid_closed,
                            );
                            if eff.is_new {
                                eprintln!(
                                    "[agentleman-daemon] start  [{source}] {label} ({id}, early) -> {} active",
                                    eff.active_count
                                );
                                let nid = notification_id(&id);
                                thread::spawn(move || {
                                    platform::dismiss_pytty_notification(&nid);
                                });
                            }
                            if eff.canceled_idle_countdown {
                                eprintln!(
                                    "[agentleman-daemon] idle suspend countdown canceled by new agent"
                                );
                            }
                            sync_guard(
                                &bookkeeper,
                                manual_holders,
                                &mut guard,
                                &mut deferred_mute,
                                &mut guard_state,
                                &mut net_probe,
                                &mut active_session,
                                &mut session_counter,
                                &mut last_sensor_check,
                            );
                        }
                        IpcRequest::RolloutStopIfActive {
                            id,
                            label,
                            source,
                            outcome,
                        } => {
                            if !bookkeeper.is_active(&id) {
                                continue;
                            }
                            let lid_closed = platform::read_lid_closed().unwrap_or(false);
                            let eff = bookkeeper.on_stop(
                                now,
                                AgentTurn::new(&id, &label, &source),
                                None,
                                outcome,
                                lid_closed,
                            );
                            let dur_txt = eff
                                .duration
                                .map(|d| format!(" ({})", format_duration(d)))
                                .unwrap_or_default();
                            eprintln!(
                                "[agentleman-daemon] stop   [{}] {} ({id}, rollout) {}{dur_txt} -> {} active",
                                eff.source,
                                eff.label,
                                outcome.as_str(),
                                eff.remaining_active
                            );

                            if !cfg.no_beep {
                                if let Some(sound) = eff.sound {
                                    let force_unmute = lid_closed;
                                    thread::spawn(move || {
                                        platform::play_sound_ex(sound, force_unmute);
                                    });
                                }
                            }

                            if outcome != AgentOutcome::Canceled {
                                let suspend_secs = if eff.started_idle_countdown {
                                    Some(cfg.bookkeeping.idle_grace.as_secs())
                                } else {
                                    None
                                };
                                let (title, body) =
                                    format_stop_notification(&eff, outcome, None, suspend_secs);
                                spawn_notification(
                                    notification_id(&id),
                                    eff.pytty_pane,
                                    eff.pid,
                                    title,
                                    body,
                                );
                            }

                            if eff.started_idle_countdown {
                                eprintln!(
                                    "[agentleman-daemon] all agents finished while lid is closed; suspending in {}s",
                                    cfg.bookkeeping.idle_grace.as_secs()
                                );
                            }

                            sync_guard(
                                &bookkeeper,
                                manual_holders,
                                &mut guard,
                                &mut deferred_mute,
                                &mut guard_state,
                                &mut net_probe,
                                &mut active_session,
                                &mut session_counter,
                                &mut last_sensor_check,
                            );
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        let now = started.elapsed();

        // If previously safety-tripped, clear lockout once the lid opens
        if bookkeeper.is_safety_tripped() && platform::read_lid_closed() == Some(false) {
            bookkeeper.on_lid_opened();
            eprintln!("[agentleman-daemon] lid opened after safety trip; lockout cleared");
            sync_guard(
                &bookkeeper,
                manual_holders,
                &mut guard,
                &mut deferred_mute,
                &mut guard_state,
                &mut net_probe,
                &mut active_session,
                &mut session_counter,
                &mut last_sensor_check,
            );
        }

        // Restore deferred closed-lid mute once the lid opens (after idle/safety suspend)
        if deferred_mute.is_some() && platform::read_lid_closed() == Some(false) {
            deferred_mute.take();
            eprintln!("[agentleman-daemon] lid opened; audio mute restored");
        }

        // Lid transition & sensor guards while armed
        if let Some(ref mut g) = guard {
            let current_lid = platform::read_lid_closed();
            match guard_state.on_lid_reading(current_lid) {
                LidAction::EnteredClosed { lock_screen } => {
                    eprintln!(
                        "[agentleman-daemon] lid closed ({} active agent(s))",
                        bookkeeper.active_count()
                    );
                    let closed_prot =
                        g.engage_closed_lid_on_transition(!cfg.no_pause_media, !cfg.no_beep);
                    if cfg.ping_interval > 0 && net_probe.is_none() {
                        net_probe = Some(NetProbeGuard::start(
                            cfg.ping_host.clone(),
                            Duration::from_secs(cfg.ping_interval),
                        ));
                    }
                    let lock_res = if lock_screen {
                        Some(platform::lock_screen())
                    } else {
                        None
                    };
                    session_counter += 1;
                    let snap = platform::read_sensors();
                    let mut sess = ClosedSessionTracker::new(session_counter, now, &snap);
                    if let Some(Err(e)) = lock_res {
                        sess.warnings.push(format!("screen lock failed: {e}"));
                    }
                    sess.warnings.extend(closed_prot.warnings);
                    active_session = Some(sess);
                }
                LidAction::EnteredOpen { wake_prompt } => {
                    eprintln!("[agentleman-daemon] lid opened");
                    if wake_prompt {
                        thread::spawn(|| {
                            let _ = platform::wake_unlock_prompt();
                        });
                    }
                    g.disengage_closed_lid();
                    let net_snap = net_probe.take().map(NetProbeGuard::finish);
                    let end_reading = platform::read_sensors();
                    if let Some(sess) = active_session.take() {
                        let summary = sess.finish(now, &end_reading);
                        log_closed_session(
                            &summary,
                            net_snap.as_ref().map(|(_, t)| t),
                            &cfg.ping_host,
                        );
                    }
                    if bookkeeper.on_lid_opened() {
                        // Drop wake guard immediately if no agents remain
                        sync_guard(
                            &bookkeeper,
                            manual_holders,
                            &mut guard,
                            &mut deferred_mute,
                            &mut guard_state,
                            &mut net_probe,
                            &mut active_session,
                            &mut session_counter,
                            &mut last_sensor_check,
                        );
                        continue;
                    }
                }
                LidAction::None => {}
            }

            let lid_closed = guard_state.is_closed_lid_engaged();
            let sensor_interval = if lid_closed {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(2)
            };

            if last_sensor_check.elapsed() >= sensor_interval {
                let mut reading = platform::read_sensors_ex(!lid_closed);
                if lid_closed && reading.power_profile.is_none() && cfg.wake.power_saver {
                    reading.power_profile = Some("power-saver".to_string());
                }
                last_sensor_check = Instant::now();

                if let Some(ref mut sess) = active_session {
                    sess.record_sample(&reading);
                }

                let eval = guard_state.on_sensor_sample(now, &reading);
                if let Some(reason) = eval.stop {
                    let clock_before = platform::suspend_clock_snapshot();
                    let is_safety_trip =
                        matches!(reason, StopReason::Overheat(_) | StopReason::LowBattery(_));
                    bookkeeper.on_safety_trip();
                    notify_safety_trip(&cfg, &reason);
                    disarm(
                        &mut guard,
                        &mut deferred_mute,
                        &mut net_probe,
                        &mut active_session,
                        started,
                        &cfg.ping_host,
                        true,
                    );
                    if is_safety_trip {
                        maybe_suspend_after_disarm(&cfg, clock_before, true);
                    }
                    continue;
                }

                if lid_closed {
                    let net_down = net_probe
                        .as_ref()
                        .map(NetProbeGuard::is_down)
                        .unwrap_or(false);
                    let low_batt_warn = cfg.min_battery > 0
                        && reading.is_discharging()
                        && reading
                            .battery_pct
                            .is_some_and(|pct| pct <= cfg.min_battery.saturating_add(10));
                    if let Some(ref mut g) = guard {
                        g.update_side_led(net_down, eval.overheat_warning, low_batt_warn);
                    }
                }
            }
        }

        // Periodic bookkeeping tick (TTL/PID pruning + idle-grace suspend)
        if last_tick.elapsed() >= Duration::from_secs(1) {
            last_tick = Instant::now();
            let lid_closed_now = platform::read_lid_closed().unwrap_or(false);
            let tick = bookkeeper.tick(now, lid_closed_now, platform::is_pid_alive);
            for stale in &tick.pruned {
                eprintln!(
                    "[agentleman-daemon] pruned stale agent [{}] {} ({})",
                    stale.source, stale.label, stale.id
                );
            }
            for id in &tick.expired_background {
                eprintln!(
                    "[agentleman-daemon] background commands of {id} no longer hold (time limit or session exit)"
                );
            }
            if tick.started_idle_countdown {
                eprintln!(
                    "[agentleman-daemon] last agent expired while lid closed; suspending in {}s",
                    cfg.bookkeeping.idle_grace.as_secs()
                );
            }
            if tick.suspend_idle {
                eprintln!(
                    "[agentleman-daemon] idle grace elapsed with lid closed; releasing guards and suspending"
                );
                let clock_before = platform::suspend_clock_snapshot();
                let lid_was_closed = platform::read_lid_closed().unwrap_or(false);
                if !cfg.no_suspend && lid_was_closed {
                    platform::notify(
                        "agentleman: suspending",
                        "All agents finished and idle grace elapsed.",
                        false,
                    );
                }
                disarm(
                    &mut guard,
                    &mut deferred_mute,
                    &mut net_probe,
                    &mut active_session,
                    started,
                    &cfg.ping_host,
                    true,
                );
                maybe_suspend_after_disarm(&cfg, clock_before, false);
            } else if tick.should_release_guard_now {
                sync_guard(
                    &bookkeeper,
                    manual_holders,
                    &mut guard,
                    &mut deferred_mute,
                    &mut guard_state,
                    &mut net_probe,
                    &mut active_session,
                    &mut session_counter,
                    &mut last_sensor_check,
                );
            }
        }
    }

    stop_flag.store(true, Ordering::SeqCst);
    if let Some(h) = rollout_watcher {
        let _ = h.join();
    }
    disarm(
        &mut guard,
        &mut deferred_mute,
        &mut net_probe,
        &mut active_session,
        started,
        &cfg.ping_host,
        false,
    );
    deferred_mute.take();
    eprintln!("[agentleman-daemon] stopped cleanly.");
    ExitCode::SUCCESS
}

/// Shows the notification on the PyTTY pane of the agent, resolving the live pane ID
/// from the agent's PID ancestry so stale `PYTTY_PANE` values inherited across PyTTY
/// restarts still jump to the right session. Falls back to a plain desktop notification.
fn spawn_notification(
    nid: String,
    pane: Option<u64>,
    pid: Option<u32>,
    title: String,
    body: String,
) {
    thread::spawn(move || {
        let live_pane =
            crate::ipc::resolve_live_pytty_pane(None, pane, pid, Duration::from_millis(300));
        if let Some(pane_id) = live_pane
            && platform::notify_pytty_pane(&nid, pane_id, &title, &body).is_ok()
        {
            return;
        }
        platform::notify(&title, &body, false);
    });
}

fn notify_safety_trip(cfg: &DaemonConfig, reason: &StopReason) {
    match reason {
        StopReason::Overheat(temp) => {
            let body = format!(
                "CPU reached {temp:.1} °C (limit {:.0} °C). Guards released for safety.",
                cfg.max_temp
            );
            eprintln!("[agentleman-daemon] THERMAL GUARD TRIPPED! {body}");
            platform::notify("agentleman: thermal guard!", &body, true);
        }
        StopReason::LowBattery(pct) => {
            let body = format!(
                "Battery dropped to {pct}% (limit {}%). Guards released for safety.",
                cfg.min_battery
            );
            eprintln!("[agentleman-daemon] BATTERY GUARD TRIPPED! {body}");
            platform::notify("agentleman: battery guard!", &body, true);
        }
        _ => return,
    }
    if !cfg.no_suspend && !cfg.no_beep {
        platform::play_sound_ex(SoundKind::UrgentSleep, true);
    }
}

fn maybe_suspend_after_disarm(
    cfg: &DaemonConfig,
    clock_before: Option<SuspendClockSnapshot>,
    is_safety_trip: bool,
) {
    let sleep_elapsed_since_start = clock_before
        .zip(platform::suspend_clock_snapshot())
        .map_or(Duration::ZERO, |(before, now)| {
            now.sleep_elapsed_since(before)
        });
    let decision = evaluate_suspend_gate(SuspendGateInput {
        suspend_allowed: !cfg.no_suspend,
        is_safety_trip,
        lid_closed_now: platform::read_lid_closed(),
        preparing_for_sleep: platform::is_preparing_for_sleep().unwrap_or(false),
        sleep_elapsed_since_start,
    });
    match decision {
        SuspendDecision::Suspend => {
            if let Err(e) = platform::suspend_system() {
                if e.contains("OperationInProgress") {
                    eprintln!("[agentleman-daemon] suspend already in progress");
                } else {
                    eprintln!("[agentleman-daemon] suspend failed: {e}");
                }
            }
        }
        SuspendDecision::SkipDisabled => {}
        other => {
            if let Some(reason) = other.skip_reason() {
                eprintln!("[agentleman-daemon] skipping suspend ({reason})");
            }
        }
    }
}

fn log_closed_session(
    summary: &crate::state::ClosedSessionSummary,
    net: Option<&crate::state::NetTracker>,
    ping_host: &str,
) {
    let mut parts = vec![format!(
        "closed #{} ({})",
        summary.index,
        format_duration(summary.duration)
    )];
    if let Some(tracker) = net {
        if let Some(net_s) = tracker.format_summary(ping_host) {
            parts.push(net_s);
        }
    }
    if let Some(pow) = summary.format_power_line() {
        parts.push(pow);
    }
    eprintln!("[agentleman-daemon] {}", parts.join(" | "));
}
