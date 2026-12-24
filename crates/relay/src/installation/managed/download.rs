//! Prefer the single compressed executable. The official npm package is a fallback
//! for hosts without GitHub access. Neither source may supply executable URLs.
use super::{Run, Target, cancelled, version};
use crate::error::{Error, Result};
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

pub(super) const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_METADATA: usize = 1024 * 1024;

pub(super) struct Registry {
    github: url::Url,
    origin: url::Url,
    proxy: crate::app_server_proxy::ProxyConfig,
}
// Only a version and a source flag reach disk. Keep the verified digest and size
// from /latest for installation within this operation, never an arbitrary URL.
pub(crate) struct Candidate {
    pub version: String,
    pub(super) source: Source,
}

pub(super) enum Source {
    Github(Package),
    Npm,
    ByTag,
}

impl Candidate {
    pub(crate) fn by_tag(version: String) -> Self {
        Self {
            version,
            source: Source::ByTag,
        }
    }

    pub(super) fn github_asset(&self) -> bool {
        matches!(self.source, Source::Github(_))
    }
}

pub(super) struct Package {
    url: url::Url,
    digest: Vec<u8>,
    pub integrity: String,
    unpacked_size: u64,
    // GitHub publishes an exact compressed size and SHA-256 for its .zst asset.
    asset_size: Option<u64>,
}

impl Package {
    pub(super) fn single_binary(&self) -> bool {
        self.asset_size.is_some()
    }
}

impl Registry {
    pub(super) fn official() -> Self {
        Self {
            github: url::Url::parse("https://api.github.com/").unwrap(),
            origin: url::Url::parse("https://registry.npmjs.org/").unwrap(),
            proxy: Default::default(),
        }
    }

