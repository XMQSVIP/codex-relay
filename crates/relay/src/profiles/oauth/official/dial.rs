//! The public Codex connector chooses a process-wide proxy. Each relay account
//! instead supplies its own resolved route, including an explicit direct route.
use crate::app_server_proxy::ResolvedProxy;
use codex_ws::tungstenite::{
    Error,
    error::UrlError,
    extensions::compression::deflate::DeflateConfig,
    handshake::client::{Request, Response},
    protocol::WebSocketConfig,
    proxy::ProxyConfig,
};
use codex_ws::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    proxy::connect_via_proxy,
};
use rustls::{ClientConfig, pki_types::ServerName};
use std::{io, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use tokio_rustls::TlsConnector;
use tracing::instrument::WithSubscriber;

pub(super) trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}
type Stream = Box<dyn Transport>;
pub(super) type WebSocketConnection = WebSocketStream<MaybeTlsStream<Stream>>;

fn invalid_proxy() -> Error {
    Error::Url(UrlError::InvalidProxyConfig("<redacted>".into()))
}

// HTTPS proxies use HTTP CONNECT inside a separately authenticated TLS stream.
fn proxy_endpoint(raw: &str) -> Result<(ProxyConfig, bool), Error> {
    let mut url = url::Url::parse(raw).map_err(|_| invalid_proxy())?;
    let tls = url.scheme() == "https";
    if tls {
        let port = url.port_or_known_default().ok_or_else(invalid_proxy)?;
        url.set_scheme("http").map_err(|_| invalid_proxy())?;
        url.set_port(Some(port)).map_err(|_| invalid_proxy())?;
    }
    let proxy = ProxyConfig::parse(url.as_str()).map_err(|_| invalid_proxy())?;
    Ok((proxy, tls))
}

async fn open(
    request: &Request,
    route: &ResolvedProxy,
    tls: &Arc<ClientConfig>,
) -> Result<Stream, Error> {
    let uri = request.uri();
    let host = uri.host().ok_or(Error::Url(UrlError::NoHostName))?;
    let default_port = match uri.scheme_str() {
        Some("wss") => 443,
        Some("ws") => 80,
        _ => return Err(Error::Url(UrlError::UnsupportedUrlScheme)),
    };
    let port = uri.port_u16().unwrap_or(default_port);
    let Some(raw) = route.official_proxy() else {
        return Ok(Box::new(
            TcpStream::connect((host.trim_matches(['[', ']']), port)).await?,
        ));
    };
    let (proxy, secure) = proxy_endpoint(raw)?;
    let socket = TcpStream::connect(proxy.authority()).await?;
    let stream: Stream = if secure {
        let name = ServerName::try_from(proxy.host.clone()).map_err(|_| invalid_proxy())?;
        Box::new(
            TlsConnector::from(tls.clone())
                .connect(name, socket)
                .await?,
        )
    } else {
        Box::new(socket)
    };
    match connect_via_proxy(stream, &proxy, host, port).await {
        #[cfg(windows)]
        Err(Error::Url(UrlError::ProxyConnect(reason)))
            if proxy.scheme == codex_ws::tungstenite::proxy::ProxyScheme::Http
                && proxy.auth.is_none()
                && reason == "HTTP CONNECT failed with status 407" =>
        {
            let target = url::Url::parse(&uri.to_string()).map_err(|_| invalid_proxy())?;
            let tunnel = codex_http_client::connect_windows_proxy(
                raw,
                &target,
                codex_http_client::WindowsProxyTls::Custom(tls.clone()),
            )
            .await?;
            Ok(Box::new(tunnel))
        }
        result => result,
    }
}

pub(super) async fn connect(
    request: Request,
    proxy: &ResolvedProxy,
    max_bytes: usize,
) -> Result<(WebSocketConnection, Response), Error> {
    // The upgrade includes bearer credentials. Keep tracing disabled only for this future.
    async {
        // Loading platform trust can block the runtime for tens of milliseconds.
        // Let the SDK coalesce overlapping root reads. Every dial still builds
        // its own config and reads custom CA policy, with no shared sessions.
        let tls = tokio::task::spawn_blocking(
            codex_http_client::build_rustls_client_config_with_custom_ca,
        )
        .await
        .map_err(|e| Error::Io(io::Error::other(e)))?
        .map_err(|e| Error::Io(io::Error::other(e)))?;
        let stream = open(&request, proxy, &tls).await?;
        let mut config = WebSocketConfig::default();
        config.extensions.permessage_deflate = Some(DeflateConfig::default());
        config.max_message_size = Some(max_bytes);
        client_async_tls_with_config(request, stream, Some(config), Some(Connector::Rustls(tls)))
            .await
    }
    .with_subscriber(tracing::Dispatch::none())
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_server_proxy::{ProxyConfig as AccountProxy, ProxyMode};
    use codex_ws::tungstenite::client::IntoClientRequest;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn https_proxy_preserves_tls_and_port() {
        for (url, port) in [
            ("https://proxy.example", 443),
            ("https://proxy.example:8443", 8443),
        ] {
            let (proxy, secure) = proxy_endpoint(url).unwrap();
            assert!(secure);
            assert_eq!(proxy.host, "proxy.example");
            assert_eq!(proxy.port, port);
        }
        assert!(!proxy_endpoint("http://proxy.example").unwrap().1);
    }

    #[tokio::test]
    async fn account_tunnel_precedes_upgrade_and_keeps_credentials_out_of_connect() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = AccountProxy {
            mode: ProxyMode::Custom,
            url: format!("http://{}", listener.local_addr().unwrap()),
        }
        .validated()
        .unwrap()
        .resolved()
        .await
        .unwrap();
        let tunnel = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(stream.read_line(&mut head).await.unwrap() > 0);
            }
            assert!(head.starts_with("CONNECT upstream.invalid:8081 HTTP/1.1"));
            assert!(!head.contains("test-token"));
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let _ws = codex_ws::accept_async(stream).await.unwrap();
        };
        let client = async {
            let mut request = "ws://upstream.invalid:8081/responses"
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            let (socket, _) = connect(request, &route, 8192).await.unwrap();
            assert_eq!(socket.get_config().max_message_size, Some(8192));
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(tunnel, client)
        })
        .await
        .unwrap();
    }
}
