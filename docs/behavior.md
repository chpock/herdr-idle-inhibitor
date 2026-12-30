# How it works

[Home](../README.md) · [Configuration](configuration.md) · [Compatibility](compatibility.md) · [Status API](status-api.md)

The [README](../README.md#everyday-use) covers popup controls and daily use. This guide explains how work observations become an idle-sleep request, the monitoring boundary, failures and ordinary process restarts.

## Monitoring scope

Each enabled Herdr configuration has its own background monitor. Its default and named sessions share one monitor, settings and Pause. Separate Herdr configurations have independent monitors, settings, Pause and native requests, even if they use the same plugin checkout.

The monitor uses `herdr session list --json` to find running default and named sessions. It checks them again after a session restarts or the monitor updates. A session with a custom socket that Herdr cannot list must invoke the plugin again after a monitor restart.

Give each custom socket its own address. Do not set `HERDR_SOCKET_PATH` to another configuration's default or named session address, even while that session is stopped. Herdr can report the same server in both configurations, so both monitors may count its agents.

The plugin observes Herdr's reports, not CPU activity, terminal text or agent-specific subprocesses. A detached/background/remote task that Herdr does not report as working is not independent evidence. The monitor does not control remote hosts or follow other users' agents.

## Monitor lifecycle

While the plugin is enabled, Herdr starts its monitor at server startup and on agent detection or status changes. Pane exit/closure and workspace creation/closure also trigger registration and refresh. These hooks use the same idempotent startup operation: an existing monitor for this configuration is reused rather than duplicated.

In Herdr 0.9.3, `enable` changes whether the plugin is enabled but does not run startup hooks immediately. After re-enabling, the next matching event or server startup starts monitoring automatically. The [manual start command](../README.md#optional-manual-start) is optional; use it if you want an immediate launch without waiting for an event. Starting the monitor does not change its saved Pause setting.

Disabling the plugin in one Herdr configuration releases that monitor's sleep-prevention request and stops that monitor. It does not stop or keep alive a monitor belonging to another configuration. For temporary stops, use Pause: it releases the request while continuing to observe sessions in the selected configuration.

## What counts as work

Only the literal Herdr agent status `working` counts. `blocked`, `idle` and `done` do not justify a request. Unknown status values, failed reads and inaccessible servers remain uncertainty, not invented work or an empty agent list. Duplicate projections of the same terminal on one server count once.

The public work state is:

- **working:** at least one fresh working agent is observed, even if another server is unavailable;
- **none:** no working agents and complete, current observation of the registered scope;
- **unknown:** neither of those conclusions can be established.

A working count with incomplete observation is a lower bound, not an exact machine-wide total. The popup and JSON API keep work, observation coverage, Pause and native request state separate. A failed or paused request does not mean agents stopped.

## Request policy

| Situation | Behavior |
| --- | --- |
| Fresh work on a server in this configuration, a freshly confirmed enabled plugin in this configuration, and Pause off | Request idle-sleep prevention even if the session list is incomplete |
| One server stops working but another still works | Keep the shared request |
| Last reported work ends | Release after the configured delay; default five seconds |
| New work arrives during release delay | Cancel release and keep the existing request |
| Observation is lost after known work | Retain an existing request for at most 30 seconds from its last valid positive evidence; repeated errors do not renew it |
| Unknown observation without an existing justified request | Do not acquire |
| Pause or loss of eligibility from disabling the plugin in this configuration | Withdraw this plugin's request without normal completion grace |
| User requests sleep or closes the lid | Leave the action to OS/user policy |

Release is not a suspend command. The desktop decides what happens after the plugin relinquishes its request. Other applications' inhibitors are untouched. No stronger fallback is used when the selected desktop rejects the request or its setup is incomplete.

## Native state is not an awake guarantee

`accepted` means the selected OS/desktop mechanism acknowledged the request, not that the OS cannot override it. KDE can report `pending` or `suppressed` while a resource is still owned. The application distinguishes policy intent, resource ownership and native acknowledgment rather than claiming an unconditional protection flag.

Windows power policy and Modern Standby on battery can defeat an ordinary request. PowerDevil has a specific user-suppression/owner-death/reallow cleanup exception. These are documented in [Compatibility](compatibility.md).

## Timing and recovery

| Operation | Interval / limit |
| --- | --- |
| Agent snapshots | Every two seconds, plus coalesced event-triggered refreshes |
| Server discovery and plugin enabled-state checks | Every five seconds |
| Installed-executable update checks | Every five seconds for eligible installations; recheck contents once a minute even when metadata matches |
| Configuration metadata checks | Every two seconds; read/parse only when changed; recreate a missing file |
| Agent observation freshness | Six seconds; explicit read failure marks uncertainty immediately |
| Discovery/enabled-state freshness | Ten seconds |
| Normal release delay | Five seconds by default; configurable 0–60 seconds |
| Existing-request observation/enabled-state retention | At most 30 seconds from the relevant last successful evidence |
| Popup refresh | About once per second; faster while waiting for the first Herdr observation |

These are scheduling targets, not hard real-time guarantees. Request acquisition/release can still be in progress while policy changes. Polling cannot prevent sleep that starts before new work is observed.

When a monitor starts, its enabled-state checks and session discovery are limited to the Herdr configuration that launched it. It cannot use an enabled plugin in another configuration as permission to request sleep prevention.

After a wake notification or a long execution gap, the monitor discards earlier observations. Before requesting sleep prevention again, it needs fresh replies to `agent.list` (at least one working agent) and `plugin.list` (plugin enabled) within this configuration. No cached work or registrations are loaded from disk.

On macOS the monitor relies on the gap check alone. A short sleep can go undetected. For gaps of 10 seconds or less, the usual freshness and retention limits still apply. For example, if you clear Pause before Herdr replies, the monitor can request sleep prevention using a still-fresh snapshot from before sleep.

If `herdr session list --json` fails, the monitor can still check known servers in the selected configuration directly. It does not wait for every session to return a list before protecting confirmed work. Status shows `complete=false`: the observed working count is a lower bound, and without a confirmed working agent the work state is `unknown`.

The monitor normally exits after 30 seconds with no running servers once discovery/retirement establishes that state, or after 120 seconds without useful observation/discovery recovery. It also exits when the selected configuration loses eligibility. Pause keeps it alive while Herdr remains present, but failed enabled-state checks cannot keep an old request alive indefinitely.

Herdr does not supervise a crashed detached monitor. A later server startup or matching event starts it again; the optional `start` action requests an immediate launch. There is no finite automatic restart guarantee if no further event occurs. A frozen process differs from a terminated one: its resource can remain held until it resumes or terminates. See the [PowerDevil cleanup exception](compatibility.md#powerdevil-suppressed-request-cleanup).

## User interface and read-only consumers

The `show` action opens Main with separate indicators for work and idle sleep prevention.
The spinner next to the agent count on Main and Overview means at least one agent is working.
It continues while sleep prevention is paused and disappears when no work is observed or activity is unknown.

The second line shows how long prevention has been **ON**, **OFF** or **PAUSED**.
The monitor starts the active timer on system acknowledgment, not when it first sees a working agent.
If work resumes during the release delay, the same request stays active and its timer continues.
Countdowns and unresolved cleanup take precedence over the elapsed time.
The display drops seconds after five minutes and rounds down to whole minutes.
Closing the popup does not reset the timer, but restarting the monitor does.
Durations are neither stored on disk nor included in `status --json`.

While a new monitor waits for its initial Herdr results, the popup can show **Checking Herdr**.
This is not confirmation of sleep prevention. A failed observation is not a successful startup.

Opening, closing, navigating and refreshing the popup never start monitoring or change Pause.
When monitoring is unavailable, **Start monitoring** requires a deliberate selection or click.
A lost connection cannot turn a highlighted Pause into a highlighted Start.
When the available actions change, the popup discards queued clicks and edits instead of applying them to new controls.
After an edit, **Reading settings** replaces the controls if the monitor is slow to report the effective values.

Settings and Diagnostics use separate Herdr popups. Switching briefly replaces the current window.
Use `s` or `d` to switch directly, including between these two windows.
`Esc` returns to the corresponding row on Main, where it closes the popup on a second press.
`q` and Ctrl+C close without reopening.

The popup displays acknowledged values from the monitor, not predicted edits or generic success messages.
If the popup loses a reply and cannot verify the requested value, a **not confirmed** warning identifies the change.
Check the displayed state or setting before trying again.
If the monitor reported an unsaved Pause before disconnecting, the popup retains that warning.
The current Pause state remains unknown until the monitor answers again.
The selected Linux method and the actual system request are separate facts.
Diagnostics opens on **Overview**. Use Left / Right, Shift-Tab / Tab or a click to switch tabs without reopening the popup.
**Details** shows technical issues, the settings path and notes. **Herdr servers** shows one server at a time.
Use Up / Down or click the arrows to choose among multiple issues or servers.
Selection follows the server address across list changes. If it disappears, the first remaining server is selected.
No window scrolls. Compact layouts summarize information; long paths retain both ends around an ellipsis.

A standalone `status --json` query also never starts monitoring, registers a session, reloads settings, or acquires/releases a request. It reads the existing monitor and returns unavailable/unknown when no compatible monitor answers. Public consumers poll; there is no watch stream, management API, HTTP endpoint, remote selector or command callback. An external program owns its own actions and must not treat uncertainty as permission to sleep. See [Status API](status-api.md).

## Automatic updates

Use the [ordinary update command](../README.md#update), or [rebuild a linked checkout](development.md#change-and-rebuild-a-linked-checkout). The mechanics below explain the restart and its failure boundary; they are not extra steps for the user.

### Installation and process restart

Each Herdr configuration has one monitor. Before retiring it, the updater checks that the installed executable runs with `--version` and verifies the SHA-256 identity of the installed executable. A preflight failure leaves the current monitor running.

After the checks pass, the current monitor releases its native request and the monitor lock for this Herdr configuration. It then asks Herdr to invoke the installed plugin's `start` action and waits for confirmation before exiting. It does not launch the replacement directly. Herdr supplies the installed executable, actual endpoint and launch environment.

The new monitor reads the saved configuration for that Herdr configuration, registers through Herdr and uses normal session discovery there. The updater waits for the expected executable to register and complete a fresh agent poll before treating the restart as ready. A Herdr action acknowledgment alone does not prove registration or successful monitoring.

The new process starts fresh rather than continuing the old monitor's in-memory state. It does not retain old registrations, discovered sessions, observations, desktop environment, native ownership or an unsaved Pause. It reads `paused` from the ordinary configuration file; only the last successfully saved value survives. No server address or registration is stored for a future monitor. A session that normal discovery cannot enumerate must invoke the plugin again after a restart.

Sleep prevention can lapse between the two requests. If startup or readiness fails after the old monitor releases ownership, it logs the failure and exits. It does not relaunch the previous monitor, restore a previous executable or roll back Herdr's installed files. Correct or reinstall the executable, then use the `start` action to retry:

```sh
herdr plugin action invoke start --plugin herdr-idle-inhibitor
```

An unchanged installed executable digest does not require a process restart. Linked checkouts use the same per-configuration restart path when their installed executable changes. For the Windows installed-executable file-lock caveat, follow the linked-build instructions in [Development](development.md#change-and-rebuild-a-linked-checkout).
