//! Register imported accounts with their requested settings.
use super::{AccountPolicy, Operations};
use crate::error::Result;
use uuid::Uuid;
impl Operations {
    pub(crate) fn settings_revision(&self) -> u64 {
        self.inner.lock().unwrap().settings.revision
    }

    pub(crate) fn check_batch(&self, revision: u64) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        if inner.draining {
            return Err(crate::error::Error::new(
                "SERVICE_DRAINING",
                "服务正在退出。",
            ));
        }
        if !inner.storage_healthy {
            return Err(crate::error::Error::new(
                "OPERATIONS_STORAGE",
                "运行存储异常，暂不能执行批量操作。",
            ));
        }
        if inner.settings.revision != revision {
            return Err(crate::error::Error::new(
                "CONFIG_CONFLICT",
                "配置已被其他操作修改，请刷新后重试剩余项目。",
            ));
        }
        Ok(())
    }

    pub(crate) fn groups_exist(&self, groups: &[Uuid]) -> bool {
        let inner = self.inner.lock().unwrap();
        groups
            .iter()
            .all(|id| inner.settings.groups.iter().any(|group| group.id == *id))
    }

    pub(crate) fn batch_group_names(&self) -> Vec<(Uuid, String)> {
        self.inner
            .lock()
            .unwrap()
            .settings
            .groups
            .iter()
            .map(|g| (g.id, g.name.clone()))
            .collect()
    }

    pub(crate) fn register_import(
        &self,
        id: Uuid,
        name: String,
        input: super::AccountInput,
        groups: Vec<Uuid>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        if groups.is_empty()
            || groups.len() > 64
            || groups
                .iter()
                .any(|id| !next.groups.iter().any(|g| g.id == *id))
            || !AccountPolicy::valid_concurrency(input.max_concurrency)
        {
            return Err(crate::error::Error::new(
                "INVALID_INPUT",
                "导入分组或并发设置无效。",
            ));
        }
        next.accounts.push(AccountPolicy {
            id,
            name,
            group_ids: groups,
            enabled: false,
            max_concurrency: input.max_concurrency,
            proxy: Default::default(),
            location: Default::default(),
            route: None,
            deleting: false,
            disabled_features: vec![],
        });
        Self::save(&mut inner, next, input.revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::{DEFAULT_GROUP, quota::QuotaWindow};
    use std::time::Duration;

    #[test]
    fn batch_checks_do_not_wait_for_quota_aggregation() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let id = Uuid::new_v4();
        ops.register_accounts(&[(id, "fixture".into())]).unwrap();
        let provider=serde_json::from_value(serde_json::json!({
            "id":"test","model":"test","baseUrl":"http://127.0.0.1:9/v1","auth":"none","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]
        })).unwrap();
        ops.set_inference_route(id, ops.settings_revision(), Some(provider))
            .unwrap();
        ops.publish_quota(
            id,
            &ops.configured_provider(id).unwrap(),
            "identity".into(),
            Ok(vec![QuotaWindow {
                bucket: "codex".into(),
                ..Default::default()
            }]),
        )
        .unwrap();
        let guard = ops.quota_db.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = ops.clone();
        let thread = std::thread::spawn(move || {
            let rev = worker.settings_revision();
            worker.check_batch(rev).unwrap();
            assert_eq!(
                worker.check_batch(rev - 1).unwrap_err().code,
                "CONFIG_CONFLICT"
            );
            assert!(worker.groups_exist(&[DEFAULT_GROUP]));
            assert!(!worker.groups_exist(&[Uuid::new_v4()]));
            assert_eq!(worker.batch_group_names().len(), 1);
            tx.send(()).unwrap();
        });
        let ready = rx.recv_timeout(Duration::from_secs(2));
        drop(guard);
        thread.join().unwrap();
        ready.unwrap();
    }

    #[test]
    #[ignore = "synthetic read cost for a 32-account batch, excluding writes and process startup"]
    fn measure_batch_revision_reads() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let accounts = (0..32)
            .map(|i| (Uuid::new_v4(), format!("account {i}")))
            .collect::<Vec<_>>();
        ops.register_accounts(&accounts).unwrap();
        let revision = ops.settings_revision();
        let reads = 2 * accounts.len() + 2;
        assert_eq!(ops.snapshot()["revision"], revision);
        let start = std::time::Instant::now();
        for _ in 0..reads {
            assert_eq!(ops.snapshot()["revision"], revision);
        }
        let snapshots = start.elapsed();
        let start = std::time::Instant::now();
        ops.check_batch(revision).unwrap();
        for _ in 1..reads {
            assert_eq!(ops.settings_revision(), revision);
        }
        crate::service_log::event!(
            "reads={reads} snapshot={snapshots:?} revision={:?}",
            start.elapsed()
        );
    }
}
