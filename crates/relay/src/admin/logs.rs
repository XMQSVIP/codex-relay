use super::AdminState;
use crate::{
    error::{Error, Result},
    service_log::{self, Config},
};
use axum::{Json, extract::State};
use serde_json::Value;
use std::sync::Arc;

pub(super) async fn get(State(state): State<Arc<AdminState>>) -> Json<Value> {
    Json(state.logs.lock().await.view())
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    revision: u64,
    settings: Config,
}
pub(super) async fn save(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<Update>,
) -> Result<Json<Value>> {
    tokio::task::spawn_blocking(move || {
        let mut settings = state.logs.blocking_lock();
        settings.save(input.revision, input.settings)?;
        Ok(Json(settings.view()))
    })
    .await
    .map_err(|_| Error::new("LOG_SETTINGS", "保存日志设置失败。"))?
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Clear {
    confirmed: bool,
}
pub(super) async fn clear(Json(input): Json<Clear>) -> Result<Json<Value>> {
    if !input.confirmed {
        return Err(Error::new("INVALID_INPUT", "请先确认清空服务日志。"));
    }
    tokio::task::spawn_blocking(service_log::clear)
        .await
        .map_err(|_| Error::new("LOG_CLEAR", "清空日志任务失败。"))?
        .map_err(|_| {
            Error::new(
                "LOG_CLEAR",
                "无法清空当前端口日志，请检查文件日志是否启用及目录权限。",
            )
        })?;
    Ok(Json(serde_json::json!({"cleared":true})))
}
