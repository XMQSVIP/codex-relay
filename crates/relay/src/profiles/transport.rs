//! Optional transport controls. The portable build injects the network adapter separately.
use super::Profiles;
use crate::error::{Error, Result};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    #[default]
    Auto,
    Ws,
    Sse,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Settings {
    pub revision: u64,
    pub enabled: bool,
    pub account_ids: Vec<Uuid>,
    pub mode: Mode,
    pub user_agent: Option<String>,
}
impl Settings {
    fn initial() -> Self {
        // Only seed an unconfigured portable installation. A saved choice always wins.
        let raw = std::env::var("BRIDGE_OFFICIAL_TRANSPORT_ACCOUNTS").unwrap_or_default();
        let account_ids = raw
            .split(',')
            .map(|v| v.trim().parse())
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap_or_default();
        if account_ids.is_empty() {
            return Self::default();
        }
        let mode = match std::env::var("BRIDGE_OFFICIAL_TRANSPORT_MODE").as_deref() {
            Ok("ws") => Mode::Ws,
            Ok("sse") => Mode::Sse,
            Ok("auto") | Err(std::env::VarError::NotPresent) => Mode::Auto,
            _ => return Self::default(),
        };
        let user_agent = std::env::var("BRIDGE_OFFICIAL_UA")
            .ok()
            .filter(|ua| ua != "auto");
        Self {
            revision: 0,
            enabled: true,
            account_ids,
            mode,
            user_agent,
        }
    }
    fn validate(&mut self) -> Result<()> {
        let mut ids = HashSet::new();
        if self.account_ids.iter().any(|id| !ids.insert(*id)) || (self.enabled && ids.is_empty()) {
            return Err(Error::new(
                "INVALID_INPUT",
                "启用 B 方案需要选择独立 OAuth 或 SIWC 账户，账户不能重复。",
            ));
        }
        if let Some(ua) = &mut self.user_agent {
            if ua.len() > 1024
                || ua.trim().is_empty()
                || !ua.bytes().all(|b| (32..=126).contains(&b))
            {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "完整 UA 必须为 1–1024 个可打印 ASCII 字符，不能包含换行。",
                ));
            }
            *ua = ua.trim().into();
        }
        Ok(())
    }
}

pub(crate) struct Controls {
    path: PathBuf,
    write: Mutex<()>,
    pub settings: watch::Sender<Arc<Settings>>,
    pub automatic_ua: watch::Sender<Option<reqwest::header::HeaderValue>>,
}
impl Controls {
    pub(super) async fn open(root: &Path) -> Result<Self> {
        let path = root.join("official-transport.json");
        let mut config = if crate::OFFICIAL_TRANSPORT_VERSION.is_none() && !cfg!(test) {
            Settings::default()
        } else {
            match tokio::fs::read(&path).await {
                Ok(data) => serde_json::from_slice(&data).map_err(|_| {
                    Error::new(
                        "INVALID_INPUT",
                        "无法解析 official-transport.json，请检查上游传输设置。",
                    )
                })?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::initial(),
                Err(e) => return Err(e.into()),
            }
        };
        config.validate()?;
        Ok(Self {
            path,
            write: Mutex::new(()),
            settings: watch::channel(Arc::new(config)).0,
            automatic_ua: watch::channel(None).0,
        })
    }
    async fn save(&self, mut input: Settings) -> Result<()> {
        input.validate()?;
        let _guard = self.write.lock().await;
        if input.revision != self.settings.borrow().revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "上游传输设置已变化，请重新加载。",
            ));
        }
        input.revision = input
            .revision
            .checked_add(1)
            .ok_or_else(|| Error::new("INVALID_INPUT", "版本号无效。"))?;
        let bytes = serde_json::to_vec_pretty(&input)?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut f = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
            f.write_all(&bytes)?;
            f.as_file().sync_all()?;
            f.persist(&path).map_err(|e| e.error)?;
            Ok(())
        })
        .await
        .map_err(|_| Error::new("IO_ERROR", "传输设置写入失败。"))??;
        self.settings.send_replace(Arc::new(input));
        Ok(())
    }
}

impl Profiles {
    pub(crate) async fn transport_settings(&self, update: Option<Settings>) -> Result<Value> {
        let eligible = stream::iter(self.metadata().await)
            .map(|(id, name)| async move {
                // A fresh isolated account can opt in before its first OAuth login.
                if !matches!(self.source(id).await.ok()?.as_str(), "isolated" | "siwc") {
                    return None;
                }
                (self.credential_source(id).await.ok()?.as_deref() != Some("desktop"))
                    .then_some((id, name))
            })
            .buffered(8)
            .filter_map(std::future::ready)
            .collect::<Vec<_>>()
            .await;
        let ids: HashSet<_> = eligible.iter().map(|(id, _)| *id).collect();
        if let Some(input) = update {
            if crate::OFFICIAL_TRANSPORT_VERSION.is_none() {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "当前构建未包含 B 方案，请使用新版便携包。",
                ));
            }
            if input.account_ids.iter().any(|id| !ids.contains(id)) {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "账户已变化或不支持 B 方案，请重新加载。",
                ));
            }
            let previous = self.transport.settings.borrow().clone();
            for id in previous.account_ids.iter().chain(&input.account_ids) {
                if (previous.enabled && previous.account_ids.contains(id))
                    != (input.enabled && input.account_ids.contains(id))
                {
                    self.require_no_login(*id)?;
                }
            }
            self.transport.save(input).await?;
        }
        let mut config = (**self.transport.settings.borrow()).clone();
        config.account_ids.retain(|id| ids.contains(id));
        config.enabled &= !config.account_ids.is_empty();
        let accounts = eligible
            .into_iter()
            .map(|(id, name)| json!({"id":id,"name":name}))
            .collect::<Vec<_>>();
        let automatic = self.transport.automatic_ua.borrow();
        Ok(
            json!({"coreVersion":crate::OFFICIAL_TRANSPORT_VERSION,"settings":config,"accounts":accounts,
            "automaticUserAgent":automatic.as_ref().and_then(|v|v.to_str().ok())}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_manual_ua_without_disclosing_it() {
        for bad in [
            "",
            " ",
            "bad\r\nAuthorization: secret",
            "\t",
            "非ASCII",
            &"x".repeat(1025),
        ] {
            let mut config = Settings {
                user_agent: Some(bad.into()),
                ..Settings::default()
            };
            let err = config.validate().unwrap_err();
            assert_eq!(err.code, "INVALID_INPUT");
            assert!(!err.message.contains("secret"));
        }
    }

    #[tokio::test]
    async fn saved_preferences_survive_restart_and_conflicting_or_invalid_updates() {
        let dir = tempfile::tempdir().unwrap();
        let controls = Controls::open(dir.path()).await.unwrap();
        let mut config = Settings {
            enabled: true,
            account_ids: vec![Uuid::new_v4()],
            mode: Mode::Ws,
            user_agent: Some("Client/1".into()),
            revision: 0,
        };
        controls.save(config.clone()).await.unwrap();
        assert_eq!(
            controls.save(config.clone()).await.unwrap_err().code,
            "CONFIG_CONFLICT"
        );
        config.revision = 1;
        config.user_agent = Some("Invalid\r\nx: bad".into());
        assert!(controls.save(config.clone()).await.is_err());
        config.user_agent = None;
        config.account_ids.clear();
        assert!(controls.save(config).await.is_err());
        let reopened = Controls::open(dir.path()).await.unwrap();
        let saved = reopened.settings.borrow();
        assert!(saved.enabled && saved.mode == Mode::Ws);
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.user_agent.as_deref(), Some("Client/1"));
    }
}
