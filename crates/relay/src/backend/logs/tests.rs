use super::*;

fn exited_pid() -> u32 {
    #[cfg(unix)]
    let mut child = std::process::Command::new("true").spawn().unwrap();
    #[cfg(windows)]
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/C", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    assert!(child.wait().unwrap().success());
    drop(child);
    assert!(usage::exited(pid));
    pid
}

async fn abandoned(root: &Path, pid: u32) -> PathBuf {
    let mut logs = Directory::create_in(root).await.unwrap();
    logs.started(Some(pid));
    for suffix in ["", "-shm", "-wal", "-journal"] {
        fs::write(
            logs.path().join(format!("logs_2.sqlite{suffix}")),
            b"fixture",
        )
        .unwrap();
    }
    logs.path().to_owned()
}

#[tokio::test]
async fn sweeper_requires_both_an_unlocked_owner_and_an_exited_child() {
    let root = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let dead = exited_pid();
    let mut active = Directory::create_in(root.path()).await.unwrap();
    active.started(Some(dead));
    let path = active.path().to_owned();
    let orphan = abandoned(root.path(), std::process::id()).await;
    let free = abandoned(root.path(), dead).await;
    sweep(root.path(), &stop).unwrap();
    assert!(path.is_dir() && orphan.is_dir());
    assert!(!free.exists());
    drop(active);
    sweep(root.path(), &stop).unwrap();
    assert!(!path.exists() && orphan.is_dir());
}

#[tokio::test]
async fn open_file_unknown_content_and_unmarked_or_invalid_owners_are_preserved() {
    let root = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let dead = exited_pid();
    let path = abandoned(root.path(), dead).await;
    let missing = abandoned(root.path(), dead).await;
    fs::remove_file(missing.join(OWNER)).unwrap();
    let invalid = abandoned(root.path(), dead).await;
    fs::copy(path.join(OWNER), invalid.join(OWNER)).unwrap();
    let held = File::open(path.join("logs_2.sqlite-wal")).unwrap();
    sweep(root.path(), &stop).unwrap();
    assert!(path.join("logs_2.sqlite").exists());
    drop(held);
    fs::write(path.join("unrelated"), b"preserve").unwrap();
    sweep(root.path(), &stop).unwrap();
    assert!(path.join("logs_2.sqlite-wal").exists());
    fs::remove_file(path.join("unrelated")).unwrap();
    sweep(root.path(), &stop).unwrap();
    assert!(!path.exists());
    assert!(missing.join("logs_2.sqlite").exists());
    assert!(invalid.join("logs_2.sqlite").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn never_follows_links_or_removes_part_of_a_suspicious_directory() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let dead = exited_pid();
    let target = abandoned(outside.path(), dead).await;
    symlink(&target, root.path().join(target.file_name().unwrap())).unwrap();
    let path = abandoned(root.path(), dead).await;
    let normal = target.join("logs_2.sqlite");
    let link = path.join("logs_3.sqlite");
    symlink(&normal, &link).unwrap();
    let stop = CancellationToken::new();
    sweep(root.path(), &stop).unwrap();
    assert!(path.join("logs_2.sqlite").exists());
    fs::remove_file(&link).unwrap();
    fs::hard_link(&normal, &link).unwrap();
    sweep(root.path(), &stop).unwrap();
    assert!(path.join("logs_2.sqlite").exists() && normal.exists());
    fs::remove_file(&link).unwrap();
    let owner = path.join(OWNER);
    let original = outside.path().join("owner");
    fs::rename(&owner, &original).unwrap();
    symlink(&original, &owner).unwrap();
    sweep(root.path(), &stop).unwrap();
    assert!(path.join("logs_2.sqlite").exists() && original.exists());
}

#[tokio::test]
async fn immediate_and_hourly_scans_stop_on_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let dead = exited_pid();
    let first = abandoned(root.path(), dead).await;
    let busy = abandoned(root.path(), dead).await;
    let held = File::open(busy.join("logs_2.sqlite")).unwrap();
    let mut second = Directory::create_in(root.path()).await.unwrap();
    second.started(Some(dead));
    let later = second.path().to_owned();
    let stop = CancellationToken::new();
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let task = tokio::spawn(run(root.path().to_owned(), stop.clone()));
    async fn wait_removed(path: &Path, phase: &str) {
        // Even the first interval tick may need the timer driver to advance
        // to its next millisecond. Yielding in a busy loop freezes paused time.
        tokio::time::timeout(Duration::from_secs(10), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{phase} cleanup did not run"));
    }
    wait_removed(&first, "startup").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(busy.exists());
    drop(held);
    drop(second);
    wait_removed(&busy, "delayed retry").await;
    tokio::time::sleep_until(start + Duration::from_secs(3599)).await;
    assert!(later.exists());
    wait_removed(&later, "hourly").await;
    stop.cancel();
    task.await.unwrap();
    tokio::time::resume();
    let pending = abandoned(root.path(), dead).await;
    run(root.path().to_owned(), stop).await;
    assert!(pending.exists());
}
