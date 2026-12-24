//! HTTP transport for native accounts. API Key forwarding keeps its own client.
use crate::{
    app_server_proxy::ResolvedProxy,
    error::{Error, Result},
};
use futures_util::TryStreamExt;
use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue, USER_AGENT};
use tokio::io::AsyncReadExt;

// Only initialized app-server instances supply identity. In particular, an
// RT-only import has no running backend and must not invent these headers.
pub(crate) fn identity(originator: &str, user_agent: Option<&str>) -> Result<HeaderMap> {
    let invalid = || Error::new("PROVIDER_CONFIG", "原生后端的 HTTP 客户端标识无效。");
    let mut headers = HeaderMap::new();
    headers.insert("originator", originator.parse().map_err(|_| invalid())?);
    if let Some(agent) = user_agent {
        headers.insert(USER_AGENT, agent.parse().map_err(|_| invalid())?);
    }
    Ok(headers)
}

// Check the advertised size and enforce the endpoint's limit after decoding.
pub(crate) async fn read_limited(response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let oversized = || Error::new("PAYLOAD_TOO_LARGE", "上游响应超过大小限制。");
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(oversized());
    }
    let mut bytes = Vec::new();
    let mut chunks = crate::upstream::native_http_chunks(response)?;
    while let Some(chunk) = chunks.try_next().await? {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(oversized());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) async fn build(proxy: &ResolvedProxy) -> Result<reqwest::Client> {
    builder(proxy)
        .await?
        .build()
        .map_err(|_| Error::new("PROVIDER_CONFIG", "无法创建上游 HTTP 连接。"))
}

pub(crate) async fn builder(proxy: &ResolvedProxy) -> Result<reqwest::ClientBuilder> {
    let ca = ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|path| !path.is_empty());
    builder_with_ca(proxy, ca.as_deref()).await
}

async fn builder_with_ca(
    proxy: &ResolvedProxy,
    ca: Option<&std::ffi::OsStr>,
) -> Result<reqwest::ClientBuilder> {
    let mut defaults = HeaderMap::new();
    defaults.insert(ACCEPT_ENCODING, HeaderValue::from_static("zstd,gzip"));
    let mut builder = proxy
        .negotiating_client_builder()?
        .default_headers(defaults)
        .retry(reqwest::retry::never());
    // Codex selects rustls for an explicit CA bundle, including on macOS.
    #[cfg(target_os = "macos")]
    if ca.is_none() {
        builder = builder.use_native_tls();
    }
    if let Some(path) = ca {
        let invalid = || Error::new("PROVIDER_CONFIG", "无法加载上游 HTTP 连接使用的 CA 证书。");
        let file = tokio::fs::File::open(path).await.map_err(|_| invalid())?;
        const MAX_CA_BYTES: usize = 1024 * 1024;
        let mut pem = Vec::new();
        file.take(MAX_CA_BYTES as u64 + 1)
            .read_to_end(&mut pem)
            .await
            .map_err(|_| invalid())?;
        if pem.len() > MAX_CA_BYTES {
            return Err(invalid());
        }
        let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| invalid())?;
        if certs.is_empty() {
            return Err(invalid());
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn custom_ca_negotiates_http2_without_changing_other_account_connections() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert.cert.pem().into_bytes(),
            cert.signing_key.serialize_pem().into_bytes(),
        )
        .await
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("https://{}/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let app =
                axum::Router::new().route("/responses", axum::routing::post(|| async { "ok" }));
            axum_server::from_tcp_rustls(listener, tls)
                .unwrap()
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        let proxy = ResolvedProxy::default();
        let ca = tempfile::NamedTempFile::new().unwrap();
        let path = ca.path().as_os_str();
        assert!(builder_with_ca(&proxy, Some(path)).await.is_err());
        std::fs::write(path, cert.cert.pem()).unwrap();
        let client = builder_with_ca(&proxy, Some(path))
            .await
            .unwrap()
            .build()
            .unwrap();
        let response = client.post(&url).send().await.unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        assert!(
            builder_with_ca(&proxy, None)
                .await
                .unwrap()
                .build()
                .unwrap()
                .post(&url)
                .send()
                .await
                .is_err()
        );
        let other = proxy
            .client_builder()
            .unwrap()
            .add_root_certificate(
                reqwest::Certificate::from_pem(cert.cert.pem().as_bytes()).unwrap(),
            )
            .build()
            .unwrap();
        assert_eq!(
            other.post(&url).send().await.unwrap().version(),
            reqwest::Version::HTTP_11
        );
        server.abort();
    }
}
