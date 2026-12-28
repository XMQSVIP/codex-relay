use super::logs::Directory;
use crate::{
    error::{Error, Result},
    process_tree::ProcessTree,
    rpc::Rpc,
};
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::Child;

struct Process {
    child: Child,
    tree: ProcessTree,
    logs: Option<Directory>,
}

impl Process {
    async fn finish(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            tokio::time::timeout(Duration::from_secs(5), self.child.wait())
                .await
                .map_err(|_| Error::new("BACKEND_STOP", "拥有的后端进程未退出。"))??;
        }
        self.tree.wait().await?;
        if let Some(logs) = &mut self.logs {
            logs.remove()?;
        }
        Ok(())
    }
}

// Own the process from spawn through initialization, including cancelled starts.
pub(super) struct ProcessGuard(Option<Process>);

impl ProcessGuard {
    pub(super) async fn attach(mut child: Child, mut logs: Directory) -> Result<Self> {
        // After spawn a dropped future is no longer proof that the files are idle.
        logs.started(child.id());
        let tree = match ProcessTree::attach(&child) {
            Ok(tree) => tree,
            Err(error) => {
                if child.kill().await.is_ok() {
                    let _ = logs.remove();
                }
                return Err(error);
            }
        };
        Ok(Self(Some(Process {
            child,
            tree,
            logs: Some(logs),
        })))
    }

    #[cfg(all(test, any(unix, windows)))]
    pub(super) fn test(child: Child) -> Self {
        let tree = ProcessTree::attach(&child).unwrap();
        Self(Some(Process {
            child,
            tree,
            logs: None,
        }))
    }

    pub(super) fn child(&mut self) -> Option<&mut Child> {
        self.0.as_mut().map(|p| &mut p.child)
    }

    pub(super) async fn stop(&mut self, rpc: &Rpc) -> Result<()> {
        if let Some(process) = &mut self.0 {
            process.tree.terminate()?;
            rpc.close();
            process.finish().await?;
            self.0 = None;
        }
        Ok(())
    }

    pub(super) fn retire(&mut self, workspace: Option<TempDir>) {
        let Some(mut process) = self.0.take() else {
            return;
        };
        // Capture descendants synchronously before Child::drop can orphan them.
        let terminated = process.tree.terminate();
        let directory = workspace.map(TempDir::keep);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let cleanup = async {
                    terminated?;
                    process.finish().await?;
                    if let Some(path) = directory {
                        std::fs::remove_dir_all(path)?;
                    }
                    Ok::<_, Error>(())
                };
                if let Err(error) = cleanup.await {
                    crate::service_log::event!("native_process_cleanup_failed: {}", error.code);
                }
            });
        } else {
            crate::service_log::event!("native_process_cleanup_unconfirmed");
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.retire(None);
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::Ordering,
    };
    use tokio::process::Command;

    async fn with_logs() -> (Backend, PathBuf) {
        let backend = Backend::test_backend();
        let mut command = Command::new("unused");
        let mut logs = Directory::create(&mut command).await.unwrap();
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(args[0], "-c");
        assert_eq!(
            args[1].to_str().unwrap(),
            format!("log_dir={}", serde_json::to_string(logs.path()).unwrap())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(logs.path()).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        let path = logs.path().to_owned();
        logs.started(Some(backend.pid));
        fs::write(path.join("logs_2.sqlite-wal"), b"fixture").unwrap();
        backend.process.lock().await.0.as_mut().unwrap().logs = Some(logs);
        (backend, path)
    }

    #[tokio::test]
    async fn logs_follow_the_process_across_leases_and_failed_stop() {
        let (first, path) = with_logs().await;
        let (second, other) = with_logs().await;
        assert_ne!(path, other);
        let lease = first.response_activity.read().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), first.stop())
                .await
                .is_err()
        );
        assert!(path.is_dir() && first.alive().await);
        drop(lease);
        first.stop_failure.store(true, Ordering::SeqCst);
        assert!(first.stop().await.is_err());
        assert!(path.is_dir());
        first.stop_failure.store(false, Ordering::SeqCst);
        first.stop().await.unwrap();
        first.stop().await.unwrap();
        assert!(!path.exists());
        assert!(other.join("logs_2.sqlite-wal").is_file() && second.alive().await);
        second.stop().await.unwrap();
        assert!(!other.exists());
    }

    #[tokio::test]
    async fn dropped_backend_reaps_its_logs_and_workspace() {
        let (backend, logs) = with_logs().await;
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().to_owned();
        *backend.response_worker.lock().unwrap() =
            Some(crate::profiles::warm::Worker::new([0; 32], workspace));
        drop(backend);
        tokio::time::timeout(Duration::from_secs(12), async {
            while logs.exists() || path.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "Requires BRIDGE_NATIVE_INSTALLATION; isolated app-server, no model calls"]
    async fn installed_app_server_routes_only_logs_out_of_the_account_home() {
        fn database(dir: &Path, prefix: &str) -> bool {
            fs::read_dir(dir).unwrap().flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(prefix) && name.ends_with(".sqlite")
            })
        }
        let installation = serde_json::from_slice(
            &fs::read(std::env::var_os("BRIDGE_NATIVE_INSTALLATION").unwrap()).unwrap(),
        )
        .unwrap();
        crate::installation::validate(&installation).await.unwrap();
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "analytics.enabled=false\nfeatures.remote_models=false\n",
        )
        .unwrap();
        let backend = Backend::start_direct(&installation, cwd.path(), Some(home.path()))
            .await
            .unwrap();
        let logs = backend
            .process
            .lock()
            .await
            .0
            .as_ref()
            .unwrap()
            .logs
            .as_ref()
            .unwrap()
            .path()
            .to_owned();
        assert!(database(&logs, "logs_"));
        assert!(database(home.path(), "state_"));
        assert!(!database(home.path(), "logs_"));
        backend.stop().await.unwrap();
        assert!(!logs.exists());
        assert!(database(home.path(), "state_"));
        assert!(!database(home.path(), "logs_"));
    }
}
