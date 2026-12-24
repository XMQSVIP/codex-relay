use super::*;
use serde_json::json;
use std::path::PathBuf;

#[test]
fn startup_client_info_accepts_observed_identity_and_rejects_unrelated_literals() {
    let package =
        json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1021.31345"});
    // Reduced from application-network-startup-B4Wezh-6.js in 26.1021.
    let source = "let n=[`--print-startup-config`,`--startup-client-info`,JSON.stringify({name:`codex_desktop`,title:`Codex Desktop`,version:t})]";
    for quote in ["`", "\"", "'"] {
        let source = source.replace('`', quote);
        let info = native_client_info(&package, &source).unwrap();
        assert_eq!(
            info,
            NativeClientInfo {
                name: "codex_desktop".into(),
                title: "Codex Desktop".into(),
                version: "26.1021.31345".into(),
            }
        );
    }
    for source in [
        source.replace("--startup-client-info", "--unrelated-option"),
        source.replace("JSON.stringify", "unrelated"),
        source.replace("codex_desktop", "other_client"),
        source.replace("Codex Desktop", "Other Client"),
        "let name=`codex_desktop`,title=`Codex Desktop`,flag=`--startup-client-info`;".into(),
    ] {
        assert!(native_client_info(&package, &source).is_none());
    }
    for (field, value) in [
        ("name", "other-package"),
        ("productName", "Other"),
        ("version", ""),
        ("version", "bad\r\nheader"),
    ] {
        let mut invalid = package.clone();
        invalid[field] = value.into();
        assert!(native_client_info(&invalid, source).is_none());
    }
}

#[test]
fn desktop_identity_accepts_reordered_fields_only_in_recognized_initializers() {
    let package = json!({"name":"openai-codex-electron","productName":"ChatGPT","version":"26.12"});
    let startup = r#"[ '--startup-client-info', JSON . stringify (
        { 'title': "Codex Desktop", version: app.getVersion(), "name": `codex_desktop`, }
    ) ]"#;
    let inline = r#"{ "clientInfo": { version, name: 'codex_desktop', title: "Codex Desktop" } }"#;
    let literal_version = startup.replace("app.getVersion()", "'26.12'");
    for source in [startup, inline, &literal_version] {
        assert_eq!(
            native_client_info(&package, source).unwrap().version,
            "26.12"
        );
    }
    for source in [
        startup.replace("JSON . stringify", "other.stringify"),
        startup.replace("app.getVersion()", ""),
        startup.replace("app.getVersion()", "'other-version'"),
        startup.replace("app.getVersion()", "null"),
        startup.replace("'title'", "'other'"),
        inline.replace("version,", "version, ...other,"),
        inline.replace("version,", "name:'other', version,"),
        inline.replace("version,", ""),
        inline.replace("\"clientInfo\"", "otherclientInfo"),
        inline.replace("'codex_desktop'", "'codex_desktop' + suffix"),
        inline.replace("'codex_desktop'", "'codex_desktop\""),
    ] {
        assert!(native_client_info(&package, &source).is_none(), "{source}");
    }
    let (_dir, archive) = bootstrap_archive_fixture(&[("main.js", startup), ("chunk.js", inline)]);
    assert_eq!(
        inspect_archive(&archive).err().unwrap().code,
        "ASAR_AMBIGUOUS"
    );
}

