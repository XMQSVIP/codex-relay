//! Caller identity is local routing/isolation data, never an upstream identity override.
use crate::operations::CompactionTrigger;
use axum::http::HeaderMap;
use serde_json::Value;

type Digest = [u8; 32];

#[derive(Clone, Copy, Debug, Default)]
struct Field {
    value: Option<Digest>,
    conflict: bool,
}
impl Field {
    fn add(&mut self, value: &str) {
        // Check controls before trimming: a newline is not harmless whitespace.
        if value.chars().any(char::is_control) {
            return;
        }
        let value = value.trim();
        if value.is_empty() || value.len() > 512 {
            return;
        }
        let digest = crate::profiles::warm::digest(&value).expect("string digest");
        self.conflict |= self.value.is_some_and(|old| old != digest);
        self.value = Some(digest);
    }
    fn present(self) -> bool {
        self.value.is_some() || self.conflict
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Fields {
    session: Field,
    thread: Field,
    turn: Field,
    window: Field,
    window_context: Field,
    window_number: Field,
    parent: Field,
    parent_name: Option<&'static str>,
    child: bool,
    // A malformed explicit identity is not evidence of a sanitized request.
    declared_identity: bool,
}
impl Fields {
    fn merge(&mut self, value: &Value) {
        self.declared_identity |= [
            "session_id",
            "conversation_id",
            "thread_id",
            "window_id",
            "x-codex-window-id",
        ]
        .iter()
        .any(|key| value.get(*key).is_some());
        for (field, names) in [
            (&mut self.session, &["session_id", "conversation_id"][..]),
            (&mut self.thread, &["thread_id"][..]),
            (&mut self.turn, &["turn_id"][..]),
            (&mut self.window, &["window_id", "x-codex-window-id"][..]),
            (&mut self.window_context, &["context_window_id"][..]),
        ] {
            for name in names {
                if let Some(value) = value[*name].as_str() {
                    field.add(value);
                }
            }
        }
        if let Some(number) = value["window_number"]
            .as_u64()
            .filter(|n| *n <= u32::MAX as u64)
        {
            self.window_number.add(&number.to_string());
        }
        for name in [
            "parent_thread_id",
            "forked_from_thread_id",
            "forked_from_id",
        ] {
            if let Some(value) = value[name].as_str() {
                self.add_parent(name, value);
            }
        }
        self.child |= value["subagent_kind"]
            .as_str()
            .is_some_and(|v| !v.trim().is_empty());
    }
    fn add_parent(&mut self, name: &'static str, value: &str) {
        self.parent.add(value);
        if self.parent.present() {
            self.parent_name.get_or_insert(name);
        }
    }
    fn metadata(&mut self, raw: &str) -> Option<Value> {
        if raw.len() > 16 * 1024 {
            return None;
        }
        let value = serde_json::from_str(raw).ok()?;
        self.merge(&value);
        Some(value)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Headers {
    pub(crate) compaction: Option<bool>,
    trigger: Option<CompactionTrigger>,
    details: CompactionFields,
    metadata: Fields,
    plain: Fields,
}

// Keep only protocol constants, never the raw header or a client identifier.
const COMPACTION_FIELDS: [(&str, &[&str]); 4] = [
    ("trigger", &["manual", "auto"]),
    (
        "reason",
        &["user_requested", "context_limit", "context_window_exceeded"],
    ),
    (
        "phase",
        &["standalone_turn", "pre_turn", "mid_turn", "post_turn"],
    ),
    ("strategy", &["memento"]),
];

type CompactionFields = [Option<&'static str>; COMPACTION_FIELDS.len()];

fn compaction_fields(turn: &Value) -> CompactionFields {
    COMPACTION_FIELDS.map(|(key, allowed)| {
        let value = turn["compaction"][key].as_str()?;
        allowed.iter().copied().find(|v| *v == value)
    })
}

fn trigger(turn: &Value) -> Option<CompactionTrigger> {
    use CompactionTrigger::*;
    let details = &turn["compaction"];
    match (details["trigger"].as_str(), details["reason"].as_str()) {
        (Some("auto"), Some("user_requested"))
        | (Some("manual"), Some("context_limit" | "context_window_exceeded")) => Some(Unknown),
        (Some("auto"), _) | (None, Some("context_limit" | "context_window_exceeded")) => Some(Auto),
        (Some("manual"), _) | (None, Some("user_requested")) => Some(Manual),
        (Some(_), _) => Some(Unknown),
        _ => None,
    }
}

impl Headers {
    // HTTP can supply details in the header, the body, or both. Conflicting
    // declarations cannot establish a trigger; do not forward a guess.
    pub(crate) fn compaction_metadata(&self, body: &Value) -> (Option<u64>, Value) {
        let mut details = serde_json::json!({});
        let turn = crate::responses::compaction_turn(body);
        let number = turn
            .as_ref()
            .and_then(|t| t["window_number"].as_u64())
            .filter(|n| *n <= u32::MAX as u64);
        if self.resolved_trigger(body, turn.as_ref()) == Some(CompactionTrigger::Unknown) {
            return (number, details);
        }
        let fields = turn.as_ref().map(compaction_fields).unwrap_or_default();
        for (i, (key, _)) in COMPACTION_FIELDS.into_iter().enumerate() {
            let (header, field) = (self.details[i], fields[i]);
            if let (Some(a), Some(b)) = (header, field)
                && a != b
            {
                continue;
            }
            if let Some(value) = field.or(header) {
                details[key] = value.into();
            }
        }
        (number, details)
    }

    fn resolved_trigger(&self, body: &Value, turn: Option<&Value>) -> Option<CompactionTrigger> {
        let metadata = &body["client_metadata"]["x-codex-turn-metadata"];
        if self.compaction == Some(false) || (!metadata.is_null() && turn.is_none()) {
            return Some(CompactionTrigger::Unknown);
        }
        match (self.trigger, turn.and_then(trigger)) {
            (Some(a), Some(b)) if a != b => Some(CompactionTrigger::Unknown),
            (a, b) => a.or(b),
        }
    }

    // Only used for an already identified compaction. Never promote a turn
    // to a compaction from the trigger or reason alone.
    pub(crate) fn compaction_trigger(&self, body: &Value) -> CompactionTrigger {
        let turn = crate::responses::compaction_turn(body);
        self.resolved_trigger(body, turn.as_ref())
            .unwrap_or(CompactionTrigger::Unknown)
    }

    pub(crate) fn parse(headers: &HeaderMap) -> Self {
        let mut result = Self::default();
        for raw in headers.get_all("x-codex-turn-metadata") {
            let turn = raw
                .to_str()
                .ok()
                .and_then(|raw| result.metadata.metadata(raw));
            // A connection upgrade is not a turn. Never carry a one-shot
            // compaction header to every future WebSocket frame.
            if !headers.contains_key("upgrade") {
                result.trigger = turn.as_ref().and_then(trigger);
                result.compaction = Some(
                    result.compaction.is_none()
                        && turn
                            .as_ref()
                            .is_some_and(crate::responses::remote_compaction_marker),
                );
                if result.compaction == Some(true)
                    && let Some(turn) = &turn
                {
                    result.details = compaction_fields(turn);
                }
            }
        }
        for (field, names) in [
            (
                &mut result.plain.session,
                &["session-id", "session_id", "conversation_id"][..],
            ),
            (&mut result.plain.thread, &["thread-id", "thread_id"][..]),
        ] {
            for name in names {
                for raw in headers.get_all(*name) {
                    result.plain.declared_identity = true;
                    if let Ok(raw) = raw.to_str() {
                        field.add(raw);
                    }
                }
            }
        }
        result.plain.declared_identity |= headers.contains_key("x-codex-window-id");
        for raw in headers.get_all("x-codex-window-id") {
            if let Ok(window) = raw.to_str() {
                result.plain.window.add(window);
            }
        }
        for raw in headers.get_all("x-codex-parent-thread-id") {
            if let Ok(raw) = raw.to_str() {
                result.plain.add_parent("x-codex-parent-thread-id", raw);
            }
        }
        result.plain.child = crate::subagent::from_headers(headers).is_some();
        result
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Body {
    explicit: Fields,
    metadata: Fields,
    plain: Fields,
    fork: Option<Result<Digest, &'static str>>,
}

// On account changes codex-proxy-rs removes the session, thread and window
// identifiers. It scopes the surviving IDs together and preserves UUIDv7 time.
// Ordinary persisted forks use their own thread as the cache key. Ephemeral
// forks can share an ancestor's key and context window, so neither is sufficient
// on its own. This separate namespace never addresses explicitly named threads.
fn scoped_fork(body: &Value, turn: &Value) -> Result<Digest, &'static str> {
    fn id(value: &Value) -> Option<uuid::Uuid> {
        let raw = value.as_str()?;
        let id = uuid::Uuid::try_parse(raw).ok()?;
        (id.get_version_num() == 7
            && id.get_variant() == uuid::Variant::RFC4122
            && id.to_string() == raw)
            .then_some(id)
    }
    let parent = id(&turn["forked_from_thread_id"]).ok_or("invalid_fork_parent")?;
    let child = id(&body["prompt_cache_key"]).ok_or("missing_or_invalid_fork_key")?;
    if child.as_bytes()[..6] <= parent.as_bytes()[..6] {
        return Err("shared_or_older_fork_key");
    }
    let ordinal = turn["forked_from_ordinal_exclusive"]
        .as_u64()
        .ok_or("missing_fork_position")?;
    let window = id(&turn["context_window_id"]).ok_or("missing_or_invalid_context_window")?;
    if child == window {
        return Err("shared_context_window_key");
    }
    crate::profiles::warm::digest(&("scoped-codex-fork-v1", parent, ordinal, window, child))
        .map_err(|_| "invalid_fork_metadata")
}

impl Body {
    pub(crate) fn parse(body: &Value) -> Self {
        let mut result = Self::default();
        result.explicit.merge(&body["client_metadata"]);
        result.plain.merge(body);
        for object in [body, &body["client_metadata"]] {
            for key in ["x-codex-turn-metadata", "turn_metadata", "turnMetadata"] {
                if let Some(raw) = object[key].as_str()
                    && let Some(turn) = result.metadata.metadata(raw)
                    && turn.get("forked_from_thread_id").is_some()
                {
                    let candidate = scoped_fork(body, &turn);
                    result.fork = Some(match result.fork {
                        Some(other) if other != candidate => Err("conflicting_fork_metadata"),
                        _ => candidate,
                    });
                }
            }
        }
        result.plain.child |= crate::subagent::from_body(body).is_some();
        result
    }

    pub(crate) fn resolve_for_transport(self, mut headers: Headers, websocket: bool) -> Identity {
        // A handshake turn cannot be a default for subsequent WebSocket frames.
        // HTTP headers, in contrast, are specific to a single request.
        if websocket {
            headers.metadata.turn = Field::default();
        }
        self.resolve(headers)
    }

    pub(crate) fn resolve(self, headers: Headers) -> Identity {
        let levels = [
            self.explicit,
            self.metadata,
            self.plain,
            headers.metadata,
            headers.plain,
        ];
        // A frame naming its own session must not inherit a connection's thread.
        // Still merge missing parent fields from connection defaults separately.
        let request_owns_identity = levels[..3]
            .iter()
            .any(|f| f.thread.present() || f.session.present());
        let select = |get: fn(Fields) -> Field, count: usize| {
            levels[..count]
                .iter()
                .copied()
                .map(get)
                .find(|f| f.present())
                .unwrap_or_default()
        };
        let count = if request_owns_identity { 3 } else { 5 };
        let session = select(|f| f.session, count);
        let thread = select(|f| f.thread, count);
        let parent = select(|f| f.parent, 5);
        let conflict = session.conflict || thread.conflict || parent.conflict;
        // Only a per-request fork can use this fallback. Never derive identity
        // from connection defaults, an anonymous agent or conflicting sources.
        let fork = self.fork.filter(|_| {
            !conflict
                && self.metadata.parent.present()
                && levels.iter().all(|f| {
                    !f.child
                        && !f.declared_identity
                        && !f.parent.conflict
                        && (!f.parent.present()
                            || (f.parent.value == self.metadata.parent.value
                                && f.parent_name == Some("forked_from_thread_id")))
                })
        });
        if let Some(Ok(scope)) = fork {
            return Identity {
                own: Some(scope),
                session: None,
                turn: None,
                window: None,
                window_context: None,
                window_number: None,
                parent: parent.value,
                thread_cache_root: None,
                reusable: true,
                scoped_fork: true,
                issue: None,
            };
        }
        let own = thread.value.or(session.value);
        let child = parent.present() || levels.iter().any(|f| f.child);
        let request_child = levels[..3].iter().any(|f| f.child || f.parent.present());
        // A shared cache-routing header alone cannot identify an anonymous child.
        let logical_session = levels[..4].iter().any(|f| f.session.present());
        let distinct_child = own.is_some()
            && own != parent.value
            && (!request_child || request_owns_identity)
            && (thread.value.is_some() || (logical_session && parent.value.is_some()));
        let reusable = !conflict && (!child || distinct_child);
        let issue = (!reusable).then(|| {
            let sources = [
                "client_metadata",
                "body_turn_metadata",
                "body",
                "header_turn_metadata",
                "headers",
            ];
            let source = |get: fn(Fields) -> Field, count: usize| {
                levels[..count]
                    .iter()
                    .position(|f| get(*f).present())
                    .map(|i| sources[i])
            };
            IdentityIssue {
                reason: if session.conflict {
                    "session_conflict"
                } else if thread.conflict {
                    "thread_conflict"
                } else if parent.conflict {
                    "parent_conflict"
                } else if own.is_none() {
                    "child_missing_identity"
                } else if own == parent.value {
                    "child_matches_parent"
                } else if request_child && !request_owns_identity {
                    "child_only_connection_identity"
                } else {
                    "child_ambiguous_session"
                },
                session_source: source(|f| f.session, count),
                thread_source: source(|f| f.thread, count),
                parent_source: source(|f| f.parent, 5),
                parent_field: levels.iter().find_map(|f| f.parent_name),
                fork_rejection: fork.and_then(Result::err),
            }
        });
        let hint = |get: fn(Fields) -> Field| {
            let field = select(get, count);
            field.value.filter(|_| !field.conflict)
        };
        Identity {
            own: if conflict { None } else { own },
            session: session.value,
            turn: hint(|f| f.turn),
            window: hint(|f| f.window),
            window_context: hint(|f| f.window_context),
            window_number: hint(|f| f.window_number),
            parent: if conflict || !distinct_child {
                None
            } else {
                parent.value
            },
            // A parent cache key is not a child identity. Require an independently
            // named thread and never infer the tree from the cache key itself.
            thread_cache_root: if reusable && thread.value.is_some() {
                session.value.filter(|id| Some(*id) != own).or(parent.value)
            } else {
                None
            },
            reusable,
            scoped_fork: false,
            issue,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Identity {
    pub own: Option<Digest>,
    pub session: Option<Digest>,
    pub turn: Option<Digest>,
    pub window: Option<Digest>,
    pub window_context: Option<Digest>,
    pub window_number: Option<Digest>,
    pub parent: Option<Digest>,
    pub(super) thread_cache_root: Option<Digest>,
    pub reusable: bool,
    pub scoped_fork: bool,
    pub issue: Option<IdentityIssue>,
}

// Only static protocol labels can reach the log. No identifiers or digests.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IdentityIssue {
    reason: &'static str,
    session_source: Option<&'static str>,
    thread_source: Option<&'static str>,
    parent_source: Option<&'static str>,
    parent_field: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fork_rejection: Option<&'static str>,
}

#[cfg(test)]
mod tests;
