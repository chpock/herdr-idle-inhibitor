use super::View;
use serde::Deserialize;
use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    str::FromStr,
    time::Duration,
};
use tokio::{io::AsyncReadExt, time::Instant};

const OPEN_DEADLINE: Duration = Duration::from_secs(3);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(1);
const BACKOFF: Duration = Duration::from_millis(25);
const FAILURE_BODY: &str = "Could not open Idle Inhibitor window. Run show to try again.";

impl View {
    pub fn entrypoint(self) -> &'static str {
        match self {
            Self::Main => "status",
            Self::Settings => "settings",
            Self::Diagnostics => "diagnostics",
        }
    }
    pub fn from_env() -> anyhow::Result<Self> {
        match std::env::var("HERDR_PLUGIN_ENTRYPOINT_ID") {
            Ok(value) => value.parse(),
            Err(std::env::VarError::NotPresent) => Ok(Self::Main),
            Err(_) => anyhow::bail!("Invalid popup entrypoint"),
        }
    }
}
impl FromStr for View {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "status" => Ok(Self::Main),
            "settings" => Ok(Self::Settings),
            "diagnostics" => Ok(Self::Diagnostics),
            _ => anyhow::bail!("Invalid popup entrypoint"),
        }
    }
}

pub fn herdr_binary() -> anyhow::Result<PathBuf> {
    let bin = std::env::var_os("HERDR_BIN_PATH")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HERDR_BIN_PATH is missing; invoke show through Herdr"))?;
    anyhow::ensure!(
        bin.is_absolute() && bin.is_file(),
        "Herdr binary must exist at an absolute path"
    );
    Ok(bin)
}

pub fn open_command(bin: &Path, target: View) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(bin);
    command.args([
        "plugin",
        "pane",
        "open",
        "--plugin",
        crate::herdr::discovery::PLUGIN_ID,
        "--entrypoint",
        target.entrypoint(),
    ]);
    command
}

pub fn spawn_transition(target: View) -> anyhow::Result<()> {
    herdr_binary()?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["_popup_transition", target.entrypoint()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Herdr owns and removes the old PTY. The short-lived helper must outlive that session.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe; the post-fork hook allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x00000008 | 0x08000000);
    }
    command.spawn()?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    id: String,
    result: Option<OkResult>,
    error: Option<CliError>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OkResult {
    r#type: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CliError {
    code: String,
    message: String,
}
#[derive(Debug, PartialEq, Eq)]
enum Response {
    Opened,
    Busy,
    Failed,
}
fn response(output: &Output) -> Response {
    // Herdr 0.9.3 writes success to stdout and structured errors to stderr.
    let bytes = if output.status.success() {
        if !output.stderr.is_empty() {
            return Response::Failed;
        }
        &output.stdout
    } else {
        if !output.stdout.is_empty() {
            return Response::Failed;
        }
        &output.stderr
    };
    let Ok(envelope) = serde_json::from_slice::<Envelope>(bytes) else {
        return Response::Failed;
    };
    if envelope.id != "cli:plugin" {
        return Response::Failed;
    }
    match (output.status.success(), envelope.result, envelope.error) {
        (true, Some(result), None) if result.r#type == "ok" => Response::Opened,
        (false, None, Some(error)) if error.code == "ui_busy" && !error.message.is_empty() => {
            Response::Busy
        }
        _ => Response::Failed,
    }
}

async fn bounded_output(
    mut command: tokio::process::Command,
    deadline: Instant,
) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().unwrap().take(65_537);
    let mut stderr = child.stderr.take().unwrap().take(65_537);
    let mut out = vec![];
    let mut err = vec![];
    // Bound both pipe consumption and the process wait, including a child that never exits.
    let result = tokio::time::timeout_at(deadline, async {
        let (status, out_result, err_result) = tokio::join!(
            child.wait(),
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        );
        out_result?;
        err_result?;
        if out.len() > 65_536 || err.len() > 65_536 {
            return Err(io::Error::other("Oversized Herdr reply"));
        }
        Ok(Output {
            status: status?,
            stdout: out,
            stderr: err,
        })
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Herdr command timed out",
            ))
        }
    }
}

