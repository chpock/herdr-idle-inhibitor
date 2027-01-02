# How it works

[Home](../README.md) · [Configuration](configuration.md) · [Compatibility](compatibility.md) · [Status API](status-api.md)

The [README](../README.md#everyday-use) covers popup controls and daily use. This guide explains how work observations become an idle-sleep request, the monitoring boundary, failures and ordinary process restarts.

## Monitoring scope

Each enabled Herdr configuration has its own background monitor. Its default and named sessions share one monitor, settings and Pause. Separate Herdr configurations have independent monitors, settings, Pause and native requests, even if they use the same plugin checkout.

The monitor uses `herdr session list --json` to find running default and named sessions.
It checks them again after a session restarts or the monitor updates.
For an unlisted custom socket, run [Start](../README.md#optional-manual-start) from that session after a monitor restart,
or wait for a matching event there. Opening the popup does not register the session.

Give each custom socket its own address. Do not set `HERDR_SOCKET_PATH` to another configuration's default or named session address, even while that session is stopped. Herdr can report the same server in both configurations, so both monitors may count its agents.

The plugin observes Herdr's reports, not CPU activity, terminal text or agent-specific subprocesses. A detached/background/remote task that Herdr does not report as working is not independent evidence. The monitor does not control remote hosts or follow other users' agents.

## Monitor lifecycle

While the plugin is enabled, Herdr starts its monitor at server startup and on agent detection or status changes. Pane exit/closure and workspace creation/closure also trigger registration and refresh. These hooks use the same idempotent startup operation: an existing monitor for this configuration is reused rather than duplicated.

Installing or enabling a plugin in a running session does not itself trigger a startup hook.
Use [Start](../README.md#optional-manual-start) for immediate monitoring instead of waiting for the next matching event.
Starting the monitor does not change saved Pause.

If the local connection reports that the monitor is unavailable, the launching command checks that Herdr has this installation enabled at the expected path.
A timeout waiting for a monitor reply does not authorize a second launch.
If the calling server is unreachable, it retries once after one second, then checks up to seven other discovered servers in parallel.
Replies are considered in discovery order. Only connection failures and timeouts permit this fallback.
A rejection, malformed reply, missing plugin, disabled plugin or different installation path cannot authorize startup.
During regular monitoring, a failed or malformed check can be retried against another server;
a valid reply showing removal or disablement is decisive.

When a monitor confirms that its plugin is disabled or removed, it attempts to release its sleep request and exits.
A connection failure is not confirmation of removal. Independent monitors in other configurations are unaffected.
For a temporary stop, Pause withdraws the request while continuing to observe sessions.

## What counts as work

Only the literal Herdr agent status `working` counts. `blocked`, `idle` and `done` do not justify a request.
Unknown status values, failed reads and inaccessible servers do not establish either work or an empty list.
Repeated entries for the same terminal on one server count once if their statuses agree.
Conflicting statuses invalidate that server's entire snapshot.

An endpoint leaves the tracked set after 30 seconds of sustained absence:
discovery must be current, the endpoint must be missing from the list, and the connection must report it absent.
Other errors reset that timer. Tracking a server does not by itself keep a sleep request active.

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
| Agent snapshots | Every two seconds after success, plus coalesced event-triggered refreshes; after failures retry after one, two, then five seconds |
| Server discovery and plugin enabled-state checks | Every five seconds |
| Installed-executable update checks | Every five seconds for linked builds or a confirmed GitHub installation awaiting activation; recheck contents once a minute even when metadata matches |
| Configuration metadata checks | Every two seconds; read/parse only when changed; recreate a missing file |
| Agent observation freshness | Six seconds; explicit read failure marks uncertainty immediately |
| Discovery/enabled-state freshness | Ten seconds |
| Normal release delay | Five seconds by default; configurable 0–60 seconds |
| Existing-request observation/enabled-state retention | At most 30 seconds from the relevant last successful evidence |
| Popup refresh | About once per second; faster while waiting for the first Herdr observation |

These are scheduling targets, not hard real-time guarantees. Request acquisition/release can still be in progress while policy changes. Polling cannot prevent sleep that starts before new work is observed.
The monitor runs up to eight agent reads concurrently. It can track more servers, but slow replies may delay later reads.
It also checks at most eight servers per round to verify that the plugin is enabled.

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
On Main and Settings, Tab / Shift-Tab or Up / Down move the selection. Enter or Space activates a Main action.
In Settings, use Left / Right or click an arrow to change a value.
The controls need at least 50 columns and 10 rows inside the popup. Below that, only `Esc`, `q` and Ctrl+C work.

The popup displays acknowledged values from the monitor, not predicted edits or generic success messages.
If the popup loses a reply and cannot verify the requested value, a **not confirmed** warning identifies the change.
Check the displayed state or setting before trying again.
If the monitor reported an unsaved Pause before disconnecting, the popup retains that warning.
The current Pause state remains unknown until the monitor answers again.
The selected Linux method and the actual system request are separate facts.
Diagnostics opens on **Overview**. Use Left / Right, Shift-Tab / Tab or a click to switch tabs without reopening the popup.
**Working agents** lists only confirmed working agents, even during Pause.
The tab shows the observed count, `3+` for at least three agents when monitoring is incomplete, or `?` when activity is unknown.
In narrow windows the tab names shorten to **Working** and **Servers**.
The current session comes first, followed by other sessions by name.
If there is no useful terminal title, look for the agent type and directory name instead.
Selection follows the same terminal when other agents start or stop. If it finishes, the next remaining agent is selected,
or the previous one if there is no next agent.

The popup looks up workspace and tab names once per visited session while **Working agents** is open.
Leave and reopen the tab to refresh renamed workspaces or retry unavailable labels.
This lookup does not affect sleep prevention. Missing or stale observations do not count as confirmed work.
When the list is incomplete, the cards may not cover all working agents.

**Details** shows technical issues, the settings path and notes. **Herdr servers** shows one server at a time.
Use Up / Down or click the arrows to choose among multiple agents, issues or servers.
Agent selection stops at the first and last agents instead of wrapping around.
On **Herdr servers**, selection follows the server address across list changes. If it disappears, the first remaining server is selected.
No window scrolls. Compact layouts summarize information; long paths retain both ends around an ellipsis.

A standalone `status --json` query also never starts monitoring, registers a session, reloads settings, or acquires/releases a request. It reads the existing monitor and returns unavailable/unknown when no compatible monitor answers. Public consumers poll; there is no watch stream, management API, HTTP endpoint, remote selector or command callback. An external program owns its own actions and must not treat uncertainty as permission to sleep. See [Status API](status-api.md).

## Automatic updates

Use the [ordinary update command](../README.md#update), or [rebuild a linked checkout](development.md#change-and-rebuild-a-linked-checkout). The mechanics below explain the restart and its failure boundary; they are not extra steps for the user.

### Installation and process restart

The plugin does not fetch new versions. It detects an installation change made by Herdr or a rebuild of a linked executable.
For a GitHub installation, a helper started during the build waits up to 30 seconds for Herdr to register the prepared revision
and for the installed executable to match the build's SHA-256 digest.
It notifies the current monitor of the verified directory and digest. This does not start a monitor or authorize a disabled installation.
A changed file alone is enough to trigger checks for a linked checkout, but not for a GitHub installation.

Before retiring, the monitor checks that the installed executable and its private copy run with `--version` and match the expected digest.
It rechecks the enabled installation and the server that will run `start`.
If these checks fail, the existing monitor does not stop for the update.

After the checks pass, the monitor waits for its native release attempt to finish, then gives up its monitor lock.
It asks Herdr to invoke the installed plugin's `start` action once. Herdr supplies the endpoint and launch environment.
The retiring monitor waits up to ten seconds after dispatch for a monitor running the expected build from the expected directory,
with the calling server registered and a current agent snapshot from that server.
An acknowledgment alone does not establish readiness. A lost reply can still be followed by a successful readiness check.

The new process rediscovers sessions, reads `paused` from `config.toml` and evaluates fresh observations.
An unsaved Pause is lost. No server list or activity snapshot is saved for the next monitor.

Sleep prevention can lapse between the two requests. If startup or readiness fails after the old monitor releases ownership, it logs the failure and exits. It does not relaunch the previous monitor, restore a previous executable or roll back Herdr's installed files. Correct or reinstall the executable, then use the `start` action to retry:

```sh
herdr plugin action invoke start --plugin herdr-idle-inhibitor
```

An unchanged installed executable digest does not require a process restart. Linked checkouts use the same per-configuration restart path when their installed executable changes. For the Windows installed-executable file-lock caveat, follow the linked-build instructions in [Development](development.md#change-and-rebuild-a-linked-checkout).
