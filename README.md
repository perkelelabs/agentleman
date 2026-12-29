# agentleman

**A gentleman carries his laptop closed.**

![A gentleman carrying a closed Lenovo ThinkPad X1 Carbon past developers balancing open laptops](assets/agentleman.svg)

`agentleman` is a lightweight Rust CLI that keeps your laptop awake with the lid closed so your background AI agents, builds, and long-running tasks can finish while you walk to a meeting or commute, protected by automatic screen locking, power-saver throttling, and thermal/battery safety guards.

## Features

While the lid is **open**, `agentleman` stays quietly armed (only holding sleep/lid inhibitors) so your laptop runs at full performance and never suspends unexpectedly in front of you. The moment you **close the lid**, it engages closed-lid mode, and restores everything cleanly when you reopen it:

- **Linux (systemd / GNOME):**
  - Inhibits lid-switch suspend, sleep, and idle suspend (`systemd-logind` + `GNOME SessionManager`) without root privileges.
  - Locks the screen automatically the moment the lid closes (`org.gnome.ScreenSaver.Lock` with `loginctl lock-session` fallback), and dismisses the GNOME lock-screen clock curtain when the lid reopens so the password and fingerprint prompt are immediately ready (via `/dev/uinput` when writable).
  - Holds the `power-saver` profile (`UPower.PowerProfiles.HoldProfile`) while the lid is closed to reduce backpack heat, and restores the previous profile immediately when the lid opens or on exit.
  - **Closed-lid radio & peripheral power saving:** automatically powers off Bluetooth (only when no device is connected, so headphones stay connected), turns off the keyboard backlight (`UPower.KbdBacklight`), and disables idle Wi-Fi scanning when traffic is already routed over WWAN or Ethernet (`NetworkManager`), restoring every setting when the lid reopens.
  - **ThinkPad lid LED pulse:** pulses the red ThinkPad lid logo dot (`tpacpi::lid_logo_dot`) in a calm heartbeat while the lid is closed without root (via `systemd-logind` `SetBrightness`) and restores it when the lid opens or on exit. Also supports `blink` (EC hardware blink when writable) and `breathe` (smooth software PWM when sysfs is directly writable via a udev rule). Silently skipped on non-ThinkPad hardware.
  - **ThinkPad dual-color USB-C side LED:** when `acpi_call` (`/proc/acpi/call`) is writable (or passwordless `sudo -n blinkpad` is configured), pulses the side LED in **white** (`EC LED 2`) in exact lockstep with the lid heartbeat (`--side-led white|auto|orange|amber|cycle|off`).
  - **Closed-lid network instrumentation:** pings a target host (default `1.1.1.1` every `30s`) while the lid is closed, tracks RTT (min/avg/max), packet loss, longest outage streak, and outgoing interface handoffs (e.g. `wlp0s20f3 -> wwan0`), and prints a clean divider-separated summary with battery/watts/peak-temp stats when the lid reopens.
  - **Agent start/stop bookkeeping & automatic daemon (`agentleman install`):** runs as a lightweight `systemd --user` service (`agentleman daemon`) integrated with Antigravity CLI (`~/.gemini/config/hooks.json`), Claude Code (`~/.claude/settings.json`), and Codex CLI (`~/.codex/hooks.json`, approve once via `/hooks` in Codex TUI) lifecycle hooks (plus manual `agentleman start` / `agentleman stop`). Automatically filters out non-interactive automations (headless/no-TTY daemons, `-p`/`--print`/`--prompt` and `codex exec`/`review` batch calls, nested child agents, subagent events, and `AGY_NESTED_DELEGATE=1`; override with `AGENTLEMAN_IGNORE=1` or `AGENTLEMAN_FORCE=1`) so only your interactive sessions arm wake protection and trigger chimes/notifications. Holds closed-lid wake protection whenever one or more interactive agents are running, plays a pleasant chime whenever an agent stops (quietly unmuting if the lid is closed, respecting mute when the lid is open), plays a subtle low two-note tone when the last agent finishes, and suspends automatically after a 30s grace window if the lid is still closed. The "finished" notification has the title `<Agent> finished in <directory> (<duration>)`, for example "Claude finished in pytty (00:27)". Its body shows the start of the last message of the agent (field `last_assistant_message` of the Claude Code and Codex `Stop` hook). When the hook gives no last message, for example with Antigravity CLI, the body shows the prompt of the user. In Claude Code, a turn that ends while a background subagent or workflow runs keeps the session active: no "finished" notification comes and the laptop does not suspend before the subagent hands back its result. When only shell commands or monitors still run in the background, the "finished" notification comes as usual, but the laptop stays awake until the next turn finishes without them, the session exits, or 2 hours pass (`agentleman daemon --background-ttl <seconds>`, 0 = never). When the body shows a prompt, it is the prompt of the user, not the hand-back message. When the user queues a prompt during a turn, agentleman keeps the prompt that started the turn for that turn. When Claude Code runs the queued prompt as a separate turn, agentleman keeps the queued prompt for that turn. Limit: a prompt that the user queues during such a separate turn becomes the prompt of that turn, because the hooks cannot tell it from a new prompt. When Claude Code waits for a permission or for an answer (`Notification` hook with the matcher `permission_prompt|elicitation_dialog`), agentleman shows `<Agent> needs input in <directory>` and plays a chime. On the PyTTY path, the next prompt removes this notification and the "finished" notification of the session replaces it. A turn that ends while a background subagent runs does not remove it, because the subagent can still wait for input. Manual `agentleman` sessions seamlessly yield/resume ownership alongside the daemon.
  - **Audible feedback, media fade-out, and closed-lid mute:** when you close the lid, smoothly fades out and pauses any playing MPRIS media (Spotify, browsers, etc., leaving it paused when you reopen the lid), plays a short, low rising-fifth tone (`F3 -> C4`), and mutes all unmuted audio sinks while the lid stays closed so calls and app notifications cannot leak. `agentleman`'s own chimes temporarily unmute only the default sink at a quiet level while muting all other streams, then re-mute afterward, and the exact pre-close mute state of each sink is restored when you reopen the lid (disable with `--no-mute`, `--no-beep`, or `--no-pause-media`). Also plays a subtle low single-note tone (`A3`) when an agent stops, a short low two-note tone (`A3 -> C#4`) when all agents finish, two short low taps (`B3, B3`) when an agent waits for input, a short low descending tone (`C4 -> F3`) before normal suspend, and three short low warning pulses (`D4 -> D4 -> A3`) before thermal/battery safety suspend.
  - **Thermal guard:** releases inhibitors, plays audible warning beeps, and suspends the laptop if CPU temperature stays at or above the threshold while the lid is closed (default `85 °C` for `15s`).
  - **Battery guard:** releases inhibitors, plays audible warning beeps, and suspends if the battery discharges to or below the threshold while the lid is closed (default `5%`).
  - **Command wrapper:** `agentleman -- <command>` stays awake until the command exits; if the lid is still closed when it finishes, it plays two gentle beeps and suspends automatically.
  - **Interactive verification:** `agentleman --test` lets you close and reopen your lid and prints a full report (awake time, clock drift, screen lock, internal display panel off state, wattage delta, CPU temperature, and battery delta).
