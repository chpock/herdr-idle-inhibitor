# Development

[Home](../README.md) · [How it works](behavior.md) · [Advanced installation](advanced-installation.md)

Use this guide to build, modify or test your own version. Ordinary users do not need a checkout or these commands: Herdr builds the GitHub installation itself, as described in the [README](../README.md#get-started).

## Toolchain

- Rust/Cargo **1.101.0**, the version used in CI. `rust-toolchain.toml` selects this version and includes rustfmt and Clippy when using rustup.
  `Cargo.toml` declares Rust 1.99 as the package minimum; the pinned toolchain is what the documented builds use.
- Git to obtain the repository.
- Native linker/build tools: a C toolchain on Linux, Apple's command-line tools on macOS, or the Windows MSVC toolchain.
- Herdr **0.9.3 or later** with a [compatible API and supported desktop/OS](compatibility.md) to run the plugin through Herdr.
- Python **3.13** for packaging scripts and their tests; Python is not a runtime dependency of the plugin.
- Linux backend tests also need `dbus-daemon` for their isolated buses. Bubblewrap is useful for running process tests without access to an already-running monitor.

Build natively for your host. CI covers Linux x86_64 GNU, macOS arm64/x86_64 and Windows x86_64 MSVC. For the macOS 13 deployment target used in CI, set `MACOSX_DEPLOYMENT_TARGET=13.0` before building; a default local build need not match that target. See [Compatibility](compatibility.md) for binary baselines and testing boundaries.

## Get source and build

```sh
git clone https://github.com/chpock/herdr-idle-inhibitor.git
cd herdr-idle-inhibitor
cargo build --release --locked --target-dir target
```

The executable is `target/release/herdr-idle-inhibitor`, or `target/release/herdr-idle-inhibitor.exe` on Windows. A successful Cargo build alone does not register or activate it in Herdr.

Do not use `cargo install` as a plugin installation method: Herdr needs the repository's manifest and directory layout, not just an executable on PATH.

## Connect your checkout to Herdr

After completing the build above, link the repository root (the directory containing `herdr-plugin.toml`) using its absolute path:

```sh
herdr plugin link /absolute/path/to/herdr-idle-inhibitor --enabled
```

On Windows, quote the absolute path, for example `"C:\Users\you\src\herdr-idle-inhibitor"`.

`plugin link` only registers this checkout; it does not run a build. Herdr will use the binary produced by the build command above: `target/release/herdr-idle-inhibitor` (`target/release/herdr-idle-inhibitor.exe` on Windows).

If the same plugin ID is currently GitHub-installed, [disable and uninstall that installation](../README.md#disable-re-enable-or-remove) first. Do this only in the Herdr configuration being changed; separate configurations own separate monitor and settings state. If replacing another linked checkout, use the [linked installation instructions](advanced-installation.md#linked-installation-maintenance).

Keep the linked checkout at that path while registered.
Monitoring starts automatically at server startup or on a [matching Herdr event](behavior.md#monitor-lifecycle).
Use [Start](../README.md#optional-manual-start) for immediate monitoring.
Check the result [in the popup](../README.md#3-check-it-while-an-agent-works).
If Hypridle also delays locking, see [Linux display troubleshooting](troubleshooting.md#linux-screen-does-not-turn-off).

## Change and rebuild a linked checkout

Edit source, then rebuild the artifact referenced by the manifest:

```sh
cargo build --release --locked --target-dir target
```

`cargo build` without `--release` updates only the debug executable.
The monitor detects changes to the linked release executable even when the package version stays the same.
Every enabled configuration linked to that checkout can pick up the rebuild.
Use a separate checkout or target directory for experiments that should not affect those monitors.

On Windows, close every plugin popup running from this checkout before rebuilding its `.exe` in place, including popups opened from another Herdr configuration.
The monitor runs from a private copy, but a popup can hold the installed executable open.
Herdr builds GitHub installations in a separate directory.

An unchanged installed executable digest does not need a restart. See [automatic-update behavior](behavior.md#automatic-updates) and [update troubleshooting](troubleshooting.md#automatic-update).

## Tab bar launcher compatibility

The copy in Herdr's `bin` directory can outlive the installation that created it.
It resolves the enabled plugin through `plugin.list` on every poll and runs the installed executable with `_indicator`.
Keep that command, its single UTF-8 output line and the `target/release` layout compatible across plugin versions.
The installed executable, not the shared copy, speaks the monitor's private protocol.

Increase `LAUNCHER_REVISION` only for changes that must reach existing launchers, such as a change in how Herdr supplies the socket.
Do not increase it just because the plugin version, popup or monitor changes.
Test with independent configurations sharing one state directory, including an older monitor starting after a newer one.

## Run checks safely

These are the normal source checks:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
python -m unittest discover -s scripts -p "test_*.py" -v
```

**Keep process tests separate from live installations.** The CLI test sets a temporary `HERDR_PLUGIN_CONFIG_DIR` and expects no existing monitor for that configuration.
On Unix, configuration-specific sockets and locks still live under the user's shared `/tmp` directory tree.
Changing `TMPDIR` alone does not move them. For extra isolation on Linux with Bubblewrap, run:

```sh
bwrap --bind / / --tmpfs /tmp --dev-bind /dev /dev --proc /proc \
  --unshare-pid --die-with-parent cargo test --locked
```

Keep the checkout outside `/tmp`, since the private mount hides its original contents. This hides the test configuration's runtime socket and contains fixture processes. It is not a sandbox for untrusted code: other host paths remain mounted. Do not stop a real monitor or delete its lock just to make a test pass.

Linux adapter tests use isolated D-Bus services. Controller/process tests use fake Herdr transport and minimized captured Herdr responses; passing them is not a physical idle-sleep test or an installed-Herdr lifecycle claim.

On Windows, `cargo test --locked` checks that update preparation waits for a busy executable without terminating clients.
The fixture must prevent a directory rename while running and allow it after closing, without disrupting the cached monitor or unrelated process.

The native power probes are opt-in. Windows checks power request acquisition and release, and notification registration and cleanup. macOS checks assertion acquisition and release. Run these checks on the corresponding native host, as CI does:

```sh
cargo test --locked --lib -- --ignored
```

Run `cargo test --locked --test upgrade_process` on Linux, macOS or Windows to exercise the same 19 restart and failure scenarios.
The suite starts real monitor executables and uses a local peer and a small Rust CLI to simulate Herdr.
It checks that the initial monitor holds its registry lock and that a successor can acquire it when Herdr receives Start.
The retiring process can still be waiting for confirmation at that point.

The Linux fixture uses `strip` and `install`.
Run it on Linux 5.4 or newer with `pidfd_open` and `pidfd_send_signal` available to the test process, including inside a container.
The fixture uses these calls to observe and stop the exact detached monitor it started, even if its PID is reused.
On macOS the fixture uses `install` and `codesign` to keep the rebuilt image runnable and `kqueue` to observe process exit.
Windows runs the installed `.exe` and uses a process handle to observe exit or force a crash.
CI includes the suite in `cargo test --locked` on every native runner.
Cross-target type checks do not run these processes. Neither the simulated replies nor the native power probes verify an update with Herdr installed or a physical sleep and wake cycle.

### Compatibility with released Herdr

The [Herdr compatibility workflow](https://github.com/chpock/herdr-idle-inhibitor/actions/workflows/herdr-compatibility.yml) is scheduled daily at 03:17 UTC on Linux x86_64.
To check all four native targets, open **Actions → Herdr compatibility → Run workflow** and select the branch to test.
The scheduled run uses the default branch. Neither trigger changes the ordinary push and pull request checks.

Each run selects the latest stable `herdrdev/herdr` release once.
On each machine, [the test](https://github.com/chpock/herdr-idle-inhibitor/blob/main/scripts/check_herdr.py) verifies the download, then uses `herdr plugin install` to build and install the exact workflow commit in an isolated configuration.
It starts a headless Herdr server without calling the plugin's Start action, then adds a named session.
`herdr pane report-agent` supplies controlled states in real panes. No AI service or agent account is needed.

For each report the test checks Herdr's command log for a new successful handler invocation in the correct session.
It compares Herdr's agent list with the monitor's fresh observations and checks the decision to prevent idle sleep as the working count changes from zero to one, two, one and zero.
It then disables the plugin and waits for the monitor to become unavailable.
After re-enabling, the next agent event must reach a new monitor that sees both sessions, without a manual Start.
This checks the Herdr integration, not automatic detection of a particular AI tool or whether a physical machine stays awake.

### Software SHA in process tests

`Cargo.toml` uses a [package-specific test profile](https://doc.rust-lang.org/cargo/reference/profiles.html#overrides)
to optimize only `sha2` (`opt-level = 3`).
The restart tests hash real executables several times. With software SHA, unoptimized hashing can exhaust a test deadline,
even with a single scenario running. Removing debug symbols reduces the input size but does not optimize hashing.
The override keeps the real digest checks, normal test deadlines, application debug assertions and parallelism.
It does not change release builds.

CI retains the ordinary suite and additionally runs all Linux update process tests with `--features sha2/force-soft`. This exercises the software path even on runners with hardware SHA instructions. The feature applies only to that Cargo invocation, not to subsequent release builds or bundles. To reproduce safely on a workstation with an active monitor:

```sh
bwrap --bind / / --tmpfs /tmp --dev-bind /dev /dev --proc /proc \
  --unshare-pid --die-with-parent \
  cargo test --locked --test upgrade_process --features sha2/force-soft
```

Keep the same isolation precautions described above. A failure still needs its own [diagnostic evidence](#diagnose-a-failing-process-test); this build setting is not a blanket classification of intermittent failures.

## Diagnose a failing process test

The CLI process test saves failure evidence **before cleaning up its fixture processes and directories**.
Successful runs create no failure artifact.
For `upgrade_process`, inspect the failing assertion and the last status printed by a failed wait in the test output instead.

By default, evidence goes to `dist/test-failures/<test-name>-<unique-suffix>/`. The failure output prints the path to `report.json`. Set `HERDR_TEST_ARTIFACTS` to choose a different destination outside the fixture directory. CI uploads these directories as `test-failures-<target>` even when the test step fails; missing artifacts do not turn a successful job into a failure.

The report contains:

- The phase, endpoint and last recorded connection error or status reply, when available.
- Commands, PIDs and observed exit states of monitor children launched through the collector, plus captured stdout/stderr.
- Executable sizes and SHA-256 hashes for those processes, and bounded copies of fixture configuration and logs.
- On Linux, live `/proc` CPU counters, process state, open files and file positions. These details are explicitly unavailable on macOS/Windows; portable child state, logs and executable identity still apply there.

Rust reports include `context_sequence`, the recording order of each context entry. A saved connection error can predate the latest reply or the current wait; do not mistake an earlier error for the final outcome.

Use the evidence to locate the failing layer, not to guess that every failure needs a larger timeout:

| Observation | Next investigation |
| --- | --- |
| Child exited; stderr explains a startup/configuration error | Fix that startup failure before investigating polling |
| Connection unavailable; no responding owner | Compare endpoint, process state and fixture paths; distinguish a missing listener from a terminated process |
| Child running; query timed out | Inspect logs and Linux CPU/file positions for work still happening before IPC service; a large debug executable is one possible hashing cost, not proof of the cause |
| Reply received but the wait failed | Compare the last reply and child exit states with the expected owner and contender counts |

The collector makes no extra Herdr/monitor queries, never signals a PID obtained from status, and leaves test deadlines and polling intervals unchanged. Direct child handles are still killed/reaped during cleanup. Artifact-writing errors are reported separately and do not replace the original failure.

Copies exclude binaries, symlink targets and full environment dumps. Text/log copies are capped at 128 files, 512 KiB per file and 8 MiB total; truncated tails and other omissions are listed in the report. Review paths/configuration before sharing an artifact. In-process transport tests print their last query error or unexpected status directly in the assertion output.

This is diagnostics, not an automatic root-cause verdict. A hard kill, process abort or job termination before cleanup runs cannot guarantee a report. Regression tests exercise early child exit, an actual IPC timeout, ordinary assertion failure, cleanup and an unwritable artifact destination.

## Build the source in a bundle

A binary bundle contains `matching-source.tar.gz`, including `vendor/`, `.cargo/config.toml`, the lockfile and matching project source. Extract it, enter its `herdr-idle-inhibitor-source` directory, then build:

```sh
cargo build --offline --release --locked --target-dir target
```

Run Cargo **from that source directory** so it finds the relative vendor configuration; a `--manifest-path` supplied from elsewhere is not equivalent. The Rust toolchain and native linker still have to be installed. Dependencies are vendored, not the compiler.

To use the binary you just built, link the extracted source directory as described in [Connect your checkout](#connect-your-checkout-to-herdr). Herdr will use that directory's `target/release` executable without rebuilding it. This is separate from linking the original binary bundle, which uses the executable supplied in the archive.

## Create and verify a native bundle

Build a native release first, then package it. Linux example:

```sh
cargo build --release --locked --target-dir target
python scripts/package.py --target x86_64-unknown-linux-gnu \
  --binary target/release/herdr-idle-inhibitor --output dist
python scripts/verify_bundle.py --target x86_64-unknown-linux-gnu --output dist
```

The verifier queries status with temporary configuration and state directories and expects an unavailable monitor without creating application files.
For additional Linux isolation, use the Bubblewrap command above with the output directory inside the checkout,
replacing `cargo test --locked` with `python scripts/verify_bundle.py --target x86_64-unknown-linux-gnu --output dist`.

Choose your host's target from the [bundle table](advanced-installation.md#find-the-matching-archive); Windows uses `target/release/herdr-idle-inhibitor.exe`. The packager checks version and executable format/architecture, removes build steps from the bundle manifest, and includes docs, schema, license and matching vendored source. Vendoring may require network access if dependencies are not already cached. The verifier checks archive checksum/layout, runs the executable, and checks matching source offline.

These scripts neither install the plugin nor publish a release. They produce unsigned archives; do not describe a cross-built or type-checked executable as natively tested. A bundle built from a modified checkout must be paired with that checkout's source.

## Source map

| Location | Responsibility |
| --- | --- |
| `src/herdr/` | Herdr registration, session discovery, installation lookup and agent snapshots |
| `src/local/` | Private directories, local connections, peer identity and bounded framing |
| `src/model.rs`, `src/policy.rs` | Observation and deterministic sleep-request policy |
| `src/controller/` | Shared monitoring, scheduling and native-request lifecycle |
| `src/backend/` | Idle-only Linux, macOS and Windows mechanisms |
| `src/runtime/` | Paths, per-configuration monitor ownership, private IPC, configuration and automatic restart coordination |
| `src/ui.rs`, `src/ui/` | Popup input, presentation, diagnostics, theme and navigation between Herdr windows |
| `src/status.rs`, `schemas/status-v1.json` | Strict public JSON projection and schema |
| `tests/`, `scripts/` | Regression/integration checks and native bundle tooling |

Keep public status queries read-only, uncertain observations distinct from no work, and manual/lid/display behavior outside the inhibitor's scope. For the implemented contracts, read [How it works](behavior.md), [Configuration](configuration.md) and [Status API](status-api.md).
