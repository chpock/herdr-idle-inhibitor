# Troubleshooting

[Home](../README.md) · [Configuration](configuration.md) · [Compatibility](compatibility.md) · [Status API](status-api.md)

## Read the popup first

| What you see | What to check |
| --- | --- |
| **At least 2 agents working** | Two are confirmed, but some data is missing. Check [Herdr servers](#missing-or-unknown-work). |
| **Agent activity is unknown** | No work is confirmed and the count is incomplete. This is different from **No agents working**. |
| **ON** with a countdown | The plugin is waiting out the release delay or briefly keeping a request after losing data. The countdown is not a scheduled sleep time. |
| **OFF** or **PAUSED** | Check the agent count separately. Resume with `p` on Main if you paused prevention. |
| **PENDING** | Read the second line: the monitor may still be checking Herdr, waiting for desktop approval or switching off. |
| **DECLINED** or **FAILED** | Check **Details** for the reason. On KDE check whether you blocked the request. |
| **HELD** or a cleanup warning while paused | The request has not cleared yet. Check the desktop's active requests before assuming sleep is possible. |
| **UNKNOWN** | The monitor or the system request could not be verified. Check the message underneath. |

Check the activity and sleep-prevention summary, then press `d` for **Diagnostics** from [Main](../README.md#2-open-status-and-settings) or Settings.
Select **Details** for error codes, the settings path and notes. Use Up / Down to inspect multiple issues.
For a shareable machine-readable snapshot, run `status --json` using [your installation's executable path](status-api.md#finding-the-executable).
Read these facts separately:

- `available`: whether the monitor answered, not whether sleep prevention works.
- `observation.work` / `complete`: reported work and coverage confidence.
- `control.paused` / `pause_persisted`: Pause state and whether it was saved for the selected Herdr configuration.
- `inhibition.desired`: policy intent.
- `inhibition.resource_owned` / `request_state` / `last_error`: native facts.

Exit 0 can include partial observation, Pause or a backend failure. Exit 3 means unavailable, not zero agents. Full fields and exit codes are in [Status API](status-api.md).

## Popup does not open

The `show` action asks Herdr to open the plugin's status/settings popup. An attached Herdr UI and an available popup slot are required.
If you see a size warning instead of the menu, enlarge the terminal. The popup needs at least 50 × 10 cells inside its border.
If only the shortcut fails, verify the binding in Herdr's config with `herdr config check`, then run `herdr server reload-config`.

Inspect Herdr's own error output in the action log. The plugin reports a subprocess exit status or launch error; it does not assume that every rejection means another popup is open. For `ui_busy`, close the other popup and retry. If no UI is attached, attach one before invoking the action.

Main, Settings and Diagnostics use separate, appropriately sized popups. Switching briefly replaces the current window. If launching a transition fails, the old window stays open with a warning. If opening the replacement fails after that window closes, the plugin attempts one Herdr notification; run `show` again. It never forcibly closes somebody else's popup. `Esc` returns to Main from Settings / Diagnostics; `q` and Ctrl+C close without reopening.

When the window is unavailable, use the [read-only status command](status-api.md#finding-the-executable) to inspect monitoring and the native sleep-prevention request.

## Monitor unavailable

Check that the plugin is enabled in the selected Herdr configuration with `herdr plugin list`. Monitoring starts automatically at Herdr server startup and when agents are detected or their status changes. Re-enabling the plugin takes effect on the next such event; Herdr 0.9.3 does not run startup commands immediately on `enable`.

If you want to start monitoring now rather than wait for an event, use the [optional manual start](../README.md#optional-manual-start). The **Start monitoring** control is also available when the popup reports **Monitoring unavailable**. Starting does not change the saved Pause setting. Use the documented action or control rather than internal underscore-prefixed commands.

If startup failed, inspect plugin command logs and the selected configuration's `monitor.log`; Herdr's action acknowledgment confirms launch, not successful monitoring. A live but unresponsive owner is an activation error, not permission to start another owner, delete a lock or kill a guessed PID.

Installing the plugin does not start a monitor in an existing session. Use Start for immediate monitoring.
A monitor can exit after its Herdr configuration is disabled, after established absence of running servers, or after prolonged loss of observation.
After a crash the next matching event or server startup launches that configuration's monitor again.

## Automatic update

For updates, use the [README update command](../README.md#update) without changing settings or disabling the plugin. A brief gap in sleep protection or status availability is possible during the restart.

If the old monitor is still running after an update, check **Details** for `update_failed` and inspect the [logs](#logs-and-privacy).
The plugin waits for Herdr to register the exact build before switching a GitHub installation.
If registration could not be verified, repeat the install command. Simply replacing the executable does not confirm installation.
On Windows the popup may close during an update. If Herdr reports a busy executable, close popups using that installation and retry.
See [restart checks](behavior.md#installation-and-process-restart) for the difference between installed and linked builds.

If the new monitor cannot start or become ready after the old one has stopped, inspect Herdr's plugin command logs and that configuration's `monitor.log`. The failure is logged; there is no automatic restart of the old monitor, restoration of an old executable or rollback of Herdr's installed files. Monitoring can remain unavailable until the executable is corrected or reinstalled. Then retry with:

```sh
herdr plugin action invoke start --plugin herdr-idle-inhibitor
```

The action operates on the Herdr configuration selected for that command. Do not delete locks or terminate a PID copied from status. For rebuilding a linked checkout in place on Windows, close its popup first as described in [Development](development.md#change-and-rebuild-a-linked-checkout).

## Configuration failures

| Diagnostic / symptom | Action |
| --- | --- |
| `invalid_config` | Correct TOML keys/types/ranges and save; changes load automatically, and new acquisition stays disabled until the startup error is corrected |
| `config_write_or_reload_failed` | Read the reported configuration error in Diagnostics / JSON diagnostics; fix invalid edits or filesystem permissions. The last valid runtime settings remain in use |
| `pause_not_persisted` / **Pause not saved** | Pause is live but restart restores the last successfully saved value; repair saving before relying on Pause persistence |
| `config changed externally` | Wait for automatic loading, then retry the popup change; correct invalid edits first |
| Resume fails | Fix saving first; failed persistence does not enable new acquisition |

The running monitor checks configuration metadata every two seconds and loads changes automatically, without opening Settings, restarting or waiting for an agent event. Invalid files are left intact; a deleted file is recreated with the current settings, including live Pause. Read-only status queries do not trigger these checks. See [editing rules](configuration.md#editing-and-persistence), including what happens to an unsaved Pause when the monitor restarts.

## Linux setup or backend failure

- **`unsupported_profile`:** check [supported exact versions](compatibility.md#platforms), desktop context and selected backend. An explicit selection cannot bypass the version guard.
- **`backend_unavailable` / native failure:** check that the required logind/session-bus/desktop service is running and accessible to your normal user. Do not use sudo or substitute a broader sleep lock.
- **`desktop_context_conflict`:** the monitor received conflicting desktop or session bus information.
  It tries to release its request and cannot acquire another until it restarts.
  Make sure all servers sharing this configuration run in the same desktop session and use the same bus.
  [Disable the plugin](../README.md#disable-re-enable-or-remove), wait for the monitor to stop, then re-enable it.
  Use [Start](../README.md#optional-manual-start) for immediate monitoring. Start alone reuses the existing monitor and cannot clear the conflict.
- **KDE `pending`:** the native activation delay is real; accepted status requires desktop confirmation.
- **KDE `suppressed`:** the user disabled that request through KDE. Allow it intentionally if wanted; the plugin does not override suppression.

On Hyprland, `systemd-inhibit --list` should show `herdr-idle-inhibitor`, reason `Herdr agents are working`, and **idle / block** while its request is held.
Match the PID to `monitor.pid` in [status](status-api.md#finding-the-executable) to distinguish configurations.

## Linux screen does not turn off

On Hyprland with Hypridle, this plugin's logind idle inhibitor can also delay screen dimming, display-off or automatic locking while agents work. Hypridle normally applies inhibitors to those listeners as well as to idle-sleep listeners. This is not a plugin error, and display tuning is **not required** to use sleep prevention. There is no confirmation checkbox to enable protection.

If you want display-off and locking to continue during agent work:

1. Inspect your existing Hypridle configuration. For each listener that only dims, turns off the display or locks the session, add `ignore_inhibit = true` while preserving its timeout and commands.
2. Keep `ignore_inhibit = false` (the default) for listeners that suspend or hibernate. If a listener combines display/locking with sleep, split those actions before allowing either to ignore inhibition.
3. Keep `ignore_systemd_inhibit = false` in `general` so Hypridle still honors the sleep-prevention request. Apply changes using your usual Hypridle/service workflow; the plugin does not edit or reload that configuration.

Per-listener `ignore_inhibit = true` ignores **all** inhibitors for that listener, including those from media players and other applications. The [optional Hypridle guide](hypridle-setup.md) shows edits to existing listeners and checks. No plugin setting or acknowledgment is needed afterwards.

If you use GNOME/KDE, or the screen stays on even when this plugin is paused, inspect desktop display settings and other applications' inhibitors. Do not change a sleep listener to ignore inhibition just to fix display-off.

## Missing or unknown work

In **Diagnostics**, select **Herdr servers** to inspect each server.
An unknown Herdr version does not mean that the agent list is missing.
Check **Agent list** and **Last update** separately from the sleep prevention request on Overview.

- **`discovery_failed`:** the monitor lacks a current session list. Check `herdr session list --json` for the expected running sessions and socket paths.
- **`agent.list`:** check `herdr agent list` in the affected session. Only `working` counts. An unfamiliar status is neither working nor confirmed idle. `snapshot_stale` means at least one server has no trustworthy current observation.
- **`plugin.list`:** check `herdr plugin list --plugin herdr-idle-inhibitor --json` under the relevant Herdr configuration directory.
  Even if agents are working, the monitor needs confirmation that the plugin is enabled before it can request sleep prevention.
  A new monitor can retry once after a connection failure or timeout if there is time within its first five seconds.
  If it cannot confirm that the plugin is enabled in this Herdr configuration, it can exit. Diagnostics then shows monitoring as unavailable instead of the last error.
  Once the server responds again, use **Start** for an immediate check or wait for the next matching Herdr event.

If a request times out or receives no reply, check that the server is running and its local socket is accessible. If Herdr rejects the request or returns an invalid response, check [API compatibility](compatibility.md#herdr-and-deployment-scope). A new release number alone does not stop monitoring.

If a custom socket is absent from normal discovery, invoke [Start](../README.md#optional-manual-start) from that session to register it.
Opening the status window does not register a server.

An incomplete non-null working count is a **lower bound**, not the exact machine-wide total. Repeated errors do not extend an existing request's bounded retention. Failure on one server does not erase fresh work on another.

## Computer still sleeps, or stays awake after work

Native acknowledgment is not an awake guarantee. Check the [Windows battery limitation](compatibility.md#windows-modern-standby-on-battery), power policy and selected Linux profile. The plugin does not explicitly request display/lock inhibition; desktop idle handling can still couple those actions to sleep prevention as described [above](#linux-screen-does-not-turn-off). Display-off and locking are not themselves host sleep.

After work, normal release grace defaults to five seconds. Lost observation can temporarily retain an already justified request. Even after this plugin releases, another application or the desktop's existing idle policy may keep the system awake. The plugin does not force suspend or guarantee immediate sleep.

A frozen process can retain its resource. The [PowerDevil suppressed-request exception](compatibility.md#powerdevil-suppressed-request-cleanup) can leave an orphan after the exact suppression/death/reallow sequence. Do not forcibly remove other applications' requests or restart services without understanding their effect.

## Logs and privacy

Use Herdr's plugin command-log listing to diagnose startup/action failures:

```sh
herdr plugin log list --plugin herdr-idle-inhibitor
```

Look for `monitor.log` under the Herdr state directory, in `plugins/herdr-idle-inhibitor/<configuration-id>/`.
The state directory defaults to `~/.local/state/herdr` on Linux and macOS or `%LOCALAPPDATA%\herdr` on Windows.
If set, `XDG_STATE_HOME` takes precedence: look under `herdr` there.
Each configuration has a separate 32-character directory name derived from its resolved plugin settings path.
The log rotates at approximately 1 MiB with one previous file, `monitor.log.1`.
It records transitions and startup errors, not raw agent traffic. Review excerpts for private information before sharing them.

The monitor keeps display information for working agents in memory, including terminal titles and directory names.
It does not read prompts or terminal output APIs, retain raw agent responses or store activity history.
Public status omits titles, session names, endpoints, terminal IDs and filesystem paths.
Check Diagnostics screenshots before sharing them: a terminal title can contain task text,
and the popup can show project names, local paths and server information.

## Reporting an issue

Use the repository [issue tracker](https://github.com/chpock/herdr-idle-inhibitor/issues). Include:

- OS, architecture, desktop/version and power source; Modern Standby availability if relevant.
- Herdr and executable versions (`herdr --version`, executable `--version`).
- Installation type, expected behavior and exact visible error.
- Public `status --json`, its exit code and a short sanitized log excerpt.
- Whether another inhibitor, a user-suppressed KDE request or a paused setting could affect the result.

Do not upload prompts, tokens, full event/context payloads, raw terminal output or private endpoint paths. Do not change timers, trigger sleep, or remove unrelated inhibitors solely to prepare an issue unless you intentionally choose to do so on a safe machine.