    async fn client(&self, asset: bool) -> Result<reqwest::Client> {
        self.proxy
            .resolved()
            .await
            .map_err(|_| network_error())?
            .client_builder()
            .map_err(|_| network_error())?
            .https_only(self.origin.scheme() == "https")
            .redirect(if asset {
                reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() == 1 && trusted_asset_redirect(attempt.url()) {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                })
            } else {
                reqwest::redirect::Policy::none()
            })
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(20 * 60))
            .user_agent(concat!("codex-relay/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| network_error())
    }

    async fn metadata(&self, suffix: &str, cancel: &CancellationToken) -> Result<Value> {
        let url = self
            .origin
            .join(&format!("@openai/codex/{suffix}"))
            .map_err(|_| invalid_metadata())?;
        self.read_metadata(url, cancel).await
    }

    async fn read_metadata(&self, url: url::Url, cancel: &CancellationToken) -> Result<Value> {
        let client = self.client(false).await?;
        let mut response = tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled()),
            response = tokio::time::timeout(Duration::from_secs(30), client.get(url).send()) =>
                response.map_err(|_| network_error())?.map_err(|_| network_error())?,
        };
        if !response.status().is_success() {
            return Err(network_error());
        }
        let mut bytes = Vec::new();
        let body = async {
            loop {
                let chunk = tokio::select! {
                    _ = cancel.cancelled() => return Err(cancelled()),
                    chunk = response.chunk() => chunk.map_err(|_| network_error())?,
                };
                let Some(chunk) = chunk else { break };
                if bytes.len().saturating_add(chunk.len()) > MAX_METADATA {
                    return Err(invalid_metadata());
                }
                bytes.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&bytes).map_err(|_| invalid_metadata())
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .map_err(|_| network_error())?
    }

    async fn release(&self, suffix: &str, cancel: &CancellationToken) -> Result<Value> {
        let url = self
            .github
            .join(&format!("repos/openai/codex/releases/{suffix}"))
            .map_err(|_| invalid_metadata())?;
        self.read_metadata(url, cancel).await
    }

    pub(super) async fn latest(
        &self,
        target: Target,
        cancel: &CancellationToken,
    ) -> Result<Candidate> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        match self.release("latest", cancel).await {
            Ok(metadata) => {
                let selected = metadata["tag_name"]
                    .as_str()
                    .and_then(|tag| tag.strip_prefix("rust-v"))
                    .filter(|s| version(s).is_some())
                    .ok_or_else(invalid_metadata)?;
                // A missing platform asset must not silently change the release
                // to a different (possibly older) version published on npm.
                let source = match parse_asset(&metadata, selected, target) {
                    Ok(package) => Source::Github(package),
                    Err(e) if e.code == "CODEX_DOWNLOAD" => Source::Npm,
                    Err(e) => return Err(e),
                };
                return Ok(Candidate {
                    version: selected.to_owned(),
                    source,
                });
            }
            Err(e) if e.code == "CODEX_DOWNLOAD" => {}
            Err(e) => return Err(e),
        }
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let metadata = self.metadata("latest", cancel).await?;
        if metadata["name"] != "@openai/codex" {
            return Err(invalid_metadata());
        }
        metadata["version"]
            .as_str()
            .filter(|value| version(value).is_some())
            .map(|s| Candidate {
                version: s.to_owned(),
                source: Source::Npm,
            })
            .ok_or_else(invalid_metadata)
    }

    pub(super) async fn fetch(
        &self,
        selected: &str,
        source: Source,
        target: Target,
        directory: &Path,
        run: &Run,
    ) -> Result<(Package, tempfile::NamedTempFile)> {
        if version(selected).is_none() {
            return Err(invalid_metadata());
        }
        run.check_cancelled()?;
        let asset = async {
            let package = match source {
                Source::Github(package) => package,
                Source::ByTag => {
                    run.phase("checking", "正在查找官方单文件发行包…");
                    let metadata = self
                        .release(&format!("tags/rust-v{selected}"), &run.cancel)
                        .await?;
                    parse_asset(&metadata, selected, target)?
                }
                Source::Npm => return Ok(None),
            };
            let archive = self.download(&package, directory, run).await?;
            Ok::<_, Error>(Some((package, archive)))
        }
        .await;
        // Never retry an integrity failure, invalid metadata, local failure or cancellation.
        match asset {
            Ok(Some(download)) => return Ok(download),
            Ok(None) => {}
            Err(e) if e.code == "CODEX_DOWNLOAD" => {}
            Err(e) => return Err(e),
        }
        run.check_cancelled()?;
        run.phase(
            "checking",
            "单文件发行包暂不可用，正在查找同版本官方 npm 平台包…",
        );
        let package_version = target.npm_version(selected);
        let metadata = self.metadata(&package_version, &run.cancel).await?;
        let package = self.parse_package(&metadata, &package_version, target)?;
        let archive = self.download(&package, directory, run).await?;
        Ok((package, archive))
    }

    fn parse_package(
        &self,
        metadata: &Value,
        package_version: &str,
        target: Target,
    ) -> Result<Package> {
        if metadata["name"] != "@openai/codex"
            || metadata["version"] != package_version
            || !metadata["os"]
                .as_array()
                .is_some_and(|values| values.len() == 1 && values[0] == target.npm_os())
            || !metadata["cpu"]
                .as_array()
                .is_some_and(|values| values.len() == 1 && values[0] == target.arch)
        {
            return Err(invalid_metadata());
        }
        let raw = metadata["dist"]["tarball"]
            .as_str()
            .ok_or_else(invalid_metadata)?;
        let url = url::Url::parse(raw).map_err(|_| invalid_metadata())?;
        if url.origin() != self.origin.origin()
            || url.path() != format!("/@openai/codex/-/codex-{package_version}.tgz")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid_metadata());
        }
        let integrity = metadata["dist"]["integrity"]
            .as_str()
            .ok_or_else(invalid_metadata)?;
        let digest = base64::engine::general_purpose::STANDARD
            .decode(
                integrity
                    .strip_prefix("sha512-")
                    .ok_or_else(invalid_metadata)?,
            )
            .map_err(|_| invalid_metadata())?;
        if digest.len() != 64 {
            return Err(invalid_metadata());
        }
        let unpacked_size = metadata["dist"]["unpackedSize"]
            .as_u64()
            .filter(|size| *size > 0 && *size <= MAX_UNPACKED_BYTES)
            .ok_or_else(invalid_metadata)?;
        Ok(Package {
            url,
            digest,
            integrity: integrity.into(),
            unpacked_size,
            asset_size: None,
        })
    }

    pub(super) async fn download(
        &self,
        package: &Package,
        directory: &Path,
        run: &Run,
    ) -> Result<tempfile::NamedTempFile> {
        run.check_cancelled()?;
        let single = package.single_binary();
        let required = package
            .unpacked_size
            .saturating_add(package.asset_size.unwrap_or(MAX_ARCHIVE_BYTES))
            .saturating_add(64 * 1024 * 1024);
        if fs2::available_space(directory)? < required {
            return Err(Error::new(
                "CODEX_DISK_SPACE",
                "磁盘空间不足，请先删除不再使用的旧版本或释放空间。",
            ));
        }
        run.phase(
            "downloading",
            if single {
                "正在下载 Codex 单文件发行包…"
            } else {
                "正在下载同版本官方 npm 平台包…"
            },
        );
        let client = self.client(single).await?;
        let mut response = tokio::select! {
            _ = run.cancel.cancelled() => return Err(cancelled()),
            response = client.get(package.url.clone()).send() => response.map_err(|_| network_error())?,
        };
        if !response.status().is_success() {
            return Err(network_error());
        }
        let total = package.asset_size.or_else(|| response.content_length());
        if total.is_some_and(|size| size == 0 || size > MAX_ARCHIVE_BYTES) {
            return Err(too_large());
        }
        let temporary = tempfile::Builder::new()
            .prefix(".download-")
            .suffix(if single { ".zst" } else { ".tgz" })
            .tempfile_in(directory)?;
        let mut output = tokio::fs::File::from_std(temporary.reopen()?);
        let mut hash: Box<dyn sha2::digest::DynDigest + Send> = if single {
            Box::new(Sha256::new())
        } else {
            Box::new(Sha512::new())
        };
        let mut received = 0u64;
        let mut last_progress = Instant::now();
        run.progress(0, total);
        loop {
            let chunk = tokio::select! {
                _ = run.cancel.cancelled() => return Err(cancelled()),
                chunk = response.chunk() => chunk.map_err(|_| network_error())?,
            };
            let Some(chunk) = chunk else { break };
            received = received
                .checked_add(chunk.len() as u64)
                .ok_or_else(too_large)?;
            if received > MAX_ARCHIVE_BYTES {
                return Err(too_large());
            }
            output.write_all(&chunk).await?;
            hash.update(&chunk);
            if last_progress.elapsed() >= Duration::from_millis(150) {
                run.progress(received, total);
                last_progress = Instant::now();
            }
        }
        output.sync_all().await?;
        run.progress(received, total);
        run.check_cancelled()?;
        run.phase("verifying", "正在核对官方文件校验值…");
        if received == 0
            || total.is_some_and(|expected| expected != received)
            || hash.finalize().as_ref() != package.digest
        {
            return Err(Error::new(
                "CODEX_INTEGRITY",
                "下载文件校验失败，已丢弃下载内容；请重试。",
            ));
        }
        Ok(temporary)
    }
}

