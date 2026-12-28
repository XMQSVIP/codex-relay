use super::*;
use base64::Engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha512};

fn manager(directory: &Path) -> Arc<Manager> {
    let mut manager = Manager::open(
        directory.join("native-codex"),
        directory.join("launch.json"),
    );
    manager.target = Target::new("linux", "x64");
    Arc::new(manager)
}

fn metadata(origin: &url::Url, bytes: &[u8]) -> Value {
    json!({"name":"@openai/codex","version":"0.166.0-linux-x64","os":["linux"],"cpu":["x64"],
        "dist":{"tarball":origin.join("@openai/codex/-/codex-0.166.0-linux-x64.tgz").unwrap().as_str(),
        "integrity":format!("sha512-{}", base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))),"unpackedSize":1024}})
}

pub(crate) fn release(manager: &Manager, selected: &str) -> Installation {
    let directory = manager.root.join("versions").join(selected);
    std::fs::create_dir_all(directory.join("bin")).unwrap();
    let relative = Target::host().unwrap().executable_paths()[0];
    let executable = directory.join(relative);
    std::fs::write(&executable, "test binary").unwrap();
    let hash = super::super::hash_file(&executable).unwrap();
    let release = Release {
        version: selected.into(),
        installed_at: 1,
        executable: relative.into(),
        sha256: hash.clone(),
        integrity: "test".into(),
    };
    write_json(&directory.join("relay-release.json"), &release).unwrap();
    manager.runtime.lock().unwrap().releases.push(release);
    serde_json::from_value(json!({"format":1,"manuallyConfigured":true,"preparedAt":1,
        "desktopExecutable":null,"archive":null,"sourceFiles":[],"nativeClientInfo":{"name":"codex_desktop","title":"Codex Desktop","version":selected},
        "appServerExecutable":executable,"appServerVersion":format!("codex-cli {selected}"),"appServerSha256":hash})).unwrap()
}

#[tokio::test]
async fn first_activation_does_not_infer_a_rollback_from_downloads() {
    let root = tempfile::tempdir().unwrap();
    let manager = manager(root.path());
    release(&manager, "0.167.0");
    release(&manager, "0.168.0");
    let current = release(&manager, "0.166.0");
    let shutdown = CancellationToken::new();
    let run = manager.begin(Action::Activate, &shutdown).await.unwrap();
    manager.activate(&run, &current).unwrap();
    manager.record_activation(&run, &current).unwrap();
    run.finish(Ok("activated".into()));
    assert!(manager.pending_cleanup().is_empty());
    assert!(!retention::rolled_back(&manager.root, "0.166.0", [0, 167, 0]).unwrap());
}

#[test]
fn rejects_unstable_versions_and_untrusted_packages() {
    for value in [
        "../0.1.0",
        "0.1.0/../../",
        "0.1.0-beta",
        "01.2.3",
        "1.2",
        "1.2.3?x",
        "1.2.3\n",
    ] {
        assert!(version(value).is_none(), "{value}");
    }
    let registry = download::Registry::official();
    let origin = url::Url::parse("https://registry.npmjs.org/").unwrap();
    let valid = metadata(&origin, b"fixture");
    assert!(
        download::test_support::parse(&registry, &valid, "0.166.0-linux-x64", linux_x64()).is_ok()
    );
    for (field, value) in [
        ("tarball", json!("https://evil.example/codex.tgz")),
        (
            "tarball",
            json!(
                "https://registry.npmjs.org/@openai/codex/-/codex-0.166.0-linux-x64.tgz?redirect=1"
            ),
        ),
        ("integrity", json!("sha512-aGVsbG8=")),
        ("unpackedSize", json!(download::MAX_UNPACKED_BYTES + 1)),
    ] {
        let mut invalid = valid.clone();
        invalid["dist"][field] = value;
        assert!(
            download::test_support::parse(&registry, &invalid, "0.166.0-linux-x64", linux_x64())
                .is_err()
        );
    }
    let mut wrong_arch = valid;
    wrong_arch["cpu"] = json!(["arm64"]);
    assert!(
        download::test_support::parse(&registry, &wrong_arch, "0.166.0-linux-x64", linux_x64())
            .is_err()
    );
}

#[tokio::test]
async fn publication_rollback_deletion_and_restart_preserve_versions() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    let old = release(&manager, "0.165.0");
    let new = release(&manager, "0.166.0");
    save_installation(&new, &manager.config).unwrap();
    let shutdown = CancellationToken::new();
    let run = manager.begin(Action::Activate, &shutdown).await.unwrap();
    manager.activate(&run, &old).unwrap();
    run.finish(Ok("old version activated".into()));
    let state = manager.snapshot(Some(&old), |_| false);
    assert_eq!(state.active_version.as_deref(), Some("0.165.0"));
    assert_eq!(state.versions.len(), 2);
    let run = manager.begin(Action::Remove, &shutdown).await.unwrap();
    assert_eq!(
        manager.detach(&run.cancel, "0.165.0").unwrap_err().code,
        "CODEX_CURRENT_VERSION"
    );
    let trash = manager.detach(&run.cancel, "0.166.0").unwrap();
    std::fs::remove_dir_all(trash).unwrap();
    run.finish(Ok("removed".into()));
    let reopened = Manager::open(manager.root.clone(), manager.config.clone());
    assert_eq!(reopened.snapshot(Some(&old), |_| false).versions.len(), 1);
    let run = manager.begin(Action::Activate, &shutdown).await.unwrap();
    std::fs::write(&manager.config, b"external change").unwrap();
    assert_eq!(
        manager.activate(&run, &old).unwrap_err().code,
        "CONFIG_CONFLICT"
    );
    assert_eq!(std::fs::read(&manager.config).unwrap(), b"external change");
}