#[test]
fn archive_inspection_records_startup_identity_and_source_hash() {
    let package = serde_json::to_vec(&json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1021.31345","main":".vite/build/application-network-startup-fixture.js"})).unwrap();
    let source = b"let n=[`--startup-client-info`,JSON.stringify({name:`codex_desktop`,title:`Codex Desktop`,version:t})];const ws=`CODEX_APP_SERVER_WS_URL`,cli=`CODEX_APP_SERVER_FORCE_CLI`;";
    let entry = "application-network-startup-fixture.js";
    let header = serde_json::to_vec(&json!({"files":{
        "package.json":{"offset":"0","size":package.len()},
        ".vite":{"files":{"build":{"files":{entry:{"offset":package.len().to_string(),"size":source.len()}}}}}
    }})).unwrap();
    let aligned = (header.len() + 3) & !3;
    let mut bytes = Vec::new();
    for n in [
        4,
        8 + aligned as u32,
        4 + aligned as u32,
        header.len() as u32,
    ] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    bytes.extend_from_slice(&header);
    bytes.resize(16 + aligned, 0);
    bytes.extend_from_slice(&package);
    bytes.extend_from_slice(source);
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("app.asar");
    std::fs::write(&archive, bytes).unwrap();
    let inspected = inspect_archive(&archive).unwrap();
    assert!(inspected.shared_websocket);
    assert_eq!(inspected.native_client_info.version, "26.1021.31345");
    assert_eq!(inspected.source_files.len(), 2);
    assert!(inspected.source_files.contains(&SourceFile {
        path: format!(".vite/build/{entry}"),
        sha256: hex::encode(Sha256::digest(source)),
    }));
}

#[test]
fn bootstrap_archive_finds_identity_among_chunks_and_rejects_ambiguity() {
    // Reduced from early-bootstrap-824-e56448c7829c41c2.js in 26.1027.
    let source = "async function k(e,t){let r=[\"--print-startup-config\",\"--startup-client-info\",JSON.stringify({name:\"codex_desktop\",title:\"Codex Desktop\",version:t})]}const ws=\"CODEX_APP_SERVER_WS_URL\",cli=\"CODEX_APP_SERVER_FORCE_CLI\";";
    let unrelated = "let name=\"codex_desktop\",title=\"Codex Desktop\";";
    let names: Vec<_> = (0..18)
        .map(|i| format!("early-bootstrap-{i}-fixture.js"))
        .collect();
    let mut scripts: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), unrelated))
        .collect();
    scripts[8].1 = source;
    let (_temp, archive) = bootstrap_archive_fixture(&scripts);
    let inspected = inspect_archive(&archive).unwrap();
    assert!(inspected.shared_websocket);
    assert_eq!(inspected.native_client_info.version, "26.1027.30824");
    assert_eq!(inspected.source_files.len(), 19);
    assert!(inspected.source_files.contains(&SourceFile {
        path: format!(".vite/build/{}", names[8]),
        sha256: hex::encode(Sha256::digest(source.as_bytes())),
    }));

    let (_temp, archive) = bootstrap_archive_fixture(&[("early-bootstrap.js", source)]);
    assert!(inspect_archive(&archive).is_ok());
    scripts[9].1 = source;
    let (_temp, archive) = bootstrap_archive_fixture(&scripts);
    assert_eq!(
        inspect_archive(&archive).err().unwrap().code,
        "ASAR_AMBIGUOUS"
    );
    let (_temp, archive) =
        bootstrap_archive_fixture(&[("early-bootstrap-824-fixture.js", unrelated)]);
    assert_eq!(
        inspect_archive(&archive).err().unwrap().code,
        "NATIVE_CLIENT_INFO"
    );
    let (_temp, archive) = bootstrap_archive_fixture(&[("unrelated.js", source)]);
    assert!(inspect_archive(&archive).is_ok());
}

#[test]
fn archive_discovers_renamed_entry_directory_and_modules_by_content() {
    let source = "clientInfo:{name:`codex_desktop`,title:`Codex Desktop`,version:r};const ws=`CODEX_APP_SERVER_WS_URL`,cli=`CODEX_APP_SERVER_FORCE_CLI`;";
    for main in ["changed/runtime/start.cjs", "start.js"] {
        let directory = main
            .rsplit_once('/')
            .map_or("", |(prefix, _)| &main[..prefix.len() + 1]);
        let chunk = format!("{directory}chunks/arbitrary-new-name.mjs");
        let dependency = format!("{directory}node_modules/dependency/index.js");
        let (_temp, archive) = application_archive_fixture(
            &format!("./{main}"),
            &[(main, ""), (&chunk, source), (&dependency, source)],
        );
        let inspected = inspect_archive(&archive).unwrap();
        assert!(inspected.shared_websocket);
        assert_eq!(inspected.native_client_info.version, "26.1027.30824");
        assert_eq!(inspected.source_files.len(), 3);
    }
    // Identity literals in renderer files outside the entry directory are not startup evidence.
    let (_temp, archive) = application_archive_fixture(
        "runtime/main.js",
        &[("runtime/main.js", ""), ("renderer/app.js", source)],
    );
    assert_eq!(
        inspect_archive(&archive).err().unwrap().code,
        "NATIVE_CLIENT_INFO"
    );
    for main in [
        "",
        "../main.js",
        "/main.js",
        "C:/main.js",
        "runtime/missing.js",
    ] {
        let (_temp, archive) = application_archive_fixture(main, &[("runtime/main.js", source)]);
        assert_eq!(inspect_archive(&archive).err().unwrap().code, "ASAR_ENTRY");
    }
}

