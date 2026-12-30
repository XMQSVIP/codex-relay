//! B owns these identifiers. Caller hashes are local lookup keys, never a source
//! of authority, WebSocket ownership, cached response IDs or upstream metadata.
use super::{Error, Result, Uuid, pool::Route};
use crate::responses::{PredictionOrigin, PredictionParent, affinity::identity::Identity};
use codex_protocol::{ContextWindowId, SessionId, ThreadId};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{ErrorKind, Write},
    path::Path,
    sync::Mutex,
    time::Duration,
};
use tokio::time::Instant;

type Digest = [u8; 32];
const MAX_THREADS: usize = 1024;
const EXPIRE: Duration = Duration::from_secs(30 * 60);
pub(super) const TURN_STATE: &str = "x-codex-turn-state";

// An isolated account is a separate relay installation. Do not inspect or
// modify the user's desktop home or app-server's installation_id file.
pub(super) async fn installation(directory: &Path) -> Result<Uuid> {
    let directory = directory.to_owned();
    let invalid = || {
        Error::new(
            "PROVIDER_CONFIG",
            "无法读取或保存 B 方案安装标识，请检查账户目录和标识文件。",
        )
    };
    tokio::task::spawn_blocking(move || -> Result<Uuid> {
        if !std::fs::symlink_metadata(&directory)?.is_dir() {
            return Err(invalid());
        }
        let path = directory.join("official-transport-installation-id");
        let read = || -> Result<Uuid> {
            let info = std::fs::symlink_metadata(&path)?;
            if !info.is_file() || info.len() != 36 {
                return Err(invalid());
            }
            let id = std::fs::read_to_string(&path)?
                .parse::<Uuid>()
                .map_err(|_| invalid())?;
            if id.get_version_num() != 4 || id.get_variant() != uuid::Variant::RFC4122 {
                return Err(invalid());
            }
            Ok(id)
        };
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return read(),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let id = Uuid::new_v4();
        let mut tmp = tempfile::NamedTempFile::new_in(&directory)?;
        write!(tmp, "{id}")?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&path) {
            Ok(_) => Ok(id),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => read(),
            Err(e) => Err(e.error.into()),
        }
    })
    .await
    .map_err(|_| invalid())?
    .map_err(|_| invalid())
}

// Compare only like-for-like hints. Learning an additional field mid-window
// (or losing one when a client changes transport) is not itself a transition.
#[derive(Clone, Copy, Default)]
struct WindowHints([Option<Digest>; 3]);
impl From<Identity> for WindowHints {
    fn from(identity: Identity) -> Self {
        Self([
            identity.window,
            identity.window_context,
            identity.window_number,
        ])
    }
}
impl WindowHints {
    fn changed(self, next: Self) -> bool {
        self.0
            .into_iter()
            .zip(next.0)
            .find_map(|(a, b)| Some(a? != b?))
            .unwrap_or(false)
    }
    fn merge(&mut self, next: Self) {
        for (field, hint) in self.0.iter_mut().zip(next.0) {
            if hint.is_some() {
                *field = hint;
            }
        }
    }
}

#[derive(Clone)]
struct Thread {
    session: SessionId,
    id: ThreadId,
    window: ContextWindowId,
    window_number: u64,
    hints: WindowHints,
}
impl Thread {
    fn new(session: Option<SessionId>, root: bool, hints: WindowHints) -> Self {
        let session = session.unwrap_or_default();
        // core/src/session/session.rs: a root thread owns its session.
        let id = if root {
            ThreadId::from(session)
        } else {
            ThreadId::new()
        };
        Self {
            session,
            id,
            window: ContextWindowId::new_uuid_v7(),
            window_number: 0,
            hints,
        }
    }
}

