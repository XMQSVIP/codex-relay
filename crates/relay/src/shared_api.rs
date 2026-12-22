//! API sessions attached to the owned desktop backend, never desktop threads.
use crate::{
    backend::Backend,
    error::{Error, Result},
    installation::Installation,
    operations::{DESKTOP_ACCOUNT, Operations},
    provider,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

pub struct SharedApi {
    session: Mutex<Option<Session>>,
    quarantined: AtomicBool,
    pub operations: Arc<Operations>,
}

#[cfg(feature = "guard-diagnostics")]
mod guarded;

#[derive(Clone)]
struct Session {
    backend: Arc<Backend>,
    #[cfg(feature = "guard-diagnostics")]
    installation: Installation,
    cwd: PathBuf,
    cancel: CancellationToken,
    #[cfg(all(test, feature = "guard-diagnostics"))]
    fixture: Option<String>,
}
impl SharedApi {
    pub fn new(operations: Arc<Operations>) -> Self {
        Self {
            session: Mutex::new(None),
            quarantined: AtomicBool::new(false),
            operations,
        }
    }
    pub async fn attach(
        &self,
        backend: Arc<Backend>,
        _installation: Installation,
        cancel: CancellationToken,
    ) -> Result<()> {
        let cwd = std::env::current_dir()?.join(".cache/shared-api-workspace");
        tokio::fs::create_dir_all(&cwd).await?;
        *self.session.lock().unwrap() = Some(Session {
            backend,
            #[cfg(feature = "guard-diagnostics")]
            installation: _installation,
            cwd,
            cancel,
            #[cfg(all(test, feature = "guard-diagnostics"))]
            fixture: None,
        });
        self.quarantined.store(false, Ordering::SeqCst);
        Ok(())
    }
    pub fn detach(&self) {
        self.session.lock().unwrap().take();
        let _ = self.operations.sync_desktop_route(None);
    }
    pub async fn check(&self) -> Result<Value> {
        let session = self.session()?;
        let value = session
            .backend
            .rpc
            .request("account/read", json!({"refreshToken":false}))
            .await?;
        Ok(
            json!({"accountId":DESKTOP_ACCOUNT,"pid":session.backend.pid,"credentialsLoaded":!value["account"].is_null(),"inferenceDispatched":false}),
        )
    }
    fn session(&self) -> Result<Session> {
        if self.quarantined.load(Ordering::SeqCst) {
            return Err(Error::new(
                "SHARED_API_CLEANUP",
                "上次 API 轮次未确认清理；共享 API 已暂停，请保存桌面工作后重启共享连接。",
            ));
        }
        self.session
            .lock()
            .unwrap()
            .clone()
            .filter(|s| !s.cancel.is_cancelled())
            .ok_or_else(|| Error::new("SHARED_NOT_CONNECTED", "桌面共享连接尚未就绪。"))
    }
    pub async fn refresh(&self, connected: bool) -> Result<Option<provider::Provider>> {
        if !connected {
            self.operations.sync_desktop_route(None)?;
            return Ok(None);
        }
        let session = self.session()?;
        let result = provider::read(&session.backend.rpc, &session.cwd).await;
        self.operations
            .sync_desktop_route(result.as_ref().ok().cloned())?;
        result.map(Some)
    }
}