- **macOS:** compiles from the same codebase using `caffeinate`, `pmset`, and `ioreg`.

## Usage

```bash
agentleman install             # enable systemd user daemon + agy/Claude/Codex lifecycle hooks
agentleman agents              # show active and recently finished agents
agentleman sound agent-done    # audition the agent stop chime (or all-done / needs-input / lid-close)
agentleman start job1 -l build # manually register a running task with the daemon
agentleman stop job1           # manually mark a task finished and play the stop chime
agentleman clear               # clear any stuck active entries
agentleman uninstall           # remove systemd user daemon and lifecycle hooks

agentleman                     # stay awake manually until Ctrl+C (yields daemon cleanly)
agentleman --test              # close/open lid test with full telemetry report
agentleman --for 2h            # stay awake for 2 hours, then suspend if lid is closed
agentleman -- claude           # stay awake while an agent or command runs
agentleman --status            # show current sensors plus daemon and agent bookkeeping
agentleman --help              # show all flags and subcommands
```

### Options

| Flag | Default | Description |
| --- | --- | --- |
| `--max-temp <C>` | `85.0` | Maximum CPU temperature in Celsius before suspending (`0` disables) |
| `--temp-grace <SEC>` | `15` | Seconds CPU must remain at/above `--max-temp` before suspending |
| `--min-battery <PCT>` | `5` | Minimum battery percentage while discharging before suspending (`0` disables) |
| `--for <DURATION>` | none | Automatic time limit (examples: `30m`, `2h`, `1h30m`) |
| `--no-power-saver` | off | Do not hold the `power-saver` profile |
| `--no-bluetooth-off` | off | Do not turn off idle Bluetooth adapters when the lid closes |
| `--no-kbd-off` | off | Do not turn off the keyboard backlight when the lid closes |
| `--no-wifi-off` | off | Do not disable idle Wi-Fi when the lid closes on WWAN/Ethernet |
| `--no-lock-on-lid` | off | Do not lock the screen automatically when the lid closes |
| `--no-wake-prompt` | off | Do not wake the lock-screen password/fingerprint prompt when the lid opens |
| `--no-suspend` | off | Release inhibitors on exit/trip without calling suspend |
| `--no-beep` | off | Do not play audible sounds (lid-close chime and pre-suspend beeps) |
| `--no-pause-media` | off | Do not fade out and pause playing media (Spotify, browsers, etc.) on lid close |
| `--no-mute` | off | Do not mute audio while the lid is closed (`agentleman` chimes still play) |
| `--lid-led <MODE>` | `heartbeat` | ThinkPad lid logo dot LED mode: `heartbeat`, `blink`, `breathe`, or `off` |
| `--side-led <MODE>` | `white` | ThinkPad USB-C side LED mode while closed: `white`, `auto`, `orange`, `amber`, `cycle`, or `off` |
| `--ping-host <HOST>` | `1.1.1.1` | Host to ping while the lid is closed to measure network connectivity |
| `--ping-interval <SEC>` | `30` | Seconds between closed-lid pings (`0` disables) |
| `--status` | off | Print current sensor readings and exit |
| `--test` | off | Run interactive lid-close verification test |
| `-q, --quiet` | off | Suppress live status bar |

