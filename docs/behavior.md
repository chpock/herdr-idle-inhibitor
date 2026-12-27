# How it works

[Home](../README.md) · [Configuration](configuration.md) · [Compatibility](compatibility.md) · [Status API](status-api.md)

The [README](../README.md#everyday-use) covers popup controls and daily use. This guide explains how work observations become an idle-sleep request, where the monitoring boundary lies, and what happens during failures, recovery and updates.

## Monitoring scope

One background monitor serves the current OS user's registered local Herdr configuration directories and endpoints. It discovers named/default servers under those directories and combines their work across panes and workspaces, including sessions with no attached UI. Multiple enabled installations share that monitor and its preferences; disabling one does not stop another enabled registration.

The plugin observes Herdr's reports, not CPU activity, terminal text or agent-specific subprocesses. A detached/background/remote task that Herdr does not report as working is not independent evidence. Custom servers under an unregistered configuration directory are not automatically found: activate their plugin registration or configure [additional local endpoints](configuration.md#additional-local-endpoints). The monitor does not control remote hosts or follow other users' agents.

## Monitor lifecycle

While the plugin is enabled, Herdr starts the monitor automatically at server startup and on agent detection or status changes. Pane exit/closure and workspace creation/closure also trigger registration and refresh. These hooks use the same idempotent startup operation: an existing monitor is reused rather than duplicated.

In Herdr 0.9.3, `enable` updates the plugin registry without running startup hooks immediately. After re-enabling, the next matching event or server startup starts monitoring automatically. The [manual start command](../README.md#optional-manual-start) is optional; use it if you want an immediate launch without waiting for an event. Starting the monitor leaves Pause unchanged.

Disabling all registered installations releases the sleep-prevention request and stops the monitor. Another enabled installation keeps the shared monitor alive. For temporary stops, use Pause: it releases the request while continuing to observe agents.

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
| Fresh work on any monitored server, at least one registered installation freshly confirmed enabled, and Pause off | Request idle-sleep prevention even if the session list is incomplete |
| One server stops working but another still works | Keep the shared request |
| Last reported work ends | Release after the configured delay; default five seconds |
| New work arrives during release delay | Cancel release and keep the existing request |
| Observation is lost after known work | Retain an existing request for at most 30 seconds from its last valid positive evidence; repeated errors do not renew it |
| Unknown observation without an existing justified request | Do not acquire |
| Pause or loss of eligibility from disabling all installations | Withdraw this plugin's request without normal completion grace |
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
| Popup refresh | About once per second |

These are scheduling targets, not hard real-time guarantees. Request acquisition/release can still be in progress while policy changes. Polling cannot prevent sleep that starts before new work is observed.

When a monitor starts, including after an update, it checks whether the plugin is enabled in each registered Herdr configuration.
If the first check fails because the servers are unreachable, close the connection or time out, the monitor schedules one retry after a second.
It repeats only `plugin.list`, using the same list of up to eight server addresses in the same order.
The retry must fit within the first five seconds of the process. It does not cut short the original check or delay the next regular poll.
Neither another event nor waking the computer restarts this window.

There is no startup retry if Herdr reports the plugin disabled or absent, rejects the request or returns an invalid reply.
The monitor cannot request sleep prevention until at least one installation is confirmed enabled.

The monitor discards earlier observations when it receives a wake notification or detects an execution gap of **more than 10 seconds**.
It measures elapsed time since its last timer tick, including time asleep. A long process stall can also trigger this reset.
Before requesting sleep prevention again, it needs fresh replies to both `agent.list` (at least one working agent) and `plugin.list` (plugin enabled).
These replies can come from different servers.
A server known only through `additional_endpoints` can report work but cannot confirm that the plugin is enabled.
No cached work is loaded from disk.

On macOS the monitor relies on the gap check alone. A short sleep can go undetected.
If the gap is 10 seconds or less, the usual freshness and retention limits still apply.
For example, if you clear Pause before Herdr replies, the monitor can request sleep prevention using a still-fresh snapshot from before sleep.

If `herdr session list --json` fails, the monitor still checks known servers directly.
It does not wait for every configuration to return a list before protecting confirmed work.
Status shows `complete=false`: the observed working count is a lower bound, and without a confirmed working agent the work state is `unknown`.

The monitor normally exits after 30 seconds with no running servers once discovery/retirement establishes that state, or after 120 seconds without useful observation/discovery recovery. It also exits when all tracked installations lose eligibility. Pause keeps it alive while Herdr remains present, but failed enabled-state checks cannot keep an old request alive indefinitely.

Herdr does not supervise a crashed detached monitor. A later server startup or matching event starts it again; the optional `start` action requests an immediate launch. There is no finite automatic restart guarantee if no further event occurs. A frozen process differs from a terminated one: its resource can remain held until it resumes or terminates. See the [PowerDevil cleanup exception](compatibility.md#powerdevil-suppressed-request-cleanup).

## User interface and read-only consumers

The `show` action opens a compact Main popup with a plain-language work and sleep-prevention summary and one Pause/Resume control (or a deliberately selected Start when monitoring is unavailable). Settings and Diagnostics are separate popups: Settings contains immediate settings controls; the larger Diagnostics window wraps and scrolls technical records. Switching briefly replaces the old window rather than expanding it. `Esc` returns to Main from Settings or Diagnostics and closes from Main; `q` and Ctrl+C always close without reopening. Opening, closing, navigating and periodic snapshot refresh never start monitoring or change Pause. Only an explicit Start requests monitoring. Settings display acknowledged effective values, not predicted edits; manual TOML edits load automatically in the monitor's configuration checks.

A standalone `status --json` query also never starts monitoring, registers a session, reloads settings, or acquires/releases a request. It reads the existing monitor and returns unavailable/unknown when no compatible monitor answers. Public consumers poll; there is no watch stream, management API, HTTP endpoint, remote selector or command callback. An external program owns its own actions and must not treat uncertainty as permission to sleep. See [Status API](status-api.md).

## Automatic updates

Use the [ordinary update command](../README.md#update), or [rebuild a linked checkout](development.md#change-and-rebuild-a-linked-checkout). The mechanics below explain the guarantees and limits; they are not extra steps for the user.

### Installation and process switch

Herdr builds a GitHub replacement in a separate directory before publishing it. The preparation command stages the executable and starts a background update worker. The command returns when the worker is ready so Herdr can publish the update. This does not mean the monitor has switched to the new code.

The worker has 30 seconds to verify that the installed executable and Herdr's registered directory and revision match the prepared update. If the registry matches but the contents differ, the worker checks the file again after one second, or sooner if the path or metadata changes or the wait is about to expire. A missing file or a temporary Windows file lock can delay the check but does not extend the deadline.

If the plugin is disabled in the installation Herdr just updated, the files are installed successfully without switching the shared monitor to that version.
Other enabled installations keep using the running monitor.
If the installer had to stop it to replace files, the updater resumes the previous version for an enabled peer.
If no monitor was running, only an independent enabled installation can start one, using its own executable.

For a deferred update, the updater tells the running monitor which installation changed and sends the executable's checksum.
The monitor remembers the update even if that installation has not yet registered a server.
It checks the file against the checksum only after a new Herdr query confirms that the plugin is enabled in that installation.
If the updater restarts the same executable or restores it after a failed switch, it preserves pending updates.
A successful switch to different executable contents cancels earlier pending switches, not the server registrations.
Enabling one of those installations later does not undo the switch.
Enabling an unchanged copy in a different directory does not by itself switch the monitor.
If there is no running monitor, the next normal startup uses the installed files.

Long-lived monitors execute immutable, content-addressed copies under the application's [state directory](configuration.md#file-locations), rather than holding the installed executable or checkout working directory open. This lets Windows replace the installation. A popup still runs from the installation; update coordination can close it to release that file. In-place developer builds must close their Windows popup themselves.

The resident monitor checks for updates without waiting for a new Herdr event. It reads the executable when its path or file metadata changes. A same-size rewrite can leave the timestamps unchanged, so the monitor also rereads the file on the first check at least a minute after the last full read. It compares contents, not package versions. Identical contents do not restart it. Separate unchanged installations do not make it oscillate between them.

During an update, repeated requests with identical connection and session details share one pending registration on disk.
Different servers and configurations remain separate. The updater removes each registration only after a running monitor accepts it.

Each attempt processes at most 1,024 published registration files, including damaged files.
If there are more, the attempt reports an error and leaves unconfirmed registrations on disk.
The next attempt starts a new scan. If the same 1,024 files keep failing, a new server can remain unmonitored until the backlog is cleared.

During replacement, the old process releases its native resource before giving up shared-monitor ownership. The new process inherits registered/discovered sessions and effective Pause, including an unsaved live Pause, and loads settings from the same configuration file. It then obtains fresh observations rather than treating old work evidence as permission to acquire. Configuration files are not rewritten to transfer state; invalid startup settings still prevent acquisition.

On Linux, replacement and recovery preserve the previous monitor's desktop session, including an unset D-Bus session address.
The update can switch processes before the first Herdr server registers.
The new monitor still checks that first server against the original session bus.

If the monitor detects a missing Herdr executable before it stops, it cancels the switch and keeps running.
If the file disappears later, both the replacement and the previous monitor during recovery can still poll known servers through their sockets.
They report incomplete discovery until they can list sessions again at the original executable path.
New registrations still require the file.

This is not a zero-gap operation: this plugin's sleep request can briefly be absent and JSON status can temporarily be unavailable.

### Failure and compatibility

If publication fails, an already cache-resident monitor can remain on its previous code. If a compatible replacement fails to start after handover, the previous cached executable is restored with the captured state. This is runtime recovery, not rollback of Herdr's installed files. Failed executable contents are not retried indefinitely; a changed artifact or explicit installation retry can try again.

Automatic replacement rejects a candidate lacking the compatible update protocol before retiring the current owner, rather than silently losing state.

For an actual failure, use [update troubleshooting](troubleshooting.md#automatic-update), not manual PID killing or lock deletion. Native Windows/macOS update execution is subject to the [documented testing boundaries](compatibility.md#platforms).
