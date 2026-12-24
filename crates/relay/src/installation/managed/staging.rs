//! Only native-codex/staging is disposable. Never enumerate its siblings.
use super::{Installation, Manager, read_json};
use crate::error::{Error, Result};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

// Do not cross filesystems or follow links, including Windows junctions.
fn ordinary(meta: &fs::Metadata, base: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments and returns the effective user ID.
        if meta.uid() != unsafe { libc::geteuid() }
            || meta.dev() != base.dev()
            || (meta.is_file() && meta.nlink() != 1)
        {
            return false;
        }
    }
    #[cfg(not(unix))]
    let _ = base;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_dir() || meta.is_file()
}

fn directory(root: &Path, create: bool) -> Result<PathBuf> {
    let invalid = || Error::new("CODEX_STATE", "托管安装临时目录必须是本机普通目录。");
    let parent = root.symlink_metadata()?;
    if !ordinary(&parent, &parent) || !parent.is_dir() {
        return Err(invalid());
    }
    let dir = root.join("staging");
    if create
        && let Err(error) = fs::create_dir(&dir)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    let meta = dir.symlink_metadata()?;
    if !ordinary(&meta, &parent) || !meta.is_dir() {
        return Err(invalid());
    }
    Ok(dir)
}

pub(super) fn create(root: &Path) -> Result<tempfile::TempDir> {
    Ok(tempfile::tempdir_in(directory(root, true)?)?)
}

// Once the rename commits, the regular staging sweep can finish the removal
// even if the service exits before the first delete attempt.
pub(super) fn retire(root: &Path, version_dir: &Path) -> Result<PathBuf> {
    let trash = directory(root, true)?.join(format!(".remove-{}", uuid::Uuid::new_v4()));
    fs::rename(version_dir, &trash)?;
    Ok(trash)
}

fn selected_in_staging(executable: &Path, staging: &Path) -> Result<bool> {
    if !executable.is_absolute() || executable.starts_with(staging) {
        return Ok(true);
    }
    // A missing program or parent directory need not block unrelated cleanup.
    // Stop at the first existing entry, including a dangling symlink: never
    // skip past a link we cannot resolve or past an ambiguous '..' component.
    for path in executable.ancestors() {
        match path.symlink_metadata() {
            Ok(_) => return Ok(path.canonicalize()?.starts_with(staging.canonicalize()?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && path.file_name().is_some() => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

impl Manager {
    // Avoid taking the admin and installation locks when there is no work.
    pub(crate) fn has_staging(&self) -> bool {
        directory(&self.root, false)
            .is_ok_and(|dir| fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()))
    }

    pub(crate) fn cleanup_staging(
        &self,
        shutdown: &CancellationToken,
        in_use: impl FnOnce(&Path) -> bool,
    ) -> Result<()> {
        let _lock = self.lock_versions()?;
        let dir = directory(&self.root, false)?;
        if shutdown.is_cancelled() || in_use(&dir) {
            return Ok(());
        }
        if let Some(saved) = read_json::<Installation>(&self.config)?
            && selected_in_staging(&saved.app_server_executable, &dir)?
        {
            return Ok(());
        }
        clear_contents(dir, shutdown)
    }
}

// Preflight the whole tree before unlinking anything. No filename, age or
// executable format assumptions: interrupted writes may leave partial files.
fn clear_contents(root: PathBuf, shutdown: &CancellationToken) -> Result<()> {
    let base = root.symlink_metadata()?;
    let mut pending = vec![root];
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata()?;
        if shutdown.is_cancelled() || !ordinary(&meta, &base) {
            return Ok(());
        }
        if meta.is_dir() {
            #[cfg(target_os = "macos")]
            if reserve(&path).is_none() {
                return Ok(());
            }
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
            dirs.push(path);
        } else {
            let Some(guard) = reserve(&path) else {
                return Ok(());
            };
            files.push((path, guard));
        }
    }
    if shutdown.is_cancelled() {
        return Ok(());
    }
    // Keep each handle until unlink. Remove only preflighted entries and
    // empty subdirectories, never staging itself or newly added contents.
    for (path, _guard) in files {
        fs::remove_file(path)?;
    }
    for dir in dirs.into_iter().skip(1).rev() {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn reserve(path: &Path) -> Option<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        fn proc_listpidspath(
            kind: u32,
            info: u32,
            path: *const libc::c_char,
            flags: u32,
            buffer: *mut libc::c_void,
            size: libc::c_int,
        ) -> libc::c_int;
    }
    let name = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut pids = [0i32; 8];
    const PROC_ALL_PIDS: u32 = 1;
    // SAFETY: name is NUL-terminated and the PID buffer is writable for its
    // reported byte length. Both a match and a query failure defer cleanup.
    let bytes = unsafe {
        proc_listpidspath(
            PROC_ALL_PIDS,
            0,
            name.as_ptr(),
            0,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as i32,
        )
    };
    (bytes == 0).then_some(())
}

#[cfg(any(target_os = "linux", windows))]
fn reserve(path: &Path) -> Option<fs::File> {
    // Never truncate. Linux denies writers to a running executable (ETXTBSY)
    // and prevents exec while the handle is held. Windows excludes other
    // readers/writers and denies deleting an image that is still mapped.
    let mut options = fs::OpenOptions::new();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_DELETE: u32 = 4;
        options.share_mode(FILE_SHARE_DELETE);
    }
    options.write(true).open(path).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn reserve(_: &Path) -> Option<()> {
    None
}
