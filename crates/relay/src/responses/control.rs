use crate::{
    error::{Error, Result},
    rpc::Rpc,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

mod steering;
pub(super) use steering::Steering;

#[derive(Default)]
struct Additions {
    items: Arc<Vec<Value>>,
    limits: Vec<super::RequestLimit>,
    attempted: bool,
    confirmed_id: Option<Uuid>,
}

pub(super) enum CacheHistory {
    Original,
    Appended(Arc<Vec<Value>>),
    Uncertain,
}

pub(crate) struct SteerCommand {
    pub items: Vec<Value>,
    pub limit: super::RequestLimit,
    pub reply: tokio::sync::oneshot::Sender<Result<()>>,
}

#[derive(Default)]
pub(super) struct Control {
    steering: Mutex<Option<tokio::sync::mpsc::Sender<SteerCommand>>>,
    output_prefix: std::sync::atomic::AtomicUsize,
    active: Mutex<Option<(Rpc, String, String)>>,
    upstream: Mutex<Option<tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<Result<()>>>>>,
    history: Mutex<Option<Additions>>,
    interrupt_requested: AtomicBool,
    interrupt_accepted: AtomicBool,
    operation: tokio::sync::Mutex<()>,
    tracker: Mutex<Option<crate::profiles::resources::Tracker>>,
    account: std::sync::OnceLock<(uuid::Uuid, String)>,
    authorization: Mutex<
        Option<(
            Arc<crate::operations::Operations>,
            crate::operations::ClientAccess,
        )>,
    >,
}

impl Control {
    pub(super) fn set_authorization(
        &self,
        ops: Arc<crate::operations::Operations>,
        access: crate::operations::ClientAccess,
    ) {
        *self.authorization.lock().unwrap() = Some((ops, access));
    }
    pub(super) fn bind_account(&self, account: uuid::Uuid, model: &str) {
        self.account.get_or_init(|| (account, model.to_owned()));
    }
    pub(super) fn check_authorization(&self) -> Result<()> {
        if let Some((ops, access)) = self.authorization.lock().unwrap().as_ref() {
            ops.check_steering_access(access, self.account.get().map(|v| v.0))?;
        }
        Ok(())
    }
    pub(super) fn set_tracker(&self, tracker: Option<crate::profiles::resources::Tracker>) {
        *self.tracker.lock().unwrap() = tracker;
    }
    pub fn activate(&self, rpc: &Rpc, thread: &str, turn: &str) {
        self.history.lock().unwrap().get_or_insert_default();
        *self.active.lock().unwrap() = Some((rpc.clone(), thread.into(), turn.into()));
    }
    pub(super) fn interrupt_channel(
        &self,
        sender: tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<Result<()>>>,
    ) {
        *self.upstream.lock().unwrap() = Some(sender);
    }
    pub(super) fn steering_channel(&self) -> tokio::sync::mpsc::Receiver<SteerCommand> {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        *self.steering.lock().unwrap() = Some(tx);
        rx
    }
    pub(super) fn commit_step(
        &self,
        output: &[Value],
        items: Vec<Value>,
        limits: Vec<super::RequestLimit>,
    ) {
        // The connection ledger must replay output *before* the user message that followed it.
        let mut history = self.history.lock().unwrap();
        let h = history.get_or_insert_default();
        let all = Arc::make_mut(&mut h.items);
        all.extend_from_slice(output);
        all.extend(items);
        h.limits.extend(limits);
        self.output_prefix
            .fetch_add(output.len(), Ordering::Relaxed);
    }
    pub(super) fn output_prefix(&self) -> usize {
        self.output_prefix.load(Ordering::Relaxed)
    }
    pub fn finish(&self) {
        self.steering.lock().unwrap().take();
        self.upstream.lock().unwrap().take();
        self.active.lock().unwrap().take();
    }
    pub fn take_additions(&self) -> (Vec<Value>, Vec<super::RequestLimit>) {
        let additions = self.history.lock().unwrap().take().unwrap_or_default();
        (Arc::unwrap_or_clone(additions.items), additions.limits)
    }
    pub fn retire(&self) {
        // Recent responses only need interrupt state, even after a failed turn.
        self.finish();
        self.history.lock().unwrap().take();
        self.tracker.lock().unwrap().take();
    }
    // Called after finish(). A pending or unacknowledged operation may already
    // have changed the native history. Never wait for it or guess its outcome.
    pub fn cache_history(&self, observed: &Steering) -> CacheHistory {
        let Ok(_operation) = self.operation.try_lock() else {
            return CacheHistory::Uncertain;
        };
        if self.interrupt_requested() {
            return CacheHistory::Uncertain;
        }
        let history = self.history.lock().unwrap();
        match history.as_ref() {
            Some(h) if !h.attempted => CacheHistory::Original,
            Some(h)
                if h.confirmed_id
                    .is_some_and(|id| observed.matches(id, &h.items)) =>
            {
                // Share the input with the WS ledger until fingerprinting finishes.
                CacheHistory::Appended(h.items.clone())
            }
            _ => CacheHistory::Uncertain,
        }
    }
    pub fn interrupt_requested(&self) -> bool {
        self.interrupt_requested.load(Ordering::SeqCst)
    }
    // Only after finish() and the matching interrupted terminal. The RPC
    // reply can trail that notification. Never wait on ordinary completions.
    pub(super) async fn confirmed_unsteered_interrupt(&self) -> bool {
        if !self.interrupt_accepted.load(Ordering::SeqCst) {
            let Ok(_operation) =
                tokio::time::timeout(std::time::Duration::from_millis(250), self.operation.lock())
                    .await
            else {
                return false;
            };
            if !self.interrupt_accepted.load(Ordering::SeqCst) {
                return false;
            }
        }
        // Accepted interrupts bar subsequent steering, even after the lock drops.
        self.history
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|h| !h.attempted)
    }
    pub async fn interrupt(&self) -> Result<()> {
        let _operation = self.operation.lock().await;
        if self.interrupt_accepted.load(Ordering::SeqCst) {
            return Ok(());
        }
        let direct = self.upstream.lock().unwrap().clone();
        if let Some(tx) = direct {
            self.check_authorization()?;
            let (ack, rx) = tokio::sync::oneshot::channel();
            let inactive = || Error::new("RESPONSE_NOT_ACTIVE", "上游响应已结束或无法中断。");
            tx.try_send(ack).map_err(|_| inactive())?;
            self.interrupt_requested.store(true, Ordering::SeqCst);
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
                .await
                .map_err(|_| inactive())
                .and_then(|r| r.map_err(|_| inactive()))
                .and_then(|r| r);
            self.interrupt_accepted
                .store(result.is_ok(), Ordering::SeqCst);
            if result
                .as_ref()
                .is_err_and(|e| e.code == "INTERRUPT_REJECTED")
            {
                self.interrupt_requested.store(false, Ordering::SeqCst);
            }
            return result;
        }
        let (rpc, thread, turn) = self
            .active
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::new("RESPONSE_NOT_ACTIVE", "响应已经结束或尚未开始。"))?;
        self.interrupt_requested.store(true, Ordering::SeqCst);
        let result = rpc
            .request_timeout(
                "turn/interrupt",
                json!({"threadId":thread,"turnId":turn}),
                std::time::Duration::from_secs(10),
            )
            .await;
        if result.is_ok() {
            self.interrupt_accepted.store(true, Ordering::SeqCst);
        } else {
            self.interrupt_requested.store(false, Ordering::SeqCst);
        }
        result.map(|_| ())
    }
    pub async fn steer(&self, input: Value, limit: super::RequestLimit) -> Result<()> {
        let _operation = self.operation.lock().await;
        if self.interrupt_requested() {
            return Err(Error::new(
                "RESPONSE_NOT_ACTIVE",
                "响应正在中断，请在下一轮提交输入。",
            ));
        }
        let items = super::request::normalize_input(input)?;
        let direct = self.steering.lock().unwrap().clone();
        if let Some(tx) = direct {
            self.check_authorization()?;
            let (reply, rx) = tokio::sync::oneshot::channel();
            let inactive = || Error::new("RESPONSE_NOT_ACTIVE", "响应已结束或不能再追加输入。");
            tx.try_send(SteerCommand {
                items,
                limit,
                reply,
            })
            .map_err(|_| inactive())?;
            return tokio::time::timeout(std::time::Duration::from_secs(10), rx)
                .await
                .map_err(|_| inactive())?
                .map_err(|_| inactive())?;
        }
        let mut native = vec![];
        let mut features = vec![];
        use crate::operations::Feature;
        for item in &items {
            if item["type"] != "message" || item["role"] != "user" {
                return Err(super::invalid("追加输入仅接受 user 消息。"));
            }
            for part in item["content"].as_array().unwrap() {
                match part["type"].as_str() {
                    Some("input_text") => {
                        native.push(json!({"type":"text","text":part["text"],"text_elements":[]}))
                    }
                    Some("input_audio") => {
                        if !features.contains(&Feature::AudioInput) {
                            features.push(Feature::AudioInput);
                        }
                        native.push(json!({"type":"audio","url":part["audio_url"]}));
                    }
                    Some("input_image") => {
                        if !features.contains(&Feature::ImageInput) {
                            features.push(Feature::ImageInput);
                        }
                        let mut image = json!({"type":"image","url":part["image_url"]});
                        if !part["detail"].is_null() {
                            image["detail"] = part["detail"].clone();
                        }
                        native.push(image);
                    }
                    _ => return Err(super::invalid("追加输入只接受用户文本、图片和音频。")),
                }
            }
        }
        let (rpc, thread, turn) = self
            .active
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::new("RESPONSE_NOT_ACTIVE", "响应尚未开始或已经结束。"))?;
        let check = || {
            if self.active.lock().unwrap().is_none() {
                return Err(Error::new("RESPONSE_NOT_ACTIVE", "响应已结束。"));
            }
            if features.is_empty() {
                return self.check_authorization();
            }
            let (account, model) = self
                .account
                .get()
                .ok_or_else(|| super::invalid("追加媒体缺少账户。"))?;
            let auth = self.authorization.lock().unwrap();
            let (ops, access) = auth
                .as_ref()
                .ok_or_else(|| super::invalid("追加媒体缺少授权。"))?;
            ops.check_steering_media(access, *account, model, &features)
        };
        check()?;
        if let Some((_, model)) = self.account.get().filter(|_| !features.is_empty()) {
            super::service_tier::verify_model(
                &rpc,
                model,
                false,
                None,
                features.contains(&Feature::AudioInput),
                features.contains(&Feature::ImageInput),
            )
            .await?;
        }
        check()?;
        if let Some(tracker) = self.tracker.lock().unwrap().as_ref() {
            tracker.reserve_input(crate::media::json_size(&native)?)?;
        }
        let mut params = json!({"threadId":thread,"expectedTurnId":turn});
        params["input"] = Value::Array(native);
        // Mark even an uncertain send before awaiting RPC. A second steer can
        // coalesce with the first, so neither can prove the exact input order.
        let candidate = {
            let mut history = self.history.lock().unwrap();
            let history = history
                .as_mut()
                .ok_or_else(|| Error::new("RESPONSE_NOT_ACTIVE", "响应已结束。"))?;
            let first = !history.attempted;
            history.attempted = true;
            history.confirmed_id = None;
            (first && crate::native_cache::enabled() && steering::plain_text(&items).is_some())
                .then(Uuid::new_v4)
        };
        if let Some(id) = candidate {
            params["clientUserMessageId"] = json!(id);
        }
        let reply = rpc.request_checked("turn/steer", params, check).await?;
        // Acknowledgement can race completion. Never repopulate a retired turn.
        if let Some(history) = self.history.lock().unwrap().as_mut() {
            history.confirmed_id = candidate.filter(|_| reply["turnId"] == turn);
            Arc::make_mut(&mut history.items).extend(items);
            history.limits.push(limit);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::{ApiKeyGroup, DEFAULT_GROUP};
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn terminal_before_interrupt_reply_needs_ack_and_no_steer_attempt() {
        use tokio::io::AsyncWriteExt;
        for (accepted, attempted) in [(true, false), (false, false), (true, true)] {
            let (client, peer) = tokio::io::duplex(1024);
            let (reader, writer) = tokio::io::split(client);
            let rpc = Rpc::from_io(reader, writer);
            let control = Control::default();
            control.activate(&rpc, "thread", "turn");
            control.history.lock().unwrap().as_mut().unwrap().attempted = attempted;
            let terminal = async {
                let (reader, mut writer) = tokio::io::split(peer);
                let line = BufReader::new(reader)
                    .lines()
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(frame["method"], "turn/interrupt");
                control.finish();
                let mut reply = if accepted {
                    json!({"result":{}})
                } else {
                    json!({"error":{"code":-32000,"message":"rejected"}})
                };
                reply["id"] = frame["id"].clone();
                let (keep, ()) = tokio::join!(control.confirmed_unsteered_interrupt(), async {
                    tokio::task::yield_now().await;
                    writer
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                });
                assert_eq!(keep, accepted && !attempted);
            };
            let (reply, ()) = tokio::join!(control.interrupt(), terminal);
            assert_eq!(reply.is_ok(), accepted);
            rpc.close();
        }
    }

    #[tokio::test]
    async fn steering_waiting_for_control_lock_rechecks_the_admitted_group() {
        let root = tempfile::tempdir().unwrap();
        let ops = crate::operations::Operations::open(root.path()).unwrap();
        let key = ops
            .create_api_key(
                serde_json::from_value(json!({"name":"steer owner","groupIds":[DEFAULT_GROUP]}))
                    .unwrap(),
            )
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        let group = ops
            .save_group(
                None,
                serde_json::from_value(json!({
                    "revision":ops.snapshot()["revision"],"name":"new group","enabled":true
                }))
                .unwrap(),
            )
            .unwrap();
        let (client, peer) = tokio::io::duplex(1024);
        let (reader, writer) = tokio::io::split(client);
        let rpc = Rpc::from_io(reader, writer);
        let control = Arc::new(Control::default());
        control.activate(&rpc, "thread", "turn");
        control.set_authorization(ops.clone(), access.clone());
        let held = control.operation.lock().await;
        let pending = {
            let control = control.clone();
            tokio::spawn(async move {
                control
                    .steer(
                        json!("late input"),
                        crate::responses::RequestMemory::default().begin(128),
                    )
                    .await
            })
        };
        ops.set_api_key_group(
            access.key_id,
            ApiKeyGroup {
                revision: 1,
                group_id: group,
            },
        )
        .unwrap();
        drop(held);
        assert_eq!(pending.await.unwrap().unwrap_err().code, "INVALID_API_KEY");
        let mut lines = BufReader::new(peer).lines();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), lines.next_line())
                .await
                .is_err()
        );
        rpc.close();
    }
}
