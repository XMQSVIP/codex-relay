//! Listener startup, stop requests and coordinated graceful shutdown.

use super::{AdminState, router};
use crate::error::{Error, Result};
use axum::{Extension, Json, extract::State, http::StatusCode};
use serde_json::{Value, json};
use std::{ffi::OsString, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub enum RestartMode {
    Helper(Vec<OsString>),
    Supervisor,
}

async fn arm_helper(args: &[OsString]) -> Result<tokio::process::ChildStdin> {
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .arg("restart-helper")
        .arg(std::process::id().to_string())
        .arg("--")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    crate::platform::hide(&mut command);
    let mut child = command.spawn()?;
    let mut ready = child.stdout.take().unwrap();
    // The helper acknowledges only after acquiring a kernel handle to this process.
    if !matches!(
        tokio::time::timeout(Duration::from_secs(5), ready.read_u8()).await,
        Ok(Ok(1))
    ) {
        let _ = child.kill().await;
        return Err(Error::new(
            "RESTART_UNAVAILABLE",
            "无法监听当前进程退出，已取消重启。",
        ));
    }
    Ok(child.stdin.take().unwrap())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ServiceAction {
    Stop,
    Restart,
}

async fn request_action(
    state: &AdminState,
    action: ServiceAction,
    mode: Option<&RestartMode>,
) -> Result<(StatusCode, Json<Value>)> {
    // Serialize both actions through the handshake. Dropping an uncommitted pipe cancels restart.
    let mut pipe = state.restart_pipe.lock().await;
    let current = *state.service_action.borrow();
    if let Some(current) = current {
        if current != action {
            return Err(Error::new("SERVICE_SHUTDOWN", "中转站已接受其他退出操作。"));
        }
    } else {
        if action == ServiceAction::Restart {
            match mode {
                Some(RestartMode::Helper(args)) => *pipe = Some(arm_helper(args).await?),
                Some(RestartMode::Supervisor) => (),
                None => {
                    return Err(Error::new(
                        "RESTART_UNAVAILABLE",
                        "当前启动方式不支持自动重启。",
                    ));
                }
            }
        }
        state.service_action.send_replace(Some(action));
    }
    let status = match action {
        ServiceAction::Stop => "stopping",
        ServiceAction::Restart => "restarting",
    };
    Ok((StatusCode::ACCEPTED, Json(json!({"state":status}))))
}

pub(super) async fn stop_service(
    State(state): State<Arc<AdminState>>,
) -> Result<(StatusCode, Json<Value>)> {
    request_action(&state, ServiceAction::Stop, None).await
}

pub(super) async fn restart_service(
    State(state): State<Arc<AdminState>>,
    mode: Option<Extension<Arc<RestartMode>>>,
) -> Result<(StatusCode, Json<Value>)> {
    request_action(
        &state,
        ServiceAction::Restart,
        mode.as_ref().map(|extension| extension.0.as_ref()),
    )
    .await
}

pub async fn serve(port: u16, web: PathBuf) -> Result<()> {
    serve_with_network(port, web, crate::network::NetworkConfig::default(), false).await
}

pub async fn serve_with_network(
    port: u16,
    web: PathBuf,
    network: crate::network::NetworkConfig,
    require_admin_token: bool,
) -> Result<()> {
    serve_configured(port, web, network, require_admin_token, None)
        .await
        .map(|_| ())
}

/// Returns true only when the external service manager must perform the restart.
pub async fn serve_configured(
    port: u16,
    web: PathBuf,
    network: crate::network::NetworkConfig,
    require_admin_token: bool,
    restart: Option<RestartMode>,
) -> Result<bool> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await?;
    let port = listener.local_addr()?.port();
    let token = require_admin_token.then(crate::secret);
    let endpoints = network.validate(port)?;
    // Validate TLS and bind every socket before starting any request processing.
    let mut clients = Vec::new();
    for config in &network.listeners {
        clients.push(crate::network::BoundListener::bind(config).await?);
    }
    let state = AdminState::new_with_network(
        port,
        std::env::current_dir()?.join("data/accounts"),
        token.clone(),
        endpoints.clone(),
    )
    .await?;
    state.tasks.spawn(crate::backend::maintain_log_directories(
        state.shutdown.clone(),
    ));
    // Keep administration and direct API Key routes available during repairs.
    super::native_runtime::watch(&state).await;
    super::activation::start_enabled(&state);
    super::activation::maintain_enabled(&state);
    super::quota::start(&state);
    super::model_trace::maintain(&state);
    super::native_runtime::maintain(&state);
    state.start_official_transport();
    state.tasks.spawn(
        state
            .operations
            .clone()
            .maintain_request_history(state.shutdown.clone()),
    );
    // Bootstrap credentials must remain accessible even at OFF, without entering logs.
    let _link = token
        .as_deref()
        .map(|secret| admin_link(port, secret))
        .transpose()?;
    let mut servers = tokio::task::JoinSet::<Result<()>>::new();
    for client in clients {
        let state = state.clone();
        servers.spawn(async move { client.serve(state.clone(), state.shutdown.clone()).await });
    }
    let admin = state.clone();
    let mut app = router(admin.clone(), web);
    if let Some(mode) = restart {
        app = app.layer(Extension(Arc::new(mode)));
    }
    servers.spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(admin.shutdown.clone().cancelled_owned())
        .await?;
        Ok(())
    });
    crate::service_log::out!("管理界面：http://127.0.0.1:{port}/");
    for endpoint in &endpoints {
        crate::service_log::out!(
            "客户端 API：{}（{}，监听 {}）",
            endpoint.base_url,
            endpoint.transport,
            endpoint.listen
        );
    }
    crate::service_log::out!(
        "后台登录与公网访问可在设置中调整；客户端 API 需调用方 Key。退出时回收本进程管理的实例。"
    );
    let mut server_failure = None;
    let mut actions = state.service_action.subscribe();
    let mut action = ServiceAction::Stop;
    tokio::select! {
        biased;
        Ok(requested) = actions.wait_for(Option::is_some) => { action = requested.unwrap(); },
        result = shutdown_signal() => {
            if result.is_err() {
                server_failure = Some(Error::new("SHUTDOWN_SIGNAL", "无法监听退出信号。"));
            }
        },
        result = servers.join_next() => {
            server_failure = Some(match result {
                Some(Ok(Err(error))) => error,
                _ => Error::new("NETWORK_SERVER_STOPPED", "监听服务意外退出，正在关闭其他入口。"),
            });
        }
    }
    let started = std::time::Instant::now();
    state.shutdown.cancel();
    state.profiles.cancel_inference();
    let mut failure = state.operations.start_shutdown().err();
    while let Some(result) = servers.join_next().await {
        match result {
            Ok(Err(error)) => {
                failure.get_or_insert(error);
            }
            Err(_) => {
                failure.get_or_insert(Error::new("NETWORK_SERVER_STOPPED", "监听服务异常退出。"));
            }
            _ => {}
        }
    }
    state.tasks.close();
    state.tasks.wait().await;
    state.desktop_control.stop().await;
    if let Err(error) = state.profiles.shutdown_checked().await {
        failure.get_or_insert(error);
    }
    crate::service_log::out!("中转站已停止，管理端口 {port}。");
    if let Some(error) = failure {
        return Err(Error::new("SERVICE_CLEANUP_FAILED", &error.to_string()));
    }
    if let Some(error) = server_failure {
        return Err(error);
    }
    if action != ServiceAction::Restart {
        return Ok(false);
    }
    if started.elapsed() >= Duration::from_secs(60) {
        return Err(Error::new(
            "SERVICE_CLEANUP_FAILED",
            "清理超时，已取消自动重启。",
        ));
    }
    if let Some(mut pipe) = state.restart_pipe.lock().await.take() {
        pipe.write_u8(1).await?;
        return Ok(false);
    }
    Ok(true)
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

fn admin_link(port: u16, token: &str) -> std::io::Result<Option<tempfile::NamedTempFile>> {
    use std::io::{IsTerminal, Write};
    let link = format!("http://127.0.0.1:{port}/#token={token}");
    if std::io::stdout().is_terminal() {
        println!("管理登录链接：{link}");
        return Ok(None);
    }
    let mut file = tempfile::Builder::new()
        .prefix(&format!("admin-{port}-"))
        .tempfile_in("data")?;
    writeln!(file, "{link}")?;
    println!("管理登录链接文件：{}", file.path().display());
    Ok(Some(file))
}
