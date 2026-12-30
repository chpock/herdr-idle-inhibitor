# Development

[Home](../README.md) · [How it works](behavior.md) · [Advanced installation](advanced-installation.md)

Use this guide to build, modify or test your own version. Ordinary users do not need a checkout or these commands: Herdr builds the GitHub installation itself, as described in the [README](../README.md#get-started).

## Toolchain

- Rust/Cargo **1.101.0**, the version used in CI. `rust-toolchain.toml` selects this version and includes rustfmt and Clippy when using rustup.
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

Keep the linked checkout at that path while registered. Monitoring starts automatically at Herdr server startup and on agent detection or status changes. Use the [optional manual start](../README.md#optional-manual-start) if you want it to begin immediately. Inspect the request using the [README checks](../README.md#2-open-status-and-settings); linking is not proof that sleep prevention is configured or working. If Hypridle also delays display-off/locking, see [Linux display troubleshooting](troubleshooting.md#linux-screen-does-not-turn-off); that tuning is optional.

## Change and rebuild a linked checkout

Edit source, then rebuild the artifact referenced by the manifest:

```sh
cargo build --release --locked --target-dir target
```

`cargo build` without `--release` updates the debug artifact, not the installed plugin executable. The monitor checks enabled linked checkouts for changed executable contents, even if you keep the same package version. For a changed executable it checks `--version` and SHA-256 identity before stopping the old monitor, then asks Herdr to invoke `start` after the old monitor gives up ownership of the monitor for that Herdr configuration. The new process reloads saved settings and waits for registration and a fresh agent poll. It starts without the old monitor's observations, sessions or unsaved Pause. If startup/readiness fails after stop, the error is logged and there is no rollback; correct the executable and invoke the documented `start` action to retry.

On Windows, close every plugin popup running from this checkout before rebuilding its `.exe` in place, including popups opened from another Herdr configuration.
The monitor runs from a private copy, but a popup can hold the installed executable open.
Herdr builds GitHub installations in a separate directory.

An unchanged installed executable digest does not need a restart. See [automatic-update behavior](behavior.md#automatic-updates) and [update troubleshooting](troubleshooting.md#automatic-update).

## Run checks safely

These are the normal source checks:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
python -m unittest discover -s scripts -p "test_*.py" -v
```

**Process tests need an isolated Herdr configuration and private runtime namespace.** Unix rendezvous uses canonical `/tmp`; changing HOME, application paths or `TMPDIR` alone does not isolate it. `tests/cli.rs` deliberately refuses a live monitor for the selected configuration. Use a disposable native CI environment, or on Linux with Bubblewrap run the Rust suite in private `/tmp` and PID namespaces:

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

The [Herdr compatibility workflow](../.github/workflows/herdr-compatibility.yml) runs daily at 03:17 UTC on Linux x86_64, even when neither project has changed.
To check all four native targets, open **Actions → Herdr compatibility → Run workflow** and select the branch to test.
The scheduled run uses the default branch. Neither trigger changes the ordinary push and pull request checks.

Each run selects the latest stable `herdrdev/herdr` release once.
On each machine, [the test](../scripts/check_herdr.py) verifies the download, then uses `herdr plugin install` to build and install the exact workflow commit in an isolated configuration.
It starts a headless Herdr server without calling the plugin's Start action, then adds a named session.
`herdr pane report-agent` supplies controlled states in real panes. No AI service or agent account is needed.

For each report the test checks Herdr's command log for a new successful handler invocation in the correct session.
It compares Herdr's agent list with the monitor's fresh observations and checks the decision to prevent idle sleep as the working count changes from zero to one, two, one and zero.
It then disables the plugin and waits for the monitor to become unavailable.
After re-enabling, the next agent event must reach a new monitor that sees both sessions, without a manual Start.
This checks the Herdr integration, not automatic detection of a particular AI tool or whether a physical machine stays awake.

### Software SHA in process tests

`Cargo.toml` optimizes **only `sha2` in the test profile** (`opt-level = 3`). This is intentional: update process tests execute Cargo's test-built application and hash real executables while detecting, verifying and starting a replacement. Removing debug symbols reduces file size but does not optimize SHA-256. Automatic detection can already consume part of the unchanged ten-second test deadline because its scan interval is five seconds; repeated unoptimized hashes add CPU work unrelated to the behavior under test.

This was added after [Linux CI run 38061716775](https://github.com/chpock/herdr-idle-inhibitor/actions/runs/38061716775), on source `9e905398aaa32cc7f2b90db6f8187741f0ed481f`, failed `resident_monitor_detects_same_version_file_replacement_without_herdr_events`. The saved report showed that the previous owner had exited successfully and the replacement was responding, but no discovery/snapshot attempt had started at its last reply. Its reported uptime includes executable hashing before the scheduler starts; uptime alone is not evidence of timer starvation.

Controlled Linux checks on four CPUs, without source changes or longer deadlines, established:

- The ordinary parallel run passed all 14 update process tests.
- Forcing the supported `sha2/force-soft` backend reproduced the same ten-second assertion failure **with just that test running**. Concurrent fixtures were not necessary. In this reproduction the previous monitor was still working and the updater had reached candidate verification; this was an earlier phase than the original CI failure.
- Optimizing only the test-profile `sha2` dependency made all 14 process tests pass with forced software SHA and the ordinary parallel runner.

These results establish a reproducible sensitivity to unoptimized hashing, not the original runner's CPU features or exact time distribution: those were not captured. Optimization also changes generated executable bytes/size, so the experiment does not isolate compression throughput alone. It does not establish a universal update-latency guarantee or a configuration-reload defect.

The override uses [Cargo's package-specific profiles](https://doc.rust-lang.org/cargo/reference/profiles.html#overrides). Application code remains at the normal test optimization level; debug assertions, overflow checks, test deadlines, parallel execution, real SHA-256 checks and restart/Pause/fresh-observation assertions remain enabled and unchanged. Release settings are unchanged; release already optimizes this dependency. This is not a reason to skip hashes, serialize tests or increase deadlines when a future failure occurs.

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

- The failed wait or assertion context, endpoint/marker, last connection error, and last received status.
- Each directly spawned process's command, PID, observed running/exit state and exit code, plus captured stdout/stderr.
- Executable size and SHA-256, original/next installed-candidate digests, and bounded copies of fixture configuration and monitor logs.
- On Linux, live `/proc` CPU counters, process state, open files and file positions. These details are explicitly unavailable on macOS/Windows; portable child state, logs and executable identity still apply there.

Rust reports include `context_sequence`, the recording order of each context entry. A saved connection error can predate the latest reply or the current wait; do not mistake an earlier error for the final outcome.

Use the evidence to locate the failing layer, not to guess that every failure needs a larger timeout:

| Observation | Next investigation |
| --- | --- |
| Child exited; stderr explains a startup/configuration error | Fix that startup failure before investigating polling |
| Connection unavailable; no responding owner | Compare endpoint, process state and fixture paths; distinguish a missing listener from a terminated process |
| Child running; query timed out | Inspect logs and Linux CPU/file positions for work still happening before IPC service; a large debug executable is one possible hashing cost, not proof of the cause |
| Reply received but `predicate_satisfied` is false | Compare the actual reply/counters with the condition expected by the failing test |
| Installed candidate `--version` or digest check fails | Compare the installed executable, expected identity and saved startup error before investigating monitor readiness |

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

**The verifier also requires no running monitor in its namespace.** Its status check must return unavailable without creating application files. On Linux, if your own monitor is active, keep the output directory inside the checkout and run the verifier in the same Bubblewrap isolation shown above, replacing `cargo test --locked` with `python scripts/verify_bundle.py --target x86_64-unknown-linux-gnu --output dist`.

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
