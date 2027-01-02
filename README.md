# Herdr Idle Inhibitor

Keep your computer awake while agents work in the [Herdr terminal](https://herdr.dev/tui/), then let it sleep normally.

Your computer can go to sleep halfway through a long agent task because you haven't touched the keyboard or mouse.
Idle Inhibitor lets you step away without changing your power settings or guessing how long a task will take.
The plugin asks your computer to stay awake while Herdr reports at least one agent as `working`.
When the last agent finishes or waits for input, the plugin releases that request after five seconds by default.
It never puts the computer to sleep itself.

## Why choose Idle Inhibitor?

- **Manage all your sessions together.** The default and named sessions in one Herdr configuration share a single monitor.
  If one task finishes while another is still running, the request stays active.
  One popup shows the combined count and lets you pause sleep prevention for all those sessions at once.
- **Find the agent that's still working.** Open **Diagnostics → Working agents** to identify the agent by its terminal title
  and working directory name, and see which Herdr session, workspace and tab it's running in.
- **Leave sleep decisions to your computer.** An agent waiting for approval (`blocked`) doesn't count as working.
  When work stops, the plugin withdraws its request instead of issuing a sleep command.
  If work resumes during the delay, the same request stays active.
- **See whether protection actually started.** The popup shows agent activity separately from the system's response.
  For example, you can tell whether KDE is still processing the request or has declined it.
- **See protection status at a glance.** An optional [tab bar indicator](#optional-tab-bar-indicator) shows whether sleep prevention
  is active, paused or off without opening the popup.
  It also flags warnings and tells you when the current state can't be confirmed.
- **Recover from missed events.** The plugin rechecks Herdr every two seconds during normal operation.
  If it loses contact and can't confirm any work, the popup shows **Agent activity is unknown** instead of reporting zero agents.
  It can keep the request for up to 30 seconds from the last confirmed work while it retries.
- **Use the same controls on Linux, macOS and Windows.** The monitor talks directly to the operating system.
  You don't need a separate keep-awake app or a script running in another terminal.
- **Check status without changing it.** A [read-only JSON command](docs/status-api.md#finding-the-executable) lets a script or status bar
  distinguish an idle session from an unreachable monitor without starting anything in the background.

## Requirements

Use **Herdr 0.9.3 or later** on the computer you want to keep awake.
The plugin runs as your normal user and controls only that computer, not a remote host.

| System | Supported desktops and versions |
| --- | --- |
| Linux x86_64 (kernel 5.4+) | Hyprland with Hypridle **0.1.8**, GNOME Session **51.0**, or KDE PowerDevil **6.7.5** |
| macOS 13+ | Apple Silicon and Intel |
| Windows 10+ | x86_64 |

**On Linux the plugin checks the exact desktop component versions above.** Other versions, including newer ones, won't activate sleep prevention.
See [Compatibility](docs/compatibility.md#platforms) for details.

Herdr builds the plugin from GitHub. Have Git, [Rust with Cargo](https://rust-lang.org/tools/install/) (pinned to **1.101.0**) and native build tools available
(a C toolchain on Linux, Command Line Tools on macOS or MSVC on Windows).
For a build-free option, see [binary bundles](docs/advanced-installation.md#install-a-binary-bundle).

## Get started

### 1. Install

```sh
herdr plugin install chpock/herdr-idle-inhibitor
```

Monitoring starts automatically when a Herdr server starts, detects an agent or reports an agent status change.
If you install during an existing task and want monitoring immediately, use [Start](#optional-manual-start).

### 2. Open status and settings

Run this in a terminal pane inside Herdr:

```sh
herdr plugin action invoke show --plugin herdr-idle-inhibitor
```

**Optional keyboard shortcut:** Add this block to Herdr's `config.toml`, not the plugin's settings file:

```toml
[[keys.command]]
key = "prefix+i"
type = "plugin_action"
command = "herdr-idle-inhibitor.show"
description = "Idle Inhibitor: status and settings"
```

Run `herdr server reload-config` to apply the change.
Press your Herdr prefix (`Ctrl+B` by default), release it, then press `i` to open the same window.

### 3. Check it while an agent works

Look for two things in the popup:

- **1 agent working** and a spinner mean Herdr sees work. The spinner continues even when prevention is paused.
- **Sleep prevention: ON** means your system accepted the request. The next line shows how long it's been active or when it will switch off.

If the status stays **PENDING**, shows **FAILED** or **DECLINED**, or the count looks wrong, press `d` for **Diagnostics**.
On KDE, approval normally takes about five seconds.
See [Troubleshooting](docs/troubleshooting.md) if you need help.

## Everyday use

Click a menu item or select it with the arrow keys and press Enter.
Closing the popup leaves monitoring running.

| On the main screen | What you can do |
| --- | --- |
| `p` · Pause / Resume | Let the computer sleep normally without stopping agents or losing sight of their activity. Pause applies to all sessions sharing this Herdr configuration and is saved across restarts. |
| `s` · Settings | Set **Release delay** from 0 to 60 seconds or choose a **Linux method** (normally Auto). Use Left / Right or click the arrows. Changes save immediately. |
| `d` · Diagnostics | Switch between **Overview**, **Working agents**, **Details** and **Herdr servers** with Left / Right or a click. Use Up / Down to select an agent, issue or server. |
| `Esc` / `q` | `Esc` goes back or closes the main window. `q` closes any window. |

If you see **Pause not saved**, Pause works now but may not survive a restart.
See [configuration errors](docs/troubleshooting.md#configuration-failures) or [edit the settings file](docs/configuration.md).

### Optional tab bar indicator

To see `☕ ON`, `☕ OFF` or `☕ PAUSED` without opening the popup, add this to **Herdr's** `config.toml` on Linux or macOS:

```toml
[ui]
tab_bar_right = [
  { type = "command", command = "~/.local/state/herdr/bin/herdr-idle-inhibitor status --indicator", interval_seconds = 5, timeout_seconds = 3 },
]
```

If `[ui]` already exists, reuse it. If you already have `tab_bar_right`, append only the `{ ... }` entry.
Run `herdr server reload-config`. The command becomes available when the monitor first starts.
For [Windows or a custom state directory](docs/status-api.md#tab-bar-indicator), use the corresponding path instead.

The indicator samples the same state as the popup every five seconds. `!` means there's an additional warning.
`☕ UNKNOWN` means the current state couldn't be confirmed. Open **Diagnostics** to investigate.

### Optional manual start

If the monitor is unavailable, select **Start monitoring** in the popup or run:

```sh
herdr plugin action invoke start --plugin herdr-idle-inhibitor
```

This starts monitoring without waiting for another Herdr event. It doesn't clear a saved Pause.
Check the popup for the result.

## What to expect from your desktop

The plugin targets **automatic idle sleep**. It doesn't block manual sleep, change lid settings, simulate input or ask the screen to stay on.
Your OS can still override a request, especially on [Windows Modern Standby on battery](docs/compatibility.md#windows-modern-standby-on-battery).
On Hyprland, Hypridle may also delay screen locking or display-off. [You can adjust those separately](docs/troubleshooting.md#linux-screen-does-not-turn-off).

## Update

For a GitHub installation, repeat the install command:

```sh
herdr plugin install chpock/herdr-idle-inhibitor
```

Sleep prevention can lapse briefly during the update. Reopen the popup to check the result.
If the new monitor fails to start, the old one won't restart automatically. See [update troubleshooting](docs/troubleshooting.md#automatic-update).
For a linked checkout or bundle, use [linked installation maintenance](docs/advanced-installation.md#linked-installation-maintenance).

## Disable, re-enable or remove

| Action | Command |
| --- | --- |
| Disable | `herdr plugin disable herdr-idle-inhibitor` |
| Re-enable | `herdr plugin enable herdr-idle-inhibitor` |
| Remove a GitHub installation | `herdr plugin uninstall herdr-idle-inhibitor` |

Disabling normally stops monitoring within about five seconds. Re-enabling restores automatic startup on the next matching event.
Use [Start](#optional-manual-start) if you need it immediately.
Before removal, disable the plugin and let the monitor stop. On Windows, close any open Idle Inhibitor windows too.
Herdr keeps your settings. If you added the shortcut, remove its `[[keys.command]]` block separately.
If you enabled the indicator, remove its entry from `tab_bar_right` and reload Herdr's configuration.
Only [remove the shared command](docs/status-api.md#tab-bar-indicator) after removing the last installation.

## Learn more

- [Troubleshooting](docs/troubleshooting.md) · [Report an issue](https://github.com/chpock/herdr-idle-inhibitor/issues)
- [Configuration](docs/configuration.md) · [Hypridle display tuning](docs/hypridle-setup.md)
- [How it works](docs/behavior.md) · [Compatibility and limitations](docs/compatibility.md)
- [Status API for scripts](docs/status-api.md) · [Advanced installation](docs/advanced-installation.md) · [Development](docs/development.md)

## License

[GPL-3.0-only](LICENSE).