#[tokio::test]
async fn cancellation_drop_and_exclusion_release_the_install_lock() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    let shutdown = CancellationToken::new();
    let run = manager.begin(Action::Install, &shutdown).await.unwrap();
    assert_eq!(
        manager
            .begin(Action::Check, &shutdown)
            .await
            .err()
            .unwrap()
            .code,
        "BUSY"
    );
    let mut other = Manager::open(manager.root.clone(), manager.config.clone());
    other.target = Target::new("linux", "x64");
    assert_eq!(
        Arc::new(other)
            .begin(Action::Check, &shutdown)
            .await
            .err()
            .unwrap()
            .code,
        "BUSY"
    );
    manager.cancel(run.id()).unwrap();
    assert!(run.cancel.is_cancelled());
    // Simulate a concurrent spawn holding a duplicate until it reaches exec.
    #[cfg(unix)]
    let _inherited = run.lock.0.try_clone().unwrap();
    drop(run);
    assert_eq!(
        manager.snapshot(None, |_| false).operation.unwrap().phase,
        "cancelled"
    );
    let run = manager.begin(Action::Check, &shutdown).await.unwrap();
    shutdown.cancel();
    assert_eq!(run.check_cancelled().unwrap_err().code, "CODEX_CANCELLED");
    drop(run);
    assert_eq!(
        manager
            .begin(Action::Check, &shutdown)
            .await
            .err()
            .unwrap()
            .code,
        "CODEX_CANCELLED"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn manually_selected_symlink_still_protects_the_current_version() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    let mut selected = release(&manager, "0.166.0");
    let link = directory.path().join("manual-codex");
    std::os::unix::fs::symlink(&selected.app_server_executable, &link).unwrap();
    selected.app_server_executable = link;
    save_installation(&selected, &manager.config).unwrap();
    assert_eq!(
        manager
            .snapshot(Some(&selected), |_| false)
            .active_version
            .as_deref(),
        Some("0.166.0")
    );
    let run = manager
        .begin(Action::Remove, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        manager.detach(&run.cancel, "0.166.0").unwrap_err().code,
        "CODEX_CURRENT_VERSION"
    );
}

#[tokio::test]
async fn daily_check_is_persisted_and_does_not_install_by_default() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    assert!(manager.due(1));
    let run = manager
        .begin(Action::Check, &CancellationToken::new())
        .await
        .unwrap();
    assert!(!manager.due(u64::MAX));
    {
        let mut state = manager.runtime.lock().unwrap();
        state.cache = Cache {
            auto_upgrade: false,
            github_asset: false,
            latest_version: Some("0.166.0".into()),
            checked_at: Some(100),
            attempted_at: Some(100),
            failed: false,
        };
    }
    manager.save_cache().unwrap();
    run.finish(Ok("checked".into()));
    assert!(!manager.due(100 + DAY_MS - 1));
    assert!(manager.due(100 + DAY_MS));
    assert!(manager.snapshot(None, |_| false).versions.is_empty());
    assert!(!manager.config.exists());
    let mut reopened = Manager::open(manager.root.clone(), manager.config.clone());
    reopened.target = Target::new("linux", "x64");
    assert!(!reopened.due(100 + DAY_MS - 1));
    assert!(
        reopened
            .snapshot(None, |_| false)
            .download_url
            .unwrap()
            .ends_with("codex-0.166.0-linux-x64.tgz")
    );
    reopened.runtime.lock().unwrap().cache.failed = true;
    assert!(!reopened.due(100 + RETRY_MS - 1));
    assert!(reopened.due(100 + RETRY_MS));
}