pub(super) fn trusted_asset_redirect(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("release-assets.githubusercontent.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path().starts_with("/github-production-release-asset/")
}

pub(super) fn parse_asset(metadata: &Value, selected: &str, target: Target) -> Result<Package> {
    let tag = format!("rust-v{selected}");
    if metadata["tag_name"] != tag || metadata["prerelease"] != false || metadata["draft"] != false
    {
        return Err(invalid_metadata());
    }
    let name = target.asset();
    let mut assets = metadata["assets"]
        .as_array()
        .ok_or_else(invalid_metadata)?
        .iter()
        .filter(|a| a["name"] == name);
    let asset = assets.next().ok_or_else(network_error)?;
    let expected = target.asset_url(selected);
    if assets.next().is_some() || asset["browser_download_url"] != expected {
        return Err(invalid_metadata());
    }
    let size = asset["size"]
        .as_u64()
        .filter(|s| (1..=MAX_ARCHIVE_BYTES).contains(s))
        .ok_or_else(invalid_metadata)?;
    let integrity = asset["digest"].as_str().ok_or_else(invalid_metadata)?;
    let digest = integrity
        .strip_prefix("sha256:")
        .filter(|s| s.len() == 64)
        .and_then(|s| hex::decode(s).ok())
        .ok_or_else(invalid_metadata)?;
    Ok(Package {
        url: expected.parse().map_err(|_| invalid_metadata())?,
        digest,
        integrity: integrity.to_owned(),
        unpacked_size: super::archive::MAX_BINARY_BYTES,
        asset_size: Some(size),
    })
}

fn invalid_metadata() -> Error {
    Error::new(
        "CODEX_METADATA",
        "官方发布记录或平台包格式无法识别，未更改当前版本。",
    )
}
fn network_error() -> Error {
    Error::new(
        "CODEX_DOWNLOAD",
        "无法读取官方 Codex 下载源，请检查服务器网络或代理后重试。",
    )
}
fn too_large() -> Error {
    Error::new(
        "CODEX_PACKAGE_SIZE",
        "Codex 下载包超过允许大小，未更改当前版本。",
    )
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    pub(in crate::installation::managed) fn registry(origin: url::Url) -> Registry {
        Registry {
            github: origin.clone(),
            origin,
            proxy: crate::app_server_proxy::ProxyConfig {
                mode: crate::app_server_proxy::ProxyMode::Direct,
                url: String::new(),
            },
        }
    }
    pub(in crate::installation::managed) fn proxied(origin: url::Url, url: String) -> Registry {
        Registry {
            github: origin.clone(),
            origin,
            proxy: crate::app_server_proxy::ProxyConfig {
                mode: crate::app_server_proxy::ProxyMode::Custom,
                url,
            },
        }
    }
    pub(in crate::installation::managed) fn parse(
        registry: &Registry,
        metadata: &Value,
        version: &str,
        target: Target,
    ) -> Result<Package> {
        registry.parse_package(metadata, version, target)
    }
}
