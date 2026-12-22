//! Installation checks and diagnostic reports.
use crate::{
    backend::{Backend, unused_port},
    error::{Error, Result},
    installation::Installation,
    provider,
    rpc::Rpc,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::PathBuf;

#[cfg(feature = "guard-diagnostics")]
mod guarded;
#[cfg(feature = "guard-diagnostics")]
pub use guarded::{TurnSummary, guard, guarded_turn, stream};

#[cfg(all(test, feature = "guard-diagnostics"))]
pub(crate) use guarded::{Fixture, fixture};

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub id: String,
    pub state: String,
    pub detail: String,
}
impl Check {
    pub fn new(id: &str, passed: bool, detail: &str) -> Self {
        Self {
            id: id.into(),
            state: if passed { "passed" } else { "blocked" }.into(),
            detail: detail.into(),
        }
    }
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub purpose: String,
    pub checked_at: u64,
    pub checks: Vec<Check>,
    pub results: Vec<Value>,
    pub gate: Value,
    pub inference_enabled: bool,
}
impl Report {
    pub fn new(purpose: &str) -> Self {
        Self {
            purpose: purpose.into(),
            checked_at: crate::now_ms(),
            checks: Vec::new(),
            results: Vec::new(),
            gate: json!({"ready":false,"missing":["same_desktop_instance","live_text_before_completion","exact_turn_correlation","confirmed_interrupt","tools_disabled_before_dispatch"]}),
            inference_enabled: false,
        }
    }
    pub fn passed(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.state != "blocked")
    }
}

pub(crate) fn require_guard() -> Result<()> {
    if cfg!(feature = "guard-diagnostics") {
        Ok(())
    } else {
        Err(Error::new(
            "INVALID_INPUT",
            "当前构建未包含 Guard 诊断。请使用启用了 guard-diagnostics 的构建。",
        ))
    }
}

pub async fn isolated_home(prefix: &str) -> Result<(PathBuf, PathBuf)> {
    let home = std::env::current_dir()?
        .join(".cache/probes")
        .join(format!("rust-{prefix}-{}", uuid::Uuid::new_v4()));
    let cwd = home.join("workspace");
    tokio::fs::create_dir_all(&cwd).await?;
    Ok((home, cwd))
}
pub async fn inspect_provider(installation: &Installation) -> Result<Value> {
    let cwd = std::env::current_dir()?.join(".cache/service-workspace");
    tokio::fs::create_dir_all(&cwd).await?;
    let backend = Backend::start(installation, &cwd, None, None, false).await?;
    let result = provider::read(&backend.rpc, &cwd).await;
    backend.stop().await?;
    Ok(
        json!({"purpose":"effective-lan-provider-inspection","provider":result?,"inferenceDispatched":false,"checkedAt":crate::now_ms()}),
    )
}
pub async fn shared(installation: &Installation) -> Result<Report> {
    let (home, cwd) = isolated_home("shared").await?;
    let backend = Backend::start(
        installation,
        &cwd,
        Some(&home),
        Some(unused_port().await?),
        true,
    )
    .await?;
    let mut report = Report::new("rust-isolated-shared-protocol");
    let result=async{
        let account=backend.rpc.request("account/read",json!({"refreshToken":false})).await?;
        report.checks.push(Check::new("isolated_no_account",account["account"].is_null(),"隔离目录没有登录账户。"));
        let wrong=Rpc::connect(backend.endpoint.as_ref().unwrap(),&"x".repeat(64)).await;
        let rejected=wrong.is_err();if let Ok(rpc)=wrong{rpc.close();}
        report.checks.push(Check::new("reject_wrong_token",rejected,"错误令牌在初始化之前被拒绝。"));
        let observer=Rpc::connect(backend.endpoint.as_ref().unwrap(),backend.token.as_ref().unwrap()).await?;
        let initialized = observer.initialize(&backend.client_info).await?;
        report.results.push(json!({"clientInfo":backend.client_info,"userAgent":backend.user_agent,"observerUserAgent":initialized["userAgent"]}));
        let started=backend.rpc.request("thread/start",json!({"cwd":cwd,"ephemeral":true,"approvalPolicy":"never","sandbox":"read-only","dynamicTools":[],"environments":[],"runtimeWorkspaceRoots":[],"selectedCapabilityRoots":[]})).await?;
        let loaded=observer.request("thread/loaded/list",json!({"limit":100})).await?;observer.close();
        report.checks.push(Check::new("two_clients_share_thread",loaded["data"].as_array().is_some_and(|a|a.contains(&started["thread"]["id"])),"两个认证连接可以看到同一内存会话。"));
        report.checks.push(Check::new("thread_permission_acknowledgment",started["approvalPolicy"]=="never"&&started["sandbox"]["type"]=="readOnly","原生后端确认候选权限；不等于所有工具已禁用。"));
        Ok::<(),Error>(())
    }.await;
    if let Err(error) = result {
        report
            .checks
            .push(Check::new(&error.code, false, &error.message));
    }
    backend.stop().await?;
    Ok(report)
}
