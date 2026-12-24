//! Restore the recorded executable without changing the selected version or history.
use super::{Candidate, Manager, Release, Run, read_record};
use crate::{
    error::{Error, Result},
    installation::{Stamp, backend_digest, cache, stamp},
};
use std::path::PathBuf;

pub(crate) struct Repair {
    _staging: tempfile::TempDir,
    replacement: PathBuf,
    verified: Stamp,
    original: Release,
    before: Option<Stamp>,
}

fn changed() -> Error {
    Error::new("CODEX_CHANGED", "修复期间版本文件已变化，请重新检查。")
}

impl Manager {
    pub(crate) async fn prepare_repair(&self, run: &Run, selected: &str) -> Result<Repair> {
        self.check_activation(run)?;
        let original = read_record(&self.root, selected)?;
        let path = self
            .root
            .join("versions")
            .join(selected)
            .join(&original.executable);
        let before = stamp(&path);
        if before.is_some() && backend_digest(&path).await? == original.sha256 {
            self.runtime
                .lock()
                .unwrap()
                .invalid_binaries
                .remove(selected);
            cache::request_check();
            return Err(Error::new("CODEX_INTACT", "程序文件校验正常，无需修复。"));
        }
        self.mark_invalid(selected);
        let (staging, downloaded, installation) =
            self.stage(run, Candidate::by_tag(selected.into())).await?;
        if downloaded.sha256 != original.sha256 {
            return Err(Error::new(
                "CODEX_INTEGRITY",
                "下载的程序与原版本摘要不一致，未替换文件。",
            ));
        }
        let replacement = installation.app_server_executable;
        Ok(Repair {
            _staging: staging,
            verified: stamp(&replacement).ok_or_else(changed)?,
            replacement,
            original,
            before,
        })
    }

    // The caller holds the installation lock and has excluded active workers.
    pub(crate) fn commit_repair(&self, run: &Run, repair: &Repair) -> Result<()> {
        self.check_activation(run)?;
        let selected = &repair.original.version;
        let record = read_record(&self.root, selected)?;
        let path = self
            .root
            .join("versions")
            .join(selected)
            .join(&record.executable);
        if record != repair.original
            || stamp(&path) != repair.before
            || stamp(&repair.replacement).as_ref() != Some(&repair.verified)
        {
            return Err(changed());
        }
        let parent = path.parent().unwrap();
        if !parent.try_exists()? {
            std::fs::create_dir(parent)?;
        }
        // The verified staging directory is on the same volume. Leave the old
        // file and version record untouched if replacement fails.
        std::fs::rename(&repair.replacement, path)?;
        self.runtime
            .lock()
            .unwrap()
            .invalid_binaries
            .remove(selected);
        cache::request_check();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installation::managed::{Action, test_release};
    use std::{fs, sync::Arc};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn missing_or_corrupt_program_can_be_restored_without_switching_or_losing_history() {
        for missing in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let manager = Arc::new(Manager::open(
                root.path().join("managed"),
                root.path().join("launch.json"),
            ));
            let selected = "0.166.0";
            let active = test_release(&manager, selected);
            let shutdown = CancellationToken::new();
            let run = manager.begin(Action::Activate, &shutdown).await.unwrap();
            manager.activate(&run, &active).unwrap();
            manager.record_activation(&run, &active).unwrap();
            run.finish(Ok("activated".into()));
            let record = read_record(&manager.root, selected).unwrap();
            let config = fs::read(&manager.config).unwrap();
            let history = fs::read(manager.root.join("history.json")).unwrap();
            let file = &active.app_server_executable;
            if missing {
                fs::remove_dir_all(file.parent().unwrap()).unwrap();
            } else {
                fs::write(file, "bad data").unwrap();
            }
            let manager = Arc::new(Manager::open(manager.root.clone(), manager.config.clone()));
            let run = manager.begin(Action::Repair, &shutdown).await.unwrap();
            let error = manager
                .validate_installed(&run, selected)
                .await
                .unwrap_err();
            assert_eq!(
                error.code,
                if missing {
                    "INSTALLATION_MISSING"
                } else {
                    "CODEX_INTEGRITY"
                }
            );
            let view = manager.snapshot(Some(&active), |_| false);
            assert_eq!(view.active_version.as_deref(), Some(selected));
            assert!(view.versions[0].needs_repair);
            assert_eq!(
                manager.detach(&run.cancel, selected).unwrap_err().code,
                "CODEX_CURRENT_VERSION"
            );
            let staging = tempfile::tempdir_in(&manager.root).unwrap();
            let replacement = staging.path().join("codex");
            fs::write(&replacement, "test binary").unwrap();
            let repair = Repair {
                verified: stamp(&replacement).unwrap(),
                replacement,
                _staging: staging,
                before: stamp(file),
                original: record,
            };
            manager.cancel(run.id()).unwrap();
            assert_eq!(
                manager.commit_repair(&run, &repair).unwrap_err().code,
                "CODEX_CANCELLED"
            );
            assert_eq!(stamp(file), repair.before);
            drop(run);
            let run = manager.begin(Action::Repair, &shutdown).await.unwrap();
            manager.commit_repair(&run, &repair).unwrap();
            assert_eq!(fs::read(file).unwrap(), b"test binary");
            assert_eq!(fs::read(&manager.config).unwrap(), config);
            assert_eq!(
                fs::read(manager.root.join("history.json")).unwrap(),
                history
            );
            assert!(!manager.snapshot(Some(&active), |_| false).versions[0].needs_repair);
        }
    }
}