// Back opens a new terminal. Pass only the name of the menu item to focus,
// never a snapshot, a command to execute, or state shared between popups.
fn transition_command(bin: &Path, source: View, target: View) -> tokio::process::Command {
    let mut command = open_command(bin, target);
    if target == View::Main && source != View::Main {
        command
            .arg("--env")
            .arg(format!("IDLE_INHIBITOR_RETURN={}", source.entrypoint()));
    }
    command
}

pub async fn transition(target: View) -> anyhow::Result<()> {
    let bin = herdr_binary()?;
    transition_with(&bin, target, OPEN_DEADLINE).await
}
async fn transition_with(bin: &Path, target: View, duration: Duration) -> anyhow::Result<()> {
    let source = View::from_env()?;
    let deadline = Instant::now() + duration;
    loop {
        if Instant::now() >= deadline {
            break;
        }
        match bounded_output(
            transition_command(bin, source, target),
            deadline.min(Instant::now() + COMMAND_TIMEOUT),
        )
        .await
        {
            Ok(output) => match response(&output) {
                Response::Opened => return Ok(()),
                Response::Busy => {
                    tokio::time::sleep_until(deadline.min(Instant::now() + BACKOFF)).await
                }
                Response::Failed => break,
            },
            Err(_) => break,
        }
    }
    let mut notification = tokio::process::Command::new(bin);
    notification.args([
        "notification",
        "show",
        "Idle Inhibitor",
        "--body",
        FAILURE_BODY,
        "--sound",
        "none",
    ]);
    // One bounded notification replaces otherwise invisible detached-helper stderr.
    let notification = bounded_output(notification, Instant::now() + NOTIFY_TIMEOUT).await;
    if !notification.is_ok_and(|output| notification_shown(&output)) {
        anyhow::bail!("Popup transition and failure notification failed");
    }
    anyhow::bail!("Popup transition failed; Herdr was notified")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationEnvelope {
    id: String,
    result: NotificationResult,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationResult {
    r#type: String,
    shown: bool,
    reason: String,
}
fn notification_shown(output: &Output) -> bool {
    output.status.success()
        && output.stderr.is_empty()
        && serde_json::from_slice::<NotificationEnvelope>(&output.stdout).is_ok_and(|reply| {
            reply.id == "cli:notification:show"
                && reply.result.r#type == "notification_show"
                && reply.result.shown
                && reply.result.reason == "shown"
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(success: bool, stdout: &str, stderr: &str) -> Output {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(if success { 0 } else { 256 })
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(if success { 0 } else { 1 })
        };
        Output {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }
    const OK: &str = r#"{"id":"cli:plugin","result":{"type":"ok"}}"#;
    const BUSY: &str = r#"{"id":"cli:plugin","error":{"code":"ui_busy","message":"a popup pane is already open"}}"#;
    const NOTIFIED: &str = r#"{"id":"cli:notification:show","result":{"type":"notification_show","shown":true,"reason":"shown"}}"#;

    #[test]
    fn strict_reply_validation_checks_exit_stream_envelope_result_and_busy_code() {
        assert_eq!(response(&output(true, OK, "")), Response::Opened);
        assert_eq!(response(&output(false, "", BUSY)), Response::Busy);
        for (success, stdout, stderr) in [
            (true, "", ""),
            (true, "{}", ""),
            (true, "not json", ""),
            (true, r#"{"id":"cli:plugin","result":{"type":"other"}}"#, ""),
            (true, r#"{"id":"wrong","result":{"type":"ok"}}"#, ""),
            (
                true,
                r#"{"id":"cli:plugin","result":{"type":"ok","extra":1}}"#,
                "",
            ),
            (
                true,
                r#"{"id":"cli:plugin","result":{"type":"ok"},"error":{"code":"ui_busy","message":"busy"}}"#,
                "",
            ),
            (true, BUSY, ""),
            (false, "", OK),
            (false, BUSY, ""),
            (true, "", OK),
            (
                false,
                "",
                r#"{"id":"cli:plugin","error":{"code":"other","message":"ui_busy"}}"#,
            ),
            (
                false,
                "",
                r#"{"id":"cli:plugin","error":{"code":"ui_busy"}}"#,
            ),
            (
                false,
                "",
                r#"{"id":"cli:plugin","error":{"code":"ui_busy","message":""}}"#,
            ),
            (true, OK, "private stderr"),
            (false, OK, BUSY),
        ] {
            assert_eq!(
                response(&output(success, stdout, stderr)),
                Response::Failed,
                "{success} {stdout} {stderr}"
            );
        }
        assert!(notification_shown(&output(true, NOTIFIED, "")));
        assert!(!notification_shown(&output(true, "{}", "")));
        assert!(!notification_shown(&output(false, NOTIFIED, "")));
        assert!(!notification_shown(&output(
            true,
            &NOTIFIED.replace("true", "false"),
            ""
        )));
    }

    #[test]
    fn finite_targets_and_commands_match_all_manifest_panes() {
        let manifest: toml::Value =
            toml::from_str(include_str!("../../herdr-plugin.toml")).unwrap();
        for target in [View::Main, View::Settings, View::Diagnostics] {
            assert_eq!(target.entrypoint().parse::<View>().unwrap(), target);
            let command = open_command(Path::new("/fixture/herdr"), target);
            let args: Vec<_> = command
                .as_std()
                .get_args()
                .map(|a| a.to_str().unwrap())
                .collect();
            assert_eq!(
                args,
                [
                    "plugin",
                    "pane",
                    "open",
                    "--plugin",
                    "herdr-idle-inhibitor",
                    "--entrypoint",
                    target.entrypoint()
                ]
            );
            assert!(
                manifest["panes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["id"].as_str() == Some(args[6]))
            );
        }
        for bad in ["", "main", "../status", "status --other", "_ensure"] {
            assert!(bad.parse::<View>().is_err());
        }
    }

    #[test]
    fn only_back_supplies_a_menu_origin_to_the_new_popup() {
        for source in [View::Settings, View::Diagnostics] {
            for target in [View::Main, View::Settings, View::Diagnostics] {
                let command = transition_command(Path::new("herdr"), source, target);
                let args: Vec<_> = command
                    .as_std()
                    .get_args()
                    .map(|s| s.to_str().unwrap())
                    .collect();
                if target == View::Main {
                    assert_eq!(args[7], "--env");
                    assert_eq!(
                        args[8],
                        format!("IDLE_INHIBITOR_RETURN={}", source.entrypoint())
                    );
                } else {
                    assert!(!args.contains(&"--env"));
                }
            }
        }
    }

    #[cfg(unix)]
    mod process {
        use super::*;
        use std::{fs, os::unix::fs::symlink};

        struct Fixture {
            dir: tempfile::TempDir,
            bin: PathBuf,
        }
        impl Fixture {
            fn new(open: &str, notification: &str) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let bin = dir.path().join("herdr");
                // A concurrent spawn can inherit a writable descriptor until exec.
                // Linux then refuses to run that file (ETXTBSY), even after our
                // write has finished. Never open the executable itself for writing.
                let cli = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/popup_cli.sh");
                symlink(cli, &bin).unwrap();
                fs::write(dir.path().join("open"), open).unwrap();
                fs::write(dir.path().join("notification"), notification).unwrap();
                fs::write(dir.path().join("calls"), "").unwrap();
                Self { dir, bin }
            }

            // Reproduce the overlap with a concurrent child deterministically:
            // retain writable handles to all files created here (not symlink targets).
            fn hold_writers(&self) -> Vec<fs::File> {
                let mut writers = Vec::new();
                for entry in fs::read_dir(self.dir.path()).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_file() {
                        writers.push(fs::File::options().write(true).open(entry.path()).unwrap());
                    }
                }
                writers
            }

            fn check_calls(&self, target: View, notified: bool) -> usize {
                let log = fs::read_to_string(self.dir.path().join("calls")).unwrap();
                let mut calls: Vec<_> = log
                    .lines()
                    .map(|line| {
                        let (argc, args) = line.split_once('|').unwrap();
                        let args: Vec<_> = args.split('|').collect();
                        assert_eq!(argc.parse::<usize>().unwrap(), args.len(), "{line}");
                        args
                    })
                    .collect();
                if notified {
                    assert_eq!(
                        calls.pop().expect("missing failure notification"),
                        [
                            "notification",
                            "show",
                            "Idle Inhibitor",
                            "--body",
                            FAILURE_BODY,
                            "--sound",
                            "none"
                        ]
                    );
                }
                for args in &calls {
                    assert_eq!(
                        args,
                        &[
                            "plugin",
                            "pane",
                            "open",
                            "--plugin",
                            "herdr-idle-inhibitor",
                            "--entrypoint",
                            target.entrypoint()
                        ]
                    );
                }
                calls.len()
            }
        }
        fn notify() -> String {
            format!("printf '%s\\n' '{NOTIFIED}'; exit 0")
        }
        fn busy() -> String {
            format!("printf '%s\\n' '{BUSY}' >&2; exit 1")
        }

        #[tokio::test]
        async fn busy_stderr_retries_until_valid_ok_without_notification_or_other_commands() {
            let fixture = Fixture::new(
                &format!(
                    "if [ \"$n\" -lt 3 ]; then {} ; fi\nprintf '%s\\n' '{OK}'; exit 0",
                    busy()
                ),
                &notify(),
            );
            transition_with(&fixture.bin, View::Settings, Duration::from_secs(1))
                .await
                .unwrap();
            assert_eq!(fixture.check_calls(View::Settings, false), 3);
        }
        #[tokio::test]
        async fn permanent_and_malformed_replies_stop_once_and_notify_once() {
            const NOT_FOUND: &str = r#"{"id":"cli:plugin","error":{"code":"plugin_pane_not_found","message":"private/path"}}"#;
            for open in [
                "exit 0".to_owned(),
                "printf 'broken'; exit 0".into(),
                format!("printf '%s\\n' '{NOT_FOUND}' >&2; exit 1"),
                format!("printf '%s\\n' '{OK}' >&2; exit 1"),
            ] {
                let fixture = Fixture::new(&open, &notify());
                let _writers = fixture.hold_writers();
                let error =
                    transition_with(&fixture.bin, View::Diagnostics, Duration::from_secs(1))
                        .await
                        .unwrap_err()
                        .to_string();
                assert_eq!(
                    error, "Popup transition failed; Herdr was notified",
                    "{open}"
                );
                assert_eq!(fixture.check_calls(View::Diagnostics, true), 1, "{open}");
            }
        }

        async fn failed_transition(
            fixture: &Fixture,
            view: View,
            retry_budget: Duration,
            limit: Duration,
        ) -> anyhow::Error {
            // Tokio polls the command before its timer, so a late final poll
            // can return a result. Measure real process time independently of
            // the executor clock as well as bounding a hung future.
            let began = crate::clock::now_ms();
            let error =
                tokio::time::timeout(limit, transition_with(&fixture.bin, view, retry_budget))
                    .await
                    .expect("popup transition did not finish")
                    .unwrap_err();
            let elapsed = Duration::from_millis(crate::clock::now_ms() - began);
            assert!(
                elapsed < limit,
                "popup transition finished late: {elapsed:?}"
            );
            error
        }

        #[tokio::test]
        async fn repeated_busy_obeys_total_deadline_and_does_not_close_foreign_popup() {
            let fixture = Fixture::new(&busy(), &notify());
            let _ = failed_transition(
                &fixture,
                View::Main,
                Duration::from_millis(140),
                Duration::from_secs(1),
            )
            .await;
            let attempts = fixture.check_calls(View::Main, true);
            assert!(attempts > 1 && attempts < 10);
        }
        #[tokio::test]
        async fn hung_cli_is_killed_and_reaped_before_one_notification() {
            let fixture = Fixture::new("echo $$ > hung-pid; while :; do :; done", &notify());
            let _ = failed_transition(
                &fixture,
                View::Settings,
                Duration::from_millis(150),
                Duration::from_secs(1),
            )
            .await;
            let pid: i32 = fs::read_to_string(fixture.dir.path().join("hung-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // No signal is sent: verify both process absence and reaping of our exact child.
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
            assert_eq!(
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            assert_eq!(fixture.check_calls(View::Settings, true), 1);
        }
        #[tokio::test]
        async fn failed_or_hung_notification_is_not_retried_and_returns_failure() {
            for notification in ["exit 1", "printf '{}'; exit 0", "while :; do :; done"] {
                let fixture = Fixture::new("exit 1", notification);
                let error = failed_transition(
                    &fixture,
                    View::Main,
                    Duration::from_millis(150),
                    Duration::from_secs(2),
                )
                .await
                .to_string();
                assert_eq!(error, "Popup transition and failure notification failed");
                assert_eq!(fixture.check_calls(View::Main, true), 1);
            }
        }
    }
}
