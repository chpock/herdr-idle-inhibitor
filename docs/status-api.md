# Public status API, version 1

[Home](../README.md) · [How it works](behavior.md) · [JSON Schema](../schemas/status-v1.json)

This is the implemented, read-only JSON interface for external consumers. Native request acknowledgment is not a physical sleep guarantee; see [Compatibility](compatibility.md). Herdr does not add the executable to PATH: use [your installation's executable path](#finding-the-executable). This command is for scripts and diagnostics; ordinary status/settings use the [popup](../README.md#2-open-status-and-settings).

## Command and side effects

```text
herdr-idle-inhibitor status --json
```

A syntactically valid invocation writes one UTF-8 JSON object followed by one newline and exits. No banners, progress output, ANSI sequences, streaming, or additional stdout lines. A caller gets a snapshot, not a transaction that freezes Herdr or the OS.

The query reads only the [selected monitor](#finding-the-executable). It never searches other configurations.
It does not create files or directories, start a monitor, register a session, query Herdr or change a sleep request.
An in-memory diagnostic read counter may advance.
The two-second timeout covers communication with the monitor, not path resolution or writing to stdout.

There is no public `watch`, outbound command hook, HTTP endpoint, or remote address option. Internal local IPC can evolve independently as long as this public projection remains compatible.

## Tab bar indicator

`status --indicator` is a display command for [Herdr's tab bar](../README.md#optional-tab-bar-indicator), not JSON.
Use one output mode at a time. On Windows with the default state directory, use this block in Herdr's `config.toml`:

```toml
[ui]
tab_bar_right = [
  { type = "command", command = '""%LOCALAPPDATA%\herdr\bin\herdr-idle-inhibitor.exe" status --indicator"', interval_seconds = 5, timeout_seconds = 3 },
]
```

If you already have `ui.tab_bar_right`, append just the command entry. Run `herdr server reload-config`.
With `XDG_STATE_HOME` set, use the executable under `herdr/bin` in that directory instead.
Quote paths containing spaces for the shell that Herdr uses (`/bin/sh` or `cmd.exe`).

Each poll uses `HERDR_SOCKET_PATH` to ask that server for the enabled plugin via `plugin.list`.
The installed version reads the monitor once and checks that it tracks that same server instance.
The command never starts monitoring, queries agents or changes settings.
Default and named sessions share the configuration's status. For custom socket paths, the shell environment must select the right configuration.

The label uses the popup's `ON`, `OFF`, `PAUSED`, `PENDING`, `DECLINED`, `FAILED`, `HELD` or `UNKNOWN` state.
An extra warning such as an unsaved pause adds `!`.
If a poll fails, the command prints `☕ UNKNOWN` and exits successfully instead of repeating the previous result.
Herdr can hide the segment if it cannot start the command or stops it before it prints a result.

When a monitor starts, it installs the shared command if missing or updates an older launcher revision.
Ordinary plugin upgrades don't require changing the tab entry. Disabling or removing one installation does not remove the command.
After removing the last installation you can delete the shared executable yourself.
To repair a damaged copy, first verify that the file belongs to this plugin, move it aside and restart the monitor.
Check [the monitor log](troubleshooting.md) if installation fails. Monitoring does not depend on the indicator.

## Finding the executable

Herdr's action command launches asynchronously and does **not** return the plugin's JSON stdout or exit code.
Call the executable directly. The caller's normal Herdr configuration selection must match the installation being queried; the command does not need a plugin-invocation environment.

The lookup uses `HERDR_PLUGIN_CONFIG_DIR` if set. Otherwise it looks under `herdr/plugins/config/herdr-idle-inhibitor`
in `XDG_CONFIG_HOME`, falling back to `~/.config` on Unix or the roaming application data directory on Windows.
`HERDR_CONFIG_PATH` alone selects a Herdr settings file, not a different monitor.
To query a specific installation, set `HERDR_PLUGIN_CONFIG_DIR` to its absolute plugin settings directory, not to the executable directory.

For GitHub installations, linked bundles and source checkouts, find the registered directory with:

```sh
herdr plugin list --plugin herdr-idle-inhibitor --json
```

Read `plugin_root` from the matching entry in `result.plugins`.
Use the same Herdr configuration selection as the installation. `herdr plugin config-dir` can create the plugin config directory, so do not use it from a read-only status check.
Look up the path again after an update: Herdr can register a different directory even when the version number stays the same.

### Linux and macOS

Replace the example directory with the value of `plugin_root`:

```sh
plugin_root='/path/to/installation'
"$plugin_root/target/release/herdr-idle-inhibitor" status --json
```

### Windows

In PowerShell, use the Windows path from `plugin_root`:

```powershell
$pluginRoot = 'C:\path\to\installation'
& "$pluginRoot\target\release\herdr-idle-inhibitor.exe" status --json
```

Exit **3** (`monitor_unavailable`) confirms that no monitor answered. Use it when checking that a disabled monitor has stopped, but never treat it as proof that no agents are working or that all OS sleep requests are gone. Full [exit-code semantics](#exit-codes-and-compatibility) are below.

## Result shape

All top-level fields listed below are required, including explicit `null` values when unavailable. Field order is not significant. Unknown additive fields must be ignored by consumers.

| Field | Type | Meaning |
| --- | --- | --- |
| `schema_version` | integer, exactly `1` | Public projection version, independent of app version and Herdr's binary wire version. |
| `available` | boolean | A live compatible monitor answered this query. It does not mean observation is complete or inhibition is effective. |
| `error` | issue or null | Query-level failure only. A live backend/observation problem belongs in diagnostics and does not make the query unavailable. |
| `monitor` | object or null | Instance identity and evaluation metadata. |
| `control` | object or null | Current Pause state for the selected Herdr configuration and whether it was saved. |
| `observation` | object | Work and confidence; remains present with unknown/null values when unavailable. |
| `inhibition` | object | Desired policy and separately reported native facts. |
| `diagnostics` | object or null | Non-sensitive issues, static known limitations, and per-instance counters. |

An **issue** is `{ "code": "stable_machine_code", "message": "Human-readable explanation" }`. Codes are extensible; consumers must not parse the message for policy. Public issues exclude arbitrary upstream payloads, paths, agent text and terminal escape sequences.

### Monitor and controls

`monitor` contains:

- `instance_id`: random identifier generated at owner startup; never reused deliberately and not a credential.
- `pid`: diagnostic integer, not an ownership proof or permission to kill that process.
- `app_version`: executable version string.
- `uptime_ms`: nonnegative elapsed time since this monitor started.
- `snapshot_seq`: local controller evaluation sequence. It resets with the instance; it is not a Herdr event cursor or persistent revision.
- `evaluated_at_unix_ms`: wall-clock correlation time of that evaluation. Clock adjustments can move it backward; it is not used for freshness decisions.

`control` contains `paused: boolean` and `pause_persisted: boolean` for the selected Herdr configuration. `pause_persisted = false` reports a live Pause that could not be saved; a restart restores the last successfully saved setting. Pause never means agents stopped working.

### Observation

| Field | Type | Meaning |
| --- | --- | --- |
| `scope` | string | `registered_local_herdr_roots_and_endpoints` identifies the local sessions of the selected Herdr configuration. It excludes other users, remote hosts and custom sockets that Herdr cannot list and that have not registered. |
| `work` | `working`, `none`, or `unknown` | Defined below; never infer it from inhibitor ownership. |
| `complete` | boolean | Discovery within the selected Herdr configuration is current/successful, all relevant running endpoints have current valid snapshots, and no unclassified/unknown agent status remains. Completeness is relative to the declared scope. |
| `working_agents_observed` | nonnegative integer or null | Deduplicated fresh `working` terminals. With incomplete observation it is a lower bound, not an exact machine-wide total. Null when the monitor is unavailable. |
| `servers_tracked` | nonnegative integer or null | All endpoints still under observation, including unreachable ones. Not a count of proven live processes. |
| `servers_current` | nonnegative integer or null | Endpoints with current successful snapshots. |
| `servers_unknown` | nonnegative integer or null | Tracked endpoints without a current successful snapshot. A listed but unresponsive server can remain here indefinitely. |
| `unknown_agents_observed` | nonnegative integer or null | Unknown/unrecognized status values within otherwise valid current snapshots. It does not guess the number of agents on an inaccessible server. |
| `oldest_snapshot_age_ms` | nonnegative integer or null | Age of the oldest retained successful snapshot among relevant endpoints, including a stale one. Null if none exists. Uses suspend-aware elapsed time, not wall time. |

Work rules:

1. At least one fresh, deduplicated `working` observation -> `working`, even if another endpoint is unknown.
2. Zero working observations **and** complete observation -> `none`.
3. Otherwise -> `unknown`.

A complete empty set can establish `none` while the monitor is waiting to exit.
Before successful session discovery, or if discovery fails or goes stale, observation is incomplete.
Without fresh evidence of work, the result is then `unknown`.
A retained native request during an error does not make work `working`.

### Inhibition

| Field | Type | Meaning |
| --- | --- | --- |
| `desired` | boolean or null | Last evaluated policy intent. It can be true while acquisition/setup fails, or false while native release is still completing. Null without a monitor. |
| `reason` | string | One of `working`, `release_grace`, `observation_grace`, `no_work`, `paused`, `ineligible`, `shutdown`, `unknown`, `unavailable`. |
| `backend` | string or null | `hypridle-logind`, `gnome-session`, `kde-powerdevil`, `macos-iokit`, `windows-power-request`; null before selection/unavailable. |
| `resource_owned` | boolean or null | The monitor knows it owns its local native resource. True is not a claim that the OS must continue honoring the request. Null when ownership cannot be determined or no monitor answered. |
| `request_state` | string | `none`, `pending`, `accepted`, `releasing`, `suppressed`, `failed`, or `unknown`. |
| `release_in_ms` | nonnegative integer or null | Remaining normal release grace, only while that deadline applies. |
| `retention_remaining_ms` | nonnegative integer or null | Remaining bounded observation-loss retention, only while it applies. |
| `last_error` | issue or null | Current native/setup/profile problem, not an old failure retained after successful recovery. |

`accepted` means the most recent relevant native acknowledgment supports the request. For KDE it additionally requires matching active-policy observation rather than merely obtaining a cookie. For Windows it does not establish that a hardware/power-policy exception will not terminate the request. No `effective = true` or `protected = true` guarantee is exposed.

Examples of valid distinctions:

- Fresh work + Pause: work `working`, desired false, resource false after cleanup.
- Fresh work + native denial: work `working`, desired true, resource false, request failed.
- KDE activation timer: desired true, resource true, request pending.
- Lost server after work: work unknown, resource may remain true for bounded observation grace.
- Confirmed idle during normal grace: work none, desired true until the release deadline.

### Diagnostics

`diagnostics` contains:

- `issues`: an array of issues, for example `discovery_failed`, `snapshot_stale`, `invalid_config`, `unsupported_profile`, `backend_unavailable`, `desktop_suppressed`, `pause_not_persisted`.
- `known_limitations`: an array of static conditional identifiers. Windows includes `windows_modern_standby_battery`; the selected KDE adapter includes `kde_powerdevil_suppressed_owner_cleanup`. These describe [platform limitations](compatibility.md), **not** detection of the current power source, hardware model or an orphaned request. Other adapters currently use an empty list; consumers allow unknown additive identifiers.
- `counters`: nonnegative per-instance integers for `status_reads`, `discovery_attempts`, `discovery_failures`, `snapshot_initial`, `snapshot_poll`, `snapshot_hook`, `snapshot_resume`, `snapshot_valid`, `snapshot_failed`, `old_results_ignored`, `hints_received`, `hints_coalesced`, `native_acquires`, `native_releases`, `native_failures`, `backend_losses`. Additions are allowed; counters reset with `instance_id`.

`agent_list_*` and `plugin_list_*` issues distinguish a rejected request (`rejected`), a malformed or mismatched reply (`invalid`), and a missing reply (`unavailable` or `timeout`). `snapshot_stale` still summarizes missing observations. A failed version lookup does not add an issue or count as a failed observation. See [troubleshooting](troubleshooting.md#missing-or-unknown-work).

- `snapshot_initial`, `snapshot_poll`, `snapshot_hook` and `snapshot_resume` count launched reads by origin.
  `snapshot_valid` counts snapshots accepted for the current server generation; `snapshot_failed` counts read or validation failures.
  `old_results_ignored` counts results discarded after the monitored state changed.
- `hints_coalesced` counts servers already busy or queued for a hook refresh when a hint arrives.
  One hint can increment it several times. A busy server gets an immediate follow-up read.
- `native_acquires` counts successful acquisitions (including a pending KDE cookie), `native_releases` counts relinquished resources,
  and `native_failures` counts failed adapter operations, not policy decisions against acquisition.
  The final counters cannot prove cleanup after a process exits.

A read may age the returned observation view but cannot use that read as a trigger for Herdr I/O or a policy action. `snapshot_seq`/evaluation metadata and native facts refer to the monitor's last evaluation; diagnostic query counts can advance independently. Scheduled timers, not public readers, perform deadline transitions.

## Illustrative successful response

Example of a successful response with current work and a native request:

```json
{
  "schema_version": 1,
  "available": true,
  "error": null,
  "monitor": {
    "instance_id": "example-instance-1",
    "pid": 12345,
    "app_version": "0.1.0",
    "uptime_ms": 40000,
    "snapshot_seq": 17,
    "evaluated_at_unix_ms": 1800000000000
  },
  "control": {"paused": false, "pause_persisted": true},
  "observation": {
    "scope": "registered_local_herdr_roots_and_endpoints",
    "work": "working",
    "complete": true,
    "working_agents_observed": 3,
    "servers_tracked": 2,
    "servers_current": 2,
    "servers_unknown": 0,
    "unknown_agents_observed": 0,
    "oldest_snapshot_age_ms": 500
  },
  "inhibition": {
    "desired": true,
    "reason": "working",
    "backend": "macos-iokit",
    "resource_owned": true,
    "request_state": "accepted",
    "release_in_ms": null,
    "retention_remaining_ms": null,
    "last_error": null
  },
  "diagnostics": {
    "issues": [],
    "known_limitations": [],
    "counters": {
      "status_reads": 4,
      "discovery_attempts": 8,
      "discovery_failures": 0,
      "snapshot_initial": 2,
      "snapshot_poll": 18,
      "snapshot_hook": 1,
      "snapshot_resume": 0,
      "snapshot_valid": 21,
      "snapshot_failed": 0,
      "old_results_ignored": 0,
      "hints_received": 2,
      "hints_coalesced": 1,
      "native_acquires": 1,
      "native_releases": 0,
      "native_failures": 0,
      "backend_losses": 0
    }
  }
}
```

## Unavailable response

An unavailable response has `available = false`, a query-level issue, and `monitor/control/diagnostics = null`. Observation/inhibition objects remain present with:

- observation: the declared scope, `work = "unknown"`, `complete = false`, all numeric/count/age fields null;
- inhibition: `desired/resource_owned/backend = null`, reason `unavailable`, request state `unknown`, both deadlines and native `last_error` null.

Never synthesize a stopped monitor as zero working agents or a successfully released native request. The OS may still have another application's inhibitor, and the query has no authority over it.

## Exit codes and compatibility

| Exit | Meaning |
| --- | --- |
| `0` | A compatible monitor answered with a valid projection, including paused/partial/unknown/backend-error states. Check fields. |
| `1` | Output/internal command failure, such as an unwritable stdout; do not expect complete JSON if it could not be written. |
| `2` | CLI usage error. Standard help/usage may be stderr-only; malformed invocations are not successful machine queries. |
| `3` | No available monitor / connection closed without returning response payload. JSON error code `monitor_unavailable`. |
| `4` | Query deadline expired. JSON error code `query_timeout`. |
| `5` | Permission, framing, protocol-version, or other query I/O failure. JSON code identifies `permission_denied`, `protocol_error`, `incompatible_monitor`, or `query_io_error`. |

An empty reply is unavailable; a partial/malformed/oversized reply is a protocol failure. Neither is a successful empty observation. Stable field meaning, type, nullability and the three work values cannot change within schema v1. Additive fields/counters/issue codes are allowed; consumers ignore additions and conservatively reject unknown incompatible versions. A breaking change requires a new schema version, not merely a changed app version.

The [JSON Schema](../schemas/status-v1.json) describes the v1 output. Validate the envelope and inspect work, observation, controls and native facts independently; do not reduce every unavailable/unknown/paused/failed state to the same `false` result.
