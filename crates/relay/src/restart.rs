//! Short-lived restart helper. Never initialize accounts, logging or listeners here.
use codex_relay::error::{Error, Result};
use std::{
    ffi::OsString,
    io::{Read, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub fn run(parent: u32, args: Vec<OsString>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let wait = watch(parent)?;
    let mut ready = std::io::stdout();
    ready.write_all(&[1])?;
    ready.flush()?;

    // EOF (e.g. crash, cleanup error or cancelled handshake) is never permission.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut byte = [0];
        if std::io::stdin().read_exact(&mut byte).is_ok() && byte == [1] {
            let _ = sender.send(());
        }
    });
    if receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .is_err()
        || !wait(deadline.saturating_duration_since(Instant::now()))
    {
        return Err(Error::new(
            "RESTART_CANCELLED",
            "未确认清理成功和旧进程退出，已取消重启。",
        ));
    }
    let mut service = Command::new(std::env::current_exe()?);
    service
        .arg("serve")
        .args(args)
        .stdin(Stdio::null())
        // stdout was the private acknowledgement pipe. Keep console diagnostics available.
        .stdout(Stdio::from(std::io::stderr()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        service.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    // The new relay outlives this helper and owns its own exclusive data lock.
    let _service = service.spawn()?;
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn watch(parent: u32) -> Result<impl FnOnce(Duration) -> bool> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: getppid is read-only. The parent remains live until the handshake completes.
    if unsafe { libc::getppid() } as u32 != parent || parent == 0 {
        return Err(Error::new("RESTART_PARENT", "无法确认中转站父进程。"));
    }
    #[cfg(target_os = "macos")]
    // SAFETY: kqueue returns an owned descriptor. Register only NOTE_EXIT for this parent.
    let fd = unsafe {
        let raw = libc::kqueue();
        if raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let fd = OwnedFd::from_raw_fd(raw);
        let change = libc::kevent {
            ident: parent as _,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if libc::kevent(raw, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        fd
    };
    #[cfg(target_os = "linux")]
    // SAFETY: pidfd_open returns a new owned process descriptor on success.
    let fd = unsafe {
        let raw = libc::syscall(libc::SYS_pidfd_open, parent, 0u32);
        if raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        OwnedFd::from_raw_fd(raw as i32)
    };
    Ok(move |remaining: Duration| {
        let mut event = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll receives one live descriptor and one writable entry. Only a
        // process exit makes the pidfd or our single-event kqueue readable.
        unsafe {
            libc::poll(&mut event, 1, remaining.as_millis() as i32) == 1
                && event.revents & libc::POLLIN != 0
        }
    })
}

#[cfg(windows)]
fn watch(parent: u32) -> Result<impl FnOnce(Duration) -> bool> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    // SAFETY: only wait access is requested. The handle is acquired before acknowledgement.
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent) };
    if raw.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: OpenProcess returned a new handle which stays owned through the wait.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    Ok(move |remaining: Duration| unsafe {
        WaitForSingleObject(process.as_raw_handle(), remaining.as_millis() as u32) == WAIT_OBJECT_0
    })
}
