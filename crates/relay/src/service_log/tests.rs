use super::*;
use files::{MAX_BYTES, Stream::*};
use std::fs::{self, File};
use std::io::{Seek, Write};

fn old(path: &std::path::Path) {
    File::create(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(8 * 86400))
        .unwrap();
}

#[test]
fn rotates_whole_records_and_keeps_three_per_stream_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let open = || Logs::open(dir.path().to_owned(), 4317).unwrap();
    let path = |s: &str| dir.path().join(format!("launcher-4317.{s}"));
    let active = path("stderr.log");
    let recent = path("stderr.log.1");
    let older = path("stderr.log.2");
    let logs = open();
    logs.append(Stdout, "启动\n".into()).unwrap();
    fs::write(&older, b"discard").unwrap();
    fs::write(&recent, b"retain").unwrap();
    File::create(&active)
        .unwrap()
        .set_len(MAX_BYTES - 4)
        .unwrap();
    logs.append(Stderr, "end\n".into()).unwrap();
    assert_eq!(fs::metadata(&active).unwrap().len(), MAX_BYTES);
    assert_eq!(fs::read(&recent).unwrap(), b"retain");
    logs.append(Stderr, "next\n".into()).unwrap();
    assert_eq!(fs::read(&active).unwrap(), b"next\n");
    assert!(fs::read(&recent).unwrap().ends_with(b"end\n"));
    assert_eq!(fs::read(&older).unwrap(), b"retain");
    assert!(!path("stderr.log.3").exists());
    drop(logs);
    let logs = open();
    logs.append(Stderr, "again\n".into()).unwrap();
    assert_eq!(fs::read(active).unwrap(), b"next\nagain\n");
    assert_eq!(fs::read_to_string(path("stdout.log")).unwrap(), "启动\n");
}

#[test]
fn trims_oversized_existing_logs_and_bounds_a_single_utf8_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("launcher-4317.stdout.log");
    let mut existing = File::create(&path).unwrap();
    existing.set_len(MAX_BYTES + 800).unwrap();
    existing.seek_relative((MAX_BYTES + 800) as i64).unwrap();
    existing.write_all(b"previous\n").unwrap();
    drop(existing);
    let logs = Logs::open(dir.path().to_owned(), 4317).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES);
    assert!(fs::read(&path).unwrap().ends_with(b"previous\n"));
    logs.append(Stdout, "测".repeat(MAX_BYTES as usize / 3 + 2))
        .unwrap();
    let text = fs::read_to_string(path).unwrap();
    assert!(text.len() as u64 <= MAX_BYTES && text.ends_with("[truncated]\n"));
}

#[test]
fn expires_old_files_on_startup_but_skips_busy_ports_and_unrelated_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = |s: &str| dir.path().join(s);
    let open = |port| Logs::open(dir.path().to_owned(), port);
    let busy = open(4318).unwrap();
    assert!(open(4318).is_err());
    let unrelated = [
        "launcher-4317.pid",
        "launcher-4317.lock",
        "launcher-04317.stdout.log",
        "launcher-4317.stderr.log.backup",
        "launcher-4317.stderr.log.3",
        "launcher-4317.other.log",
        "launcher-4318.stdout.log.1",
        "other.log",
    ];
    for name in unrelated {
        old(&path(name));
    }
    old(&path("launcher-4317.stderr.log.1"));
    old(&path("launcher-4319.stderr.log"));
    fs::write(path("launcher-4317.stdout.log.2"), "keep").unwrap();
    let logs = open(4317).unwrap();
    assert!(!path("launcher-4317.stderr.log.1").exists());
    assert!(!path("launcher-4319.stderr.log").exists());
    assert!(path("launcher-4317.stdout.log.2").exists());
    for name in unrelated {
        assert!(path(name).exists(), "{name}");
    }
    drop(busy);
    logs.clean(SystemTime::now()).unwrap();
    assert!(!path("launcher-4318.stdout.log.1").exists());
}

#[test]
fn idle_timer_expires_active_file_and_shutdown_drains_pending_lines() {
    let dir = tempfile::tempdir().unwrap();
    let logs = Logs::open(dir.path().to_owned(), 4317).unwrap();
    let path = dir.path().join("launcher-4317.stderr.log");
    old(&path);
    let (tx, rx) = mpsc::sync_channel(4);
    let worker = thread::spawn(move || run(logs, rx, Duration::from_millis(10)));
    let deadline = Instant::now() + Duration::from_secs(3);
    while path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!path.exists());
    tx.send((Stderr, "last error\n".into())).unwrap();
    drop(tx);
    worker.join().unwrap();
    assert_eq!(fs::read(path).unwrap(), b"last error\n");
}

#[cfg(unix)]
#[test]
fn refuses_linked_log_targets_and_cache_directory() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("preserve");
    let path = dir.path().join("launcher-4317.stdout.log");
    fs::write(&target, "original").unwrap();
    symlink(&target, &path).unwrap();
    assert!(Logs::open(dir.path().to_owned(), 4317).is_err());
    assert!(path.is_symlink());
    fs::remove_file(&path).unwrap();
    fs::hard_link(&target, &path).unwrap();
    assert!(Logs::open(dir.path().to_owned(), 4317).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"original");
    fs::remove_file(&path).unwrap();
    let linked = dir.path().join("linked");
    symlink(dir.path(), &linked).unwrap();
    assert!(Logs::open(linked, 4317).is_err());
}
