//! Only a successful activation retires files. A cancelled install may leave a
//! new, verified binary for the user to activate later, even during a retry.
use super::{Installation, Manager, Release, Run, read_json, version, write_json};
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

// Remember the managed pair across restarts and detours through desktop mode.
// The launch config remains the authority for the actual selected executable.
#[derive(Deserialize, Serialize)]
struct History {
    current: String,
    previous: Option<String>,
    // Version and installation time bind retries to this exact installation.
    retired: BTreeMap<String, u64>,
}

// If the user went back to an older version, don't undo that choice on the
// next daily check. A release newer than the rejected one is still eligible.
pub(super) fn rolled_back(root: &Path, current: &str, candidate: [u64; 3]) -> Result<bool> {
    Ok(read_json::<History>(&root.join("history.json"))?
        .filter(|history| history.current == current)
        .and_then(|history| history.previous)
        .and_then(|previous| version(&previous))
        .is_some_and(|previous| candidate <= previous))
}

pub(super) fn pending(root: &Path, releases: &[Release]) -> Vec<String> {
    let Ok(Some(history)) = read_json::<History>(&root.join("history.json")) else {
        return vec![];
    };
    releases
        .iter()
        .filter(|r| {
            r.version != history.current
                && Some(&r.version) != history.previous.as_ref()
                && history.retired.get(&r.version) == Some(&r.installed_at)
        })
        .map(|r| r.version.clone())
        .collect()
}

impl Manager {
    /// Called after publication, outside admission locks but under install.lock.
    pub(crate) fn record_activation(&self, run: &Run, installation: &Installation) -> Result<()> {
        // A rollback may have just selected an entry queued for deferred removal.
        self.runtime.lock().unwrap().pending_cleanup.clear();
        let view = self.snapshot(Some(installation), |_| false);
        let current = view
            .active_version
            .ok_or_else(|| Error::new("CODEX_STATE", "无法识别已启用的托管版本，已跳过清理。"))?;
        let history_path = self.root.join("history.json");
        let prior = run
            .original_installation()
            .and_then(|old| self.snapshot(Some(&old), |_| false).active_version)
            .filter(|old| old != &current);
        let previous = match prior {
            Some(version) => Some(version),
            None => match read_json::<History>(&history_path)? {
                Some(history) => [Some(history.current), history.previous]
                    .into_iter()
                    .flatten()
                    .find(|v| v != &current && view.versions.iter().any(|r| &r.version == v)),
                // Older installs have no activation history. Keep one local fallback.
                None => view
                    .versions
                    .iter()
                    .filter(|r| r.version != current)
                    .max_by_key(|r| r.installed_at)
                    .map(|r| r.version.clone()),
            },
        };
        // Queue only releases present at this commit. Never rescan for candidates
        // on a timer: a later cancelled or failed upgrade must remain untouched.
        let retired = view
            .versions
            .into_iter()
            .filter(|r| r.version != current && Some(&r.version) != previous.as_ref())
            .map(|r| (r.version, r.installed_at))
            .collect();
        let history = History {
            current,
            previous,
            retired,
        };
        write_json(&history_path, &history)?;
        self.runtime.lock().unwrap().pending_cleanup = history.retired.into_keys().collect();
        Ok(())
    }

    pub(crate) fn pending_cleanup(&self) -> Vec<String> {
        self.runtime.lock().unwrap().pending_cleanup.clone()
    }
}
