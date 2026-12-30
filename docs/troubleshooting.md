# Troubleshooting

[Home](../README.md) · [Configuration](configuration.md) · [Compatibility](compatibility.md) · [Status API](status-api.md)

## Start with separate facts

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

If you are upgrading from an earlier alpha, the running monitor may reject the new executable or keep running separately. Disable the plugin **before** updating and confirm that the old monitor has stopped. After updating, enable the plugin and invoke `start` if you want monitoring immediately. The new monitor does not import the old settings file. See [Configuration](configuration.md#file-location) before relying on a previously saved Pause.

Before retiring the existing monitor, the updater checks that the installed executable runs with `--version` and verifies its SHA-256 identity. A failure at this stage leaves the old monitor running. After preflight, it releases the native request and gives up ownership of the monitor for that Herdr configuration, then asks Herdr to invoke `start` for the installed plugin. The new monitor must register through Herdr and obtain a fresh agent poll; a Herdr action acknowledgment alone is not success.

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
- **`desktop_context_conflict`:** registrations belong to different desktop/bus contexts. One active desktop session is supported; multiple Herdr servers within it are fine.
- **KDE `pending`:** the native activation delay is real; accepted status requires desktop confirmation.
- **KDE `suppressed`:** the user disabled that request through KDE. Allow it intentionally if wanted; the plugin does not override suppression.

On Hyprland, `systemd-inhibit --list` should show `herdr-idle-inhibitor`, reason `Herdr agents are working`, and **idle / block** while its request is held. The application does not invoke that diagnostic command itself. Do not confuse another application's inhibitor with this one.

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

If a running custom socket is absent from normal Herdr discovery, invoke the plugin action from that session so it can register. There is no manually maintained endpoint list. Do not expect monitoring of other users, arbitrary remote processes or tasks absent from Herdr's reports.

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

The monitor's own log is `monitor.log` in the plugin's application data for the selected Herdr configuration. It is rotated at approximately 1 MiB with one previous file, `monitor.log.1`. It records bounded transitions/startup errors, not raw agent traffic. Review any log excerpt before sharing it; errors or private diagnostics can include local environment information.

Observation reads minimal identity/status from `agent.list`; unrelated wire fields are discarded. The plugin does not read prompts or terminal output APIs, retain raw agent responses, or store activity history. Public status omits session names, endpoints, terminal IDs and filesystem paths. The Diagnostics window can show local paths and server information; inspect screenshots before publishing them.

## Reporting an issue

Use the repository [issue tracker](https://github.com/chpock/herdr-idle-inhibitor/issues). Include:

- OS, architecture, desktop/version and power source; Modern Standby availability if relevant.
- Herdr and executable versions (`herdr --version`, executable `--version`).
- Installation type, expected behavior and exact visible error.
- Public `status --json`, its exit code and a short sanitized log excerpt.
- Whether another inhibitor, a user-suppressed KDE request or a paused setting could affect the result.

Do not upload prompts, tokens, full event/context payloads, raw terminal output or private endpoint paths. Do not change timers, trigger sleep, or remove unrelated inhibitors solely to prepare an issue unless you intentionally choose to do so on a safe machine.
