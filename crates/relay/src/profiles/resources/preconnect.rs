//! One unused, ephemeral Codex thread per compatible account worker. Its only
//! RPC is thread/start. Only an admitted caller may inject history or start a turn.
use super::{Ledger, State, Token, Tracker, close_context};
use crate::{
    backend::Backend,
    operations::ClientAccess,
    profiles::{Profiles, Slot, warm},
    provider::Provider,
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(30);
const REPEAT_WINDOW: Duration = Duration::from_secs(60);
const MAX_SPARES: usize = 32;
const MIN_AVAILABLE_BYTES: u64 = 1024 * 1024 * 1024;
static ACCOUNTS: std::sync::Mutex<Vec<Uuid>> = std::sync::Mutex::new(Vec::new());

struct Permit(Uuid);
impl Permit {
    fn try_new(account: Uuid) -> Option<Self> {
        // Only an active worker with repeated demand reaches this point.
        // Unique holders bound the pool by both demand and the process cap.
        let mut accounts = ACCOUNTS.lock().unwrap();
        if accounts.len() >= MAX_SPARES || accounts.contains(&account) {
            return None;
        }
        accounts.push(account);
        Some(Self(account))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        ACCOUNTS.lock().unwrap().retain(|id| *id != self.0);
    }
}

const MAX_TEMPLATE: usize = 256 * 1024;

pub(crate) struct Template {
    signature: [u8; 32],
    bytes: usize,
    params: Value,
    provider: Provider,
}

impl Template {
    // params is the actual thread/start payload, before substituting a fresh
    // working directory. It never contains a client session ID or transcript.
    pub(crate) fn new(access: &ClientAccess, provider: &Provider, params: &Value) -> Option<Self> {
        if provider.id != "openai"
            || !provider.is_chatgpt_account()
            || params["isolatedDynamicTools"] != true
            || params["ephemeral"] != true
            || params.get("input").is_some()
        {
            return None;
        }
        let bytes = crate::media::json_size(params).ok()?;
        if bytes > MAX_TEMPLATE {
            return None;
        }
        let signature = warm::digest(&(access.key_id, access.group_id, provider, params)).ok()?;
        Some(Self {
            signature,
            bytes,
            params: params.clone(),
            provider: provider.clone(),
        })
    }
}

pub(super) struct Spare {
    pub(super) token: Token,
    _permit: Permit,
    signature: [u8; 32],
    deadline: Instant,
    ready: Option<(PathBuf, Value)>,
}

impl Ledger {
    fn discard_unstarted(&mut self, token: Token) {
        if self.spare.as_ref().is_some_and(|s| s.token == token)
            && self
                .entry_mut(token)
                .is_some_and(|e| e.state == State::Reserved && e.thread.is_none())
        {
            self.finish(token, false, false, false);
            self.release(token);
        }
    }

    fn stage(&mut self, account: Uuid, template: &Template) -> Option<Token> {
        // A single digest per worker, never one entry per customer key.
        let now = Instant::now();
        let last = self.recent_start.replace((template.signature, now));
        if !last.is_some_and(|(signature, at)| {
            signature == template.signature && now.duration_since(at) < REPEAT_WINDOW
        }) {
            return None;
        }
        // Never evict to speculate. Leave room for actual requests and avoid
        // racing active siblings or parked tool callbacks.
        if self.spare.is_some()
            || self.entries.len() + 1 >= self.limits.threads
            || self.bytes().saturating_add(template.bytes) > self.limits.bytes / 2
            || self.entries.values().any(|e| e.state != State::Idle)
        {
            return None;
        }
        let permit = Permit::try_new(account)?;
        let token = self.reserve(None, template.bytes, None).ok()?;
        self.spare = Some(Spare {
            token,
            _permit: permit,
            signature: template.signature,
            deadline: Instant::now() + TTL,
            ready: None,
        });
        Some(token)
    }

    fn claim(&mut self, token: Token, signature: [u8; 32]) -> Option<(PathBuf, Value)> {
        let spare = self.spare.as_ref()?;
        if spare.signature != signature || spare.deadline <= Instant::now() || spare.ready.is_none()
        {
            return None;
        }
        let old = spare.token;
        let entry = self.entries.get(&old.id)?;
        if entry.token != old || entry.state != State::Idle {
            return None;
        }
        let thread = entry.thread.clone()?;
        let current = self.entry_mut(token)?;
        if current.state != State::Reserved || current.thread.is_some() {
            return None;
        }
        // The incoming reservation already pays for its own full instructions
        // and tool catalog. Transfer the empty thread, never a transcript.
        current.thread = Some(thread);
        self.entries.remove(&old.id);
        self.spare.take()?.ready
    }

    fn expire(&mut self, token: Token) -> Option<String> {
        let spare = self.spare.as_ref()?;
        if spare.token != token || spare.deadline > Instant::now() {
            return None;
        }
        let entry = self.entry_mut(token)?;
        if entry.state != State::Idle {
            return None;
        }
        entry.state = State::Closing;
        entry.thread.clone()
    }
}

impl Tracker {
    pub(crate) fn take_preconnected(&self, template: &Template) -> Option<(PathBuf, Value)> {
        let backend = self.backend.upgrade()?;
        let mut worker = backend.response_worker.lock().unwrap();
        let worker = worker.as_mut().filter(|s| !s.retired)?;
        worker.resources.claim(self.token, template.signature)
    }
}

impl Profiles {
    pub(in crate::profiles) fn preconnect(
        &self,
        account: Uuid,
        slot: &Slot,
        backend: &Arc<Backend>,
        template: Template,
    ) {
        self.preconnect_with_memory(
            account,
            slot,
            backend,
            template,
            crate::responses::available_memory,
        );
    }

    fn preconnect_with_memory(
        &self,
        account: Uuid,
        slot: &Slot,
        backend: &Arc<Backend>,
        mut template: Template,
        available: fn() -> Option<u64>,
    ) {
        let Ok(current) = slot.try_lock() else { return };
        if !current.as_ref().is_some_and(|b| Arc::ptr_eq(b, backend)) {
            return;
        }
        let Ok(activity) = backend.response_activity.clone().try_read_owned() else {
            return;
        };
        let cancel = CancellationToken::new();
        let Ok(registration) = self.register_retained(account, cancel.clone()) else {
            return;
        };
        let (token, root) = {
            let mut worker = backend.response_worker.lock().unwrap();
            let Some(worker) = worker
                .as_mut()
                .filter(|s| s.standby && !s.retired && s.managed_contexts)
            else {
                return;
            };
            let Some(token) = worker.resources.stage(account, &template) else {
                return;
            };
            (token, worker.directory.path().to_owned())
        };
        let backend = backend.clone();
        let slot = slot.clone();
        tokio::spawn(async move {
            let _registration = registration;
            let _activity = activity;
            // Sample only after demand and budget checks, outside all locks.
            // No directory or RPC is needed when memory is scarce or unknown.
            let dir = available()
                .filter(|&bytes| bytes >= MIN_AVAILABLE_BYTES)
                .and_then(|_| {
                    tempfile::Builder::new()
                        .prefix("conversation-")
                        .tempdir_in(&root)
                        .ok()
                });
            let Some(dir) = dir else {
                if let Some(w) = backend.response_worker.lock().unwrap().as_mut() {
                    w.resources.discard_unstarted(token);
                }
                return;
            };
            let path = dir.keep();
            template.params["cwd"] = json!(path);
            let result = tokio::select! {
                biased;
                _=cancel.cancelled()=>return, // account shutdown owns the process
                result=backend.rpc.preconnect_responses_thread(template.params)=>result,
            };
            let started = match result {
                Ok(started) => started,
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "RPC_BACKPRESSURE"
                            | "RPC_PENDING_LIMIT"
                            | "RPC_REMOTE"
                            | "RPC_QUEUE_FULL"
                            | "RPC_METHOD_UNSUPPORTED"
                    ) =>
                {
                    // No thread started. A busy or rejecting RPC must not
                    // cause the loss of existing conversations.
                    if let Some(w) = backend.response_worker.lock().unwrap().as_mut() {
                        w.resources.discard_unstarted(token);
                        w.resources.directories += 1;
                    }
                    return;
                }
                Err(_) => {
                    // An unconfirmed start may have allocated a native thread.
                    warm::retire(&slot, &backend);
                    return;
                }
            };
            let Some(id) = started["thread"]["id"].as_str() else {
                warm::retire(&slot, &backend);
                return;
            };
            let valid = crate::native_session::verify_policy(&started, &template.provider).is_ok();
            let deadline = {
                let mut state = backend.response_worker.lock().unwrap();
                let Some(worker) = state.as_mut() else { return };
                let ledger = &mut worker.resources;
                if ledger.bind(token, id).is_err() {
                    return;
                }
                ledger.finish(token, false, false, true);
                if !valid || worker.retired || cancel.is_cancelled() {
                    None
                } else {
                    let spare = ledger.spare.as_mut().unwrap();
                    // Keep only the fields needed to recheck policy and defaults.
                    let mut summary: Value = [
                        "model",
                        "modelProvider",
                        "approvalPolicy",
                        "sandbox",
                        "reasoningEffort",
                        "serviceTier",
                    ]
                    .into_iter()
                    .filter_map(|k| started.get(k).map(|v| (k.to_owned(), v.clone())))
                    .collect();
                    summary["thread"] = json!({"id":id});
                    spare.ready = Some((path, summary));
                    Some(spare.deadline)
                }
            };
            if let Some(deadline) = deadline {
                schedule_expiry(&backend, &slot, deadline, token);
            } else {
                close_context(&backend, &slot, id).await;
            }
        });
    }
}

fn schedule_expiry(backend: &Arc<Backend>, slot: &Slot, deadline: Instant, token: Token) {
    // The timer must not extend a process lifetime or block account stop.
    let backend = Arc::downgrade(backend);
    let slot = Arc::downgrade(slot);
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        let (Some(backend), Some(slot)) = (backend.upgrade(), slot.upgrade()) else {
            return;
        };
        let Ok(_guard) = backend.response_activity.clone().try_read_owned() else {
            return;
        };
        let thread = backend
            .response_worker
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|s| s.resources.expire(token));
        if let Some(id) = thread {
            close_context(&backend, &slot, &id).await;
        }
    });
}

#[cfg(test)]
mod tests;
