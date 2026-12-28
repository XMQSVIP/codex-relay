//! Outbound UA only. No installed desktop app or downstream identity is required.
mod cache;

use crate::error::{Error, Result};
use reqwest::{Client, header::HeaderValue};
use std::{path::PathBuf, sync::LazyLock, time::Duration};

const FEED: &str = "https://persistent.oaistatic.com/codex-app-prod/appcast.xml";
const SPARKLE: &str = "http://www.andymatuschak.org/xml-namespaces/sparkle";
const FALLBACK: &str = "26.1218.51550";
const TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn default_header() -> HeaderValue {
    automatic(FALLBACK)
}

fn automatic(version: &str) -> HeaderValue {
    let core = env!("BRIDGE_OFFICIAL_BUILD_VERSION");
    HeaderValue::from_str(&format!(
        "Codex Desktop/{core} (Mac OS 27.3.1; arm64) unknown (Codex Desktop; {version})"
    ))
    .expect("validated desktop version and build version")
}

// Codex puts the originator before /<core version>. The final comment
// describes the client title and version and must not override that name.
// The caller supplies the already selected outbound UA, never incoming headers.
pub(super) fn originator(ua: &str) -> Option<&str> {
    static PRODUCT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^([A-Za-z0-9][A-Za-z0-9._ -]*)/[0-9][0-9A-Za-z.+_-]*(?: |$)")
            .expect("outbound UA product pattern")
    });
    let name = PRODUCT.captures(ua)?.get(1)?.as_str();
    Some(name.trim_end())
}

// Evaluate on configuration changes only. Never include a manual UA in logs.
fn manual_ua_warning(config: &super::Settings) -> Option<&'static str> {
    (config.enabled && config.user_agent.as_deref().is_some_and(|ua| originator(ua).is_none()))
        .then_some("B 方案无法从手动 UA 识别客户端名称。将按原值发送 UA，省略请求头和正文中的 originator。请检查 UA 是否以“名称/版本”开头。")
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
    // The model's headers are attached to model requests only, never to this GET.
    let response = client.get(url).timeout(TIMEOUT).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = crate::codex_http::read_limited(response, 512 * 1024)
        .await
        .ok()?;
    latest(std::str::from_utf8(&bytes).ok()?)
}

impl crate::admin::AdminState {
    pub(super) fn start_official_ua(&self, path: PathBuf) {
        let mut settings = self.profiles.transport.settings.subscribe();
        let tx = self.profiles.transport.automatic_ua.clone();
        let ops = self.operations.clone();
        let shutdown = self.shutdown.clone();
        self.tasks.spawn(async move {
            loop {
                let config = settings.borrow_and_update().clone();
                if let Some(message) = manual_ua_warning(&config) {
                    crate::service_log::event!("official_transport: 警告：{message}");
                }
                let worker = async {
                    if !config.enabled || config.user_agent.is_some() {
                        return std::future::pending::<()>().await;
                    }
                    let cached = cache::Cache::load(&path).await;
                    if let Some(c) = &cached {
                        tx.send_replace(Some(c.ua()));
                    }
                    let lookup = || async {
                        let id = config
                            .account_ids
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
                    cache::run(path.clone(), cached, tx.clone(), lookup).await;
                };
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    changed = settings.changed() => if changed.is_err() { break; },
                    _ = worker => break,
                }
            }
        });
    }
}

pub(super) async fn get(
    profiles: &super::Profiles,
    config: &super::Settings,
) -> Result<HeaderValue> {
    if let Some(ua) = &config.user_agent {
        return HeaderValue::from_str(ua)
            .map_err(|_| Error::new("PROVIDER_CONFIG", "上游 UA 无效。"));
    }
    let mut rx = profiles.transport.automatic_ua.subscribe();
    if rx.borrow().is_none() {
        let _ = tokio::time::timeout(TIMEOUT, rx.wait_for(Option::is_some)).await;
    }
    Ok(rx.borrow().clone().unwrap_or_else(default_header))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn originator_uses_only_the_configured_product_name() {
        assert_eq!(
            originator(automatic(FALLBACK).to_str().unwrap()),
            Some("Codex Desktop")
        );
        for (ua, expected) in [
            (
                "Codex Desktop/0.180.0-alpha.5.1 (Mac OS 27.3.1; arm64) unknown (Codex Desktop; 26.1218.51550)",
                Some("Codex Desktop"),
            ),
            ("Example/2.0 (test)", Some("Example")),
            ("My App/1.2.3 (Title; 26.1.2)", Some("My App")),
            ("agent_cli/3.0.0-beta+5", Some("agent_cli")),
            ("raw UA", None),
            ("client/", None),
            ("/1.0", None),
            ("bad(prefix)/1.0", None),
            ("not a product (Example/1.0)", None),
        ] {
            assert_eq!(originator(ua), expected);
        }
    }

    #[test]
    fn warning_only_for_active_unrecognized_manual_ua_and_never_echoes_it() {
        let mut config = super::super::Settings {
            enabled: true,
            ..Default::default()
        };
        assert!(manual_ua_warning(&config).is_none());
        config.user_agent = Some("My Client/1.0".into());
        assert!(manual_ua_warning(&config).is_none());
        config.user_agent = Some("private-manual-UA".into());
        let message = manual_ua_warning(&config).unwrap();
        assert!(message.contains("originator") && !message.contains("private-manual-UA"));
        config.enabled = false;
        assert!(manual_ua_warning(&config).is_none());
    }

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
