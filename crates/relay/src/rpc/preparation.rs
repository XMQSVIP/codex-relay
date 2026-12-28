//! Only concurrent reads of the same host configuration can share work.
//! Login status, provider checks, caller authorization and turns remain separate.
use super::Rpc;
use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::{OnceCell, Semaphore, SemaphorePermit};

// A burst of thread/start calls can delay both new threads and notifications
// for running turns on the same app-server. Do not gate the turns themselves.
const STARTS_PER_HOST: usize = 4;
type ConfigRead = OnceCell<Result<Value>>;

pub(super) struct Preparation {
    starts: Semaphore,
    config: Mutex<Option<(PathBuf, Weak<ConfigRead>)>>,
}

impl Default for Preparation {
    fn default() -> Self {
        Self {
            starts: Semaphore::new(STARTS_PER_HOST),
            config: Mutex::new(None),
        }
    }
}

impl Rpc {
    // Speculative work must never queue behind real thread starts.
    pub(super) fn try_start_permit(&self) -> Result<SemaphorePermit<'_>> {
        self.inner
            .preparation
            .starts
            .try_acquire()
            .map_err(|_| Error::new("RPC_BACKPRESSURE", "原生线程启动名额已满，跳过预连。"))
    }

    pub(super) async fn start_permit(&self) -> Result<SemaphorePermit<'_>> {
        let closed = || Error::new("RPC_CLOSED", "原生连接已关闭。");
        tokio::select! {
            biased;
            _ = self.closed() => Err(closed()),
            result = self.inner.preparation.starts.acquire() => result.map_err(|_| closed()),
            _ = tokio::time::sleep(Duration::from_secs(15)) =>
                Err(Error::new("RPC_BACKPRESSURE", "等待原生线程启动超时，未发送请求。")),
        }
    }

    pub(crate) async fn provider_config(&self, cwd: &Path) -> Result<Value> {
        let read = {
            let mut slot = self.inner.preparation.config.lock().unwrap();
            slot.as_ref()
                .filter(|(path, _)| path.as_os_str() == cwd.as_os_str())
                .and_then(|(_, weak)| weak.upgrade())
                .filter(|read| !read.initialized())
                .unwrap_or_else(|| {
                    let read = Arc::new(OnceCell::new());
                    *slot = Some((cwd.to_owned(), Arc::downgrade(&read)));
                    read
                })
        };
        // A cancelled initializer leaves the cell available to a waiting reader.
        // No TTL: even the very next non-overlapping read hits the host again.
        read.get_or_init(|| self.request("config/read", json!({"cwd":cwd,"includeLayers":false})))
            .await
            .clone()
    }
}
