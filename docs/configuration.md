# Configuration

[Home](../README.md) · [How it works](behavior.md) · [Optional Hypridle display tuning](hypridle-setup.md)

For everyday changes, use [Settings in the popup](../README.md#everyday-use). This reference covers stored settings and manual editing.

Settings belong to a Herdr configuration, not the OS user, workspace, individual session or plugin checkout. The monitor is the only configuration writer. Configuration stores preferences, not agent history or proof that a native request exists.

## File location

Herdr provides `HERDR_PLUGIN_CONFIG_DIR` for the selected plugin installation. The settings file is `HERDR_PLUGIN_CONFIG_DIR/config.toml`. To locate the directory interactively, run:

```sh
herdr plugin config-dir herdr-idle-inhibitor
```

This command can create the plugin config directory; do not use it in a check that must remain read-only. Each Herdr configuration has a separate plugin config directory, so its settings are isolated from other configurations even when they use the same checkout.

The former standalone application config is not read, copied or migrated. It is left untouched. If you need old preferences, copy only supported settings into this Herdr config's `config.toml`. Runtime coordination and monitor logs are also scoped to the selected Herdr configuration; do not copy or remove active runtime files.

A missing config is initialized with defaults when the monitor starts. If it disappears while the monitor is running, the monitor recreates it with current settings, including effective Pause. Invalid startup configuration prevents acquisition until a corrected file is loaded automatically. A read-only `status --json` query never creates these directories or files.

## Default file

```toml
paused = false
release_delay_secs = 5

[linux]
backend = "auto"
```

Missing settings receive defaults. Unknown keys, wrong types, invalid backend names and out-of-range values are rejected rather than silently ignored or clamped. `additional_endpoints` is no longer supported; it is an unknown key whether the list is empty or populated. Remove it from any older file you copy into this configuration directory.

| Setting | Accepted values | Meaning |
| --- | --- | --- |
| `paused` | Boolean; default `false` | Pause for this Herdr configuration until Resume or a saved configuration change |
| `release_delay_secs` | Integer 0–60; default `5` | Grace after confirmed completion of the last work |
| `linux.backend` | `auto`, `hypridle`, `gnome`, `kde` | Linux desktop mechanism selection |

The `[linux]` section is accepted on every platform, but backend selection only affects Linux. The obsolete Boolean `linux.hypridle_integration_confirmed` is still accepted in old configuration files, has no effect, and is omitted on the next save; no manual migration is required. Timing other than release delay is fixed; see [How it works](behavior.md#timing-and-recovery).

## Linux backend selection

`auto` uses the registered `XDG_CURRENT_DESKTOP` context to choose Hyprland/Hypridle, GNOME or KDE/Plasma. Missing or ambiguous desktop context requires an explicit supported selection in Settings/TOML.

An explicit backend does **not** bypass desktop-version checks, required services or permissions. It does not select a stronger fallback. Conflicting desktop/session-bus registrations are reported instead of switching one live request between unrelated desktops.

Hypridle needs no plugin-side confirmation. If sleep prevention also delays display-off or locking, use [Linux display troubleshooting](troubleshooting.md#linux-screen-does-not-turn-off); display-listener tuning is optional.

## Editing and persistence

- Press `s` to open **Settings**. Use Left / Right or click the arrows beside a value.
  The monitor saves changes immediately. The popup reads back the effective value instead of predicting it.
  Enter and Space do not edit settings. At either delay limit, the unavailable arrow disappears and no redundant save occurs.
  Press `d` for Diagnostics, `Esc` for Main, or `q` or Ctrl+C to close.
- The running monitor checks the file's modification time and size every two seconds.
  If both stay the same, a manual edit can go unnoticed until a save detects the conflict.
  No popup, Herdr event or restart is needed for edits that change either value.
- Saving through a temporary file and renaming it over `config.toml` is supported. The application records its own saves so they do not trigger a redundant reload.
- Invalid edits keep the last valid runtime settings and show a persistent popup warning.
  Open **Diagnostics** → **Details** for an error summary or check JSON diagnostics.
  The invalid file is not overwritten or repeatedly parsed; correct and save it to retry.
  With an invalid startup file, new acquisition stays disabled until the file is corrected.
- If the file disappears, it is recreated with the current runtime settings rather than resetting preferences. Filesystem access/creation failures are reported and retried at the same two-second interval.
- If a popup save detects a different file, it refuses to overwrite the edit.
  The next scheduled check reads the changed contents even if the modification time and size stayed the same.
  Wait for valid settings to load before retrying. Fix invalid edits first.
- Pause applies in memory even if saving fails. **Pause not saved** warns that restarting may undo it.
  Automatic loading does not undo that unsaved Pause while this monitor runs.
  A restarted monitor reads the last successfully saved `paused` value; updates do not save an unsaved Pause.
  Use Resume to save an unpaused state, or save `paused = true` to persist Pause.

Checks run in the existing monitor loop without an OS file-watcher service or additional thread. They are scheduling targets, not a hard real-time guarantee. `status --json` and passive popup refreshes only read monitor state; they do not trigger configuration checks or file creation.

The application saves settings by replacing `config.toml` with a temporary file in the same directory.
On Unix, it creates the file with mode `0600`, subject to the process umask.
It leaves existing directory permissions unchanged and uses the system defaults for new directories.
No database or native ownership flag is persisted.

## Popup appearance

All three windows use Herdr's panel background, including in empty space around the controls.
`[theme.custom] panel_bg` takes precedence over `[theme] name` (Catppuccin by default).
For RGB backgrounds the popup chooses contrasting text and highlight colors for light and dark panels.
With terminal defaults or named ANSI colors, contrast depends on the terminal palette.
Main and Settings also mark the selected row with `▸`.
Diagnostics uses the same highlight colors for the active tab above a horizontal divider.

Each window reads Herdr's configuration once when opened, honoring `HERDR_CONFIG_PATH` or Herdr's standard configuration location. It never writes that file or watches it. Reopen the popup after changing the Herdr theme. Missing configuration uses Herdr's default background. Read errors, invalid TOML syntax or wrong field types show an appearance-only note in Diagnostics and use terminal defaults. Unknown theme names and invalid custom colors use Herdr's own fallbacks (Catppuccin and cyan, respectively), also with a note in Diagnostics.

Herdr's `auto_switch` does not expose the active client palette to plugins. With it enabled, the popup uses the manually named theme and shared `panel_bg` override, shows an appearance-only note in Diagnostics, and may not match the active light/dark variant. Appearance-specific overrides are not applied. There is no separate plugin theme setting.
