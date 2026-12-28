use clap::{Parser, Subcommand};
use herdr_idle_inhibitor::{
    runtime::{
        bootstrap,
        ipc::{self, Operation},
        paths::Paths,
    },
    status::Status,
};
use std::{
    io::{self, Write},
    path::Path,
    process::ExitCode,
};
#[derive(Parser)]
#[command(version, about = "Idle-only sleep inhibition for working Herdr agents")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}
#[derive(Subcommand)]
enum Commands {
    Status {
        #[arg(long, required = true)]
        json: bool,
    },
    #[command(name = "_ensure", hide = true)]
    Ensure,
    #[command(name = "_serve", hide = true)]
    Serve,
    #[command(name = "_open", hide = true)]
    Open,
    #[command(name = "_ui", hide = true)]
    Ui,
    #[command(name = "_popup_transition", hide = true)]
    PopupTransition {
        target: herdr_idle_inhibitor::ui::View,
    },
    #[command(name = "_prepare_update", hide = true)]
    PrepareUpdate,
    #[command(name = "_upgrade_worker", hide = true)]
    UpgradeWorker { plan: std::path::PathBuf },
    #[command(name = "_resume", hide = true)]
    Resume { handoff: std::path::PathBuf },
    #[command(name = "_capabilities", hide = true)]
    Capabilities,
}
#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Commands::Status { .. } = cli.command {
        let result = match Paths::get() {
            Ok(paths) => ipc::query(&paths.endpoint, Operation::GetStatus { details: false }).await,
            Err(_) => Err(ipc::QueryError {
                code: "query_io_error",
                exit: 5,
            }),
        };
        let (value, exit) = match result {
            Ok(r) => (r.status, 0),
            Err(e) => (
                serde_json::to_value(Status::unavailable(
                    e.code,
                    "Monitor query failed; work and native ownership are unavailable",
                ))
                .unwrap(),
                e.exit,
            ),
        };
        let mut stdout = io::stdout().lock();
        return if serde_json::to_writer(&mut stdout, &value).is_ok()
            && stdout.write_all(b"\n").is_ok()
        {
            ExitCode::from(exit)
        } else {
            ExitCode::FAILURE
        };
    }
    let result = match cli.command {
        Commands::Ensure => {
            async {
                let r = herdr_idle_inhibitor::herdr::discovery::Registration::from_env()?;
                bootstrap::ensure(r).await?;
                Ok(())
            }
            .await
        }
        Commands::Serve => {
            async { herdr_idle_inhibitor::controller::serve(Paths::get()?).await }.await
        }
        Commands::Open => open().await,
        Commands::Ui => herdr_idle_inhibitor::ui::run().await,
        Commands::PopupTransition { target } => {
            herdr_idle_inhibitor::ui::popup::transition(target).await
        }
        Commands::PrepareUpdate => herdr_idle_inhibitor::runtime::update::prepare().await,
        Commands::UpgradeWorker { plan } => {
            return herdr_idle_inhibitor::runtime::update::worker_command(&plan).await;
        }
        Commands::Resume { handoff } => {
            match herdr_idle_inhibitor::runtime::update::read_handoff(&handoff) {
                Ok(boot) => {
                    herdr_idle_inhibitor::controller::serve_with_handoff(
                        boot,
                        Box::new(herdr_idle_inhibitor::backend::NativeBackend),
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        Commands::Capabilities => {
            println!(
                "{{\"update_protocol\":{}}}",
                herdr_idle_inhibitor::runtime::update::UPDATE_PROTOCOL
            );
            Ok(())
        }
        Commands::Status { .. } => unreachable!(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "{}",
                herdr_idle_inhibitor::diagnostics::sanitize(&e.to_string())
            );
            ExitCode::FAILURE
        }
    }
}
async fn open() -> anyhow::Result<()> {
    let bin = herdr_idle_inhibitor::ui::popup::herdr_binary()?;
    let status = popup_command(&bin)
        .status()
        .await
        .map_err(|error| anyhow::anyhow!("Cannot execute Herdr popup command: {error}"))?;
    anyhow::ensure!(
        status.success(),
        "Herdr popup command failed ({status}); see Herdr's error output"
    );
    Ok(())
}

fn popup_command(herdr_bin: &Path) -> tokio::process::Command {
    herdr_idle_inhibitor::ui::popup::open_command(herdr_bin, herdr_idle_inhibitor::ui::View::Main)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_separates_explicit_start_from_show_and_reuses_the_startup_role() {
        let manifest: toml::Value = toml::from_str(include_str!("../herdr-plugin.toml")).unwrap();
        let actions = manifest["actions"].as_array().unwrap();
        let start = actions
            .iter()
            .find(|a| a["id"].as_str() == Some("start"))
            .expect("explicit monitor start action is missing");
        let show = actions
            .iter()
            .find(|a| a["id"].as_str() == Some("show"))
            .unwrap();
        assert_eq!(start["command"], manifest["startup"][0]["command"]);
        assert_eq!(start["command"][1].as_str(), Some("_ensure"));
        assert_eq!(show["command"][1].as_str(), Some("_open"));
        assert_ne!(start["command"], show["command"]);
    }

    #[test]
    fn popup_command_uses_named_flags_and_the_manifest_entrypoint() {
        let manifest: toml::Value = toml::from_str(include_str!("../herdr-plugin.toml")).unwrap();
        let program = Path::new("herdr");
        let command = popup_command(program);
        let command = command.as_std();
        assert_eq!(command.get_program(), program);
        let arguments: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            arguments,
            [
                "plugin",
                "pane",
                "open",
                "--plugin",
                "herdr-idle-inhibitor",
                "--entrypoint",
                "status"
            ]
        );
        assert_eq!(manifest["id"].as_str(), Some(arguments[4]));
        let pane = manifest["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pane| pane["id"].as_str() == Some(arguments[6]))
            .unwrap();
        assert_eq!(pane["placement"].as_str(), Some("popup"));
        assert_eq!(pane["command"].as_array().unwrap()[1].as_str(), Some("_ui"));
        let action = manifest["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["id"].as_str() == Some("show"))
            .unwrap();
        assert_eq!(
            action["command"].as_array().unwrap()[1].as_str(),
            Some("_open")
        );
    }
}

#[cfg(test)]
mod popup_manifest_tests {
    #[test]
    fn dedicated_popups_have_owner_approved_dimensions_and_same_binary() {
        let manifest: toml::Value = toml::from_str(include_str!("../herdr-plugin.toml")).unwrap();
        let panes = manifest["panes"].as_array().unwrap();
        assert_eq!(panes.len(), 3);
        for (id, height) in [("status", 12), ("settings", 14), ("diagnostics", 22)] {
            let pane = panes.iter().find(|p| p["id"].as_str() == Some(id)).unwrap();
            assert_eq!(pane["width"].as_integer(), Some(76));
            assert_eq!(pane["height"].as_integer(), Some(height));
            assert_eq!(pane["placement"].as_str(), Some("popup"));
            assert_eq!(pane["command"][1].as_str(), Some("_ui"));
        }
    }
}
