# Herdr Idle Inhibitor

Keep long-running Herdr agent work from being interrupted by automatic idle sleep.

The plugin watches the agent states reported by your local Herdr sessions. While at least one agent reports `working`, it asks the operating system to hold off idle sleep. When the last agent stops working, it releases that request after five seconds by default. The computer then follows its normal sleep policy; the plugin never sends it to sleep itself.

- Only idle sleep is targeted; display-off and locking remain controlled by your desktop.
- Closing the lid and choosing Sleep manually remain under OS/user control.
- `blocked`, `idle` and `done` do not count as working. Waiting for input is not active work.
- Monitoring runs in the background for the local sessions in one Herdr configuration.
- The default and named sessions in that configuration share a monitor, settings and Pause; separate Herdr configurations have independent monitors and settings, even when they use the same plugin checkout.

## Requirements

Install with **Herdr 0.9.3 or later** on your native desktop, as your normal user. No administrator helper or system service is needed.

| System | Supported environment |
| --- | --- |
| Linux x86_64 | Hyprland with Hypridle **0.1.8**, GNOME session **51.0**, or KDE with PowerDevil **6.7.5** |
| macOS arm64 / x86_64 | macOS **13.0+** |
| Windows x86_64 | Windows **10+**, native MSVC build |

The monitor checks the JSON responses it needs. A new Herdr version alone does not require a plugin update. On Linux, the plugin still checks the desktop versions listed above. See [Compatibility](docs/compatibility.md) for details and limitations.

The normal GitHub installation builds the plugin for you. Have [Rust/Cargo](https://rust-lang.org/tools/install/) **1.101.0** and native build tools available to Herdr: a C toolchain on Linux, Apple's command-line tools on macOS, or Microsoft C++ (MSVC) build tools on Windows. You do not need to clone the repository or build it manually. If you want an already-built executable instead, use [Advanced installation](docs/advanced-installation.md).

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

The **Idle Inhibitor** window shows whether sleep prevention is active and how many agents are working.
Click a row, or move the highlight with the arrow keys and press Enter.
**Settings** and **Diagnostics** open separate windows. `Esc` takes you back to the corresponding menu item.

**Optional keyboard shortcut:** Add this block to Herdr's `config.toml` (not the plugin's settings file):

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

Start an agent task that Herdr reports as `working`. In the popup, check:

- **3 agents working**, for example, reports current work. **At least 3 agents working** means some agent data is unavailable; **Agent activity is unknown** is not the same as no work.
- **Sleep prevention: ON** means the plugin wants prevention, owns its request, and the OS or desktop has acknowledged it.
  It is not a guarantee against every power-policy exception.
  The next line shows how long the current state has lasted or when the plugin expects to release the request.

On KDE, **PENDING** with **Waiting for approval** can appear for about five seconds.
Current monitoring problems remain visible beside the controls; **Diagnostics** provides their technical details.
Action failures are explained in the window where they occur.
A working agent alone does not mean sleep prevention is on.
If the popup does not open or prevention fails, start with [Troubleshooting](docs/troubleshooting.md).

Use Herdr normally; the background monitor follows agent work and releases its sleep-prevention request when work ends.

## Everyday use

Use `show` whenever you want to inspect work or change settings.
The bottom line shows the controls for the current window.

| Key | Action |
| --- | --- |
| `p` | Pause / Resume sleep prevention on Main |
| `s` / `d` | Open Settings / Diagnostics, including directly from the other window |
| Tab / Shift-Tab or Up / Down | Move between controls on Main or in Settings |
| Enter / Space | Activate the highlighted action on Main |
| Left / Right | Adjust a setting or switch tabs in Diagnostics |
| Tab / Shift-Tab | Next / previous tab in Diagnostics |
| Up / Down | Select an issue in Details or a server in Herdr servers |
| `Esc` | Return to Main from Settings / Diagnostics; close from Main |
| `q` / Ctrl+C | Close the popup from anywhere |

