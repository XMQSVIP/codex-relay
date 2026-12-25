#![recursion_limit = "256"]

use clap::Parser;
use codex_app_server::{AppServerRuntimeOptions, AppServerTransport, RemoteControlStartupMode};
use codex_arg0::arg0_dispatch_or_else;
use codex_config::LoaderOverrides;
use codex_protocol::protocol::SessionSource;
use codex_utils_cli::CliConfigOverrides;
use codex_websocket_auth::WebsocketAuthArgs;

use codex_core::build_models_manager;
use codex_core::config::ConfigBuilder;
use codex_login::AuthManager;
use codex_models_manager::bundled_models_response;
use codex_models_manager::manager::RefreshStrategy;
use std::sync::Arc;

// Extracted verbatim from the matching upstream CLI by the build script.
include!("relay_models.rs");

#[derive(Parser)]
enum DebugCommand {
    Models(DebugModelsCommand),
}

#[derive(Parser)]
struct DebugModelsCommand {
    #[arg(long)]
    bundled: bool,
}

#[derive(Parser)]
enum Worker {
    #[command(subcommand)]
    Debug(DebugCommand),
    AppServer {
        #[command(flatten)]
        overrides: CliConfigOverrides,
        #[arg(long, default_value = "stdio://")]
        listen: AppServerTransport,
        #[command(flatten)]
        auth: WebsocketAuthArgs,
    },
}

fn main() -> anyhow::Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!("codex-cli {}+relay.core", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    arg0_dispatch_or_else(|paths| async move {
        let command = Worker::parse();
        if let Worker::Debug(DebugCommand::Models(cmd)) = command {
            return run_debug_models_command(cmd, CliConfigOverrides::default()).await;
        }
        let Worker::AppServer {
            overrides,
            listen,
            auth,
        } = command
        else {
            unreachable!()
        };
        let loader = LoaderOverrides::default();
        let source = SessionSource::VSCode;
        match listen {
            AppServerTransport::Stdio => {
                codex_app_server::in_process::relay_worker::run(paths, overrides, loader, source)
                    .await
            }
            AppServerTransport::WebSocket { bind_address } if bind_address.ip().is_loopback() => {
                let auth = auth.try_into_settings()?;
                anyhow::ensure!(
                    auth.config.is_some(),
                    "loopback probe requires authentication"
                );
                let options = AppServerRuntimeOptions {
                    remote_control_startup_mode: RemoteControlStartupMode::DisabledEphemeral,
                    ..Default::default()
                };
                codex_app_server::run_main_with_transport_options(
                    paths, overrides, loader, false, false, listen, source, auth, options,
                )
                .await?;
                Ok(())
            }
            _ => anyhow::bail!("only stdio and loopback probes are supported"),
        }
    })
}