### Exit codes

- `0`: Stopped normally (`Ctrl+C`, `--for` timeout, or wrapped command exited `0`)
- `2`: Invalid CLI arguments (such as malformed `--for` duration)
- `3`: Thermal guard tripped
- `4`: Battery guard tripped
- `127`: Wrapped command failed to start
- `<code & 0xff>`: Exit code of wrapped command

### Agent launches and tokenhub

`agentleman launch -- <agent> ...` starts `agy`, `claude`, `codex` or `agents codex` after the network answers. PyTTY restore commands use it. When `~/.local/bin/tokenhub` exists and the hub answers, the agent runs through `tokenhub run <provider> --auto`, so a restored session does not start with expired local credentials. At boot the tailnet comes up a few seconds after the panes, so it waits for the hub: in a terminal until the hub answers or Ctrl-C, elsewhere up to 20 s and then it fails. It never starts the agent with the local credentials by itself; `TOKENHUB_DISABLE=1` turns the routing off.

Claude Code never saves trust for the home directory and asks "Trust this folder?" at each start there. For `claude` started directly in `$HOME`, `launch` sets `CLAUDE_CODE_SANDBOXED=1`, which skips the dialog. The variable is undocumented: check it when the dialog comes back after a Claude Code update.

## Installation

### From source (Rust / Cargo)

```bash
cargo install --git https://github.com/perkelelabs/agentleman
```

Or build locally:

```bash
git clone https://github.com/perkelelabs/agentleman.git
cd agentleman
cargo build --release
install -Dm755 target/release/agentleman ~/.local/bin/agentleman
```

### With just

The `justfile` contains the build, test and install steps. Run `just` to list all recipes.

```bash
just check         # cargo fmt --check, clippy and the unit tests
just install       # build, copy to ~/.local/bin, then run `agentleman install`
just install-bin   # build and copy the binary only (no daemon, no hooks)
just uninstall     # run `agentleman uninstall`, then remove the binary
```

Set `BINDIR` to install to a different directory, for example `BINDIR=/usr/local/bin just install-bin`.

### Linux via Podman (no host Rust toolchain required)

```bash
podman build -t agentleman-builder .
podman run --rm -v "$PWD:/src:Z" agentleman-builder cargo build --release
install -Dm755 target/release/agentleman ~/.local/bin/agentleman
```

## License

MIT. See [LICENSE](LICENSE).
