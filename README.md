# Herdr Idle Inhibitor

Keep long-running Herdr agent work from being interrupted by automatic idle sleep.

The plugin watches the agent states reported by your local Herdr sessions. While at least one agent reports `working`, it asks the operating system to hold off idle sleep. When the last agent stops working, it releases that request after five seconds by default. The computer then follows its normal sleep policy; the plugin never sends it to sleep itself.

- Only idle sleep is targeted; display-off and locking remain controlled by your desktop.
- Closing the lid and choosing Sleep manually remain under OS/user control.
- `blocked`, `idle` and `done` do not count as working. Waiting for input is not active work.
- Monitoring runs in the background across registered local Herdr sessions for your OS user, regardless of which pane or workspace is focused.
- Pause and settings are shared across those sessions, not tied to a popup or workspace.

## Requirements

Install with **Herdr 0.9.3 or later** on your native desktop, as your normal user. No administrator helper or system service is needed.

| System | Supported environment |
| --- | --- |
| Linux x86_64 | Hyprland with Hypridle **0.1.8**, GNOME session **51.0**, or KDE with PowerDevil **6.7.5** |
| macOS arm64 / x86_64 | macOS **13.0+** |
| Windows x86_64 | Windows **10+**, native MSVC build |

The monitor checks the JSON responses it needs. A new Herdr version alone does not require a plugin update. On Linux, the plugin still checks the desktop versions listed above. See [Compatibility](docs/compatibility.md) for details and limitations.