#[derive(Clone)]
pub(super) struct Turn {
    installation: Uuid,
    thread: Thread,
    id: Uuid,
    hint: Option<Digest>,
    explicit: bool,
    prediction: Option<(PredictionParent, &'static str)>,
    // Filled after checkout. The registry only sees the pre-connection clone.
    state: Option<String>,
}
impl Turn {
    pub(super) fn fresh(installation: Uuid) -> Self {
        Self {
            installation,
            thread: Thread::new(None, true, WindowHints::default()),
            id: Uuid::now_v7(),
            hint: None,
            explicit: false,
            prediction: None,
            state: None,
        }
    }
    pub(super) fn scope(&self) -> (Uuid, Option<(ThreadId, u64)>) {
        (
            self.installation,
            self.explicit
                .then_some((self.thread.id, self.thread.window_number)),
        )
    }
    // Only after checkout has verified the connection, route, request options,
    // response ID and entire transcript. A tool reply can continue the same turn.
    pub(super) fn resume(&mut self, previous: &Self, delta: &[Value]) {
        if !self.explicit {
            self.thread = previous.thread.clone();
        }
        if !delta.is_empty()
            && delta.iter().all(|i| {
                matches!(
                    i["type"].as_str(),
                    Some(
                        "function_call_output"
                            | "custom_tool_call_output"
                            | "video_metadata_call_output"
                            | "video_read_call_output"
                            | "additional_tools"
                            | "configuration_update"
                    )
                )
            })
            && super::wire::has_input(delta)
        {
            if self.hint.is_none() {
                self.id = previous.id;
            }
            if self.id == previous.id && self.scope() == previous.scope() {
                self.state.clone_from(&previous.state);
            }
        }
    }
    // Only the first valid value from the upstream handshake or a metadata
    // event on that connection is authoritative. Never read downstream state.
    pub(super) fn remember_state(&mut self, value: &str) {
        if self.state.is_none()
            && !value.trim().is_empty()
            && value.len() <= 8192
            && value.bytes().all(|b| (32..=126).contains(&b))
        {
            self.state = Some(value.to_owned());
        }
    }
    pub(super) fn session(&self) -> String {
        self.thread.session.to_string()
    }
    pub(super) fn thread(&self) -> String {
        self.thread.id.to_string()
    }
    // The caller can only name the turn. The connection is the sole source of
    // its opaque state; a new or manual turn gets no previous state.
    pub(super) fn compact_metadata(
        &self,
        request: &super::Request,
        data: &mut Value,
    ) -> Result<()> {
        let mut turn: Value = serde_json::from_str(
            data["x-codex-turn-metadata"]
                .as_str()
                .ok_or_else(super::invalid)?,
        )?;
        data.as_object_mut()
            .ok_or_else(super::invalid)?
            .remove(TURN_STATE);
        let same = self.hint.is_some()
            && self.hint == request.official_identity.and_then(|i| i.turn)
            && turn["compaction"]["trigger"] == "auto"
            && turn["compaction"]["phase"] == "mid_turn";
        data["x-codex-installation-id"] = json!(self.installation);
        turn["installation_id"] = json!(self.installation);
        if same {
            data["turn_id"] = json!(self.id);
            turn["turn_id"] = json!(self.id);
            if let Some(state) = &self.state {
                data[TURN_STATE] = json!(state);
            }
        }
        if self.thread.session == SessionId::from(self.thread.id) {
            data["root_turn_id"] = turn["turn_id"].clone();
            turn["root_turn_id"] = turn["turn_id"].clone();
        }
        data["x-codex-turn-metadata"] = Value::String(turn.to_string());
        Ok(())
    }
    pub(super) fn context_window(&self) -> String {
        self.thread.window.to_string()
    }
    pub(super) fn window(&self) -> String {
        format!("{}:{}", self.thread.id, self.thread.window_number)
    }
    pub(super) fn installation(&self) -> String {
        self.installation.to_string()
    }
    pub(super) fn id(&self) -> Uuid {
        self.id
    }
    pub(super) fn prediction_parent(&self) -> Option<PredictionParent> {
        Some(PredictionParent {
            thread: Uuid::parse_str(&self.thread()).ok()?,
            turn: self.id,
            session: Uuid::parse_str(&self.session()).ok()?,
            origin: PredictionOrigin::Official(self.thread.window.clone()),
        })
    }
    pub(super) fn prediction(
        installation: Uuid,
        parent: PredictionParent,
        trigger: &'static str,
    ) -> Self {
        let mut child = Self::fresh(installation);
        if let PredictionOrigin::Official(window) = &parent.origin {
            child.thread.window = window.clone();
        }
        child.prediction = Some((parent, trigger));
        child
    }
    // A sample owns its own metadata session. Only cache routing uses the
    // verified parent's session, as in Codex's session_id_override.
    pub(super) fn cache_session(&self) -> String {
        self.prediction
            .as_ref()
            .map_or_else(|| self.session(), |(parent, _)| parent.session.to_string())
    }
    pub(super) fn turn_json(&self) -> String {
        let mut data = json!({
            "installation_id": self.installation,
            "thread_id": self.thread.id,
            "session_id": self.thread.session,
            "turn_id": self.id,
            "window_id": self.window(),
            "window_number": self.thread.window_number,
            "context_window_id": self.thread.window.to_string(),
            "request_kind": "turn"
        });
        if self.thread.session == SessionId::from(self.thread.id) {
            data["root_turn_id"] = json!(self.id);
        }
        if let Some((parent, trigger)) = &self.prediction {
            data["history_initialization"] = json!("warm_fork");
            data["thread_source"] = json!("composer_predictions");
            data["turn_trigger"] = json!("composer_predictions");
            data["forked_from_thread_id"] = json!(parent.thread);
            data["prediction_source_thread_id"] = json!(parent.thread);
            data["prediction_source_turn_id"] = json!(parent.turn);
            data["prediction_trigger"] = json!(trigger);
        }
        data.to_string()
    }
    pub(super) fn metadata(&self) -> Value {
        let mut data = json!({
            "x-codex-installation-id": self.installation,
            "session_id": self.thread.session,
            "thread_id": self.thread.id,
            "turn_id": self.id,
            "x-codex-window-id": self.window(),
            "x-codex-turn-metadata": self.turn_json()
        });
        if let Some(state) = &self.state {
            data[TURN_STATE] = json!(state);
        }
        if self.thread.session == SessionId::from(self.thread.id) {
            data["root_turn_id"] = json!(self.id);
        }
        data
    }
}

struct Entry {
    route: Route,
    tree: Digest,
    own: Digest,
    turn: Turn,
    // One unconsumed summary issued for this exact window, never its contents.
    pending_summary: Option<Digest>,
    touched: Instant,
}
#[derive(Default)]
pub(super) struct Registry(Mutex<VecDeque<Entry>>);
impl Registry {
    pub(super) fn begin(
        &self,
        route: &Route,
        installation: Uuid,
        input: Option<Identity>,
        adopted: Option<Digest>,
    ) -> Turn {
        let Some(identity) = input.filter(|i| i.reusable) else {
            return Turn::fresh(installation);
        };
        let Some(own) = identity.own else {
            return Turn::fresh(installation);
        };
        let tree = identity.session.unwrap_or(own);
        let mut entries = self.0.lock().unwrap();
        let same_tree = |e: &Entry| {
            e.route == *route
                && e.turn.installation == installation
                && e.tree == tree
                && e.touched.elapsed() < EXPIRE
        };
        let mut pending_summary = None;
        let hints = WindowHints::from(identity);
        let turn = if let Some(index) = entries.iter().position(|e| same_tree(e) && e.own == own) {
            let entry = entries.remove(index).unwrap();
            let mut previous = entry.turn;
            let thread = &mut previous.thread;
            // Receipt and explicit window change can refer to the same cut.
            // Advance exactly once, using only locally generated identifiers.
            if thread.hints.changed(hints)
                || (adopted.is_some() && adopted == entry.pending_summary)
            {
                thread.window_number = thread.window_number.saturating_add(1);
                thread.window = ContextWindowId::new_uuid_v7();
                thread.hints = hints;
            } else {
                pending_summary = entry.pending_summary;
                thread.hints.merge(hints);
            }
            if identity.turn.is_none() || identity.turn != previous.hint {
                previous.id = Uuid::now_v7();
            }
            previous.hint = identity.turn;
            previous
        } else {
            let session = entries
                .iter()
                .find(|e| same_tree(e))
                .map(|e| e.turn.thread.session);
            Turn {
                installation,
                thread: Thread::new(session, own == tree, hints),
                id: Uuid::now_v7(),
                hint: identity.turn,
                explicit: true,
                prediction: None,
                state: None,
            }
        };
        if entries.len() >= MAX_THREADS {
            entries.pop_front();
        }
        entries.push_back(Entry {
            route: route.clone(),
            tree,
            own,
            turn: turn.clone(),
            pending_summary,
            touched: Instant::now(),
        });
        turn
    }
    // Correlate compaction with an existing B window.
    // Never claim a socket, copy turn state, or advance a window on a request
    // which might fail, be cancelled or arrive late from the previous window.
    pub(super) fn compaction_scope(
        &self,
        route: &Route,
        install: Uuid,
        input: Option<Identity>,
    ) -> Option<crate::profiles::compaction::WireScope> {
        let identity = input.filter(|i| i.reusable && !i.scoped_fork)?;
        let own = identity.own?;
        let tree = identity.session.unwrap_or(own);
        let entries = self.0.lock().unwrap();
        let entry = entries.iter().find(|e| {
            e.route == *route
                && e.turn.installation == install
                && e.tree == tree
                && e.own == own
                && e.touched.elapsed() < EXPIRE
        })?;
        let thread = &entry.turn.thread;
        // For a standalone request, reject *any* contradictory window hint.
        // The primary window ID alone cannot overrule a conflicting context UUID.
        if thread
            .hints
            .0
            .into_iter()
            .zip(WindowHints::from(identity).0)
            .any(|(a, b)| matches!((a,b),(Some(a),Some(b)) if a!=b))
        {
            return None;
        }
        Some(crate::profiles::compaction::WireScope {
            session: entry.turn.session(),
            thread: entry.turn.thread(),
            number: thread.window_number,
            context_window: Some(thread.window.to_string()),
        })
    }
    pub(super) fn remember_summary(&self, window: &str, digest: Digest) {
        // The context UUID came from compaction_scope, never the client. If the
        // route retired or another turn advanced meanwhile, ignore a late result.
        let Ok(window) = serde_json::from_value::<ContextWindowId>(json!(window)) else {
            return;
        };
        let mut entries = self.0.lock().unwrap();
        if let Some(entry) = entries
            .iter_mut()
            .rev()
            .find(|e| e.turn.thread.window == window && e.touched.elapsed() < EXPIRE)
        {
            entry.pending_summary = Some(digest);
        }
    }
    pub(super) fn retire(&self, account: Uuid) {
        self.0
            .lock()
            .unwrap()
            .retain(|e| e.route.account != account);
    }
    pub(super) fn prune(&self) {
        self.0
            .lock()
            .unwrap()
            .retain(|e| e.touched.elapsed() < EXPIRE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn installation_is_atomic_persistent_and_account_local() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (first, second) = tokio::join!(installation(a.path()), installation(a.path()));
        let id = first.unwrap();
        assert_eq!(id.get_version_num(), 4);
        assert_eq!(id, second.unwrap());
        assert_eq!(id, installation(a.path()).await.unwrap());
        assert_ne!(id, installation(b.path()).await.unwrap());
        let file = a.path().join("official-transport-installation-id");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), id.to_string());
        std::fs::write(&file, "invalid").unwrap();
        assert!(installation(a.path()).await.is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "invalid");
    }
}

