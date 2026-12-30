//! Reuse exact continuations owned by the same API key; admission checks current groups.
use super::Request;
use crate::{error::Result, operations::ClientAccess};
use serde_json::{Value, json};
use uuid::Uuid;

const BLOCK: usize = 32;
mod context;
mod matcher;
mod observed;
mod transcript;
mod window;
mod wire;
pub(super) use context::Context;
pub(crate) use matcher::{History, Matcher};
pub(super) use wire::{WirePrefix, WireStep};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Recovery {
    Interrupted,
    InitialTimeout,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Session {
    pub thread: String,
    pub directory: std::path::PathBuf,
    owner: Uuid,
    // Diagnostic scope only. Authorization and all reuse digests are still required.
    client_session: Option<[u8; 32]>,
    // Only used to scope a direct HTTP compaction hint. Ordinary continuation
    // still checks the key's current permissions independently of its old group.
    compaction_group: Uuid,
    compaction_branch: Option<super::affinity::CompactionBranch>,
    pub(super) wire: WirePrefix,
    pub(super) use_responses_lite: bool,
    settings: [u8; 32],
    thread_settings: [u8; 32],
    pending_settings: [u8; 32],
    model: String,
    effort: Option<String>,
    summary: Option<String>,
    service_tier: Option<String>,
    pub(super) default_effort: Option<String>,
    pub(super) default_summary: Option<String>,
    pub(super) default_service_tier: Option<Option<String>>,
    prefix: [u8; 32],
    window: window::Window,
    checkpoints: std::sync::Arc<[[u8; 16]]>,
    plain_reply: Option<[u8; 32]>,
    recovery: Option<Recovery>,
    count: usize,
    // The client transcript is an append-only verification ledger, not a copy
    // of native's current prompt. This checkpoint pairs that ledger with the
    // owned thread after confirmed native compaction; it also fences snapshots.
    pub(super) native_checkpoint: Option<[u8; 32]>,
    pub calls: Vec<super::continuation::Call>,
    reusable: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompactionHint {
    wire: WirePrefix,
    pub matched_items: usize,
    pub thread: Uuid,
    pub use_responses_lite: bool,
    pub inherited_effort: Option<String>,
}
#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CompactionCheck {
    pub reason: &'static str,
    // Zero-based, half-open interval, only if a single same-scope ledger was compared.
    history_difference: Option<(usize, usize)>,
}
impl CompactionCheck {
    pub(crate) fn record(&mut self, reason: &'static str) {
        self.reason = reason;
        self.history_difference = None;
    }
}
pub(crate) struct Reuse<'a> {
    pub access: &'a ClientAccess,
    pub session: &'a mut Option<Session>,
    pub continuation: Option<&'a mut super::continuation::Continuation>,
    pub defaults: crate::native_catalog::ResponseDefaults,
}

