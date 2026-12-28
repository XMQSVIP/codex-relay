//! A failed lookup or a reused PID must defer reclamation.
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub(super) fn exited(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // The backend starts its own session. Signal zero only tests existence.
    [pid, -pid].into_iter().all(|id| {
        // SAFETY: no actual signal is delivered, even to a reused process group.
        (unsafe { libc::kill(id, 0) == -1 })
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
}

#[cfg(windows)]
pub(super) fn exited(pid: u32) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    // SAFETY: request wait-only access, and close a successful handle exactly once.
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        return std::io::Error::last_os_error().raw_os_error()
            == Some(ERROR_INVALID_PARAMETER as i32);
    }
    // SAFETY: the non-null process handle remains owned through the zero-time wait.
    let _handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    unsafe { WaitForSingleObject(raw, 0) == WAIT_OBJECT_0 }
}

#[cfg(not(any(unix, windows)))]
pub(super) fn exited(_: u32) -> bool {
    false
}

#[cfg(target_os = "macos")]
pub(super) fn reserve(dir: &Path, files: &[PathBuf]) -> Option<()> {
    crate::platform::macos::path_unused(dir)?;
    for path in files {
        crate::platform::macos::path_unused(path)?;
    }
    Some(())
}

#[cfg(windows)]
pub(super) fn reserve(_: &Path, files: &[PathBuf]) -> Option<Vec<std::fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    // Exclude other readers and writers. Keep these handles until unlink.
    const FILE_SHARE_DELETE: u32 = 4;
    files
        .iter()
        .map(|path| {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_DELETE)
                .open(path)
                .ok()
        })
        .collect()
}

#[cfg(target_os = "linux")]
pub(super) fn reserve(dir: &Path, _: &[PathBuf]) -> Option<()> {
    use std::{fs, io, os::unix::fs::MetadataExt};
    let dir = dir.canonicalize().ok()?;
    let uid = dir.metadata().ok()?.uid();
    // Only reached for an unlocked, marked directory with a dead native PID.
    // Check the owning user's open files and working directories, including
    // descendants that may have left the original session. Ignore exited tasks.
    let owner = dir.join(super::OWNER);
    let unused = |path: &Path| match fs::read_link(path) {
        Ok(target) => target == owner || !target.starts_with(&dir),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    };
    for entry in fs::read_dir("/proc").ok()? {
        let entry = entry.ok()?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        match entry.metadata() {
            Ok(meta) if meta.uid() != uid => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
            _ => {}
        }
        let process = entry.path();
        if !unused(&process.join("cwd")) {
            return None;
        }
        let fds = match fs::read_dir(process.join("fd")) {
            Ok(fds) => fds,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for fd in fds {
            let path = fd.ok()?.path();
            if !unused(&path) {
                return None;
            }
        }
    }
    Some(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) fn reserve(_: &Path, _: &[PathBuf]) -> Option<()> {
    None
}