#[cfg(test)]
mod turn_tests {
    use super::*;

    #[test]
    fn compaction_state_requires_explicit_matching_mid_turn() {
        use crate::responses::affinity::identity::{Body, Headers};
        let mut r = crate::responses::Request::parse(json!({"model":"m","input":"text"})).unwrap();
        let id = |turn: &str| {
            Body::parse(&json!({"client_metadata":{"thread_id":"t","turn_id":turn}}))
                .resolve(Headers::default())
        };
        let mut prior = Turn::fresh(Uuid::new_v4());
        prior.hint = id("same").turn;
        prior.remember_state("opaque");
        for (trigger, phase, turn, same) in [
            ("auto", "mid_turn", "same", true),
            ("auto", "pre_turn", "same", false),
            ("manual", "mid_turn", "same", false),
            ("auto", "mid_turn", "new", false),
        ] {
            r.official_identity = Some(id(turn));
            let mut meta = json!({"turn_id":"fresh","x-codex-turn-metadata":json!({"turn_id":"fresh","compaction":{"trigger":trigger,"phase":phase}}).to_string()});
            prior.compact_metadata(&r, &mut meta).unwrap();
            assert_eq!(meta.get(TURN_STATE).is_some(), same);
            assert_eq!(meta["turn_id"] == json!(prior.id), same);
        }
    }