pub(crate) fn prediction_history(history: &[Value], output: &[Value]) -> Result<[u8; 32]> {
    Ok(transcript::fingerprint(history, output, false, false)?.exact)
}
fn digest(value: &impl serde::Serialize) -> Result<[u8; 32]> {
    crate::profiles::warm::digest(value)
}
pub(super) fn provider_digest(provider: &crate::provider::Provider) -> Result<[u8; 32]> {
    digest(&provider.route_identity())
}
fn settings_value(request: &Request) -> Value {
    let mut settings = json!({"isolatedDynamicTools":request.isolated_tools(),"model":request.model,"instructions":request.instructions,
        "toolChoice":request.tool_choice,"parallelToolCalls":request.parallel_tool_calls,"reasoning":request.reasoning,
        "text":request.text,"serviceTier":request.service_tier,"cyberAccessProgram":request.cyber_access_program,"clientSession":request.client_session});
    // An otherwise identical unlabelled request uses a different output schema.
    if request.guardian_contract().is_some() {
        settings["guardianOutput"] = json!(true);
    }
    if crate::native_cache::enabled() {
        // Match the parameters actually applied to the native thread/turn.
        // Null effort/summary/verbosity inherit configuration, just like omission.
        // Do not normalize nested schemas, tool definitions or explicit defaults.
        settings["reasoning"]
            .as_object_mut()
            .unwrap()
            .retain(|_, value| !value.is_null());
        if settings["text"]["verbosity"].is_null() {
            settings["text"]
                .as_object_mut()
                .unwrap()
                .remove("verbosity");
        }
        settings["instructions"] = json!(request.instructions.as_deref().unwrap_or(""));
        if request.service_tier.as_deref() == Some("auto") {
            settings["serviceTier"] = Value::Null;
        }
    } else {
        // Only rollback mode includes per-response tracing in its local match.
        settings["clientMetadata"] = json!(request.client_metadata);
    }
    settings
}
// "tools" sorts last in the settings map. Borrow the catalog for all three
// digests instead of cloning its schemas and descriptions into each projection.
fn digest_settings(request: &Request, fields: Value) -> Result<[u8; 32]> {
    #[derive(serde::Serialize)]
    struct Settings<'a> {
        #[serde(flatten)]
        fields: Value,
        tools: &'a [Value],
    }
    digest(&Settings {
        fields,
        tools: request.declared_tools(),
    })
}
pub(super) fn settings(request: &Request) -> Result<[u8; 32]> {
    digest_settings(request, settings_value(request))
}
// With no tools, tool_policy emits no parallelism instruction. Keep the raw
// flag for response delivery and for matching pending tool calls.
fn thread_parallel_tool_calls(request: &Request) -> Option<bool> {
    request
        .parallel_tool_calls
        .filter(|_| !request.declared_tools().is_empty())
}
pub(super) fn thread_settings(request: &Request) -> Result<[u8; 32]> {
    let mut settings = settings_value(request);
    if crate::native_cache::enabled() {
        settings["parallelToolCalls"] = thread_parallel_tool_calls(request).into();
        settings.as_object_mut().unwrap().remove("model");
        settings["reasoning"]
            .as_object_mut()
            .unwrap()
            .remove("effort");
        settings["reasoning"]
            .as_object_mut()
            .unwrap()
            .remove("summary");
        settings.as_object_mut().unwrap().remove("serviceTier");
        // outputSchema is scoped to turn/start. Plain text and JSON Schema do
        // not alter thread instructions; json_object uses a thread instruction.
        if !request.json_object() {
            settings["text"].as_object_mut().unwrap().remove("format");
        }
    }
    digest_settings(request, settings)
}
fn pending_settings(request: &Request) -> Result<[u8; 32]> {
    let mut settings = settings_value(request);
    if crate::native_cache::enabled() {
        for field in ["effort", "summary"] {
            settings["reasoning"].as_object_mut().unwrap().remove(field);
        }
        settings.as_object_mut().unwrap().remove("serviceTier");
    }
    digest_settings(request, settings)
}
fn requested_tier(request: &Request) -> Option<&str> {
    request
        .service_tier
        .as_deref()
        .filter(|tier| *tier != "auto")
}
pub(crate) fn text_history(history: &[Value]) -> bool {
    history.iter().all(|item| match item["type"].as_str() {
        Some("message") => item["content"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .all(|part| matches!(part["type"].as_str(), Some("input_text" | "output_text")))
        }),
        Some("reasoning") => true,
        _ => false,
    })
}
fn appended_user_turn(history: &[Value], request: &Request) -> bool {
    let enabled = crate::native_cache::enabled();
    let mut has_user = false;
    for item in history {
        match item["type"].as_str() {
            Some("message") if item["role"] == "user" => has_user = true,
            Some("message")
                if enabled && matches!(item["role"].as_str(), Some("system" | "developer")) => {}
            Some("agent_message") if enabled => {}
            Some("configuration_update") if enabled => {}
            // Only validated fixed catalogs may skip a repeated namespace.
            Some("additional_tools") if enabled && request.repeated_catalog(item) => {}
            Some("additional_tools")
                if enabled
                    && item["tools"].as_array().is_some_and(|tools| {
                        tools.as_slice() == request.declared_tools()
                            && tools.iter().all(|tool| {
                                matches!(tool["type"].as_str(), Some("function" | "custom"))
                            })
                    }) => {}
            _ => return false,
        }
    }
    has_user
}

