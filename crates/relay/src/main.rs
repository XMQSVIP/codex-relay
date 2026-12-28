use clap::{Parser, Subcommand};
use codex_relay::{
    admin, desktop,
    error::{Error, Result},
    installation, service_log,
};
use std::{path::PathBuf, process::ExitCode};
mod restart;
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
    RestartHelper {
        parent: u32,
        #[arg(last = true, required = true)]
        args: Vec<std::ffi::OsString>,
    },
    #[command(hide = true)]
    DocumentWorker {
        format: String,
    },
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
fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Action::RestartHelper { parent, args } => {
            restart::run(parent, args).map(|_| ExitCode::SUCCESS)
        }
        _ => run(cli),
    };
    let code = result.unwrap_or_else(|error| {
        service_log::diagnostic(format_args!("{}", serde_json::json!({"error":error})));
        if error.code == "SERVICE_CLEANUP_FAILED" {
            // The systemd template excludes failed cleanup from automatic restarts.
            ExitCode::from(76)
        } else {
            ExitCode::FAILURE
        }
    });
    service_log::finish();
    code
}

fn lock_service_directory() -> Result<()> {
    // Keep the lock until process exit, including runtime teardown and final log flush.
    static LOCK: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();
    std::fs::create_dir_all("data")?;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open("data/relay.lock")?;
    fs2::FileExt::try_lock_exclusive(&file)
        .map_err(|_| Error::new("OPERATIONS_LOCKED", "已有中转站使用这份运行数据。"))?;
    LOCK.set(file).expect("service lock already initialized");
    Ok(())
}

#[tokio::main]
async fn run(cli: Cli) -> Result<ExitCode> {
    let value = match cli.command {
        Action::RestartHelper { .. } => unreachable!(),
        Action::TransportVersion => {
            println!(
                "{}",
                codex_relay::OFFICIAL_TRANSPORT_VERSION.unwrap_or("unavailable")
            );
            return Ok(ExitCode::SUCCESS);
        }
        Action::ModelTraceWorker => {
            return codex_relay::run_model_trace_worker().map(|_| ExitCode::SUCCESS);
        }
        Action::DocumentWorker { format } => {
            return codex_relay::run_document_worker(&format).map(|_| ExitCode::SUCCESS);
        }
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
                return Ok(ExitCode::SUCCESS);
            }
            lock_service_directory()?;
            service_log::start(port, launcher_logs).map_err(|_| {
                Error::new(
                    "LAUNCHER_LOGS",
                    "无法初始化服务日志，请检查日志设置、.cache 目录和端口占用。",
                )
            })?;
            if !web_dir.join("index.html").is_file() {
                return Err(Error::new(
                    "WEB_BUILD_REQUIRED",
                    "请先执行 pnpm run build:web。",
                ));
            }
            let network = match &network_config {
                Some(path) => codex_relay::network::NetworkConfig::read(path).await?,
                None => codex_relay::network::NetworkConfig::default(),
            };
            let mode = if cfg!(target_os = "linux")
                && std::env::var("BRIDGE_SYSTEMD_RESTART").as_deref() == Ok("1")
            {
                admin::RestartMode::Supervisor
            } else {
                let mut args = vec![
                    "--port".into(),
                    port.to_string().into(),
                    "--web-dir".into(),
                    web_dir.clone().into_os_string(),
                ];
                if let Some(path) = network_config {
                    args.extend(["--network-config".into(), path.into_os_string()]);
                }
                if require_admin_token {
                    args.push("--require-admin-token".into());
                }
                if launcher_logs {
                    args.push("--launcher-logs".into());
                }
                admin::RestartMode::Helper(args)
            };
            if launcher_logs {
                let name = if cfg!(windows) {
                    ".cache/rust-admin.pid".to_owned()
                } else {
                    format!(".cache/launcher-{port}.pid")
                };
                std::fs::write(name, format!("{}\n", std::process::id()))?;
            }
            if admin::serve_configured(port, web_dir, network, require_admin_token, Some(mode))
                .await?
            {
                return Ok(ExitCode::from(75));
            }
            return Ok(ExitCode::SUCCESS);
        }
        Action::Launch {
            backend_port,
            desktop_port,
            verify_lan,
        } => {
            desktop::launch(backend_port, desktop_port, verify_lan).await?;
            return Ok(ExitCode::SUCCESS);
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
    Ok(ExitCode::SUCCESS)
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
