//! Compiled inside the pinned codex-app-server crate. Each worker owns one
//! CODEX_HOME, proxy environment and runtime for the lifetime of its process.
use super::{InProcessClientHandle, InProcessServerEvent, InProcessStartArgs, start_uninitialized};
use crate::config_manager::ConfigManager;
use codex_app_server_protocol::{ClientRequest, JSONRPCMessage};
use codex_arg0::Arg0DispatchPaths;
use codex_config::{LoaderOverrides, NoopThreadConfigLoader};
use codex_core::config::find_codex_home;
use codex_exec_server::{EnvironmentManager, ExecServerRuntimeOptions};
use codex_feedback::CodexFeedback;
use codex_protocol::protocol::SessionSource;
use codex_utils_cli::CliConfigOverrides;
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub async fn run(
    arg0_paths: Arg0DispatchPaths,
    overrides: CliConfigOverrides,
    loader: LoaderOverrides,
    session_source: SessionSource,
) -> anyhow::Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let line = lines
        .next_line()
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing initialize"))?;
    let ClientRequest::Initialize { request_id, params } = serde_json::from_str(&line)? else {
        anyhow::bail!("expected initialize");
    };
    let home = find_codex_home()?;
    let cli_overrides = overrides.parse_overrides().map_err(anyhow::Error::msg)?;
    let policy = super::EmbeddedNetworkPolicy::load(&loader).await;
    let manager = ConfigManager::new(
        home.to_path_buf(),
        cli_overrides.clone(),
        loader.clone(),
        false,
        Default::default(),
        arg0_paths.clone(),
        Arc::new(NoopThreadConfigLoader),
    )
    .with_embedded_network_policy(policy.clone());
    let mut config = manager
        .load_managed_startup_config(Some(std::env::current_dir()?), None)
        .await?
        .config?;
    policy.activate(&mut config);
    let paths = ExecServerRuntimeOptions::from_optional_paths(
        arg0_paths.codex_self_exe.clone(),
        arg0_paths.codex_linux_sandbox_exe.clone(),
    )?;
    #[cfg(target_os = "macos")]
    let paths = paths.with_allowed_symlinked_codex_home(
        codex_config::allowed_symlinked_codex_home(&config.config_layer_stack, &config.codex_home),
    );
    let environment = EnvironmentManager::from_codex_home(
        home,
        Some(paths),
        policy.bind(config.http_client_factory()),
    )
    .await?;
    let state_db = codex_rollout::state_db::try_init(&config).await?;
    // The public start() consumes the initialize result. Forward the actual
    // result, including userAgent, and let the relay send initialized once.
    let mut client = Box::pin(start_uninitialized(InProcessStartArgs {
        arg0_paths,
        config: Arc::new(config),
        cli_overrides,
        loader_overrides: loader,
        strict_config: false,
        cloud_config_bundle: manager.current_managed_config_loader(),
        embedded_network_policy: policy,
        thread_config_loader: Arc::new(NoopThreadConfigLoader),
        feedback: CodexFeedback::new(),
        log_db: None,
        state_db: Some(state_db),
        environment_manager: Arc::new(environment),
        config_warnings: Vec::new(),
        session_source,
        enable_codex_api_key_env: false,
        initialize: params.clone(),
        channel_capacity: 512,
    }))
    .await?;
    let result = pump(
        &mut client,
        lines,
        ClientRequest::Initialize { request_id, params },
    )
    .await;
    client.shutdown().await?;
    result
}

async fn pump(
    client: &mut InProcessClientHandle,
    mut lines: tokio::io::Lines<BufReader<tokio::io::Stdin>>,
    first: ClientRequest,
) -> anyhow::Result<()> {
    let sender = client.sender();
    let request = |req: ClientRequest| {
        let sender = sender.clone();
        async move {
            let id = req.id().clone();
            sender.request(req).await.map(|reply| match reply {
                Ok(result) => json!({"id": id, "result": result}),
                Err(error) => json!({"id": id, "error": error}),
            })
        }
        .boxed()
    };
    let mut pending = FuturesUnordered::new();
    pending.push(request(first));
    let mut stdout = tokio::io::stdout();
    loop {
        // Poll requests before reading another line to preserve submission order.
        // Never wait for a reply while the core may need a tool/auth callback.
        let output: Value = tokio::select! {
            biased;
            Some(reply) = pending.next(), if !pending.is_empty() => reply?,
            event = client.next_event() => match event {
                Some(InProcessServerEvent::ServerRequest(req)) => serde_json::to_value(req)?,
                Some(InProcessServerEvent::ServerNotification(msg)) => serde_json::to_value(msg)?,
                _ => anyhow::bail!("core event stream interrupted"),
            },
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                match serde_json::from_str::<JSONRPCMessage>(&line)? {
                    JSONRPCMessage::Response(r) => sender.respond_to_server_request(r.id, r.result)?,
                    JSONRPCMessage::Error(e) => sender.fail_server_request(e.id, e.error)?,
                    JSONRPCMessage::Notification(_) => sender.notify(serde_json::from_str(&line)?)?,
                    JSONRPCMessage::Request(r) => {
                        let id = r.id.clone();
                        if pending.len() >= 512 {
                            emit(&mut stdout, json!({"id": id, "error": {"code": -32001, "message": "worker busy"}})).await?;
                        } else if let Ok(req) = ClientRequest::try_from(r) {
                            pending.push(request(req));
                        } else {
                            emit(&mut stdout, json!({"id": id, "error": {"code": -32600, "message": "invalid request"}})).await?;
                        }
                    }
                }
                continue;
            }
        };
        emit(&mut stdout, output).await?;
    }
}

async fn emit(stdout: &mut tokio::io::Stdout, output: Value) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(&output)?;
    bytes.push(b'\n');
    stdout.write_all(&bytes).await?;
    stdout.flush().await?;
    Ok(())
}