#[tokio::test]
async fn auto_upgrade_requires_opt_in_and_a_matching_managed_installation() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    let shutdown = CancellationToken::new();
    let active = release(&manager, "0.9.0");
    save_installation(&active, &manager.config).unwrap();
    let run = manager.begin(Action::Check, &shutdown).await.unwrap();
    assert!(!run.start_auto_upgrade("0.10.0").unwrap());
    assert_eq!(
        manager.set_auto_upgrade(true).await.unwrap_err().code,
        "BUSY"
    );
    drop(run);
    manager.set_auto_upgrade(true).await.unwrap();
    let manager = Arc::new(Manager::open(manager.root.clone(), manager.config.clone()));
    assert!(manager.snapshot(None, |_| false).auto_upgrade);
    let run = manager.begin(Action::Check, &shutdown).await.unwrap();
    for version in ["0.8.9", "0.9.0", "0.10.0-rc.1"] {
        assert!(!run.start_auto_upgrade(version).unwrap());
    }
    assert!(run.start_auto_upgrade("0.10.0").unwrap());
    manager.cancel(run.id()).unwrap();
    assert_eq!(
        run.start_auto_upgrade("0.10.0").unwrap_err().code,
        "CODEX_CANCELLED"
    );
    drop(run);

    let mut desktop = active.clone();
    desktop.manually_configured = false;
    desktop.desktop_executable = Some(directory.path().join("desktop"));
    let mut external = active.clone();
    external.app_server_executable = directory.path().join("codex");
    std::fs::copy(
        &active.app_server_executable,
        &external.app_server_executable,
    )
    .unwrap();
    let mut mismatched = active;
    mismatched.app_server_sha256 = "0".repeat(64);
    for install in [Some(desktop), Some(external), Some(mismatched), None] {
        if let Some(install) = install {
            save_installation(&install, &manager.config).unwrap();
        } else {
            std::fs::remove_file(&manager.config).unwrap();
        }
        let run = manager.begin(Action::Check, &shutdown).await.unwrap();
        assert!(!run.start_auto_upgrade("0.10.0").unwrap());
    }
    manager.set_auto_upgrade(false).await.unwrap();
    let reopened = Manager::open(manager.root.clone(), manager.config.clone());
    assert!(!reopened.snapshot(None, |_| false).auto_upgrade);
}

fn github_release(target: Target, v: &str) -> Value {
    json!({"tag_name":format!("rust-v{v}"), "draft":false, "prerelease":false, "assets":[{
        "name":target.asset(), "size":120, "digest":format!("sha256:{}", "ab".repeat(32)),
        "browser_download_url":target.asset_url(v)
    }]})
}

#[tokio::test]
async fn github_latest_precedes_npm_and_only_unavailable_sources_fall_back() {
    use axum::{
        Json,
        http::{StatusCode, Uri},
    };
    const GITHUB: &str = "/repos/openai/codex/releases/latest";
    const NPM: &str = "/@openai/codex/latest";
    let github = github_release(linux_x64(), "0.181.0");
    let mut missing = github.clone();
    missing["assets"] = json!([]);
    let mut invalid = github.clone();
    invalid["assets"][0]["digest"] = json!("sha256:bad");
    for (status, body, expected, from_github) in [
        (StatusCode::OK, github.clone(), Some("0.181.0"), true),
        (
            StatusCode::TOO_MANY_REQUESTS,
            Value::Null,
            Some("0.180.0"),
            false,
        ),
        (StatusCode::OK, missing, Some("0.181.0"), false),
        (StatusCode::OK, invalid, None, false),
        (
            StatusCode::OK,
            github_release(linux_x64(), "0.181.0-beta"),
            None,
            false,
        ),
    ] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let app = axum::Router::new().fallback(move |uri: Uri| {
            log.lock().unwrap().push(uri.path().to_owned());
            let reply = match uri.path() {
                GITHUB => (status, body.clone()),
                NPM => (
                    StatusCode::OK,
                    json!({"name":"@openai/codex","version":"0.180.0"}),
                ),
                _ => (StatusCode::NOT_FOUND, Value::Null),
            };
            async move { (reply.0, Json(reply.1)) }
        });
        let (origin, task) = serve(app).await;
        let directory = tempfile::tempdir().unwrap();
        let mut manager = manager(directory.path());
        Arc::get_mut(&mut manager).unwrap().registry = download::test_support::registry(origin);
        let run = manager
            .begin(Action::Check, &CancellationToken::new())
            .await
            .unwrap();
        let result = manager.check(&run).await;
        if let Some(version) = expected {
            let candidate = result.unwrap();
            assert_eq!(candidate.version, version);
            assert_eq!(candidate.github_asset(), from_github);
            run.finish(Ok("checked".into()));
            let mut reopened = Manager::open(manager.root.clone(), manager.config.clone());
            reopened.target = Some(linux_x64());
            let view = reopened.snapshot(None, |_| false);
            assert_eq!(view.latest_version.as_deref(), expected);
            let url = if from_github {
                linux_x64().asset_url(version)
            } else {
                format!("https://registry.npmjs.org/@openai/codex/-/codex-{version}-linux-x64.tgz")
            };
            assert_eq!(view.download_url, Some(url));
        } else {
            assert_eq!(result.err().unwrap().code, "CODEX_METADATA");
            assert!(manager.snapshot(None, |_| false).latest_version.is_none());
            drop(run);
        }
        let cancelled = manager
            .begin(Action::Check, &CancellationToken::new())
            .await
            .unwrap();
        manager.cancel(cancelled.id()).unwrap();
        assert_eq!(
            manager.check(&cancelled).await.err().unwrap().code,
            "CODEX_CANCELLED"
        );
        assert_eq!(
            *requests.lock().unwrap(),
            if status.is_success() {
                vec![GITHUB]
            } else {
                vec![GITHUB, NPM]
            }
        );
        task.abort();
    }
}

pub(crate) async fn mock_latest(
    manager: &mut Manager,
    latest: &str,
) -> tokio::task::JoinHandle<()> {
    let body = github_release(manager.target.unwrap(), latest);
    let (origin, task) = server(body.to_string().into_bytes()).await;
    manager.registry = download::test_support::registry(origin);
    task
}

