use clap::{Parser, Subcommand};
use codex_relay::{
    admin, desktop,
    error::{Error, Result},
    installation, service_log,
};
use std::path::PathBuf;
mod server_config;

#[derive(Parser)]
#[command(version, about = "Codex Relay · Codex 中转站 — 原生客户端推理中转服务")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    #[command(hide = true)]
    ModelTraceWorker,
    #[command(hide = true)]
    TransportVersion,
    Serve {
        #[arg(long)]
        port: Option<u16>,
        /// Print the resolved port without starting the server (for launchers).
        #[arg(long)]
        print_port: bool,
        /// Write bounded, rotating service logs under .cache instead of the console.
        #[arg(long)]
        launcher_logs: bool,
        #[arg(long, default_value = "web/dist")]
        web_dir: PathBuf,
        /// JSON file enabling separate client HTTP/HTTPS listeners.
        #[arg(long)]
        network_config: Option<PathBuf>,
        /// Require a random per-start management token in addition to configured login.
        #[arg(long)]
        require_admin_token: bool,
    },
    Prepare {
        #[arg(long, conflicts_with = "codex_path")]
        desktop_pid: Option<u32>,
        /// Absolute Codex executable path for headless servers (no desktop required).
        #[arg(long)]
        codex_path: Option<PathBuf>,
    },
    Doctor,
    Inspect,
    InspectProvider,
    Probe {
        /// guard, stream and provider require the guard-diagnostics feature.
        #[arg(value_parser=["shared","guard","stream","provider"])]
        kind: String,
    },
    Launch {
        #[arg(long, default_value_t = 4500)]
        backend_port: u16,
        #[arg(long, default_value_t = 4501)]
        desktop_port: u16,
        /// Verify the real LAN provider (requires guard-diagnostics).
        #[arg(long)]
        verify_lan: bool,
    },
    Status,
}
#[tokio::main]
async fn main() -> std::process::ExitCode {
    let result = run(Cli::parse()).await;
    if let Err(error) = &result {
        service_log::diagnostic(format_args!("{}", serde_json::json!({"error":error})));
    }
    service_log::finish();
    if result.is_ok() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

async fn run(cli: Cli) -> Result<()> {
    let value = match cli.command {
        Action::TransportVersion => {
            println!(
                "{}",
                codex_relay::OFFICIAL_TRANSPORT_VERSION.unwrap_or("unavailable")
            );
            return Ok(());
        }
        Action::ModelTraceWorker => return codex_relay::run_model_trace_worker(),
        Action::Serve {
            port,
            print_port,
            launcher_logs,
            web_dir,
            network_config,
            require_admin_token,
        } => {
            let port =
                server_config::resolve_port(std::path::Path::new("relay.config.json"), port)?;
            if print_port {
                println!("{port}");
                return Ok(());
            }
            if launcher_logs {
                service_log::start(port).map_err(|_| {
                    Error::new(
                        "LAUNCHER_LOGS",
                        "无法打开服务日志，请检查 .cache 目录和端口占用。",
                    )
                })?;
            }
            if !web_dir.join("index.html").is_file() {
                return Err(Error::new(
                    "WEB_BUILD_REQUIRED",
                    "请先执行 pnpm run build:web。",
                ));
            }
            let network = match network_config {
                Some(path) => codex_relay::network::NetworkConfig::read(&path).await?,
                None => codex_relay::network::NetworkConfig::default(),
            };
            admin::serve_with_network(port, web_dir, network, require_admin_token).await?;
            return Ok(());
        }
        Action::Launch {
            backend_port,
            desktop_port,
            verify_lan,
        } => {
            desktop::launch(backend_port, desktop_port, verify_lan).await?;
            return Ok(());
        }
        Action::Prepare {
            desktop_pid,
            codex_path,
        } => serde_json::to_value(match codex_path {
            Some(path) => installation::prepare_standalone(path).await?,
            None => installation::prepare(desktop_pid).await?,
        })?,
        Action::Doctor => admin::run_job("doctor").await?,
        Action::InspectProvider => admin::run_job("inspect-provider").await?,
        Action::Probe { kind } => admin::run_job(&kind).await?,
        Action::Status => desktop::status().await,
        Action::Inspect => {
            let install = installation::read().await?;
            let (_, archive) = install.desktop_paths()?;
            let inspection = installation::inspect_archive(archive)?;
            serde_json::json!({"files":inspection.source_files,"sharedWebSocketOverride":inspection.shared_websocket,"nativeClientInfo":inspection.native_client_info})
        }
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    if value["checks"]
        .as_array()
        .is_some_and(|a| a.iter().any(|c| c["state"] == "blocked"))
    {
        std::process::exit(2);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standalone_prepare_accepts_a_path_and_excludes_desktop_selection() {
        let cli =
            Cli::try_parse_from(["relay", "prepare", "--codex-path", "/opt/codex/codex"]).unwrap();
        assert!(
            matches!(cli.command, Action::Prepare { codex_path: Some(path), desktop_pid: None }
            if path == std::path::Path::new("/opt/codex/codex"))
        );
        assert!(
            Cli::try_parse_from([
                "relay",
                "prepare",
                "--codex-path",
                "/opt/codex/codex",
                "--desktop-pid",
                "123"
            ])
            .is_err()
        );
    }

    #[test]
    fn management_token_is_opt_in() {
        for (args, required) in [
            (vec!["bridge", "serve"], false),
            (vec!["bridge", "serve", "--require-admin-token"], true),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Action::Serve { require_admin_token, .. } if require_admin_token == required)
            );
        }
    }
}