    #[test]
    fn only_a_tool_result_in_the_same_turn_can_reuse_upstream_state() {
        let mut first = Turn::fresh(Uuid::new_v4());
        for invalid in [
            "",
            " ",
            "invalid
",
            &"a".repeat(8193),
        ] {
            first.remember_state(invalid);
        }
        assert!(first.metadata().get(TURN_STATE).is_none());
        first.remember_state("opaque");
        first.remember_state("replacement");
        let tool = json!({"type":"custom_tool_call_output","call_id":"c","output":"ok"});
        let mut reply = Turn::fresh(first.installation);
        reply.resume(&first, std::slice::from_ref(&tool));
        assert_eq!(reply.metadata()[TURN_STATE], "opaque");
        assert!(!reply.turn_json().contains("opaque"));
        for delta in [
            vec![tool.clone(), json!({"type":"message"})],
            vec![json!({"type":"additional_tools"})],
            vec![],
        ] {
            let mut next = Turn::fresh(first.installation);
            next.resume(&first, &delta);
            assert!(next.metadata().get(TURN_STATE).is_none());
        }
        let mut different = Turn::fresh(first.installation);
        different.hint = Some([2; 32]);
        different.resume(&first, &[tool]);
        assert!(different.metadata().get(TURN_STATE).is_none());
    }
}