async fn server(body: Vec<u8>) -> (url::Url, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new().fallback(move || {
        let body = body.clone();
        async move { body }
    });
    serve(app).await
}

async fn serve(app: axum::Router) -> (url::Url, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (origin, task)
}

#[tokio::test]
async fn downloads_direct_or_through_proxy_and_discards_bad_checksums() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    let run = manager
        .begin(Action::Install, &CancellationToken::new())
        .await
        .unwrap();
    let bytes = b"fixture archive";
    let (origin, task) = server(bytes.to_vec()).await;
    let registry = download::test_support::registry(origin.clone());
    let package = download::test_support::parse(
        &registry,
        &metadata(&origin, bytes),
        "0.166.0-linux-x64",
        linux_x64(),
    )
    .unwrap();
    let downloaded = registry
        .download(&package, &manager.root, &run)
        .await
        .unwrap();
    assert_eq!(std::fs::read(downloaded.path()).unwrap(), bytes);
    drop(downloaded);
    let bad = download::test_support::parse(
        &registry,
        &metadata(&origin, b"different"),
        "0.166.0-linux-x64",
        linux_x64(),
    )
    .unwrap();
    assert_eq!(
        registry
            .download(&bad, &manager.root, &run)
            .await
            .err()
            .unwrap()
            .code,
        "CODEX_INTEGRITY"
    );
    // The origin cannot resolve: success requires the explicitly configured proxy.
    let unreachable = url::Url::parse("http://codex-download.invalid/").unwrap();
    let proxy = download::test_support::proxied(unreachable.clone(), origin.to_string());
    let package = download::test_support::parse(
        &proxy,
        &metadata(&unreachable, bytes),
        "0.166.0-linux-x64",
        linux_x64(),
    )
    .unwrap();
    let downloaded = proxy.download(&package, &manager.root, &run).await.unwrap();
    assert_eq!(std::fs::read(downloaded.path()).unwrap(), bytes);
    drop(downloaded);
    task.abort();
    assert!(proxy.download(&package, &manager.root, &run).await.is_err());
    manager.cancel(run.id()).unwrap();
    assert_eq!(
        registry
            .download(&bad, &manager.root, &run)
            .await
            .err()
            .unwrap()
            .code,
        "CODEX_CANCELLED"
    );
    assert!(!std::fs::read_dir(&manager.root).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".download-")
    }));
}

fn archive_fixture(path: &Path, name: &str, kind: tar::EntryType, payload: &[u8]) {
    let encoder =
        flate2::write::GzEncoder::new(File::create(path).unwrap(), flate2::Compression::default());
    let mut archive = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(0o755);
    header.set_size(payload.len() as u64);
    if kind.is_symlink() {
        header.set_link_name("/tmp/escape").unwrap();
    }
    header.set_cksum();
    archive.append_data(&mut header, name, payload).unwrap();
    archive.into_inner().unwrap().finish().unwrap();
}

#[test]
fn fallback_extracts_only_one_executable_and_rejects_ambiguity() {
    let temp = tempfile::tempdir().unwrap();
    let target = Target::new("windows", "x64").unwrap();
    for duplicate in [false, true] {
        let archive_path = temp.path().join("package.tgz");
        let encoder = flate2::write::GzEncoder::new(
            File::create(&archive_path).unwrap(),
            flate2::Compression::default(),
        );
        let mut builder = tar::Builder::new(encoder);
        let mut files = vec![
            "bin/codex-code-mode-host.exe",
            "bin/codex.exe",
            "codex-resources/voice/bin/unused.dll",
            "codex-path/rg.exe",
        ];
        if duplicate {
            files.push("codex/codex.exe");
        }
        for relative in files {
            let bytes = executable_fixture(target);
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(bytes.len() as u64);
            header.set_cksum();
            let name = format!("package/vendor/{}/{relative}", target.triple);
            builder.append_data(&mut header, name, &bytes[..]).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        let out = temp.path().join(duplicate.to_string());
        let result = archive::extract(&archive_path, &out, target, &CancellationToken::new());
        if duplicate {
            assert_eq!(result.unwrap_err().code, "CODEX_ARCHIVE");
        } else {
            result.unwrap();
            assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
            assert_eq!(std::fs::read_dir(out.join("bin")).unwrap().count(), 1);
            assert_eq!(archive::executable(&out, target).unwrap(), "bin/codex.exe");
        }
    }
}

#[test]
fn archive_rejects_links_wrong_architecture_and_corruption() {
    let directory = tempfile::tempdir().unwrap();
    let archive_path = directory.path().join("native.tgz");
    let target = linux_x64();
    let name = format!("package/vendor/{}/bin/codex", target.triple);
    archive_fixture(&archive_path, &name, tar::EntryType::Symlink, b"");
    assert!(
        archive::extract(
            &archive_path,
            &directory.path().join("bad"),
            target,
            &CancellationToken::new()
        )
        .is_err()
    );
    let mut elf = [0u8; 64];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    elf[18] = 62;
    archive_fixture(&archive_path, &name, tar::EntryType::Regular, &elf);
    let output = directory.path().join("good");
    archive::extract(&archive_path, &output, target, &CancellationToken::new()).unwrap();
    assert_eq!(
        archive::executable(&output, linux_x64()).unwrap(),
        "bin/codex"
    );
    assert!(archive::executable(&output, Target::new("linux", "arm64").unwrap()).is_err());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&archive_path)
        .unwrap();
    file.set_len(file.metadata().unwrap().len() - 8).unwrap();
    assert!(
        archive::extract(
            &archive_path,
            &directory.path().join("truncated"),
            target,
            &CancellationToken::new()
        )
        .is_err()
    );
}

