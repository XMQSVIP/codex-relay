use super::{Level, apply, configure_files};
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Config {
    pub level: Level,
    pub retention_days: u8,
    #[serde(rename = "fileMiB")]
    pub file_mib: u8,
    pub backups: u8,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            level: Level::Info,
            retention_days: 3,
            file_mib: 5,
            backups: 1,
        }
    }
}
impl Config {
    pub(super) fn bytes(self) -> u64 {
        u64::from(self.file_mib) * 1024 * 1024
    }
    fn valid(self) -> bool {
        (1..=90).contains(&self.retention_days)
            && (1..=50).contains(&self.file_mib)
            && self.backups <= 2
    }
}

pub(crate) struct Settings {
    path: PathBuf,
    config: Config,
    until: u64,
    revision: u64,
}
impl Settings {
    pub(crate) fn load(path: PathBuf) -> io::Result<Self> {
        let config: Config = match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e),
        };
        if !config.valid() || config.level == Level::Debug {
            return Err(io::Error::other("invalid service log settings"));
        }
        Ok(Self {
            path,
            config,
            until: 0,
            revision: 0,
        })
    }
    pub(super) fn initialize(&self) -> Config {
        apply(self.config.level, 0);
        self.config
    }
    pub(crate) fn view(&self) -> serde_json::Value {
        let debug = self.until > crate::now_ms();
        serde_json::json!({
            "level":if debug {Level::Debug}else{self.config.level},
            "baseLevel":self.config.level,
            "debugUntil":debug.then_some(self.until),
            "retentionDays":self.config.retention_days,
            "fileMiB":self.config.file_mib,
            "backups":self.config.backups,
            "fileLogging":super::sender().is_some(),
            "revision":self.revision
        })
    }
    pub(crate) fn save(&mut self, revision: u64, mut next: Config) -> Result<()> {
        if revision != self.revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "日志设置已变化，请重新加载。",
            ));
        }
        if !next.valid() {
            return Err(Error::new(
                "INVALID_INPUT",
                "保留天数应为 1–90，单文件大小为 1–50 MiB，备份数为 0–2。",
            ));
        }
        let until = if next.level == Level::Debug {
            next.level = self.config.level;
            crate::now_ms() + 30 * 60 * 1000
        } else {
            0
        };
        if next != self.config {
            let mut file = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
            serde_json::to_writer(&mut file, &next)?;
            file.persist(&self.path).map_err(|e| e.error)?;
        }
        let files_changed = (
            self.config.retention_days,
            self.config.file_mib,
            self.config.backups,
        ) != (next.retention_days, next.file_mib, next.backups);
        self.config = next;
        self.until = until;
        self.revision += 1;
        apply(next.level, until);
        if files_changed {
            configure_files(next).map_err(|_| {
                Error::new(
                    "LOG_ROTATION",
                    "设置已保存，整理日志文件失败，请检查目录权限。",
                )
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_persists_and_restores_previous_level_after_debug() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service-log.json");
        let mut settings = Settings::load(path.clone()).unwrap();
        let mut config = Config {
            level: Level::Warn,
            retention_days: 0,
            ..Config::default()
        };
        assert!(settings.save(0, config).is_err());
        config.retention_days = 8;
        settings.save(0, config).unwrap();
        assert!(!super::super::enabled(Level::Info));
        assert!(super::super::enabled(Level::Error));
        assert!(settings.save(0, config).is_err());
        let before = crate::now_ms();
        settings
            .save(
                1,
                Config {
                    level: Level::Debug,
                    ..config
                },
            )
            .unwrap();
        assert!(settings.until >= before + 1800000 && settings.until <= crate::now_ms() + 1800000);
        assert!(super::super::debug_enabled());
        assert_eq!(Settings::load(path).unwrap().config, config);
        settings.until = 1;
        apply(config.level, settings.until);
        assert!(!super::super::debug_enabled());
        assert_eq!(settings.view()["level"], "WARN");
        apply(Level::Off, 0);
        assert!(!super::super::enabled(Level::Error));
        apply(Level::Info, 0);
    }
}
