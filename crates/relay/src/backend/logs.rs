//! Process-private app-server diagnostics. Never scan an account home or a workspace.
use crate::error::{Error, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;
mod usage;

const PREFIX: &str = "codex-relay-logs-";
const SUFFIX_LEN: usize = 16;
const OWNER: &str = ".codex-relay-owner-v1";

pub(super) struct Directory {
    lease: Option<File>,
    dir: TempDir,
}

impl Directory {
    pub(super) async fn create(command: &mut Command) -> Result<Self> {
        let logs = Self::create_in(&std::env::temp_dir()).await?;
        // SQLite diagnostics are independent of stderr and RUST_LOG. Leave
        // authentication and the state database in the original native home.
        command.args([
            "-c",
            &format!("log_dir={}", serde_json::to_string(logs.path())?),
        ]);
        Ok(logs)
    }

    async fn create_in(root: &Path) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(PREFIX).rand_bytes(SUFFIX_LEN);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(root)?;
        #[cfg(windows)]
        crate::platform::protect_directory(dir.path()).await?;
        let lease = lock(dir.path(), true)?;
        Ok(Self {
            lease: Some(lease),
            dir,
        })
    }

    pub(super) fn path(&self) -> &Path {
        self.dir.path()
    }

    pub(super) fn started(&mut self, pid: Option<u32>) {
        self.dir.disable_cleanup(true);
        // The lock protects startup and retirement. The PID also protects a
        // surviving child if the relay exits abruptly and loses the lock.
        if let Some(pid) = pid {
            let name = self.path().file_name().unwrap().to_string_lossy();
            let record = format!("{name}\n{pid}\n");
            if self
                .lease
                .as_mut()
                .unwrap()
                .write_all(record.as_bytes())
                .is_err()
            {
                crate::service_log::event!("native_log_owner_write_failed");
            }
        }
    }

    // Only called after the owned process has exited. Retain the path for
    // another stop attempt if the filesystem temporarily refuses removal.
    pub(super) fn remove(&mut self) -> Result<()> {
        self.lease.take();
        match fs::remove_dir_all(self.path()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(Error::new("BACKEND_STOP", "无法清理原生进程的临时日志。"))
            }
            _ => Ok(()),
        }
    }
}

fn lock(dir: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(dir.join(OWNER))?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

fn ordinary(meta: &fs::Metadata, base: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid only reads the current process's effective user ID.
        meta.uid() == unsafe { libc::geteuid() }
            && meta.dev() == base.dev()
            && ((meta.is_dir() && meta.mode() & 0o077 == 0)
                || (meta.is_file() && meta.nlink() == 1))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let _ = base;
        meta.file_attributes() & 0x400 == 0 && (meta.is_file() || meta.is_dir())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (meta, base);
        false
    }
}

fn diagnostic_file(name: &str) -> bool {
    name.strip_prefix("logs_")
        .and_then(|s| s.split_once(".sqlite"))
        .is_some_and(|(version, suffix)| {
            !version.is_empty()
                && version.bytes().all(|b| b.is_ascii_digit())
                && matches!(suffix, "" | "-shm" | "-wal" | "-journal")
        })
}

enum Outcome {
    Skip,
    Busy,
    Removed,
}

fn reclaim(dir: &Path, shutdown: &CancellationToken) -> io::Result<Outcome> {
    let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
        return Ok(Outcome::Skip);
    };
    if !name
        .strip_prefix(PREFIX)
        .is_some_and(|s| s.len() == SUFFIX_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Ok(Outcome::Skip);
    }
    let base = dir.symlink_metadata()?;
    if !base.is_dir() || !ordinary(&base, &base) {
        return Ok(Outcome::Skip);
    }
    let marker = dir.join(OWNER);
    let meta = marker.symlink_metadata()?;
    if !meta.is_file() || !ordinary(&meta, &base) || meta.len() > 80 {
        return Ok(Outcome::Skip);
    }
    let lease = lock(dir, false)?;
    let mut record = String::new();
    (&lease).take(81).read_to_string(&mut record)?;
    let Some(pid) = record
        .strip_prefix(name)
        .and_then(|v| v.strip_prefix('\n'))
        .and_then(|v| v.strip_suffix('\n'))
        .and_then(|v| v.parse::<u32>().ok())
    else {
        return Ok(Outcome::Skip);
    };
    if pid <= 1 {
        return Ok(Outcome::Skip);
    }
    if !usage::exited(pid) {
        return Ok(Outcome::Busy);
    }

    // Preflight the entire directory before unlinking any files. Avoid recursive
    // deletion in the shared temp root, even if a new entry appears during cleanup.
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == OWNER {
            continue;
        }
        let path = entry.path();
        let meta = path.symlink_metadata()?;
        if !entry.file_name().to_str().is_some_and(diagnostic_file)
            || !meta.is_file()
            || !ordinary(&meta, &base)
        {
            return Ok(Outcome::Skip);
        }
        files.push(path);
    }
    {
        let Some(_unused) = usage::reserve(dir, &files) else {
            return Ok(Outcome::Busy);
        };
        if shutdown.is_cancelled() {
            return Ok(Outcome::Skip);
        }
        for file in files {
            fs::remove_file(file)?;
        }
    }
    fs::remove_file(marker)?;
    drop(lease);
    fs::remove_dir(dir)?;
    Ok(Outcome::Removed)
}

fn sweep(root: &Path, shutdown: &CancellationToken) -> io::Result<Vec<PathBuf>> {
    let mut busy = Vec::new();
    for entry in fs::read_dir(root)?.flatten() {
        if shutdown.is_cancelled() {
            break;
        }
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(PREFIX.as_bytes())
        {
            continue;
        }
        let path = entry.path();
        if matches!(reclaim(&path, shutdown), Ok(Outcome::Busy)) {
            busy.push(path);
        }
    }
    Ok(busy)
}

pub(crate) async fn maintain(shutdown: CancellationToken) {
    run(std::env::temp_dir(), shutdown).await;
}

async fn run(root: PathBuf, shutdown: CancellationToken) {
    // The first interval tick is immediate. Never overlap scans or replay missed ticks.
    let mut ticks = tokio::time::interval(Duration::from_secs(3600));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = ticks.tick() => {}
        }
        let root = root.clone();
        let stop = shutdown.clone();
        let Ok(Ok(busy)) = tokio::task::spawn_blocking(move || sweep(&root, &stop)).await else {
            crate::service_log::event!("native_log_sweep_failed");
            continue;
        };
        if busy.is_empty() {
            continue;
        }
        // On a quick restart the relay lock may already be gone while the
        // native group is still exiting. Recheck only these directories once.
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
        let stop = shutdown.clone();
        if tokio::task::spawn_blocking(move || {
            for path in busy {
                if stop.is_cancelled() {
                    break;
                }
                let _ = reclaim(&path, &stop);
            }
        })
        .await
        .is_err()
        {
            crate::service_log::event!("native_log_sweep_failed");
        }
    }
}
