//! Shared native context accounting. No transcript bodies are retained here.
use crate::{
    error::{Error, Result},
    native_cache::Limits,
};
use std::collections::HashMap;
use uuid::Uuid;

mod preconnect;
pub(crate) use preconnect::Template;

const MAX_DIRECTORIES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum State {
    /// Capacity is reserved under exclusive selection, before native preparation.
    Reserved,
    /// Bound to a native thread; output continues to add to its byte budget.
    Running,
    /// Reusable completed conversation; only Idle entries are ordinary LRU victims.
    Idle,
    /// Native turn still owns tool callbacks although its HTTP request has ended.
    Waiting,
    /// Still charged to the ledger until native closure is confirmed by release().
    Closing,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Token {
    id: Uuid,
    // A new claim increments this version so late cleanup cannot free its owner.
    version: u64,
}
struct Entry {
    token: Token,
    thread: Option<String>,
    state: State,
    bytes: usize,
    identity: Option<[u8; 32]>,
    success_version: u64,
    used: u64,
    cleanup_started: bool,
}
pub(crate) struct Ledger {
    entries: HashMap<Uuid, Entry>,
    pressure: tokio::sync::watch::Sender<()>,
    spare: Option<preconnect::Spare>,
    recent_start: Option<([u8; 32], tokio::time::Instant)>,
    pub(super) limits: Limits,
    version: u64,
    clock: u64,
    directories: usize,
}
impl Default for Ledger {
    fn default() -> Self {
        Self::new(
            crate::native_cache::limits().expect("native cache configuration validated at startup"),
        )
    }
}
impl Ledger {
    fn new(limits: Limits) -> Self {
        Self {
            entries: HashMap::new(),
            pressure: tokio::sync::watch::channel(()).0,
            spare: None,
            recent_start: None,
            limits,
            version: 0,
            clock: 0,
            directories: 0,
        }
    }
    pub(super) fn bytes(&self) -> usize {
        self.entries
            .values()
            .fold(0usize, |sum, e| sum.saturating_add(e.bytes))
    }
    fn by_thread(&self, thread: &str) -> Option<&Entry> {
        self.entries
            .values()
            .find(|e| e.thread.as_deref() == Some(thread))
    }
    pub(super) fn room(&self, thread: Option<&str>, bytes: usize) -> bool {
        self.room_after(thread, bytes, 0, self.bytes())
    }
    fn room_after(&self, thread: Option<&str>, bytes: usize, removed: usize, used: usize) -> bool {
        if thread.is_some_and(|t| {
            self.by_thread(t)
                .is_none_or(|e| !matches!(e.state, State::Idle | State::Waiting))
        }) {
            return false;
        }
        let remaining = self.entries.len() - removed;
        self.directories + removed < MAX_DIRECTORIES
            && (thread.is_some() || remaining < self.limits.threads)
            // One oversized conversation may complete in an otherwise empty
            // host. It cannot admit siblings and is discarded after completion.
            && (used.saturating_add(bytes) <= self.limits.bytes
                || remaining == usize::from(thread.is_some()))
    }
    // Simulate the real eviction order before closing even the first thread.
    // A large waiting turn may leave too little room even with every idle
    // sibling gone. Never count the continuation itself as reclaimable.
    fn next_eviction(&self, offer: &Offer) -> Option<String> {
        let thread = offer.thread.as_deref();
        let mut used = self.bytes();
        if self.room_after(thread, offer.bytes, 0, used) {
            return None;
        }
        let victims = self.candidates(thread);
        for (index, victim) in victims.iter().enumerate() {
            used = used.checked_sub(self.by_thread(victim)?.bytes)?;
            if self.room_after(thread, offer.bytes, index + 1, used) {
                return victims.into_iter().next();
            }
        }
        None
    }
    pub(super) fn retire(&self) -> bool {
        self.directories >= MAX_DIRECTORIES
    }
    pub(super) fn reserve(
        &mut self,
        thread: Option<&str>,
        bytes: usize,
        identity: Option<[u8; 32]>,
    ) -> Result<Token> {
        if !self.room(thread, bytes) {
            return Err(full());
        }
        self.version += 1;
        let version = self.version;
        if let Some(thread) = thread {
            let entry = self
                .entries
                .values_mut()
                .find(|e| e.thread.as_deref() == Some(thread))
                .ok_or_else(full)?;
            if !matches!(entry.state, State::Idle | State::Waiting) {
                return Err(full());
            }
            entry.token.version = version;
            entry.state = State::Reserved;
            entry.bytes = entry.bytes.saturating_add(bytes);
            return Ok(entry.token);
        }
        let token = Token {
            id: Uuid::new_v4(),
            version,
        };
        self.entries.insert(
            token.id,
            Entry {
                token,
                thread: None,
                state: State::Reserved,
                bytes,
                identity,
                success_version: 0,
                used: 0,
                cleanup_started: false,
            },
        );
        Ok(token)
    }
    fn entry_mut(&mut self, token: Token) -> Option<&mut Entry> {
        self.entries.get_mut(&token.id).filter(|e| e.token == token)
    }
    pub(super) fn bind(&mut self, token: Token, thread: &str) -> Result<()> {
        let entry = self.entry_mut(token).ok_or_else(full)?;
        if entry.state != State::Reserved || entry.thread.as_deref().is_some_and(|t| t != thread) {
            return Err(full());
        }
        entry.thread = Some(thread.into());
        entry.state = State::Running;
        Ok(())
    }
    pub(super) fn output(&mut self, token: Token, bytes: usize) {
        if let Some(e) = self.entry_mut(token) {
            e.bytes = e.bytes.saturating_add(bytes);
            self.notify_pressure();
        }
    }
    pub(super) fn watch_pressure(&self) -> tokio::sync::watch::Receiver<()> {
        self.pressure.subscribe()
    }
    fn notify_pressure(&self) {
        if self.pressure.receiver_count() != 0 && self.bytes() > self.limits.bytes {
            self.pressure.send_replace(());
        }
    }
    pub(super) fn finish(
        &mut self,
        token: Token,
        success: bool,
        waiting: bool,
        keep: bool,
    ) -> bool {
        self.clock += 1;
        let clock = self.clock;
        let limit = self.limits.bytes;
        let Some(e) = self.entry_mut(token) else {
            return false;
        };
        if e.state == State::Closing {
            return false;
        }
        if success {
            e.used = clock;
            e.success_version = token.version;
        }
        let keep = keep && e.bytes <= limit;
        e.state = if waiting {
            State::Waiting
        } else if keep {
            State::Idle
        } else {
            State::Closing
        };
        self.notify_pressure();
        keep
    }
    pub(super) fn oversized(&self, thread: &str) -> bool {
        self.by_thread(thread)
            .is_some_and(|e| e.bytes > self.limits.bytes)
    }
    pub(super) fn expire_waiter(&self, thread: &str) -> bool {
        self.oversized(thread)
            || (self.bytes() > self.limits.bytes
                // trim_contexts gets first choice of idle victims. Recheck
                // the actual remaining budget only after release confirms it.
                && !self.entries.values().any(|e| matches!(e.state, State::Idle | State::Closing))
                && self
                    .entries
                    .values()
                    .filter(|e| e.state == State::Waiting)
                    .min_by_key(|e| e.used)
                    .is_some_and(|e| e.thread.as_deref() == Some(thread)))
    }
    pub(super) fn closing(&mut self, thread: &str) -> Option<Token> {
        let entry = self
            .entries
            .values_mut()
            .find(|e| e.thread.as_deref() == Some(thread))?;
        if entry.cleanup_started {
            return None;
        }
        entry.cleanup_started = true;
        entry.state = State::Closing;
        Some(entry.token)
    }
    pub(super) fn release_unstarted(&mut self, token: Token) -> bool {
        self.entry_mut(token)
            .is_some_and(|entry| entry.thread.is_none())
            && self.release(token)
    }
    pub(super) fn release(&mut self, token: Token) -> bool {
        if self
            .entries
            .get(&token.id)
            .is_some_and(|e| e.token == token && e.state == State::Closing)
        {
            let entry = self.entries.remove(&token.id).unwrap();
            if self.spare.as_ref().is_some_and(|s| s.token == token) {
                self.spare = None;
            }
            self.directories += usize::from(entry.thread.is_some());
            self.notify_pressure();
            true
        } else {
            false
        }
    }
    pub(super) fn candidates(&self, protect: Option<&str>) -> Vec<String> {
        let mut entries: Vec<_> = self
            .entries
            .values()
            .filter(|e| e.state == State::Idle && e.thread.as_deref() != protect)
            .collect();
        entries.sort_by_key(|e| {
            let old = e.identity.is_some_and(|identity| {
                self.entries.values().any(|other| {
                    other.identity == Some(identity) && other.success_version > e.success_version
                })
            });
            // Discard an unused connection before any user conversation.
            (
                self.spare.as_ref().is_none_or(|s| s.token != e.token),
                !old,
                e.used,
                e.token.version,
            )
        });
        entries
            .into_iter()
            .filter_map(|e| e.thread.clone())
            .collect()
    }
}
pub(super) struct Offer {
    pub thread: Option<String>,
    pub bytes: usize,
}

/// The caller owns a native activity lease. Never release ledger capacity on
/// an acknowledgement alone, and never delete a live process's directories.
pub(crate) async fn close_context(
    backend: &std::sync::Arc<crate::backend::Backend>,
    slot: &super::Slot,
    thread: &str,
) -> bool {
    let token = {
        let mut state = backend.response_worker.lock().unwrap();
        let Some(state) = state.as_mut() else {
            return false;
        };
        state.sessions.retain(|s| s.thread != thread);
        state.resources.closing(thread)
    };
    let Some(token) = token else { return true };
    if backend.rpc.close_idle_thread(thread).await.is_err() {
        super::warm::retire(slot, backend);
        return false;
    }
    let retire = {
        let mut state = backend.response_worker.lock().unwrap();
        let Some(state) = state.as_mut() else {
            return false;
        };
        state.resources.release(token);
        state.resources.retire()
    };
    if retire {
        super::warm::retire(slot, backend);
    }
    true
}

impl super::Profiles {
    pub(super) async fn resource_offers(
        &self,
        account: Uuid,
        key: &[u8; 32],
        plan: &mut crate::responses::ReservationPlan<'_>,
        matched: &HashMap<u32, std::collections::HashSet<crate::responses::reuse::Session>>,
        waiting: Option<(u32, &crate::responses::reuse::Session)>,
    ) -> Result<HashMap<u32, Offer>> {
        let slots = self
            .response_slots
            .lock()
            .await
            .get(&account)
            .cloned()
            .unwrap_or_default();
        let mut offers = HashMap::new();
        let mut candidates = Vec::new();
        for slot in slots {
            let backend = {
                let Ok(worker) = slot.try_lock() else {
                    continue;
                };
                worker.clone()
            };
            let Some(backend) = backend else { continue };
            let session = {
                let state = backend.response_worker.lock().unwrap();
                let Some(state) = state
                    .as_ref()
                    .filter(|s| s.managed_contexts && s.matches(key) && !s.resources.retire())
                else {
                    continue;
                };
                if let Some((pid, session)) = waiting
                    && pid == backend.pid
                    && state
                        .resources
                        .by_thread(&session.thread)
                        .is_some_and(|e| matches!(e.state, State::Reserved | State::Running))
                {
                    return Err(Error::new(
                        "RESPONSE_CONTINUATION_BUSY",
                        "这组工具结果的原生续接正在处理中。",
                    ));
                }
                waiting
                    .filter(|(pid, _)| *pid == backend.pid)
                    .map(|(_, s)| s.clone())
                    .or_else(|| {
                        state
                            .sessions
                            .iter()
                            .find(|s| matched.get(&backend.pid).is_some_and(|m| m.contains(*s)))
                            .cloned()
                    })
            };
            let offer = Offer {
                thread: session.as_ref().map(|s| s.thread.clone()),
                bytes: plan.bytes(Some(&backend.rpc), session.as_ref())?,
            };
            let fits = backend
                .response_worker
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.resources.room(offer.thread.as_deref(), offer.bytes));
            candidates.push((slot, backend, offer.thread.is_some(), fits));
            offers.insert(candidates.last().unwrap().1.pid, offer);
        }
        // Only reclaim from the host we intend to use. Spare compatible hosts
        // must not lose their caches just because another host needs capacity.
        if candidates
            .iter()
            .any(|(_, _, target, fits)| *target && *fits)
        {
            return Ok(offers);
        }
        let can_reclaim = |backend: &crate::backend::Backend| {
            backend
                .response_worker
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.resources.next_eviction(&offers[&backend.pid]).is_some())
        };
        let chosen = candidates
            .iter()
            .position(|(_, backend, target, _)| *target && can_reclaim(backend))
            .or_else(|| {
                if candidates.iter().any(|(_, _, _, fits)| *fits) {
                    None
                } else {
                    candidates
                        .iter()
                        .position(|(_, backend, _, _)| can_reclaim(backend))
                }
            });
        if let Some(index) = chosen {
            let (slot, backend, _, _) = candidates.swap_remove(index);
            let offer = &offers[&backend.pid];
            loop {
                let victim = {
                    let state = backend.response_worker.lock().unwrap();
                    state
                        .as_ref()
                        .filter(|s| s.matches(key) && !s.resources.retire())
                        .and_then(|s| s.resources.next_eviction(offer))
                };
                let Some(victim) = victim else { break };
                if !self
                    .evict_context(account, &slot, &backend, &victim)
                    .await?
                {
                    break;
                }
            }
        }
        Ok(offers)
    }
    async fn evict_context(
        &self,
        account: Uuid,
        slot: &super::Slot,
        backend: &std::sync::Arc<crate::backend::Backend>,
        thread: &str,
    ) -> Result<bool> {
        let Ok(guard) = backend.response_activity.clone().try_read_owned() else {
            return Ok(false);
        };
        // Detach atomically before spawning; stale matches cannot claim this thread.
        {
            let mut state = backend.response_worker.lock().unwrap();
            let Some(state) = state.as_mut() else {
                return Ok(false);
            };
            if !state.resources.candidates(None).iter().any(|t| t == thread) {
                return Ok(false);
            }
            state.sessions.retain(|s| s.thread != thread);
            let entry = state
                .resources
                .entries
                .values_mut()
                .find(|e| e.thread.as_deref() == Some(thread))
                .unwrap();
            entry.state = State::Closing;
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let registration = match self.register_retained(account, cancel.clone()) {
            Ok(value) => value,
            Err(error) => {
                super::warm::retire(slot, backend);
                return Err(error);
            }
        };
        let backend = backend.clone();
        let slot = slot.clone();
        let thread = thread.to_owned();
        // Owned task survives a request dropping its join handle. Stop cancels
        // this task's wait and retires the host while siblings drain normally.
        tokio::spawn(async move {
            let _registration = registration;
            let _guard = guard;
            tokio::select! {
                result=close_context(&backend,&slot,&thread)=>result,
                _=cancel.cancelled()=>{super::warm::retire(&slot,&backend);false}
            }
        })
        .await
        .map_err(|_| full())
    }
    pub(super) async fn trim_contexts(
        &self,
        account: Uuid,
        slot: &super::Slot,
        backend: &std::sync::Arc<crate::backend::Backend>,
    ) -> Result<()> {
        loop {
            let victim = {
                let state = backend.response_worker.lock().unwrap();
                state
                    .as_ref()
                    .filter(|s| s.resources.bytes() > s.resources.limits.bytes)
                    .and_then(|s| s.resources.candidates(None).into_iter().next())
            };
            let Some(victim) = victim else { return Ok(()) };
            if !self.evict_context(account, slot, backend, &victim).await? {
                return Ok(());
            }
        }
    }
}
fn full() -> Error {
    Error::new(
        "NATIVE_RESOURCE_CHANGED",
        "原生线程容量或领取状态已变化，请重新准备请求。",
    )
}