#[test]
fn bootstrap_archive_keeps_candidate_count_and_total_size_bounded() {
    let names: Vec<_> = (0..257)
        .map(|i| format!("early-bootstrap-{i}-fixture.js"))
        .collect();
    let scripts: Vec<_> = names.iter().map(|name| (name.as_str(), "")).collect();
    let (_temp, archive) = bootstrap_archive_fixture(&scripts);
    assert_eq!(
        inspect_archive(&archive).err().unwrap().code,
        "ASAR_AMBIGUOUS"
    );
    let package =
        serde_json::to_vec(&json!({"main":".vite/build/early-bootstrap-0-fixture.js"})).unwrap();
    let files: serde_json::Map<_, _> = (0..5)
        .map(|i| {
            (
                format!("early-bootstrap-{i}-fixture.js"),
                json!({"offset":"0","size":32 * 1024 * 1024}),
            )
        })
        .collect();
    let (_temp, archive) = write_archive_fixture(
        json!({"files":{
            "package.json":{"offset":"0","size":package.len()},
            ".vite":{"files":{"build":{"files":files}}}
        }}),
        &package,
    );
    assert_eq!(inspect_archive(&archive).err().unwrap().code, "ASAR_SIZE");
}

fn bootstrap_archive_fixture(scripts: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let paths: Vec<_> = scripts
        .iter()
        .map(|(name, _)| format!(".vite/build/{name}"))
        .collect();
    let scripts: Vec<_> = paths
        .iter()
        .zip(scripts)
        .map(|(path, (_, source))| (path.as_str(), *source))
        .collect();
    application_archive_fixture(&paths[0], &scripts)
}

fn application_archive_fixture(
    main: &str,
    scripts: &[(&str, &str)],
) -> (tempfile::TempDir, PathBuf) {
    let mut contents = serde_json::to_vec(&json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1027.30824","main":main})).unwrap();
    let mut header = json!({"files":{"package.json":{"offset":"0","size":contents.len()}}});
    for (path, source) in scripts {
        let mut parent = &mut header;
        let parts: Vec<_> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            parent = parent["files"]
                .as_object_mut()
                .unwrap()
                .entry(*part)
                .or_insert_with(|| json!({"files":{}}));
        }
        parent["files"][parts[parts.len() - 1]] =
            json!({"offset":contents.len().to_string(),"size":source.len()});
        contents.extend_from_slice(source.as_bytes());
    }
    write_archive_fixture(header, &contents)
}

fn write_archive_fixture(header: Value, contents: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let header = serde_json::to_vec(&header).unwrap();
    let aligned = (header.len() + 3) & !3;
    let mut bytes = Vec::new();
    for n in [
        4,
        8 + aligned as u32,
        4 + aligned as u32,
        header.len() as u32,
    ] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    bytes.extend_from_slice(&header);
    bytes.resize(16 + aligned, 0);
    bytes.extend_from_slice(contents);
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("app.asar");
    std::fs::write(&archive, bytes).unwrap();
    (temp, archive)
}

#[test]
fn native_identity_uses_desktop_package_version_and_requires_known_initializer() {
    let package =
        json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1016.51333"});
    let source = "clientInfo:{name:`codex_desktop`,title:`Codex Desktop`,version:r}";
    let info = native_client_info(&package, source).unwrap();
    assert_eq!(info.version, "26.1016.51333");
    assert_eq!(info.name, "codex_desktop");
    assert!(native_client_info(&package, "").is_none());
    assert!(
        native_client_info(&package, &source.replace("codex_desktop", "unrecognized")).is_none()
    );
    assert!(native_client_info(&json!({"version":"0.163.0"}), source).is_none());
    let mut invalid = package;
    invalid["version"] = "bad\r\nheader".into();
    assert!(native_client_info(&invalid, source).is_none());
}