The normal GitHub installation builds the plugin for you. Have [Rust/Cargo](https://rust-lang.org/tools/install/) **1.99.0** and native build tools available to Herdr: a C toolchain on Linux, Apple's command-line tools on macOS, or Microsoft C++ (MSVC) build tools on Windows. You do not need to clone the repository or build it manually. If you want an already-built executable instead, use [Advanced installation](docs/advanced-installation.md).

## Get started

### 1. Install

```sh
herdr plugin install chpock/herdr-idle-inhibitor
```

While the plugin is enabled, monitoring starts automatically at Herdr server startup and when agents are detected or their status changes. No manual start command is required for normal use.

### 2. Open status and settings

Run this in a terminal pane inside a running Herdr window:

```sh
herdr plugin action invoke show --plugin herdr-idle-inhibitor
```

This opens the compact **Idle Inhibitor** main window with the working-agent count and sleep-prevention status. Use **Pause sleep prevention / Resume sleep prevention** for a temporary stop. **Settings** and **Diagnostics** open separate windows sized for their contents. Switching windows briefly replaces the current popup; `Esc` returns to Main from either window, and `Esc` on Main closes it.

### 3. Check it while an agent works

Start an agent task that Herdr reports as `working`. In the popup, check:

- **3 agents working**, for example, reports current work. **At least 3 agents working** means some agent data is unavailable; **Agent activity is unknown** is not the same as no work.
- **Idle sleep prevention is on** means this plugin wants prevention, owns its request, and the OS/desktop has acknowledged it. It is not a guarantee against every power-policy exception.

KDE can show **Sleep prevention is waiting for approval** for about five seconds. Current monitoring problems remain visible beside the controls; **Diagnostics** provides their technical details. Action failures are explained in the window where they occur. A working agent alone does not mean sleep prevention is on. If the popup does not open or prevention fails, start with [Troubleshooting](docs/troubleshooting.md).

Use Herdr normally; the background monitor follows agent work and releases its sleep-prevention request when work ends.

## Everyday use

Open the same popup command whenever you want to inspect work or change settings.

| Key | Action |
| --- | --- |
| `p` | Pause / Resume sleep prevention on Main |
| `s` / `d` | Open Settings / Diagnostics from Main |
| Tab / Shift-Tab or Up / Down | Move focus between visible controls |
| Enter / Space | Activate the focused control |
| Left / Right | Adjust the focused delay or Linux sleep-prevention method in Settings |
| PageUp / PageDown / Home / End | Scroll Diagnostics, including long messages and paths |
| `Esc` | Return to Main from Settings / Diagnostics; close from Main |
| `q` / Ctrl+C | Close the popup from anywhere |

Use **Pause / Resume** for temporary stops, rather than disabling and re-enabling the plugin. **Pause** asks this plugin to release its sleep-prevention request but keeps observing agents; agents keep working. It applies to all monitored local sessions and is saved across restarts and updates. It has no timeout: press `p` on Main again or choose **Resume sleep prevention** when you want prevention back. A release failure can leave a request outstanding even while paused. If **PAUSE NOT SAVED** appears, the live Pause applies but could be lost on restart; see [configuration errors](docs/troubleshooting.md#configuration-failures).

In **Settings**, **Keep sleep prevention after agents finish** chooses how long to retain sleep prevention after confirmed work ends (0–60 seconds, default 5). This is not a countdown to system sleep. On Linux, **Advanced sleep-prevention method** selects auto, Hypridle, GNOME or KDE. Use Left / Right on the selected setting. Changes take effect and are saved when acknowledged; there is no separate Save button. Failed changes keep the previous effective value, except that Pause can apply even if saving fails. Most users can keep the defaults. Manual TOML edits also load automatically; the monitor checks for changes every two seconds. File locations and extra endpoints are in [Configuration](docs/configuration.md).

Each window needs at least **50 columns × 10 child rows** to show its controls. Below that size, only `Esc`, `q` and Ctrl+C work; `Esc` still returns to Main from Settings / Diagnostics. **Diagnostics** contains technical request details, full errors, configuration and server paths, platform caveats and appearance notes. These paths can be private: inspect screenshots before sharing. Its background follows the Herdr theme when opened; see [popup appearance](docs/configuration.md#popup-appearance) for theme-change and automatic light/dark switching limits.

### Optional manual start

Monitoring starts automatically at Herdr server startup and on agent detection or status changes. If you want to start it immediately without waiting for one of those events, you can run:

```sh
herdr plugin action invoke start --plugin herdr-idle-inhibitor
```

This is optional and leaves Pause unchanged. Use **Resume** when you want to end a previous Pause.

Herdr acknowledges launching an action, not successful monitor startup or sleep protection. Check the popup or the [read-only status command](docs/status-api.md#finding-the-executable) afterwards; inspect [Troubleshooting](docs/troubleshooting.md#monitor-unavailable) if it remains unavailable.

## Update

If a monitor from an earlier alpha is running, check [update compatibility](docs/troubleshooting.md#automatic-update) first.
For a compatible update, run the install command again:

```sh
herdr plugin install chpock/herdr-idle-inhibitor
```

For an enabled installation, the monitor switches automatically and keeps its sessions, settings and Pause.
It compares executable contents, not version numbers. A monitor running from its normal cached copy stays running if the contents match.

Updating a disabled installation changes its files but does not switch the shared monitor to that version.
See [what happens after re-enabling](docs/behavior.md#installation-and-process-switch).

Sleep protection can briefly be absent while the old process hands over to the new one. A Windows popup may close during replacement; reopen it with the usual popup command. If installation fails, inspect [update troubleshooting](docs/troubleshooting.md#automatic-update) and retry after fixing the reported error. The plugin does not undo Herdr's file installation.

## Disable, re-enable or remove

To disable the plugin:

```sh
herdr plugin disable herdr-idle-inhibitor
```

The monitor normally notices within about five seconds and stops after releasing its request. If you use multiple Herdr configuration directories, disable it in each one; another enabled installation keeps the shared monitor alive. For an explicit stop check, use the [status command](docs/status-api.md#finding-the-executable).

To enable it again:

```sh
herdr plugin enable herdr-idle-inhibitor
```

Monitoring starts automatically at the next agent detection or status change, or when a Herdr server starts. No separate start command is required. If you want monitoring to begin immediately, you can use the [optional manual start](#optional-manual-start).

Saved Pause remains unchanged; Resume if you intentionally want to end it.

To remove a GitHub installation, disable it as above and wait for the monitor to stop. On Windows, also close any open **Idle Inhibitor** window so its installed `.exe` can be deleted. Then run:

```sh
herdr plugin uninstall herdr-idle-inhibitor
```

Settings and logs remain in the [application data directories](docs/configuration.md#file-locations), so reinstalling does not reset your preferences. For a linked bundle or checkout, see [linked installation maintenance](docs/advanced-installation.md#linked-installation-maintenance).

## Important limits

- On Hyprland with Hypridle, sleep prevention may also delay display-off or automatic locking. This is not a blocker; optional adjustments are in [Troubleshooting](docs/troubleshooting.md#linux-screen-does-not-turn-off).
- Only Herdr's reported `working` state counts, not CPU activity, terminal output or arbitrary remote/background tasks. Other users and remote-host power control are outside the scope.
- Lost observations mean **unknown**, not that all work finished. An existing justified request can be retained briefly, but errors do not keep the computer awake indefinitely. See [How it works](docs/behavior.md).
- Native acceptance is not a guarantee against every OS policy. In particular, **Windows Modern Standby on battery can still sleep** despite a request.
- **PowerDevil 6.7.5:** a user-suppressed request can lose its owner association, survive monitor termination and reactivate when later allowed. See the [exact cleanup limitation](docs/compatibility.md#powerdevil-suppressed-request-cleanup).
- The plugin does not rewrite power plans, handle lid policy, block manual sleep, simulate input, or override other applications' inhibitors.

Linux is the only platform tested on a local workstation. Hosted checks cover Linux update scenarios, release of the Windows installation directory lock, and native power requests on Windows and macOS. They do not verify physical sleep or the full update process with Herdr installed. See [Compatibility](docs/compatibility.md) for details. Please [open an issue](https://github.com/chpock/herdr-idle-inhibitor/issues) if something does not work; [Troubleshooting](docs/troubleshooting.md#reporting-an-issue) explains what to include.

## Learn more

| Guide | Read it when you want to… |
| --- | --- |
| [Configuration](docs/configuration.md) | Find/edit settings, select a Linux desktop mechanism, or add custom local endpoints |
| [Hypridle display tuning](docs/hypridle-setup.md) | Optionally keep display-off and locking independent of sleep prevention on Hyprland |
| [How it works](docs/behavior.md) | Understand observation, timing, shared monitoring, recovery and automatic updates |
| [Compatibility](docs/compatibility.md) | Check exact platform support, OS mechanisms, testing coverage and known limitations |
| [Troubleshooting](docs/troubleshooting.md) | Diagnose setup, work detection, updates and native request failures |
| [Status API](docs/status-api.md) | Query `status --json` from a script and interpret its result safely |
| [Advanced installation](docs/advanced-installation.md) | Install an available binary bundle, choose a repository revision, or maintain a linked installation |
| [Development](docs/development.md) | Obtain source, build and link your own version, run tests, or create a bundle |

## License

[GPL-3.0-only](LICENSE).
