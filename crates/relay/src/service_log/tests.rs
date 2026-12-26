use super::*;
use files::Stream::*;
const MAX_BYTES: u64 = 5 * 1024 * 1024;
use std::fs::{self, File};
use std::io::{Seek, Write};

fn old(path: &std::path::Path) {
    File::create(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3 * 86400))
        .unwrap();
}

#[test]
fn rotates_whole_records_and_keeps_two_per_stream_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let open = || Logs::open(dir.path().to_owned(), 4317, Config::default()).unwrap();
    let path = |s: &str| dir.path().join(format!("launcher-4317.{s}"));
    let active = path("stderr.log");
    let recent = path("stderr.log.1");
    let older = path("stderr.log.2");
    let logs = open();
    logs.append(Stdout, "启动\n".into()).unwrap();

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
    assert!(!older.exists());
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
    let logs = Logs::open(dir.path().to_owned(), 4317, Config::default()).unwrap();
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
    let open = |port| Logs::open(dir.path().to_owned(), port, Config::default());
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
    assert!(!path("launcher-4317.stdout.log.2").exists());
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
    let logs = Logs::open(dir.path().to_owned(), 4317, Config::default()).unwrap();
    let path = dir.path().join("launcher-4317.stderr.log");
    old(&path);
    let (tx, rx) = mpsc::sync_channel(4);
    let worker = thread::spawn(move || run(logs, rx, Duration::from_millis(10)));
    let deadline = Instant::now() + Duration::from_secs(3);
    while path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!path.exists());
    tx.send(Message::Line(Stderr, "last error\n".into()))
        .unwrap();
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
    assert!(Logs::open(dir.path().to_owned(), 4317, Config::default()).is_err());
    assert!(path.is_symlink());
    fs::remove_file(&path).unwrap();
    fs::hard_link(&target, &path).unwrap();
    assert!(Logs::open(dir.path().to_owned(), 4317, Config::default()).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"original");
    fs::remove_file(&path).unwrap();
    let linked = dir.path().join("linked");
    symlink(dir.path(), &linked).unwrap();
    assert!(Logs::open(linked, 4317, Config::default()).is_err());
}

#[test]
fn clear_is_ordered_and_only_affects_current_port() {
    let dir = tempfile::tempdir().unwrap();
    let logs = Logs::open(dir.path().into(), 4317, Config::default()).unwrap();
    let other = dir.path().join("launcher-4318.stderr.log");
    let backup = dir.path().join("launcher-4317.stdout.log.1");
    fs::write(&other, "keep").unwrap();
    fs::write(&backup, "remove").unwrap();
    let (tx, rx) = mpsc::sync_channel(2);
    let worker = thread::spawn(move || run(logs, rx, Duration::from_secs(60)));
    tx.send(Message::Line(Stdout, "first".into())).unwrap();
    tx.send(Message::Line(Stderr, "second".into())).unwrap();
    control(tx.clone(), Message::Clear).unwrap();
    assert!(!backup.exists());
    assert!(!dir.path().join("launcher-4317.stdout.log").exists());
    assert_eq!(fs::read(other).unwrap(), b"keep");
    tx.send(Message::Line(Stderr, "third".into())).unwrap();
    drop(tx);
    worker.join().unwrap();
    assert_eq!(
        fs::read(dir.path().join("launcher-4317.stderr.log")).unwrap(),
        b"third"
    );
}

#[test]
fn live_rotation_can_reduce_size_and_disable_backups() {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::open(dir.path().into(), 4317, Config::default()).unwrap();
    let path = dir.path().join("launcher-4317.stdout.log");
    let backup = dir.path().join("launcher-4317.stdout.log.1");
    fs::write(&backup, "old").unwrap();
    File::create(&path).unwrap().set_len(MAX_BYTES).unwrap();
    let next = Config {
        file_mib: 1,
        backups: 0,
        ..Config::default()
    };
    logs.configure(next).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), next.bytes());
    logs.append(Stdout, "next".into()).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"next");
    assert!(!backup.exists());
}

#[test]
fn full_queue_drops_debug_without_displacing_an_error() {
    let (tx, rx) = mpsc::sync_channel(1);
    assert!(enqueue(&tx, Message::Line(Stderr, "error".into()), false));
    let worker = thread::spawn(move || enqueue(&tx, Message::Line(Stderr, "debug".into()), true));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(worker.is_finished());
    assert!(worker.join().unwrap());
    assert!(matches!(rx.try_recv(),Ok(Message::Line(Stderr,text)) if text=="error"));
    assert!(rx.try_recv().is_err());
}