#[cfg(test)]
fn matching_sessions(
    access: &ClientAccess,
    request: &Request,
    history: &[Value],
    sessions: Vec<Session>,
) -> Result<std::collections::HashSet<Session>> {
    Matcher::new(access, request, history).matching_sessions(sessions)
}

// A derived branch scope is only a candidate filter. Require an identifiable
// output of this very turn inside the exact transcript, even for plain text.
pub(super) fn has_replay_identity(request: &Request, output: &[Value]) -> bool {
    !request.scoped_fork
        || output.iter().any(|item| {
            ["id", "call_id"]
                .iter()
                .any(|key| item[*key].as_str().is_some_and(|id| !id.trim().is_empty()))
        })
}

impl Session {
    pub(crate) fn require_exact_continuation(&mut self) {
        self.recovery.get_or_insert(Recovery::Interrupted);
        self.plain_reply = None;
    }

    pub(super) fn allow_timeout_retry(&mut self) {
        self.recovery = Some(Recovery::InitialTimeout);
        self.plain_reply = None;
    }

    // Read-only layout snapshot for a previously authorized prediction.
    // Never claim a live turn or displace a parked callback.
    pub(crate) fn prediction_hint(
        &self,
        access: &ClientAccess,
        model: &str,
        thread: Uuid,
        client_thread: [u8; 32],
        prefix: [u8; 32],
        count: usize,
    ) -> Option<CompactionHint> {
        (self.owner == access.key_id
            && self.compaction_group == access.group_id
            && self.client_session == Some(client_thread)
            && self.model == model
            && self.prefix == prefix
            && self.count == count
            && self.calls.is_empty()
            && self.reusable
            && self.recovery.is_none()
            && self.native_checkpoint.is_none()
            && self.use_responses_lite
            && self.wire.last_input > 0
            && Uuid::try_parse(&self.thread) == Ok(thread))
        .then(|| CompactionHint {
            thread,
            wire: self.wire.clone(),
            matched_items: self.count,
            use_responses_lite: true,
            inherited_effort: None,
        })
    }

