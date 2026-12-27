# Configuration

[Home](../README.md) · [How it works](behavior.md) · [Optional Hypridle display tuning](hypridle-setup.md)

For everyday changes, use [Settings in the popup](../README.md#everyday-use). This reference covers stored settings, manual editing and advanced endpoints/paths.

Settings are shared by the current OS user's monitor, not by workspace, Herdr server or plugin checkout. The monitor is the application's only configuration writer. Configuration stores preferences, not agent history or proof that a native request exists.

## File locations

| OS | Configuration | Log directory |
| --- | --- | --- |
| Linux | `${XDG_CONFIG_HOME:-$HOME/.config}/herdr-idle-inhibitor/config.toml` | `${XDG_STATE_HOME:-$HOME/.local/state}/herdr-idle-inhibitor/` |
| macOS | `~/Library/Application Support/herdr-idle-inhibitor/config.toml` | `~/Library/Logs/herdr-idle-inhibitor/` |
| Windows | Known Folder LocalAppData, `herdr-idle-inhibitor/config.toml` | Same application directory, `logs/` |

On Windows the OS Known Folder location is authoritative; changing the text of an environment variable is not a way to relocate it. The private runtime lock lives under that application's `runtime/` directory. Unix rendezvous uses a private `herdr-idle-inhibitor-<uid>` directory beneath canonical `/tmp`.

The log/state directory also contains `bin/` (private cached executables) and `updates/` (automatic-update control files). Long-lived monitors run from these copies so the installed checkout remains replaceable. These files are not configuration or agent history; do not remove them while monitoring or an update is active.

A missing config is initialized with defaults when the monitor starts. If it disappears while the monitor is running, the monitor recreates it with the current settings, including Pause. Invalid startup configuration prevents acquisition until a corrected file is loaded automatically. A read-only `status --json` query never creates these directories or files.

## Default file

```toml
paused = false
release_delay_secs = 5
additional_endpoints = []

[linux]
backend = "auto"
```

Missing settings receive defaults. Unknown keys, wrong types, invalid backend names and out-of-range values are rejected rather than silently ignored or clamped.

| Setting | Accepted values | Meaning |
| --- | --- | --- |
| `paused` | Boolean; default `false` | Persistent shared Pause until Resume or an intentional config change |
| `release_delay_secs` | Integer 0–60; default `5` | Grace after confirmed completion of the last work |
| `additional_endpoints` | Array of up to 128 absolute local paths; default empty | Extra native Herdr endpoints within the current user's local scope |
| `linux.backend` | `auto`, `hypridle`, `gnome`, `kde` | Linux desktop mechanism selection |

The `[linux]` section is accepted on every platform, but backend selection only affects Linux. The obsolete Boolean `linux.hypridle_integration_confirmed` is still accepted in old configuration files, has no effect, and is omitted on the next save; no manual migration is required. Timing other than release delay is fixed; see [How it works](behavior.md#timing-and-recovery).

## Linux backend selection

`auto` uses the registered `XDG_CURRENT_DESKTOP` context to choose Hyprland/Hypridle, GNOME or KDE/Plasma. Missing or ambiguous desktop context requires an explicit supported selection in Settings/TOML.

An explicit backend does **not** bypass desktop-version checks, required services or permissions. It does not select a stronger fallback. Conflicting desktop/session-bus registrations are reported instead of switching one live request between unrelated desktops.

Hypridle needs no plugin-side confirmation. If sleep prevention also delays display-off or locking, use [Linux display troubleshooting](troubleshooting.md#linux-screen-does-not-turn-off); display-listener tuning is optional.

## Additional local endpoints

Normally registration plus `herdr session list --json` discovers the relevant servers. A server with an unusual endpoint or configuration root must register through its plugin activation or be listed explicitly.

Use the exact native endpoint path reported by Herdr, such as `socket_path` in its session listing or the `HERDR_SOCKET_PATH` provided to plugins. On Unix this is a socket path. On Windows Herdr uses that exact local path string to name its pipe; do not substitute a guessed pipe address or change its case.

Unix example:

```toml
additional_endpoints = ["/absolute/path/to/custom-herdr.sock"]
```

Windows TOML example, using single quotes to preserve backslashes:

```toml
additional_endpoints = ['C:\Users\example\AppData\Local\herdr\custom.sock']
```

These are illustrative paths, not defaults. URLs, NULs and Windows remote UNC paths are rejected. Current-user peer checks still apply. Listing an endpoint does not grant access to another user or authorize native acquisition without a freshly enabled plugin installation.

## Editing and persistence

- Open the separate **Settings** window from Main with `s`. Left / Right adjusts the delay or Linux method and saves immediately through acknowledged operations on the shared monitor. Displayed values are effective settings read back from the monitor, not predictions. `Esc` returns to Main; `q` or Ctrl+C closes without returning.
- The running monitor checks the file's modification time and size every two seconds.
  If both stay the same, a manual edit can go unnoticed until a save detects the conflict.
  No popup, Herdr event or restart is needed for edits that change either value.
- Saving through a temporary file and renaming it over `config.toml` is supported. The application records its own saves so they do not trigger a redundant reload.
- Invalid edits keep the last valid runtime settings and show a persistent popup warning with the full error in Diagnostics / JSON diagnostics. The invalid file is not overwritten or repeatedly parsed; correct and save it to retry. With an invalid startup file, new acquisition stays disabled until the file is corrected.
- If the file disappears, it is recreated with the current runtime settings rather than resetting preferences. Filesystem access/creation failures are reported and retried at the same two-second interval.
- If a popup save detects a different file, it refuses to overwrite the edit.
  The next scheduled check reads the changed contents even if the modification time and size stayed the same.
  Wait for valid settings to load before retrying. Fix invalid edits first.
- Pause applies in memory even if saving fails, with **PAUSE NOT SAVED** visible. Automatic loading does not undo that unsaved Pause. Use Resume to save an unpaused state, or save `paused = true` to persist the live Pause; recreating a deleted file also preserves and saves it.

Checks run in the existing monitor loop without an OS file-watcher service or additional thread. They are scheduling targets, not a hard real-time guarantee. `status --json` and passive popup refreshes only read monitor state; they do not trigger configuration checks or file creation.

The application saves settings by replacing `config.toml` with a temporary file in the same directory.
On Unix, it creates the file with mode `0600`, subject to the process umask.
It leaves existing directory permissions unchanged and uses the system defaults for new directories.
No database or native ownership flag is persisted.

## Popup appearance

All three popup windows inherit their background from Herdr 0.9.3: `[theme.custom] panel_bg` takes precedence over the background of `[theme] name` (Catppuccin by default). Only this background is inherited; text and highlight colors remain the plugin's own. The entire popup interior, including blank space, uses that background.

Each window reads Herdr's configuration once when opened, honoring `HERDR_CONFIG_PATH` or Herdr's standard configuration location. It never writes that file or watches it. Reopen the popup after changing the Herdr theme. Missing configuration uses Herdr's default background. Read errors, invalid TOML syntax or wrong field types show an appearance-only note in Diagnostics and use terminal defaults. Unknown theme names and invalid custom colors use Herdr's own fallbacks (Catppuccin and cyan, respectively), also with a note in Diagnostics.

Herdr's `auto_switch` does not expose the active client palette to plugins. With it enabled, the popup uses the manually named theme and shared `panel_bg` override, shows an appearance-only note in Diagnostics, and may not match the active light/dark variant. Appearance-specific overrides are not applied. There is no separate plugin theme setting.

## Path overrides

Advanced environments may set these before starting the first monitor:

| Environment variable | Value |
| --- | --- |
| `HERDR_IDLE_INHIBITOR_CONFIG` | Absolute path to the configuration file |
| `HERDR_IDLE_INHIBITOR_STATE` | Absolute path to the log/state directory |

Relative paths are rejected. Overrides apply to the monitor at startup. An already-running monitor continues using the paths it started with. To relocate them, stop the monitor first and provide consistent environment settings for reactivation. Do not copy runtime locks or infer power-request ownership from saved files.