#[tokio::test]
#[ignore = "Downloads official Codex and starts isolated app-server; no account login or model request"]
async fn official_download_install_activate_and_reload() {
    let directory = tempfile::tempdir().unwrap();
    let manager = Arc::new(Manager::open(
        directory.path().join("native-codex"),
        directory.path().join("launch.json"),
    ));
    let run = manager
        .begin(Action::Install, &CancellationToken::new())
        .await
        .unwrap();
    let candidate = manager.check(&run).await.unwrap();
    let checked = manager.snapshot(None, |_| false);
    assert_eq!(checked.latest_version.as_ref(), Some(&candidate.version));
    println!("Selected {}", checked.download_url.unwrap());
    let installed = manager.install(&run, candidate).await.unwrap();
    assert!(!manager.has_staging());
    assert_eq!(
        std::fs::read_dir(
            installed
                .app_server_executable
                .parent()
                .unwrap()
                .parent()
                .unwrap()
        )
        .unwrap()
        .count(),
        2
    );
    let binary = &installed.app_server_executable;
    assert_eq!(
        std::fs::read_dir(binary.parent().unwrap()).unwrap().count(),
        1
    );
    let record = binary
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("relay-release.json");
    let release = read_json::<Release>(&record).unwrap().unwrap();
    println!(
        "Verified {} {}",
        release.version,
        release.integrity.split([':', '-']).next().unwrap()
    );
    manager.activate(&run, &installed).unwrap();
    run.finish(Ok("installed".into()));
    let selected = manager
        .snapshot(Some(&installed), |_| false)
        .active_version
        .unwrap();
    // Exercise the real download/verification path again with only the
    // managed executable missing. All files belong to this temporary root.
    let config = std::fs::read(&manager.config).unwrap();
    std::fs::remove_file(binary).unwrap();
    assert!(manager.snapshot(Some(&installed), |_| false).versions[0].needs_repair);
    let repair_run = manager
        .begin(Action::Repair, &CancellationToken::new())
        .await
        .unwrap();
    let repair = manager
        .prepare_repair(&repair_run, &selected)
        .await
        .unwrap();
    manager.commit_repair(&repair_run, &repair).unwrap();
    drop(repair);
    assert!(!manager.has_staging());
    repair_run.finish(Ok("repaired".into()));
    assert_eq!(std::fs::read(&manager.config).unwrap(), config);
    assert!(!manager.snapshot(Some(&installed), |_| false).versions[0].needs_repair);
    let run = manager
        .begin(Action::Activate, &CancellationToken::new())
        .await
        .unwrap();
    let started = crate::now_ms();
    let revalidated = manager.validate_installed(&run, &selected).await.unwrap();
    assert!(revalidated.prepared_at.as_u64().unwrap() >= started);
    assert!(revalidated.same_runtime(&installed));
    manager.activate(&run, &revalidated).unwrap();
    assert_eq!(
        manager.detach(&run.cancel, &selected).unwrap_err().code,
        "CODEX_CURRENT_VERSION"
    );
    run.finish(Ok("revalidated".into()));
    let reopened = Manager::open(manager.root.clone(), manager.config.clone());
    assert_eq!(
        reopened
            .snapshot(Some(&installed), |_| false)
            .active_version,
        Some(selected)
    );
}

fn linux_x64() -> Target {
    Target::new("linux", "x64").unwrap()
}

pub(crate) fn staged_extraction(manager: &Manager) -> PathBuf {
    std::fs::create_dir_all(&manager.root).unwrap();
    let dir = staging::create(&manager.root).unwrap().keep();
    let target = manager.target.unwrap();
    let binary = dir.join(target.executable_paths()[0]);
    std::fs::create_dir(binary.parent().unwrap()).unwrap();
    std::fs::write(&binary, executable_fixture(target)).unwrap();
    binary
}

