//! Pinned account diagnostics. No retry, account fallback or automatic isolation.
use super::{AdminState, chat_test};
use crate::{
    error::{Error, Result},
    model_trace::{Answer, Score},
    operations::{
        Lease,
        model_trace::{Run, Schedule, Update},
    },
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct SettingsInput {
    auto_update: bool,
    revision: u64,
    schedule: Schedule,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    model: String,
}

pub(super) async fn settings(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<SettingsInput>,
) -> Result<Json<Value>> {
    state
        .operations
        .set_model_trace(input.revision, input.schedule, input.auto_update)?;
    Ok(Json(state.operations_snapshot()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Action {
    Check,
    Update,
    Restore,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateInput {
    revision: u64,
    action: Action,
}

pub(super) async fn update(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<UpdateInput>,
) -> Result<(StatusCode, Json<Value>)> {
    if matches!(input.action, Action::Restore) {
        state.operations.restore_trace(input.revision)?;
        return Ok((StatusCode::OK, Json(json!({"state":"restored"}))));
    }
    let update = state
        .operations
        .begin_trace_update(Some(input.revision), matches!(input.action, Action::Update))?
        .ok_or_else(|| Error::new("BUSY", "暂时无法检查更新。"))?;
    state.tasks.clone().spawn(async move {
        run_update(&state, update).await;
    });
    Ok((StatusCode::ACCEPTED, Json(json!({"state":"running"}))))
}

async fn run_update(state: &AdminState, update: Update) {
    tokio::select! {
        _ = state.shutdown.cancelled() => {},
        result = update.run() => if let Err(error)=result {crate::service_log::event!("model_trace_update: {}",error.code);},
    }
}

fn reserve(state: &AdminState, id: Uuid, model: String, automatic: bool) -> Result<(Run, Lease)> {
    state.profiles.require_no_login(id)?;
    let run = state
        .operations
        .trace_start(id, model, automatic, state.shutdown.child_token())?;
    let lease = run.lease(1)?;
    Ok((run, lease))
}

pub(super) async fn start(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<Uuid>,
    Json(input): Json<Input>,
) -> Result<(StatusCode, Json<Value>)> {
    let (run, first) = reserve(&state, id, input.model, false)?;
    state.tasks.clone().spawn(async move {
        execute(&state, run, first).await;
    });
    Ok((StatusCode::ACCEPTED, Json(json!({"state":"running"}))))
}

pub(super) async fn cancel(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    state.operations.cancel_trace(id)?;
    Ok(Json(json!({"state":"stopping"})))
}

async fn detect(state: &Arc<AdminState>, run: &Run, first: Lease) -> Result<Score> {
    let mut first = Some(first);
    let mut answers = Vec::with_capacity(3);
    let questions = tokio::select! {
        _=run.cancel.cancelled()=>return Err(Error::new("REQUEST_CANCELLED","检测已取消。")),
        questions=run.bundle.questions()=>questions?,
    };
    for (index, challenge) in questions.into_iter().enumerate() {
        state.profiles.require_no_login(run.id)?;
        let lease = match first.take() {
            Some(lease) => lease,
            None => run.next_lease(index + 1).await?,
        };
        if run.cancel.is_cancelled() {
            return Err(Error::new("REQUEST_CANCELLED", "检测已取消。"));
        }
        let text = chat_test::probe(state, run, lease, challenge.prompt).await?;
        answers.push(Answer {
            text,
            expected_count: challenge.expected_count,
        });
    }
    // Serialize CPU/memory-intensive classification after the last probe finishes.
    static SCORER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let _permit = tokio::select! {
        _=run.cancel.cancelled()=>return Err(Error::new("REQUEST_CANCELLED","检测已取消。")),
        result=SCORER.acquire()=>result.unwrap(),
    };
    run.bundle.classify(run.model.clone(), answers).await
}

async fn execute(state: &Arc<AdminState>, run: Run, first: Lease) {
    let result = detect(state, &run, first).await;
    if let Err(error) = run.finish(result) {
        crate::service_log::event!("model_trace_storage: {} {}", run.id, error.code);
    }
}

pub(super) fn maintain(state: &Arc<AdminState>) {
    let updater = state.clone();
    state.tasks.spawn(async move {
        loop {
            if let Ok(Some(update)) = updater.operations.begin_trace_update(None, true) {
                run_update(&updater, update).await;
            }
            tokio::select! {
                _=updater.shutdown.cancelled()=>break,
                _=tokio::time::sleep(Duration::from_secs(60))=>{},
            }
        }
    });
    start_scanner(state);
}

fn start_scanner(state: &Arc<AdminState>) {
    let wake = state.operations.trace_signal();
    let state = state.clone();
    state.tasks.clone().spawn(async move {
        loop {
            tokio::select! {
                _=state.shutdown.cancelled()=>break,
                _=wake.notified()=>{},
                _=tokio::time::sleep(Duration::from_secs(60))=>{},
            }
            for (id, model) in state.operations.trace_due() {
                if state.shutdown.is_cancelled() {
                    return;
                }
                if let Ok((run, first)) = reserve(&state, id, model, true) {
                    execute(&state, run, first).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::activation::{self, ActivationInput};
    use axum::{Router, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn activation_wakes_scanner_once_per_start_and_respects_disable() {
        let calls = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new().route("/v1/responses",post({
            let calls = calls.clone();
            move |Json(request): Json<Value>| async move {
                assert_eq!(request["model"],Schedule::default().model);
                if calls.fetch_add(1,Ordering::SeqCst) < 3 {
                    assert_eq!(request["reasoning"],json!({"effort":"low"}));
                } else {
                    assert_eq!(request["reasoning"],json!({"effort":"high"}));
                }
                Json(json!({"id":"resp_fixture","object":"response","status":"completed","model":request["model"],
                    "output":[{"id":"msg","type":"message","role":"assistant","content":[{"type":"output_text","text":"1,2,3"}]}],
                    "usage":{"input_tokens":1,"output_tokens":3,"total_tokens":4}}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let state = AdminState::new_with_network(4317, dir.path().join("accounts"), None, vec![])
            .await
            .unwrap();
        let config = crate::upstream::Input {
            base_url,
            api_key: Some("fixture".into()),
            transport: Default::default(),
        }
        .validate(None)
        .unwrap();
        let account = state
            .profiles
            .create_upstream("trace", config.clone(), "")
            .await
            .unwrap();
        let id = account.id;
        let ops = &state.operations;
        ops.register_accounts(&[(id, account.name)]).unwrap();
        ops.set_inference_route(id, ops.settings_revision(), Some(config.provider()))
            .unwrap();
        start_scanner(&state);
        let activate = async |enabled| {
            let _ = activation::set_activation(
                State(state.clone()),
                Path(id),
                Json(ActivationInput {
                    revision: ops.settings_revision(),
                    enabled,
                }),
            )
            .await
            .unwrap();
        };
        let wait_for = async |expected, active: usize| {
            // Allow the scoring engine to finish within its own 30-second deadline.
            tokio::time::timeout(Duration::from_secs(50), async {
                loop {
                    let snapshot = ops.snapshot();
                    let trace = &snapshot["accounts"][0]["modelTrace"];
                    if calls.load(Ordering::SeqCst) >= expected && trace["running"].is_null() {
                        assert_eq!(calls.load(Ordering::SeqCst), expected);
                        assert_eq!(trace["report"]["latest"]["automatic"], true);
                        assert_eq!(snapshot["active"], active);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        };
        let key = ops
            .create_api_key(
                serde_json::from_value(json!({
                    "name":"caller", "groupIds": [crate::operations::DEFAULT_GROUP]
                }))
                .unwrap(),
            )
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        ops.set_global(ops.settings_revision(), 1).unwrap();
        let client = ops.acquire_client(id, &access).await.unwrap();
        activation::start_enabled(&state);
        wait_for(3, 1).await;
        client.complete(Ok(())).unwrap();
        activation::start_enabled(&state);
        activate(true).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        activate(false).await;
        let mut schedule = ops.snapshot()["modelTrace"]["schedule"].clone();
        schedule["reasoningEffort"] = json!("high");
        ops.set_model_trace(
            ops.settings_revision(),
            serde_json::from_value(schedule).unwrap(),
            true,
        )
        .unwrap();
        activate(true).await;
        wait_for(6, 0).await;
        assert_eq!(
            ops.snapshot()["accounts"][0]["modelTrace"]["report"]["latest"]["reasoningEffort"],
            "high"
        );
        let mut config = ops.snapshot()["modelTrace"]["schedule"].clone();
        config["enabled"] = json!(false);
        ops.set_model_trace(
            ops.settings_revision(),
            serde_json::from_value(config).unwrap(),
            true,
        )
        .unwrap();
        activate(false).await;
        activate(true).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        state.shutdown.cancel();
        state.tasks.close();
        state.tasks.wait().await;
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        server.abort();
    }
}