    /// Return the wire identity and layout only, never a claim on a thread.
    /// Compare the whole pre-compaction transcript, with no relaxed ID matching.
    pub(crate) fn compaction_hint<'a>(
        sessions: impl IntoIterator<Item = &'a Self>,
        access: &ClientAccess,
        request: &Request,
        history: &[Value],
        check: &mut CompactionCheck,
    ) -> Result<Option<CompactionHint>> {
        check.record("ineligible");
        if !crate::native_cache::enabled() || !request.native_compaction_candidate() {
            return Ok(None);
        }
        let history = match history {
            [prior @ .., trigger] if trigger["type"] == "compaction_trigger" => prior,
            other => other,
        };
        let mut candidates = sessions
            .into_iter()
            .filter(|s| {
                s.owner == access.key_id
                    && s.compaction_group == access.group_id
                    && s.compaction_branch == request.compaction_branch
                    && s.reusable
                    && s.recovery.is_none()
                    && s.native_checkpoint.is_none()
                    && !s.model_changed(request)
                    && if s.calls.is_empty() {
                        s.count == history.len()
                    } else {
                        request.isolated_tools() && s.count + s.calls.len() <= history.len()
                    }
            })
            .peekable();
        check.record("no_eligible_ledger");
        if candidates.peek().is_none() {
            return Ok(None);
        }
        check.record("settings");
        let mut ledgers = std::collections::HashMap::new();
        let mut compared = 0;
        // Only a missing effort (no explicit value or history update) may
        // inherit. The pending digest omits effort, summary and tier, so
        // compare the latter two separately. Never prefer a default-low match
        // over another otherwise identical transcript with a different effort.
        let inherit = request.effort_defaulted;
        let expected = if inherit {
            pending_settings(request)?
        } else {
            settings(request)?
        };
        let mut matched = None;
        for s in candidates.filter(|s| {
            if inherit {
                s.pending_settings == expected
                    && s.summary.as_deref() == request.reasoning["summary"].as_str()
                    && s.service_tier.as_deref() == requested_tier(request)
            } else {
                s.settings == expected
            }
        }) {
            // The parked transcript ends at the calls. Only a complete result
            // batch may follow it; do not accept unrelated appended messages.
            if !s.calls.is_empty()
                && super::continuation::replies(request, s, history, s.count)
                    .is_none_or(|batch| !batch.trailing.is_empty())
            {
                if compared == 0 {
                    check.record("pending_results");
                }
                continue;
            }
            compared += 1;
            let ledger =
                match ledgers.entry(s.count) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => e.insert(
                        transcript::fingerprint(&history[..s.count], &[], false, true)?,
                    ),
                };
            if s.prefix != ledger.exact {
                check.record("history");
                if compared == 1 {
                    let equal = s
                        .checkpoints
                        .iter()
                        .zip(&ledger.checkpoints)
                        .take_while(|(a, b)| a == b)
                        .count();
                    let start = equal * BLOCK;
                    let end = if equal < s.checkpoints.len().min(ledger.checkpoints.len()) {
                        start + BLOCK
                    } else {
                        s.count
                    };
                    check.history_difference = Some((start, end));
                }
                continue;
            }
            if matched.replace(s).is_some() {
                check.record("ambiguous");
                return Ok(None);
            }
        }
        let hint = match matched {
            Some(s) if !inherit || s.effort.as_deref().is_some_and(super::standard_effort) => {
                Uuid::try_parse(&s.thread)
                    .ok()
                    .map(|thread| CompactionHint {
                        wire: s.wire.clone(),
                        matched_items: s.count,
                        thread,
                        use_responses_lite: s.use_responses_lite,
                        inherited_effort: if inherit { s.effort.clone() } else { None },
                    })
            }
            _ => None,
        };
        if matched.is_some() {
            check.record(if hint.is_some() {
                "matched"
            } else {
                "unsupported_identity_or_effort"
            });
        }
        Ok(hint)
    }

    pub(super) fn model_changed(&self, request: &Request) -> bool {
        self.model != request.model
    }
    // Thread instructions and the saved summary reset value belong to the
    // starting model. Only a switch with compatible defaults can keep them.
    pub(crate) fn compatible_defaults(
        &self,
        request: &Request,
        defaults: impl Fn(&str) -> crate::native_catalog::ResponseDefaults,
    ) -> bool {
        if !self.model_changed(request) {
            return true;
        }
        let old = defaults(&self.model);
        let new = defaults(&request.model);
        old.summary == new.summary
            && (thread_parallel_tool_calls(request) != Some(false)
                || old.use_responses_lite == new.use_responses_lite)
    }
    fn matches_settings(
        &self,
        request: &Request,
        settings: [u8; 32],
        thread_settings: [u8; 32],
    ) -> bool {
        if crate::native_cache::enabled() && (!request.reuse_allowed || !self.reusable) {
            return false;
        }
        let explicit_effort = !request.effort_defaulted && request.reasoning["effort"].is_string();
        if self.recovery.is_some() {
            if !crate::native_cache::enabled()
                || request.scoped_fork
                || request.client_session.is_none()
                || !self.calls.is_empty()
            {
                return false;
            }
            if self.settings == settings {
                return true;
            }
            // Only the next turn's explicit effort may differ. The thread digest
            // alone also ignores model, summary, tier and schema, so recheck the
            // full settings with the previous effort before matching history.
            if !explicit_effort || self.thread_settings != thread_settings {
                return false;
            }
            let mut prior = settings_value(request);
            let reasoning = prior["reasoning"].as_object_mut().unwrap();
            if let Some(effort) = &self.effort {
                reasoning.insert("effort".into(), json!(effort));
            } else {
                reasoning.remove("effort");
            }
            return digest_settings(request, prior).is_ok_and(|digest| digest == self.settings);
        }
        if !crate::native_cache::enabled() {
            return self.settings == settings;
        }
        if !self.calls.is_empty() {
            return self.settings == settings
                || (pending_settings(request).is_ok_and(|value| self.pending_settings == value)
                    && self.can_restore_defaults(request)
                    && (requested_tier(request) == self.service_tier.as_deref()
                        || requested_tier(request).is_some()
                        || self.default_service_tier.is_some()));
        }
        // A relay fallback does not count as an explicit model-switch override.
        self.thread_settings == thread_settings
            && (!self.model_changed(request) || explicit_effort)
            && self.can_restore_defaults(request)
    }

    fn can_restore_defaults(&self, request: &Request) -> bool {
        (request.reasoning["effort"].is_string()
            || self.effort.is_none()
            || self.default_effort.is_some())
            && (request.reasoning["summary"].is_string()
                || self.summary.is_none()
                || self.default_summary.is_some())
    }

    pub(super) fn pending_update(&self, request: &Request) -> Result<Value> {
        let mut update = json!({});
        for (field, previous, default) in [
            ("effort", &self.effort, &self.default_effort),
            ("summary", &self.summary, &self.default_summary),
        ] {
            let requested = request.reasoning[field].as_str();
            if requested != previous.as_deref() {
                update[field] = json!(requested.or(default.as_deref()).ok_or_else(|| {
                    crate::error::Error::new("NATIVE_REUSE_MISMATCH", "无法恢复原生轮次默认设置。")
                })?);
            }
        }
        if requested_tier(request) != self.service_tier.as_deref() {
            update["serviceTier"] = match requested_tier(request) {
                Some(tier) => json!(tier),
                None => json!(self.default_service_tier.as_ref().ok_or_else(|| {
                    crate::error::Error::new(
                        "NATIVE_REUSE_MISMATCH",
                        "无法恢复原生服务等级默认设置。",
                    )
                })?),
            };
        }
        Ok(update)
    }

    pub(super) fn apply_turn_defaults(&self, request: &Request, params: &mut Value) {
        // A live override changes only the running turn. Even if the latest
        // tool-result request omitted an override, turn/start may still retain
        // one from the first request of that tool chain. Restore known defaults
        // on every new turn instead of inferring them from the last HTTP request.
        if crate::native_cache::enabled()
            && self.calls.is_empty()
            && request.reasoning["effort"].is_null()
            && let Some(effort) = &self.default_effort
        {
            params["effort"] = json!(effort);
        }
        if crate::native_cache::enabled()
            && self.calls.is_empty()
            && request.reasoning["summary"].is_null()
            && let Some(summary) = &self.default_summary
        {
            params["summary"] = json!(summary);
        }
    }

    pub fn new<'a>(
        thread: String,
        directory: std::path::PathBuf,
        access: &ClientAccess,
        request: &Request,
        history: impl IntoIterator<Item = &'a Value>,
        output: &'a [Value],
    ) -> Result<Self> {
        let mut window = window::Builder::default();
        let observe = crate::native_cache::enabled()
            && request.client_session.is_some()
            && !request.scoped_fork;
        let fingerprint = transcript::fingerprint(
            history.into_iter().inspect(|item| {
                if observe {
                    window.observe(item);
                }
            }),
            output,
            !request.scoped_fork
                && request.client_session.is_some()
                && request.declared_tools().is_empty(),
            request.client_session.is_some()
                && crate::service_log::enabled(crate::service_log::Level::Info),
        )?;
        Ok(Self {
            thread,
            directory,
            owner: access.key_id,
            client_session: request.client_session,
            compaction_group: access.group_id,
            compaction_branch: request.compaction_branch,
            wire: WirePrefix::default(),
            use_responses_lite: false,
            settings: settings(request)?,
            thread_settings: thread_settings(request)?,
            pending_settings: pending_settings(request)?,
            model: request.model.clone(),
            effort: request.reasoning["effort"].as_str().map(str::to_owned),
            summary: request.reasoning["summary"].as_str().map(str::to_owned),
            service_tier: requested_tier(request).map(str::to_owned),
            default_effort: None,
            default_summary: None,
            default_service_tier: None,
            prefix: fingerprint.exact,
            window: window.finish(),
            checkpoints: fingerprint.checkpoints.into(),
            plain_reply: fingerprint.plain_reply,
            recovery: None,
            count: fingerprint.count,
            native_checkpoint: None,
            calls: vec![],
            reusable: request.reuse_allowed && has_replay_identity(request, output),
        })
    }
    pub fn continuation(
        &self,
        access: &ClientAccess,
        request: &Request,
        history: &[Value],
    ) -> Result<Option<usize>> {
        Matcher::new(access, request, history).continuation(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl CompactionHint {
        pub(crate) fn test_prediction_layout(request: &Request, history: &[Value]) -> Self {
            let mut access = ClientAccess {
                alternatives: vec![],
                group_models: vec![],
                denied_models: vec![],
                fast_mode: false,
                key_id: Uuid::new_v4(),
                group_id: Uuid::new_v4(),
                models: vec![],
            };
            let thread = Uuid::new_v4();
            let mut request = request.clone();
            request.client_session = Some([1; 32]);
            let (answer, prior) = history.split_last().unwrap();
            let mut session = Session::new(
                thread.to_string(),
                Default::default(),
                &access,
                &request,
                prior,
                std::slice::from_ref(answer),
            )
            .unwrap();
            let ledger = prediction_history(history, &[]).unwrap();
            let hint = |s: &Session, access: &ClientAccess| {
                s.prediction_hint(
                    access,
                    &request.model,
                    thread,
                    [1; 32],
                    ledger,
                    history.len(),
                )
            };
            session.use_responses_lite = true;
            assert!(hint(&session, &access).is_none());
            session.wire.last_input = prior.len();
            session.wire.injected_items = 1;
            session.wire.injected_effort = Some("low".into());
            let layout = hint(&session, &access).unwrap();
            assert!(
                session
                    .prediction_hint(
                        &access,
                        &request.model,
                        thread,
                        [1; 32],
                        [0; 32],
                        history.len()
                    )
                    .is_none()
            );
            let group = access.group_id;
            access.group_id = Uuid::new_v4();
            assert!(hint(&session, &access).is_none());
            access.group_id = group;
            access.key_id = Uuid::new_v4();
            assert!(hint(&session, &access).is_none());
            layout
        }
    }

    #[test]
    fn unused_tools_allow_reuse_but_different_sessions_or_catalogs_do_not() {
        if !crate::native_cache::enabled() {
            return;
        }
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec![],
        };
        let tools = json!([{"type":"function","name":"echo","parameters":{"type":"object","properties":{}}}]);
        let mut request =
            Request::parse(json!({"model":"m","input":"first","tools":tools})).unwrap();
        request.client_session = Some([1; 32]);
        let output = vec![
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
        ];
        let session = Session::new(
            "thread".into(),
            "directory".into(),
            &access,
            &request,
            &request.input,
            &output,
        )
        .unwrap();
        let mut history = request.input.clone();
        history.extend(output);
        history.push(
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}),
        );
        assert!(
            session
                .continuation(&access, &request, &history)
                .unwrap()
                .is_some()
        );
        request.client_session = Some([2; 32]);
        assert!(
            session
                .continuation(&access, &request, &history)
                .unwrap()
                .is_none()
        );
        request.client_session = Some([1; 32]);
        request.tools[0]["name"] = json!("changed");
        assert!(
            session
                .continuation(&access, &request, &history)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn exact_continuations_are_scoped_and_settings_never_leak() {
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec![],
        };
        let request =
            Request::parse(json!({"model":"m","input":"first","reasoning":{"effort":"high"}}))
                .unwrap();
        let output = vec![
            json!({"type":"reasoning","id":"r","status":"completed","summary":[]}),
            json!({"type":"message","id":"answer","role":"assistant","status":"completed","content":[{"type":"output_text","text":"one","annotations":[]}]}),
        ];
        let session = Session::new(
            "thread".into(),
            std::path::PathBuf::from("synthetic-session"),
            &access,
            &request,
            &request.input,
            &output,
        )
        .unwrap();
        let mut history = request.input.clone();
        history.extend(output);
        history.push(json!({"role":"user","content":"second"}));
        let next =
            Request::parse(json!({"model":"m","input":history,"reasoning":{"effort":"high"}}))
                .unwrap();
        assert_eq!(
            session.continuation(&access, &next, &next.input).unwrap(),
            Some(3)
        );
        let matched =
            matching_sessions(&access, &next, &next.input, vec![session.clone()]).unwrap();
        assert!(matched.contains(&session));
        let mut newer = session.clone();
        newer.count += 1;
        assert!(
            !matched.contains(&newer),
            "a changed session must not match a stale preparation snapshot"
        );
        let moved = ClientAccess {
            group_id: Uuid::new_v4(),
            ..access.clone()
        };
        assert_eq!(
            session.continuation(&moved, &next, &next.input).unwrap(),
            Some(3)
        );
        assert!(
            matching_sessions(&moved, &next, &next.input, vec![session.clone()])
                .unwrap()
                .contains(&session)
        );
        let other = ClientAccess {
            key_id: Uuid::new_v4(),
            ..moved
        };
        assert_eq!(
            session.continuation(&other, &next, &next.input).unwrap(),
            None
        );
        assert!(
            matching_sessions(&other, &next, &next.input, vec![session.clone()])
                .unwrap()
                .is_empty()
        );
        for (field, value) in [
            ("reasoning", json!({"effort":"medium"})),
            ("instructions", json!("different")),
            ("model", json!("other")),
            ("service_tier", json!("priority")),
            ("text", json!({"verbosity":"low"})),
        ] {
            let mut body = json!({"model":"m","input":history,"reasoning":{"effort":"high"}});
            let mutable = crate::native_cache::enabled()
                && matches!(field, "reasoning" | "service_tier" | "model");
            body[field] = value;
            let changed = Request::parse(body).unwrap();
            assert_eq!(
                session
                    .continuation(&access, &changed, &changed.input)
                    .unwrap(),
                mutable.then_some(3)
            );
        }
        let mut changed = next.input.clone();
        changed[0]["content"][0]["text"] = json!("edited first turn");
        assert_eq!(
            session.continuation(&access, &next, &changed).unwrap(),
            None
        );
        assert_eq!(
            session
                .continuation(&access, &next, &next.input[..3])
                .unwrap(),
            None
        );
        changed = next.input.clone();
        changed[3]["role"] = json!("developer");
        assert_eq!(
            session.continuation(&access, &next, &changed).unwrap(),
            None
        );
    }
}

#[cfg(test)]
#[path = "reuse_tests.rs"]
mod desktop_tests;

#[cfg(test)]
#[path = "turn_settings_tests.rs"]
mod turn_settings_tests;

#[cfg(test)]
#[path = "compaction_reuse_tests.rs"]
mod compaction_tests;