#[test]
fn sweep_empties_only_the_dedicated_staging_directory_across_restart() {
    let root = tempfile::tempdir().unwrap();
    let original = manager(root.path());
    assert!(!original.has_staging());
    assert!(!original.root.exists());
    let current = release(&original, "0.180.0");
    save_installation(&current, &original.config).unwrap();
    let orphan = staged_extraction(&original);
    let staging = original.root.join("staging");
    assert!(orphan.starts_with(&staging));
    std::fs::create_dir_all(staging.join("partial/nested/empty")).unwrap();
    std::fs::write(staging.join(".download-incomplete"), "unfinished").unwrap();
    std::fs::write(staging.join("partial/nested/unknown"), "unfinished").unwrap();
    let old = original.root.join(".install-AbC123/bin/codex");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::copy(&orphan, &old).unwrap();
    let history = original.root.join("history.json");
    std::fs::write(&history, "preserve").unwrap();
    drop(original);
    let reopened = manager(root.path());
    assert!(reopened.pending_cleanup().is_empty());
    assert!(reopened.has_staging());
    let cancel = CancellationToken::new();
    cancel.cancel();
    reopened.cleanup_staging(&cancel, |_| false).unwrap();
    assert!(orphan.exists());
    reopened
        .cleanup_staging(&CancellationToken::new(), |_| false)
        .unwrap();
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    assert!(!reopened.has_staging());
    assert!(current.app_server_executable.is_file());
    assert!(old.is_file());
    assert_eq!(std::fs::read_to_string(history).unwrap(), "preserve");
    assert_eq!(
        read_json::<Installation>(&reopened.config).unwrap(),
        Some(current)
    );
}

#[test]
fn interrupted_removal_is_recovered_after_restart_without_touching_a_reinstall() {
    let root = tempfile::tempdir().unwrap();
    let original = manager(root.path());
    let current = release(&original, "0.180.0");
    save_installation(&current, &original.config).unwrap();
    let old = release(&original, "0.179.0");
    let cancel = CancellationToken::new();
    let lock = original.lock_versions().unwrap();
    let trash = original.detach(&cancel, "0.179.0").unwrap();
    assert_eq!(trash.parent().unwrap(), original.root.join("staging"));
    assert!(!old.app_server_executable.exists());
    assert!(trash.join("relay-release.json").is_file());
    // Simulate interruption before remove_dir_all, with no history entry to retry.
    drop(lock);
    drop(original);
    let reopened = manager(root.path());
    assert!(reopened.pending_cleanup().is_empty());
    assert!(reopened.has_staging());
    let reinstalled = release(&reopened, "0.179.0");
    reopened.cleanup_staging(&cancel, |_| false).unwrap();
    assert!(!trash.exists());
    assert!(!reopened.has_staging());
    assert!(current.app_server_executable.is_file());
    assert!(reinstalled.app_server_executable.is_file());
}

#[test]
fn missing_selected_program_outside_staging_does_not_block_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let manager = manager(root.path());
    let current = release(&manager, "0.180.0");
    save_installation(&current, &manager.config).unwrap();
    let exe = &current.app_server_executable;
    std::fs::remove_file(exe).unwrap();
    for missing_parent in [false, true] {
        if missing_parent {
            std::fs::remove_dir(exe.parent().unwrap()).unwrap();
        }
        let orphan = staged_extraction(&manager);
        manager
            .cleanup_staging(&CancellationToken::new(), |_| false)
            .unwrap();
        assert!(!orphan.exists());
        assert!(!exe.exists());
        assert!(manager.snapshot(Some(&current), |_| false).versions[0].needs_repair);
    }
    assert_eq!(
        read_json::<Installation>(&manager.config).unwrap(),
        Some(current)
    );
}

#[test]
fn sweep_does_not_clear_anything_when_staging_is_selected() {
    let root = tempfile::tempdir().unwrap();
    let manager = manager(root.path());
    let mut selected = release(&manager, "0.180.0");
    let orphan = staged_extraction(&manager);
    let binary = staged_extraction(&manager);
    selected.app_server_executable = binary.clone();
    #[cfg(unix)]
    {
        let alias = root.path().join("manual");
        std::os::unix::fs::symlink(&binary, &alias).unwrap();
        selected.app_server_executable = alias;
    }
    save_installation(&selected, &manager.config).unwrap();
    manager
        .cleanup_staging(&CancellationToken::new(), |_| false)
        .unwrap();
    assert!(orphan.exists());
    assert!(binary.exists());
    std::fs::remove_file(&binary).unwrap();
    selected.app_server_executable = binary;
    save_installation(&selected, &manager.config).unwrap();
    manager
        .cleanup_staging(&CancellationToken::new(), |_| false)
        .unwrap();
    assert!(orphan.exists());
}

#[cfg(unix)]
#[test]
fn missing_program_under_aliased_staging_and_dangling_links_are_protected() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let manager = manager(root.path());
    let mut selected = release(&manager, "0.180.0");
    let orphan = staged_extraction(&manager);
    let alias = root.path().join("manual");
    symlink(manager.root.join("staging"), &alias).unwrap();
    selected.app_server_executable = alias.join("missing/bin/codex");
    save_installation(&selected, &manager.config).unwrap();
    let sweep = || manager.cleanup_staging(&CancellationToken::new(), |_| false);
    sweep().unwrap();
    assert!(orphan.exists());
    std::fs::remove_file(&alias).unwrap();
    symlink(root.path().join("gone"), alias).unwrap();
    assert!(sweep().is_err());
    assert!(orphan.exists());
}

