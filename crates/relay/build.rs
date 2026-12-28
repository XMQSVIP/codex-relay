fn main() {
    const SOURCE: &str = "../../experiments/official-transport/upstream.json";
    println!("cargo:rerun-if-changed={SOURCE}");
    println!("cargo:rerun-if-changed=../../Cargo.lock");
    let info: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(SOURCE).unwrap()).unwrap();
    let version = info["version"].as_str().expect("missing transport version");
    let revision = info["revision"]
        .as_str()
        .expect("missing transport revision");
    // Never advertise a different version in requests and the portable binary.
    let expected = format!("git+https://github.com/openai/codex.git?rev={revision}#{revision}");
    let lock = include_str!("../../Cargo.lock");
    let matches = lock.split("[[package]]").any(|entry| {
        let field = |name: &str, value: &str| {
            let line = format!("{name} = {value:?}");
            entry.lines().any(|item| item == line)
        };
        field("name", "codex-api") && field("source", &expected) && field("version", version)
    });
    assert!(
        matches,
        "Codex 版本与 Cargo.lock 不符，请运行 pnpm upgrade:codex"
    );
    println!("cargo:rustc-env=BRIDGE_OFFICIAL_BUILD_VERSION={version}");
}