/// A version-fenced handle used by the Responses adapter, never serialized.
#[derive(Clone)]
pub(crate) struct Tracker {
    pub(super) backend: std::sync::Weak<crate::backend::Backend>,
    pub(super) token: Token,
}
impl Tracker {
    pub(crate) fn reserve_input(&self, bytes: usize) -> Result<()> {
        let backend = self.backend.upgrade().ok_or_else(full)?;
        let mut worker = backend.response_worker.lock().unwrap();
        let state = worker.as_mut().ok_or_else(full)?;
        if state.resources.bytes().saturating_add(bytes) > state.resources.limits.bytes
            && state.resources.entries.len() != 1
        {
            return Err(full());
        }
        if state
            .resources
            .entry_mut(self.token)
            .is_none_or(|e| e.state != State::Running)
        {
            return Err(full());
        }
        state.resources.output(self.token, bytes);
        Ok(())
    }
    pub(crate) fn bind(&self, thread: &str) -> Result<()> {
        let backend = self.backend.upgrade().ok_or_else(full)?;
        let mut worker = backend.response_worker.lock().unwrap();
        worker
            .as_mut()
            .ok_or_else(full)?
            .resources
            .bind(self.token, thread)
    }
    pub(crate) fn output(&self, bytes: usize) {
        if let Some(backend) = self.backend.upgrade()
            && let Some(worker) = backend.response_worker.lock().unwrap().as_mut()
        {
            worker.resources.output(self.token, bytes);
        }
    }
}
pub(super) struct Reservation {
    pub tracker: Tracker,
    pub slot: super::Slot,
    pub finished: bool,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.finished
            && let Some(backend) = self.tracker.backend.upgrade()
        {
            super::warm::retire(&self.slot, &backend);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn add(l: &mut Ledger, t: &str, i: Option<[u8; 32]>, b: usize) -> Token {
        let v = l.reserve(None, b, i).unwrap();
        l.bind(v, t).unwrap();
        l.finish(v, true, false, true);
        v
    }
    #[test]
    fn cancelled_start_releases_only_its_unbound_reservation() {
        let mut ledger = Ledger::new(Limits {
            threads: 2,
            bytes: 128,
        });
        let live = add(&mut ledger, "live", None, 40);
        let waiting = ledger.reserve(None, 30, None).unwrap();
        assert!(!ledger.release_unstarted(waiting));
        ledger.finish(waiting, false, false, false);
        assert!(ledger.release_unstarted(waiting));
        assert!(!ledger.release_unstarted(waiting));
        assert_eq!(ledger.bytes(), 40);
        let closing = ledger.closing("live").unwrap();
        assert_eq!(closing, live);
        assert!(!ledger.release_unstarted(closing));
        assert!(ledger.release(closing));
    }
    #[test]
    fn counts_live_contexts_and_fences_late_cleanup() {
        let mut l = Ledger::new(Limits {
            threads: 2,
            bytes: 100,
        });
        let old = add(&mut l, "a", None, 20);
        add(&mut l, "b", None, 20);
        assert!(!l.room(None, 1));
        assert!(l.room(Some("a"), 1));
        let new = l.reserve(Some("a"), 5, None).unwrap();
        l.bind(new, "a").unwrap();
        assert_eq!(l.bytes(), 45);
        assert!(!l.release(old));
        assert_eq!(l.candidates(None), vec!["b"]);
        l.finish(new, true, true, true);
        assert_eq!(l.candidates(None), vec!["b"]);
        let closing = l.closing("b").unwrap();
        assert!(!l.room(None, 1));
        assert!(l.release(closing));
        assert!(!l.release(closing));
        assert!(l.room(None, 1));
    }
    #[test]
    fn a_large_rebuild_cannot_flush_idle_siblings_while_the_old_turn_is_waiting() {
        let mut l = Ledger::new(Limits {
            threads: 7,
            bytes: 128,
        });
        let old = l.reserve(None, 69, None).unwrap();
        l.bind(old, "old").unwrap();
        for n in 0..6 {
            add(&mut l, &n.to_string(), None, 1);
        }
        let rebuild = Offer {
            thread: None,
            bytes: 69,
        };
        assert_eq!(l.next_eviction(&rebuild), None); // running
        l.finish(old, true, true, true);
        assert_eq!(l.next_eviction(&rebuild), None); // waiting
        assert_eq!(l.candidates(None).len(), 6);
        let old = l.closing("old").unwrap();
        assert_eq!(l.next_eviction(&rebuild), None); // still charged
        l.release(old);
        assert!(l.room(None, rebuild.bytes));
        assert_eq!(l.next_eviction(&rebuild), None);
        assert_eq!(l.candidates(None).len(), 6);
    }
    #[test]
    fn eviction_stops_at_capacity_and_protects_the_matched_thread() {
        let mut l = Ledger::new(Limits {
            threads: 4,
            bytes: 100,
        });
        add(&mut l, "target", None, 30);
        add(&mut l, "cold", None, 10);
        add(&mut l, "hot", None, 20);
        let active = l.reserve(None, 35, None).unwrap();
        let mut offer = Offer {
            thread: Some("target".into()),
            bytes: 36,
        };
        assert_eq!(
            l.next_eviction(&offer),
            None,
            "reserved bytes cannot be freed"
        );
        offer.bytes = 35;
        assert_eq!(l.next_eviction(&offer).as_deref(), Some("cold"));
        let cold = l.closing("cold").unwrap();
        l.release(cold);
        assert_eq!(l.next_eviction(&offer).as_deref(), Some("hot"));
        l.output(active, 1);
        assert_eq!(l.next_eviction(&offer), None, "recheck after each close");
        offer.bytes = 14;
        assert!(l.room(Some("target"), offer.bytes));
        assert_eq!(l.next_eviction(&offer), None);
        l.directories = MAX_DIRECTORIES - 1;
        offer.bytes = 15;
        assert_eq!(l.next_eviction(&offer), None, "would retire this host");
    }
    #[test]
    fn oversized_input_runs_alone_then_releases_only_after_close() {
        let mut l = Ledger::new(Limits {
            threads: 4,
            bytes: 10,
        });
        let t = l.reserve(None, 12, None).unwrap();
        l.bind(t, "large").unwrap();
        assert!(!l.room(None, 0));
        assert!(!l.finish(t, true, false, true));
        assert_eq!(l.bytes(), 12);
        assert!(!l.room(None, 0));
        assert!(l.release(t));
        add(&mut l, "continued", None, 8);
        let continued = l.reserve(Some("continued"), 3, None).unwrap();
        l.bind(continued, "continued").unwrap();
        assert!(!l.finish(continued, true, false, true));
        assert_eq!(l.bytes(), 11);
    }
    #[test]
    fn old_versions_precede_lru_and_late_success_cannot_replace_newer() {
        let mut l = Ledger::new(Limits {
            threads: 8,
            bytes: 100,
        });
        add(&mut l, "unrelated", None, 1);
        let slow = l.reserve(None, 1, Some([1; 32])).unwrap();
        l.bind(slow, "slow").unwrap();
        add(&mut l, "new", Some([1; 32]), 1);
        l.finish(slow, true, false, true);
        assert_eq!(l.candidates(None), vec!["slow", "unrelated", "new"]);
        let reused = l.reserve(Some("slow"), 1, None).unwrap();
        l.bind(reused, "slow").unwrap();
        l.finish(reused, true, false, true);
        assert_eq!(l.candidates(None), vec!["new", "unrelated", "slow"]);
        assert_eq!(l.candidates(Some("new")), vec!["unrelated", "slow"]);
    }
    #[test]
    fn budget_pressure_wakes_waiters_and_rechecks_after_each_close() {
        let mut ledger = Ledger::new(Limits {
            threads: 3,
            bytes: 10,
        });
        let first = ledger.reserve(None, 4, None).unwrap();
        ledger.bind(first, "first").unwrap();
        ledger.finish(first, true, true, true);
        let next = ledger.reserve(None, 5, None).unwrap();
        ledger.bind(next, "next").unwrap();
        ledger.finish(next, true, true, true);
        let changes = ledger.watch_pressure();
        ledger.output(next, 1);
        assert!(!changes.has_changed().unwrap());
        ledger.output(next, 2);
        assert!(changes.has_changed().unwrap());
        assert!(ledger.expire_waiter("first"));
        assert!(!ledger.expire_waiter("next"));
        assert_eq!(ledger.closing("first"), Some(first));
        assert!(!ledger.expire_waiter("next"));
        assert!(ledger.release(first));
        assert_eq!(ledger.bytes(), 8);
        assert!(!ledger.expire_waiter("next"));
    }

    #[test]
    fn output_pressure_and_directory_limit() {
        let mut l = Ledger::new(Limits {
            threads: 1,
            bytes: 10,
        });
        for n in 0..256 {
            let t = n.to_string();
            let v = add(&mut l, &t, None, 1);
            l.output(v, 20);
            assert!(!l.finish(v, true, false, true));
            assert!(l.release(v));
        }
        assert!(l.retire());
        assert!(!l.room(None, 0));
        assert_eq!(l.bytes(), 0);
    }
    #[test]
    fn unknown_identities_failures_and_budget_reservations_do_not_refresh_lru() {
        let mut l = Ledger::new(Limits {
            threads: 4,
            bytes: 10,
        });
        add(&mut l, "a", None, 2);
        add(&mut l, "b", None, 2);
        let failed = l.reserve(Some("a"), 1, None).unwrap();
        l.bind(failed, "a").unwrap();
        l.finish(failed, false, false, true);
        assert_eq!(l.candidates(None), vec!["a", "b"]);
        let active = l.reserve(None, 4, Some([9; 32])).unwrap();
        l.bind(active, "active").unwrap();
        assert!(l.reserve(None, 2, None).is_err());
        assert_eq!(l.bytes(), 9);
        assert!(!l.candidates(None).contains(&"active".to_owned()));
        l.output(active, 4);
        l.finish(active, true, true, true);
        assert!(!l.expire_waiter("active"));
        let a = l.closing("a").unwrap();
        assert!(!l.expire_waiter("active"));
        l.release(a);
        assert!(!l.expire_waiter("active"));
        let b = l.closing("b").unwrap();
        l.release(b);
        assert!(!l.expire_waiter("active"));
    }
}