#[cfg(unix)]
#[test]
fn staging_never_writes_or_cleans_through_links() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let manager = manager(root.path());
    let outside = root.path().join("external");
    std::fs::create_dir_all(&outside).unwrap();
    let keep = outside.join("important");
    std::fs::write(&keep, "preserve").unwrap();
    std::fs::create_dir_all(&manager.root).unwrap();
    let staging = manager.root.join("staging");
    symlink(&outside, &staging).unwrap();
    assert!(!manager.has_staging());
    assert!(staging::create(&manager.root).is_err());
    let old = release(&manager, "0.179.0");
    assert_eq!(
        manager
            .detach(&CancellationToken::new(), "0.179.0")
            .unwrap_err()
            .code,
        "CODEX_STATE"
    );
    assert!(old.app_server_executable.is_file());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    assert!(
        manager
            .cleanup_staging(&CancellationToken::new(), |_| false)
            .is_err()
    );
    std::fs::remove_file(&staging).unwrap();
    let orphan = staged_extraction(&manager);
    for target in [&outside, &keep] {
        let link = orphan.with_file_name("link");
        symlink(target, &link).unwrap();
        manager
            .cleanup_staging(&CancellationToken::new(), |_| false)
            .unwrap();
        assert!(orphan.exists());
        assert!(link.is_symlink());
        assert_eq!(std::fs::read_to_string(&keep).unwrap(), "preserve");
        std::fs::remove_file(link).unwrap();
    }
}

#[tokio::test]
async fn staging_waits_for_blocking_extraction_even_if_the_run_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    let manager = manager(root.path());
    let run = manager
        .begin(Action::Install, &CancellationToken::new())
        .await
        .unwrap();
    let orphan = staged_extraction(&manager);
    let extracting = run.lock.clone();
    drop(run);
    let sweep = || manager.cleanup_staging(&CancellationToken::new(), |_| false);
    assert_eq!(sweep().unwrap_err().code, "BUSY");
    assert!(orphan.exists());
    drop(extracting);
    sweep().unwrap();
    assert!(!orphan.exists());
}

#[test]
fn sweep_waits_for_an_untracked_native_executable_to_exit() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    // Run this test binary from a staging path, outside the worker registry.
    if std::env::var_os("RELAY_STAGING_CHILD").is_some() {
        println!("child-ready");
        std::io::stdin().read_line(&mut String::new()).unwrap();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let manager = Manager::open(
        root.path().join("native-codex"),
        root.path().join("launch.json"),
    );
    let exe = staged_extraction(&manager);
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let mut child = Command::new(&exe)
        .args([
            "sweep_waits_for_an_untracked_native_executable_to_exit",
            "--nocapture",
        ])
        .env("RELAY_STAGING_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    assert!(
        (&mut output)
            .lines()
            .any(|line| line.unwrap().contains("child-ready"))
    );
    let other = staged_extraction(&manager);
    let sweep = || {
        manager
            .cleanup_staging(&CancellationToken::new(), |_| false)
            .unwrap()
    };
    sweep();
    assert!(exe.exists());
    assert!(other.exists());
    assert!(child.try_wait().unwrap().is_none());
    assert!(child.wait().unwrap().success());
    sweep();
    assert!(!exe.exists());
    assert!(!other.exists());
}

