# Compatibility and limitations

[Home](../README.md) · [Advanced installation](advanced-installation.md) · [Troubleshooting](troubleshooting.md)

## Herdr and deployment scope

Herdr **0.9.3** is the minimum for installation and linking. At runtime the monitor checks the JSON responses it uses, not the Herdr release number or the private binary protocol version. New JSON fields are ignored.

| Operation | Required data |
| --- | --- |
| `herdr session list --json` | Session name, running state and local socket path |
| `plugin.list` | Plugin ID, enabled state and installation directory |
| `agent.list` | Terminal ID and agent status |

**Diagnostics → Working agents** uses optional agent type, terminal title, working directory and workspace/tab identifiers from `agent.list`.
Only the popup requests `session.snapshot` for workspace and tab names.
It shows the name as Herdr provides it and uses the number only when no usable name is available.
Missing display fields or an unavailable snapshot do not prevent monitoring.

The plugin also checks that `plugin_root` is an absolute path.
For a GitHub update, the installer additionally checks `source.resolved_commit` and, when reinstalling the same revision in place,
uses `source.installed_unix_ms` to distinguish a new installation from an existing one.
See [update checks](behavior.md#installation-and-process-restart).
The monitor checks the request ID and result type on socket replies. A failed call or an invalid reply cannot establish an empty list. A new agent status counts as unknown until the plugin understands its meaning. See [Missing or unknown work](troubleshooting.md#missing-or-unknown-work).

After the first successful agent list, the monitor requests `ping` separately to display the version on **Herdr servers**.
An unavailable version appears as **Unknown**.
The monitor checks again after an agent list failure and recovery or after waking.
Monitoring and sleep prevention do not wait for the version.

Run as the current user on the native host, with one active OS desktop session and any number of registered local Herdr servers in one configuration. Each Herdr configuration has an independent monitor and state. Remote-host control, WSL-to-Windows/container-to-host power bridges, other users' agents, and concurrent mixed-desktop/multi-seat sessions are outside this deployment scope.

## Platforms

| Platform | Architecture/profile | Native request |
| --- | --- | --- |
| Linux GNU | x86_64; Hyprland with Hypridle **0.1.8** | logind `idle / block`; optional [display/lock tuning](hypridle-setup.md) |
| Linux GNU | x86_64; GNOME session **51.0** | SessionManager suspend flag `4`, without idle/display flag `8` |
| Linux GNU | x86_64; PowerDevil **6.7.5** | PolicyAgent `InterruptSession = 1`, without screen policy |
| macOS | Apple Silicon / Intel; deployment target **13.0** | IOKit `PreventUserIdleSystemSleep` |
| Windows | x86_64 MSVC; Windows **10+** | `PowerRequestSystemRequired`, without Display/Away Mode |

Linux checks the selected desktop program's version and rejects unqualified profiles; manually selecting it does not bypass the guard. GNOME behavior is version-sensitive: the GNOME 51 suspend-only path uses weak logind forwarding and skips inhibitors for explicit sleep, unlike some older implementations. Distribution patches and settings still matter.

Linux support starts at kernel **5.4**.
The Linux bundle targets **glibc 2.39** or newer.
CI checks the symbol versions referenced by the executable, since the build machine uses a newer glibc.
There are no Linux/Windows arm64 artifacts. Both macOS architectures are native binaries, not a universal archive.

Local workstation checks were performed on Linux.
[Hosted checks](https://github.com/chpock/herdr-idle-inhibitor/actions/workflows/ci.yml) use Ubuntu 26.04, Windows Server 2025, macOS 26 on Intel and macOS 27 on Apple Silicon.
macOS 13 and Windows 10 are runtime targets, not those hosted execution environments.
The [Herdr compatibility check](development.md#compatibility-with-released-herdr) separately installs the plugin in a real headless Herdr,
checks automatic startup and agent changes across two sessions, then disables and re-enables the plugin.
The [restart tests](development.md#run-checks-safely) use real monitors with simulated Herdr responses on all four targets.
Neither check certifies an end-to-end update with an installed Herdr, physical sleep, display locking, lid behavior, hardware resume or OS security prompts.
GNOME/KDE checks use isolated D-Bus interfaces rather than physical desktops.
Please report platform failures as [issues](https://github.com/chpock/herdr-idle-inhibitor/issues).

Separate native probes exercise a power request and notification registration on Windows and a power assertion on macOS. They do not simulate sleep or verify delivery of wake events.

Popup navigation between Main, Settings and Diagnostics has been exercised with the real Herdr client on Linux,
including keyboard input, pointer clicks, tab switching, resizing and return focus.
The interactive windows have not been exercised natively on Windows or macOS.
Neither cross-compilation nor the hosted headless Herdr and power-API checks establish that behavior.

## What a native request means

The plugin requests only automatic idle-sleep prevention. It does not explicitly request that the display stay on, intercept lid/manual sleep, emit input, force suspend when work ends, alter a power plan or install a privileged service. Hypridle can also delay display-off/locking in response to an idle inhibitor; [optional listener tuning](troubleshooting.md#linux-screen-does-not-turn-off) separates those actions without blocking use of the plugin.

`resource_owned` and `request_state = accepted` are not an unconditional awake guarantee. The OS can honor safety policy, user actions or independent power settings. Unknown/setup/error/suppressed states are visible rather than hidden by a stronger fallback.

## KDE activation and suppression

PowerDevil has an approximately **five-second activation delay**. The plugin owns a cookie before the desktop reports it active and shows `pending` during that interval; it does not bridge the delay with a stronger request.

If you suppress the application in KDE, the plugin reports `suppressed` and keeps the existing cookie state. It does not repeatedly reacquire or change identity to defeat your choice. Later allowance can restore the request while the monitor is alive.

PowerDevil remembers your choice by application and request text.
For `$HOME/.config/herdr`, the text is `Herdr agents are working`.
Other configurations append a stable label, for example `Herdr agents are working (a91c42e70b35)`.
The label uses the first 12 hexadecimal digits of the identifier derived from the resolved plugin settings directory.
It does not show the path. Moving the directory changes the label.

This rule affects only the text in KDE. Herdr still uses `XDG_CONFIG_HOME` to locate settings.
Two monitors on the same desktop can run with different `XDG_CONFIG_HOME` values.
If each used its own value to decide which request to leave unlabelled, KDE could apply your choice to both configurations.
Default and named sessions of the same configuration share one request.

### PowerDevil suppressed-request cleanup

PowerDevil **6.7.5** can lose the owner association of a user-suppressed request while retaining its cookie:

1. The plugin holds an active request.
2. You suppress it in KDE.
3. The monitor dies or its connection closes while it is suppressed.
4. You later allow that application/reason again.
5. PowerDevil can reactivate an orphaned request although its monitor no longer exists.

Normal graceful explicit release is different and is still attempted. Closing a connection cannot repair owner tracking already discarded by PowerDevil. An orphan may require desktop-side cleanup by the user; this plugin does not release other applications' requests or restart PowerDevil. This specific exception is not a blanket failure of all process-exit cleanup.

[PowerDevil's retained-cookie release/owner mapping](https://invent.kde.org/plasma/powerdevil/-/blob/5627bacf05394a737f1dd50295b187748150ffb1/daemon/powerdevilpolicyagent.cpp#L733-758) and [owner-disappearance handling](https://invent.kde.org/plasma/powerdevil/-/blob/5627bacf05394a737f1dd50295b187748150ffb1/daemon/powerdevilpolicyagent.cpp#L516-526) describe this limitation. The status identifier `kde_powerdevil_suppressed_owner_cleanup` is a conditional caveat, not detection of an orphan.

## Windows Modern Standby on battery

On Modern Standby hardware running on battery, Windows can terminate ordinary system/execution power requests **five minutes after the system sleep timeout expires**. This is not five minutes after an agent starts and is not the Battery Saver toggle. The plugin may therefore fail to prevent idle sleep in that combination.

Independent Windows policy can also ignore application system-required requests. The application respects it: no power-plan rewrite, synthetic activity, special helper, Away Mode or model-specific workaround is used. Locking the display does not itself cause the plugin to clear or recreate the request.

Microsoft documents the conditions in [PowerSetRequest](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-powersetrequest) and [Modern Standby preparation](https://learn.microsoft.com/en-us/windows-hardware/design/device-experiences/prepare-software-for-modern-standby). The status identifier `windows_modern_standby_battery` does not detect the current hardware or power source.

## Crash, freeze and recovery

Native resources normally disappear after their owner terminates, subject to the precise PowerDevil exception above. A frozen/stopped process is not a dead process and can keep a request; application deadlines cannot execute while it is stopped.

Herdr does not supervise a crashed detached monitor. A later server startup or matching agent/lifecycle event starts the monitor for that configuration again; the optional `start` action requests an immediate launch. There is no finite automatic restart guarantee without another event.

After a restart or a detected wake, the monitor needs fresh responses from Herdr. It does not restore work from disk.
On macOS the monitor does not subscribe to sleep or wake notifications.
It detects a gap only if more than 10 seconds have elapsed since its last timer tick, including time asleep.
For gaps of 10 seconds or less, the [usual freshness and retention limits](behavior.md#timing-and-recovery) apply.

## Distribution and OS security

Prebuilt bundles are unsigned; macOS archives are also unnotarized. Gatekeeper/quarantine or Windows SmartScreen may prevent execution. Approve an individual application only when you trust its origin; do not disable system-wide protections. CI archive execution is not a clean-machine approval or installation guarantee.

A SHA-256 companion checks archive integrity but is not a signature. CI artifacts have limited retention and are not automatically promoted to published releases. Ordinary [GitHub installation](../README.md#get-started) builds from source. To build your own checkout instead, see the [development toolchain](development.md#toolchain).
