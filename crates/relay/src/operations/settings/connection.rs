//! One revision for the edited sections of the connection page.
use super::{ModelMapping, Operations, validate_mappings};
use crate::{
    error::{Error, Result},
    operations::{model_trace::Schedule, retention},
};
use serde::Deserialize;

// Omission leaves a setting untouched. Explicit null must not silently skip
// an invalid part of a multi-section edit while committing the other parts.
fn provided<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConnectionInput {
    pub revision: u64,
    #[serde(default, deserialize_with = "provided")]
    pub global_limit_auto: Option<bool>,
    #[serde(default, deserialize_with = "provided")]
    pub global_limit: Option<u32>,
    #[serde(default, deserialize_with = "provided")]
    pub queue_limit: Option<u32>,
    #[serde(default, deserialize_with = "provided")]
    pub queue_timeout_seconds: Option<u32>,
    #[serde(default, deserialize_with = "provided")]
    pub native_affinity_ttl_hours: Option<u32>,
    #[serde(default, deserialize_with = "provided")]
    pub native_affinity_wait_seconds: Option<u32>,
    #[serde(default, deserialize_with = "provided")]
    pub retention_days: Option<u32>,
    #[serde(rename = "requestBodyLimitMiB")]
    #[serde(default, deserialize_with = "provided")]
    pub request_body_limit_mib: Option<u32>,
    #[serde(default, deserialize_with = "provided")]
    pub schedule: Option<Schedule>,
    #[serde(default, deserialize_with = "provided")]
    pub auto_update: Option<bool>,
    #[serde(default, deserialize_with = "provided")]
    pub skip_degraded: Option<bool>,
    #[serde(default, deserialize_with = "provided")]
    pub model_mappings: Option<Vec<ModelMapping>>,
}

impl Operations {
    pub(crate) fn set_connection(&self, input: ConnectionInput) -> Result<()> {
        if input.global_limit_auto.is_none()
            && input.queue_limit.is_none()
            && input.native_affinity_ttl_hours.is_none()
            && input.retention_days.is_none()
            && input.request_body_limit_mib.is_none()
            && input.model_mappings.is_none()
            && input.schedule.is_none()
            && input.skip_degraded.is_none()
        {
            return Err(Error::new("INVALID_INPUT", "请提供要保存的设置。"));
        }
        // A retention change must serialize with ongoing reclamation. Acquire this
        // gate before Inner and leave subsequent batches to history maintenance.
        let _cleanup = input
            .retention_days
            .map(|_| self.history_cleanup.lock().unwrap());
        let mut inner = self.inner.lock().unwrap();
        if inner.draining {
            return Err(Error::new("SERVICE_DRAINING", "服务正在退出，请稍后重试。"));
        }
        let mut next = inner.settings.clone();
        match (input.global_limit_auto, input.global_limit) {
            (None, None) => (),
            (Some(true), None) => next.global_limit_auto = true,
            (Some(false), Some(limit @ 1..=256)) => {
                next.global_limit_auto = false;
                next.global_limit = limit;
            }
            _ => {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "仅手动模式需要设置并发上限，应为 1–256。",
                ));
            }
        }
        match (input.queue_limit, input.queue_timeout_seconds) {
            (None, None) => (),
            (Some(limit @ 1..=4096), Some(seconds @ 1..=300)) => {
                next.queue_limit = limit;
                next.queue_timeout_seconds = seconds;
            }
            _ => {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "队列长度应为 1–4096，等待超时应为 1–300 秒。",
                ));
            }
        }
        match (
            input.native_affinity_ttl_hours,
            input.native_affinity_wait_seconds,
        ) {
            (None, None) => (),
            (Some(hours @ 1..=720), Some(wait @ 0..=300)) => {
                next.native_affinity_ttl_hours = hours;
                next.native_affinity_wait_seconds = wait;
            }
            _ => {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "账户亲和时间应为 1–720 小时，等待时间应为 0–300 秒。",
                ));
            }
        }
        if let Some(days) = input.retention_days {
            retention::validate_days(days)?;
            next.retention_days = days;
        }
        if let Some(mib) = input.request_body_limit_mib {
            next.request_body_limit_mib = mib;
        }
        if let Some(skip) = input.skip_degraded {
            next.model_trace_skip_degraded = skip;
        }
        if let Some(rules) = input.model_mappings {
            validate_mappings(&rules)?;
            next.model_mappings = rules;
        }
        match (input.schedule, input.auto_update) {
            (Some(schedule), Some(auto_update)) => {
                inner.runtime.model_trace.validate_schedule(&schedule)?;
                next.model_trace = schedule;
                next.model_trace_auto_update = auto_update;
            }
            (None, None) => (),
            _ => {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "请同时提供定时检测和自动更新设置。",
                ));
            }
        }
        // Existing requests keep their queue deadline, affinity window and body limit.
        let wake = inner.settings.global_limit != next.global_limit
            || inner.settings.global_limit_auto != next.global_limit_auto
            || inner.settings.model_trace_skip_degraded != next.model_trace_skip_degraded;
        Self::commit_settings(&mut inner, next, wake, input.revision, |_| Ok(()))
    }
}