fn executable_fixture(target: Target) -> Vec<u8> {
    let mut bytes = vec![0; 1024];
    let arm = target.arch == "arm64";
    match target.os {
        "macos" => {
            bytes[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
            bytes[4..8].copy_from_slice(&[if arm { 12 } else { 7 }, 0, 0, 1]);
            bytes[12] = 2;
        }
        "windows" => {
            bytes[..2].copy_from_slice(b"MZ");
            bytes[60] = 128;
            bytes[128..132].copy_from_slice(b"PE\0\0");
            bytes[132..134].copy_from_slice(&(if arm { 0xaa64u16 } else { 0x8664 }).to_le_bytes());
            bytes[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        }
        _ => {
            bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            bytes[18] = if arm { 183 } else { 62 };
        }
    }
    bytes
}

#[test]
fn platform_assets_and_binary_headers_are_bound_to_the_host() {
    let origin = url::Url::parse("https://registry.npmjs.org/").unwrap();
    for (os, arch, suffix, triple) in [
        ("windows", "x64", "win32-x64", "x86_64-pc-windows-msvc"),
        ("windows", "arm64", "win32-arm64", "aarch64-pc-windows-msvc"),
        ("macos", "x64", "darwin-x64", "x86_64-apple-darwin"),
        ("macos", "arm64", "darwin-arm64", "aarch64-apple-darwin"),
        ("linux", "x64", "linux-x64", "x86_64-unknown-linux-musl"),
        (
            "linux",
            "arm64",
            "linux-arm64",
            "aarch64-unknown-linux-musl",
        ),
    ] {
        let target = Target::new(os, arch).unwrap();
        assert_eq!(target.triple, triple);
        let version = format!("0.166.0-{suffix}");
        assert_eq!(target.npm_version("0.166.0"), version);
        let mut meta = metadata(&origin, b"fixture");
        meta["version"] = json!(version);
        meta["os"] = json!([suffix.split('-').next().unwrap()]);
        meta["cpu"] = json!([arch]);
        meta["dist"]["tarball"] = json!(format!("{origin}@openai/codex/-/codex-{version}.tgz"));
        assert!(
            download::test_support::parse(&download::Registry::official(), &meta, &version, target)
                .is_ok()
        );
        let temp = tempfile::tempdir().unwrap();
        let bytes = executable_fixture(target);
        let zst = temp.path().join("native.zst");
        std::fs::write(&zst, zstd::encode_all(&bytes[..], 1).unwrap()).unwrap();
        let out = temp.path().join("single");
        archive::decompress(&zst, &out, target, &CancellationToken::new()).unwrap();
        let binary = archive::executable(&out, target).unwrap();
        assert_eq!(
            binary,
            if os == "windows" {
                "bin/codex.exe"
            } else {
                "bin/codex"
            }
        );
        assert_eq!(std::fs::read(out.join(&binary)).unwrap(), bytes);
        let other = Target::new(os, if arch == "arm64" { "x64" } else { "arm64" }).unwrap();
        assert!(archive::executable(&out, other).is_err());
        let tgz = temp.path().join("native.tgz");
        archive_fixture(
            &tgz,
            &format!("package/vendor/{triple}/{binary}"),
            tar::EntryType::Regular,
            &bytes,
        );
        let out = temp.path().join("fallback");
        archive::extract(&tgz, &out, target, &CancellationToken::new()).unwrap();
        assert_eq!(archive::executable(&out, target).unwrap(), binary);
    }
    assert!(Target::new("linux", "ia32").is_none());
    assert!(Target::new("other", "x64").is_none());
}

#[test]
fn single_binary_requires_the_exact_release_and_verified_asset_origin() {
    let target = Target::new("windows", "x64").unwrap();
    let name = "codex-x86_64-pc-windows-msvc.exe.zst";
    let metadata = json!({"tag_name":"rust-v0.166.0", "draft":false, "prerelease": false, "assets":[{
        "name":name,"size":120,"digest":format!("sha256:{}","ab".repeat(32)),
        "browser_download_url":format!("https://github.com/openai/codex/releases/download/rust-v0.166.0/{name}")
    }]});
    let parse = |v: &Value| download::parse_asset(v, "0.166.0", target);
    assert!(parse(&metadata).unwrap().single_binary());
    for (path, value) in [
        ("/tag_name", json!("rust-v0.165.0")),
        ("/draft", json!(true)),
        ("/prerelease", json!(true)),
        ("/assets/0/digest", json!("sha256:bad")),
        (
            "/assets/0/browser_download_url",
            json!("https://example.com/file"),
        ),
        ("/assets/0/size", json!(0)),
    ] {
        let mut wrong = metadata.clone();
        *wrong.pointer_mut(path).unwrap() = value;
        assert_eq!(parse(&wrong).err().unwrap().code, "CODEX_METADATA");
    }
    for origin in [
        "https://example.com",
        "http://release-assets.githubusercontent.com",
        "https://release-assets.githubusercontent.com:4040",
        "https://x@release-assets.githubusercontent.com",
        "https://release-assets.githubusercontent.com",
    ] {
        let url = format!("{origin}/github-production-release-asset/123?q=1")
            .parse()
            .unwrap();
        assert_eq!(
            download::trusted_asset_redirect(&url),
            origin == "https://release-assets.githubusercontent.com"
        );
    }
}

#[test]
fn managed_checks_are_opt_in_on_desktop() {
    let temp = tempfile::tempdir().unwrap();
    let mut manager = Manager::open(temp.path().join("managed"), temp.path().join("config"));
    for os in ["macos", "windows"] {
        manager.target = Target::new(os, "arm64");
        manager.runtime.lock().unwrap().cache.attempted_at = None;
        assert!(!manager.due(100));
        manager.runtime.lock().unwrap().cache.attempted_at = Some(100);
        assert!(manager.due(100 + DAY_MS));
    }
}

#[tokio::test]
async fn install_cannot_downgrade_even_if_the_old_version_is_already_installed() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    let current = release(&manager, "0.180.0");
    let old = release(&manager, "0.179.0");
    save_installation(&current, &manager.config).unwrap();
    let run = manager
        .begin(Action::Install, &CancellationToken::new())
        .await
        .unwrap();
    for selected in ["0.179.0", "0.99.9"] {
        let result = manager
            .install(&run, Candidate::by_tag(selected.into()))
            .await;
        assert_eq!(result.unwrap_err().code, "CODEX_DOWNGRADE");
    }
    assert_eq!(run.original_installation(), Some(current));
    // The list's explicit Activate action is the only rollback path.
    drop(run);
    let run = manager
        .begin(Action::Activate, &CancellationToken::new())
        .await
        .unwrap();
    manager.activate(&run, &old).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_executable_parent_is_never_a_repair_target() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path());
    let installed = release(&manager, "0.166.0");
    let bin = installed.app_server_executable.parent().unwrap();
    std::fs::remove_dir_all(bin).unwrap();
    std::os::unix::fs::symlink(directory.path(), bin).unwrap();
    assert_eq!(
        manager.version_directory("0.166.0").unwrap_err().code,
        "CODEX_STATE"
    );
    assert!(read_record(&manager.root, "0.166.0").is_err());
}