**Pause** releases this plugin's request to prevent idle sleep. It does not stop agents or monitoring.
It applies to all sessions in this Herdr configuration and lasts until you resume.
Press `p` on Main or click **Resume sleep prevention** to resume.

If you see **Pause not saved**, Pause took effect but the next monitor will read the last saved setting.
If **Resume failed** appears, Pause is still active.
If releasing the request fails, the status can show an outstanding request even while paused.
See [configuration errors](docs/troubleshooting.md#configuration-failures).

In **Settings**, use Left / Right or click the `‹` and `›` arrows next to a value.
Changes save immediately. The displayed value comes from the monitor; there is no Save button.

- **Release delay** keeps preventing idle sleep for 0–60 seconds after the last agent finishes (default: 5 seconds).
  This is not a countdown to system sleep.
- **Linux method** selects Auto, Hypridle, GNOME or KDE. Most users can leave it on Auto.
  Saving a choice does not guarantee the desktop accepts the request. Press `d` to investigate a warning.

You can also [edit the configuration file](docs/configuration.md). The monitor checks for changes every two seconds.

Each window needs at least **50 columns × 10 child rows** to show its controls.
Below that size, only `Esc`, `q` and Ctrl+C work; `Esc` still returns to Main from Settings / Diagnostics.

In **Diagnostics**, use Left / Right or click **Overview**, **Details** or **Herdr servers**.
When multiple issues or servers are available, use Up / Down or click `↑` and `↓` to choose one.
**Details** shows error summaries, the settings path and any platform or appearance notes.
The windows do not scroll. Enlarge the terminal to see more detail.
Long paths can be shortened in the middle and may contain private information. Check screenshots before sharing.
See [popup appearance](docs/configuration.md#popup-appearance) for theme settings and limitations.

### Optional manual start

Monitoring starts automatically at Herdr server startup and on agent detection or status changes. If you want to start it immediately without waiting for one of those events, you can run:

```sh
herdr plugin action invoke start --plugin herdr-idle-inhibitor
```

This is optional and does not clear a saved Pause. A newly started monitor reads Pause from the selected configuration's saved settings.

Herdr acknowledges launching an action, not successful monitor startup or sleep protection. Check the popup or the [read-only status command](docs/status-api.md#finding-the-executable) afterwards; inspect [Troubleshooting](docs/troubleshooting.md#monitor-unavailable) if it remains unavailable.

## Update

**Upgrading from an earlier alpha?** [Disable the plugin](#disable-re-enable-or-remove) and check that the old monitor has stopped **before** installing.
Otherwise the old and new monitors can run side by side. The new monitor does not import the old settings or Pause.
After installation, re-enable the plugin and [start it](#optional-manual-start) for immediate monitoring.
See [first upgrade precautions](docs/troubleshooting.md#automatic-update).

To update, repeat the install command:

```sh
herdr plugin install chpock/herdr-idle-inhibitor
```

The monitor checks that the installed executable runs with `--version` and verifies its SHA-256 digest. If either check fails, the existing monitor keeps running. Otherwise it releases its sleep-prevention request and the monitor lock before asking Herdr to invoke the installed plugin's `start` action.

The new monitor reads saved settings for that Herdr configuration, registers through Herdr and waits for a fresh agent poll. It does not inherit old sessions, observations or an unsaved Pause. A saved Pause remains effective because the new process reads it from `config.toml`.

If the new monitor does not start or become ready, the failure is logged and there is no rollback or restart of the previous monitor. Monitoring can remain unavailable until the executable is corrected or reinstalled; then invoke the [manual start action](#optional-manual-start). A Herdr action acknowledgment alone does not prove monitoring is ready. For details, see [update troubleshooting](docs/troubleshooting.md#automatic-update).

Sleep protection can briefly be absent during the restart. A Windows popup may close; reopen it with the usual popup command. Herdr's file installation is not undone by the plugin.

## Disable, re-enable or remove

To disable the plugin:

```sh
herdr plugin disable herdr-idle-inhibitor
```

The monitor normally notices within about five seconds and stops after releasing its request. This command affects only the selected Herdr configuration; another configuration has its own independent monitor. For an explicit stop check, use the [status command](docs/status-api.md#finding-the-executable) with the same Herdr configuration selected.

To enable it again:

```sh
herdr plugin enable herdr-idle-inhibitor
```

Monitoring starts automatically at the next agent detection or status change, or when a Herdr server starts. No separate start command is required. If you want monitoring to begin immediately, you can use the [optional manual start](#optional-manual-start).

The next monitor reads the saved Pause for this Herdr configuration. An unsaved live Pause is lost when its monitor stops; Resume if you intentionally want to end a saved Pause.

To remove a GitHub installation, disable it as above and wait for the monitor to stop. On Windows, also close any open **Idle Inhibitor** window so its installed `.exe` can be deleted. Then run:

```sh
herdr plugin uninstall herdr-idle-inhibitor
```

Settings are stored in this Herdr configuration's plugin config directory, outside the executable directory. An earlier standalone application config is not imported. For a linked bundle or checkout, see [linked installation maintenance](docs/advanced-installation.md#linked-installation-maintenance).

## Important limits

- On Hyprland with Hypridle, sleep prevention may also delay display-off or automatic locking. This is not a blocker; optional adjustments are in [Troubleshooting](docs/troubleshooting.md#linux-screen-does-not-turn-off).
- Only Herdr's reported `working` state counts, not CPU activity, terminal output or arbitrary remote/background tasks. Other users and remote-host power control are outside the scope.
- Lost observations mean **unknown**, not that all work finished. An existing justified request can be retained briefly, but errors do not keep the computer awake indefinitely. See [How it works](docs/behavior.md).
- Native acceptance is not a guarantee against every OS policy. In particular, **Windows Modern Standby on battery can still sleep** despite a request.
- **PowerDevil 6.7.5:** a user-suppressed request can lose its owner association, survive monitor termination and reactivate when later allowed. See the [exact cleanup limitation](docs/compatibility.md#powerdevil-suppressed-request-cleanup).
- The plugin does not rewrite power plans, handle lid policy, block manual sleep, simulate input, or override other applications' inhibitors.

Linux is the only platform tested on a local workstation. Hosted checks cover Linux process-update scenarios, release of the Windows installation directory lock, and native power requests on Windows and macOS. They do not verify the full update process with Herdr installed, physical sleep or hardware wake behavior. See [Compatibility](docs/compatibility.md) for details. Please [open an issue](https://github.com/chpock/herdr-idle-inhibitor/issues) if something does not work; [Troubleshooting](docs/troubleshooting.md#reporting-an-issue) explains what to include.

## Learn more

| Guide | Read it when you want to… |
| --- | --- |
| [Configuration](docs/configuration.md) | Find/edit settings or select a Linux desktop mechanism |
| [Hypridle display tuning](docs/hypridle-setup.md) | Optionally keep display-off and locking independent of sleep prevention on Hyprland |
| [How it works](docs/behavior.md) | Understand observation, per-configuration monitoring, process restarts and automatic updates |
| [Compatibility](docs/compatibility.md) | Check exact platform support, OS mechanisms, testing coverage and known limitations |
| [Troubleshooting](docs/troubleshooting.md) | Diagnose setup, work detection, updates and native request failures |
| [Status API](docs/status-api.md) | Query `status --json` from a script and interpret its result safely |
| [Advanced installation](docs/advanced-installation.md) | Install an available binary bundle, choose a repository revision, or maintain a linked installation |
| [Development](docs/development.md) | Obtain source, build and link your own version, run tests, or create a bundle |

## License

[GPL-3.0-only](LICENSE).
