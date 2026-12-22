//! Dedicated worker for controlled LAN text streams.
use super::{Profiles, warm};
use crate::{
    backend::Backend,
    error::{Error, Result},
    installation,
};
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

impl Profiles {
    pub async fn stream_lan(
        &self,
        job: &crate::inference::TextJob,
        ops: &crate::operations::Operations,
        sender: tokio::sync::mpsc::Sender<Value>,
        cancel: CancellationToken,
    ) -> Result<crate::streaming::GuardedSummary> {
        let id = job.request.account;
        async {
            if cancel.is_cancelled() {
                return Err(Error::new("STREAM_CANCELLED", "请求在实例启动前已取消。"));
            }
            self.require_source(id, "native-config").await?;
            let (_, mut worker) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Error::new("STREAM_CANCELLED", "请求已取消。")),
                claimed = self.response_slot(id, ops.account_concurrency(id)?, |_| Ok(false)) => claimed?,
            };
            if cancel.is_cancelled() {
                return Err(Error::new("STREAM_CANCELLED", "请求在实例启动前已取消。"));
            }
            let installation = installation::read_with_refresh().await?;
            warm::stop_owned(&mut worker).await?;
            let workspace = self.root.join(id.to_string()).join("workspace");
            let directory = tempfile::Builder::new()
                .prefix("lan-worker-")
                .tempdir_in(&workspace)?;
            let cwd = directory.path().to_path_buf();
            *worker = Some(Arc::new(
                Backend::start_with_proxy(
                    &installation,
                    directory.path(),
                    None,
                    false,
                    &self.account_proxy(id),
                )
                .await?,
            ));
            let backend = worker
                .as_ref()
                .ok_or_else(|| Error::new("WORKER_STOPPED", "实例已停止。"))?;
            self.track_client(id, backend);
            *backend.response_worker.lock().unwrap() = Some(warm::Worker::new([0; 32], directory));
            let result = async {
                let mut provider = crate::provider::read(&backend.rpc, &cwd).await?;
                if !provider.same_route(&job.request.provider) {
                    return Err(Error::new(
                        "ROUTE_CHANGED",
                        "原生提供方配置已变化，请重新启用路由。",
                    ));
                }
                job.request.check_route(ops, &provider, &job.request.model)?;
                provider.model.clone_from(&job.request.model);
                let guard = crate::guard::Guard::lan(
                    &provider,
                    Arc::new(std::sync::atomic::AtomicU32::new(backend.pid)),
                    crate::installation::read_with_refresh()
                        .await?
                        .app_server_executable,
                )
                .await?;
                let guard = guard.with_client(job.client_payload.as_ref(), sender.clone());
                let result = crate::streaming::guarded_stream(
                    &backend.rpc,
                    &guard,
                    crate::streaming::StreamRequest {
                        provider: &provider,
                        cwd: &cwd,
                        prompt: &job.prompt,
                        timeout: std::time::Duration::from_secs(120),
                    },
                    sender,
                    cancel,
                )
                .await;
                guard.close().await;
                result
            }
            .await;
            warm::stop_owned(&mut worker).await?;
            result
        }
        .await
    }
}
