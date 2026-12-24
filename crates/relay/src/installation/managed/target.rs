//! Resolve packages on the relay host, independently of the administrator's browser.
use super::{Error, Result};

#[derive(Clone, Copy, Debug)]
pub(super) struct Target {
    pub os: &'static str,
    pub arch: &'static str,
    pub triple: &'static str,
}

impl Target {
    pub fn host() -> Option<Self> {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            _ => return None,
        };
        Self::new(std::env::consts::OS, arch)
    }

    pub fn new(os: &'static str, arch: &'static str) -> Option<Self> {
        let triple = match (os, arch) {
            ("linux", "x64") => "x86_64-unknown-linux-musl",
            ("linux", "arm64") => "aarch64-unknown-linux-musl",
            ("macos", "x64") => "x86_64-apple-darwin",
            ("macos", "arm64") => "aarch64-apple-darwin",
            ("windows", "x64") => "x86_64-pc-windows-msvc",
            ("windows", "arm64") => "aarch64-pc-windows-msvc",
            _ => return None,
        };
        Some(Self { os, arch, triple })
    }

    pub fn npm_os(self) -> &'static str {
        match self.os {
            "windows" => "win32",
            "macos" => "darwin",
            _ => "linux",
        }
    }

    pub fn npm_version(self, version: &str) -> String {
        format!("{version}-{}-{}", self.npm_os(), self.arch)
    }

    pub fn asset(self) -> String {
        let extension = if self.os == "windows" { ".exe" } else { "" };
        format!("codex-{}{extension}.zst", self.triple)
    }

    pub fn asset_url(self, version: &str) -> String {
        format!(
            "https://github.com/openai/codex/releases/download/rust-v{version}/{}",
            self.asset()
        )
    }

    pub fn executable_paths(self) -> [&'static str; 2] {
        if self.os == "windows" {
            ["bin/codex.exe", "codex/codex.exe"]
        } else {
            ["bin/codex", "codex/codex"]
        }
    }
}

pub(super) fn supported(target: Option<Target>) -> Result<Target> {
    target.ok_or_else(|| {
        Error::new(
            "CODEX_PLATFORM",
            "当前系统或架构不支持托管安装，请使用独立模式。",
        )
    })
}
