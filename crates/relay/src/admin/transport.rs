use super::AdminState;
use crate::{
    error::{Error, Result},
    profiles::transport::Settings,
};
use axum::{Json, extract::State};
use serde_json::Value;
use std::sync::Arc;

pub(super) async fn read(State(state): State<Arc<AdminState>>) -> Result<Json<Value>> {
    state.profiles.transport_settings(None).await.map(Json)
}

pub(super) async fn save(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<Settings>,
) -> Result<Json<Value>> {
    // Complete persistence and publication together even if the admin tab is closed.
    let owner = state.clone();
    state
        .tasks
        .spawn(async move {
            let ids = if input.enabled {
                input.account_ids.clone()
            } else {
                Vec::new()
            };
            let saved = {
                let _setup = owner.account_setup.lock().await;
                owner.profiles.transport_settings(Some(input)).await?
            };
            for id in ids {
                owner.profiles.retire_idle_native_for_b(id).await;
            }
            Ok(saved)
        })
        .await
        .map_err(|_| Error::new("IO_ERROR", "传输设置保存失败。"))?
        .map(Json)
}
