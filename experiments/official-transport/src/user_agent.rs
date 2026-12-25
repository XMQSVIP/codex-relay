//! Outbound UA only. No installed desktop app or downstream identity is required.
mod cache;

use crate::error::{Error, Result};
use reqwest::{Client, header::HeaderValue};
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{LazyLock, OnceLock},
    time::Duration,
};
use tokio::sync::watch;

const FEED: &str = "https://persistent.oaistatic.com/codex-app-prod/appcast.xml";
const SPARKLE: &str = "http://www.andymatuschak.org/xml-namespaces/sparkle";
const FALLBACK: &str = "26.1218.51550";
const TIMEOUT: Duration = Duration::from_secs(3);

fn automatic(version: &str) -> HeaderValue {
    let core = env!("BRIDGE_OFFICIAL_BUILD_VERSION");
    HeaderValue::from_str(&format!(
        "Codex Desktop/{core} (Mac OS 27.3.1; arm64) unknown (Codex Desktop; {version})"
    ))
    .expect("validated desktop version and build version")
}

fn version_parts(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.split('.');
    let mut numbers = [0u32; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if part.len() > 9 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

fn latest(xml: &str) -> Option<String> {
    let options = roxmltree::ParsingOptions {
        nodes_limit: 10000,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(xml, options).ok()?;
    let channel = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("channel"))?;
    channel
        .children()
        .filter(|n| n.has_tag_name("item"))
        .filter_map(|item| {
            let field = |name| {
                item.children()
                    .find(|n| n.has_tag_name((SPARKLE, name)))
                    .and_then(|n| n.text())
                    .map(str::trim)
            };
            if !matches!(field("channel"), None | Some("stable"))
                || field("hardwareRequirements").is_some_and(|arch| arch != "arm64")
            {
                return None;
            }
            // The Sparkle build number is not the public client version.
            let value = field("shortVersionString")?;
            Some((version_parts(value)?, value))
        })
        .max_by_key(|(numbers, _)| *numbers)
        .map(|(_, value)| value.to_owned())
}

async fn fetch(client: &Client, url: &str) -> Option<String> {
    // The model's headers are attached to its POST only, never to this GET.
    let response = client.get(url).timeout(TIMEOUT).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = crate::codex_http::read_limited(response, 512 * 1024)
        .await
        .ok()?;
    latest(std::str::from_utf8(&bytes).ok()?)
}

fn manual(setting: Option<OsString>) -> Result<Option<HeaderValue>> {
    let Some(raw) = setting else {
        return Ok(None);
    };
    if raw == "auto" {
        return Ok(None);
    }
    let invalid = || {
        Error::new(
            "PROVIDER_CONFIG",
            "BRIDGE_OFFICIAL_UA 必须是 auto 或完整的单行 UA（1–1024 个可打印 ASCII 字符）。",
        )
    };
    let value = raw.to_str().ok_or_else(invalid)?;
    if value.len() > 1024
        || value.trim().is_empty()
        || !value.bytes().all(|b| (32..=126).contains(&b))
    {
        return Err(invalid());
    }
    HeaderValue::from_str(value.trim())
        .map(Some)
        .map_err(|_| invalid())
}

static MANUAL: LazyLock<Result<Option<HeaderValue>>> =
    LazyLock::new(|| manual(std::env::var_os("BRIDGE_OFFICIAL_UA")));
static CURRENT: OnceLock<watch::Receiver<Option<HeaderValue>>> = OnceLock::new();

impl crate::admin::AdminState {
    pub(crate) async fn start_official_ua(&self, path: PathBuf) {
        let accounts = super::enabled_accounts();
        if accounts.is_empty() || !matches!(&*MANUAL, Ok(None)) {
            return;
        }
        let cached = cache::Cache::load(&path).await;
        let (tx, rx) = watch::channel(cached.as_ref().map(cache::Cache::ua));
        if CURRENT.set(rx).is_err() {
            return;
        }
        let ops = self.operations.clone();
        let shutdown = self.shutdown.clone();
        self.tasks.spawn(async move {
            let lookup = || async {
                // Re-resolve the first configured account's proxy on every daily check.
                let id = accounts
                    .iter()
                    .copied()
                    .find(|id| ops.account_concurrency(*id).is_ok())?;
                let proxy = ops.account_proxy(id).resolved().await.ok()?;
                let client = super::client(&proxy).ok()?;
                #[cfg(not(test))]
                let url = FEED;
                #[cfg(test)]
                let url = &super::tests::feed_url();
                fetch(&client, url).await
            };
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => (),
                _ = cache::run(path, cached, tx, lookup) => (),
            }
        });
    }
}

pub(super) async fn get() -> Result<HeaderValue> {
    if let Some(ua) = MANUAL.clone()? {
        return Ok(ua);
    }
    if let Some(mut rx) = CURRENT.get().cloned() {
        // Only a cold cache may need to wait. Refreshes never block model requests.
        if rx.borrow().is_none() {
            let _ = tokio::time::timeout(TIMEOUT, rx.wait_for(Option::is_some)).await;
        }
        if let Some(ua) = rx.borrow().clone() {
            return Ok(ua);
        }
    }
    Ok(automatic(FALLBACK))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stable_arm_versions_numerically_and_ignores_build_numbers() {
        let data = format!(
            r#"<rss xmlns:s="{SPARKLE}"><channel>
        <item><s:shortVersionString>26.99.700</s:shortVersionString></item>
        <item><s:version>60000</s:version><s:shortVersionString>26.101.2</s:shortVersionString></item>
        <item><s:shortVersionString>27.10.6</s:shortVersionString><s:channel>beta</s:channel></item>
        <item><s:shortVersionString>28.10.9</s:shortVersionString><s:hardwareRequirements>x86_64</s:hardwareRequirements></item>
        <item><s:shortVersionString>29.1.2&#10;Bad: 1</s:shortVersionString></item>
        <item><s:shortVersionString>26.100.600</s:shortVersionString></item>
        </channel></rss>"#
        );
        assert_eq!(latest(&data).as_deref(), Some("26.101.2"));
        assert_eq!(latest("<rss><channel/></rss>"), None);
        assert_eq!(latest("invalid"), None);
    }

    #[test]
    fn manual_is_complete_and_validated() {
        assert!(manual(None).unwrap().is_none());
        assert!(manual(Some("auto".into())).unwrap().is_none());
        let ua = "My Product/2.0 (Linux; x86_64) Client/1.1";
        assert_eq!(manual(Some(ua.into())).unwrap().unwrap(), ua);
        for bad in [
            "",
            " ",
            "bad\r\nAuthorization: secret",
            "\t",
            "非ASCII",
            &"x".repeat(1025),
        ] {
            let err = manual(Some(bad.into())).unwrap_err();
            assert_eq!(err.code, "PROVIDER_CONFIG");
            assert!(!err.message.contains("secret"));
        }
    }

    #[tokio::test]
    #[ignore = "explicit live check of the public update feed; no model or account"]
    async fn live_desktop_feed() {
        let proxy = crate::app_server_proxy::ProxyConfig::default()
            .resolved()
            .await
            .unwrap();
        let client = super::super::client(&proxy).unwrap();
        let version = fetch(&client, FEED)
            .await
            .expect("no usable desktop version");
        println!("Live feed UA: {}", automatic(&version).to_str().unwrap());
    }
}
