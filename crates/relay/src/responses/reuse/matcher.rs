//! A single read-only match pass over snapshots. A later claim still verifies
//! the exact session and current authorization before sending any input.
use super::{
    Request, Session, appended_user_turn, settings, text_history, thread_settings, transcript,
    window,
};
use crate::{error::Result, operations::ClientAccess};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

// Diagnostics only. Require the same grants owner, route, settings (including
// client identity), transcript prefix and full batch of returned call IDs.
fn closed_tool_key(
    account: Uuid,
    owner: Uuid,
    provider: &crate::provider::Provider,
    settings: [u8; 32],
    prefix: [u8; 32],
    mut ids: Vec<(&str, bool)>,
) -> Option<[u8; 32]> {
    if ids.is_empty() {
        return None;
    }
    ids.sort_unstable();
    super::digest(&(
        account,
        owner,
        provider.route_identity(),
        settings,
        prefix,
        ids,
    ))
    .ok()
}

impl Session {
    pub(crate) fn closed_tool_key(
        &self,
        account: Uuid,
        provider: &crate::provider::Provider,
    ) -> Option<[u8; 32]> {
        closed_tool_key(
            account,
            self.owner,
            provider,
            self.pending_settings,
            self.prefix,
            self.calls
                .iter()
                .map(|call| (call.id.as_str(), call.custom))
                .collect(),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Empty,
    Settings,
    Length,
    ShortenedAfterCompaction,
    Suffix,
    ToolResults,
    Prefix,
    Matched,
}

// Only this immutable slice can use these prefix digests. Never carry a
// session selection or an authorization decision into the final check.
pub(crate) struct History<'a> {
    items: &'a [Value],
    prefixes: HashMap<usize, [u8; 32]>,
}

impl<'a> History<'a> {
    pub(in crate::responses) fn new(items: &'a [Value]) -> Self {
        Self {
            items,
            prefixes: HashMap::new(),
        }
    }

    pub(in crate::responses) fn items(&self) -> &'a [Value] {
        self.items
    }

    pub(super) fn prefix(&mut self, count: usize) -> Result<[u8; 32]> {
        Ok(match self.prefixes.entry(count) {
            std::collections::hash_map::Entry::Occupied(e) => *e.get(),
            std::collections::hash_map::Entry::Vacant(e) => {
                *e.insert(transcript::fingerprint(&self.items[..count], &[], false, false)?.exact)
            }
        })
    }

    pub(in crate::responses) fn continuation(
        self,
        access: &ClientAccess,
        request: &Request,
        session: &Session,
    ) -> Result<Option<usize>> {
        // Recompute settings after resolving the request against its history.
        Matcher::with_history(access, request, self).continuation(session)
    }
}

pub(crate) struct Matcher<'a> {
    access: &'a ClientAccess,
    request: &'a Request,
    history: History<'a>,
    digests: Option<([u8; 32], [u8; 32])>,
    stage: Stage,
    windows: Vec<window::Window>,
}

// Hosted Codex deduplicates injected mail by item ID. A repeated ID could
// silently drop a new message. Check both the existing ledger and the append
// before either a new turn or a pending callback can claim the thread.
fn distinct_appended_mail(history: &[Value], offset: usize) -> bool {
    let mut ids = HashSet::new();
    for item in history[offset..]
        .iter()
        .filter(|v| v["type"] == "agent_message")
    {
        let Some(id) = item["id"].as_str() else {
            return false;
        };
        // The request parser validates author, recipient and text/cipher parts.
        if id.trim().is_empty()
            || !ids.insert(id)
            || !item.as_object().is_some_and(|fields| {
                fields.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "type" | "id" | "author" | "recipient" | "content"
                    )
                })
            })
            || !item["content"].as_array().is_some_and(|parts| {
                !parts.is_empty()
                    && parts
                        .iter()
                        .all(|part| part.as_object().is_some_and(|p| p.len() == 2))
            })
        {
            return false;
        }
    }
    history.iter().enumerate().all(|(i, item)| {
        (i >= offset && item["type"] == "agent_message")
            || item["id"].as_str().is_none_or(|id| !ids.contains(id))
    })
}

impl<'a> Matcher<'a> {
    pub(crate) fn closed_tool_key(
        &mut self,
        account: Uuid,
        provider: &crate::provider::Provider,
    ) -> Option<[u8; 32]> {
        let items = self.history.items;
        let mut ids = Vec::new();
        let mut offset = items.len();
        for item in items.iter().rev() {
            match item["type"].as_str() {
                Some("function_call_output") => ids.push((item["call_id"].as_str()?, false)),
                Some("custom_tool_call_output") => ids.push((item["call_id"].as_str()?, true)),
                Some("configuration_update") => {}
                Some("additional_tools") if self.request.repeated_catalog(item) => {}
                _ => break,
            }
            offset -= 1;
        }
        if ids.is_empty() || !self.request.reuse_allowed {
            return None;
        }
        closed_tool_key(
            account,
            self.access.key_id,
            provider,
            super::pending_settings(self.request).ok()?,
            self.history.prefix(offset).ok()?,
            ids,
        )
    }

    pub(crate) fn new(
        access: &'a ClientAccess,
        request: &'a Request,
        history: &'a [Value],
    ) -> Self {
        Self::with_history(access, request, History::new(history))
    }

    fn with_history(access: &'a ClientAccess, request: &'a Request, history: History<'a>) -> Self {
        Self {
            access,
            request,
            history,
            digests: None,
            stage: Stage::Empty,
            windows: Vec::new(),
        }
    }

    // Report the furthest validation stage reached, not a guessed reason
    // for a provider cache miss. Do not expose other keys' sessions.
    pub(crate) fn reason(&self) -> &'static str {
        if !crate::native_cache::enabled() {
            return "cache_disabled";
        }
        if !self.request.reuse_allowed {
            return "identity_not_reusable";
        }
        if matches!(
            self.stage,
            Stage::Length | Stage::Suffix | Stage::ToolResults | Stage::Prefix
        ) && let Some(reason) = window::change(&self.windows, self.history.items)
        {
            return reason;
        }
        match self.stage {
            Stage::Empty => "no_candidate",
            Stage::Settings => "settings_changed",
            Stage::Length => "history_not_extended",
            Stage::ShortenedAfterCompaction => "history_shortened_after_compaction",
            Stage::Suffix => "not_user_append",
            Stage::ToolResults => "tool_results_mismatch",
            Stage::Prefix => "history_changed",
            Stage::Matched => "matched_not_acquired",
        }
    }

    pub(crate) fn into_history(self) -> History<'a> {
        self.history
    }

    pub(in crate::responses) fn continuation(&mut self, s: &Session) -> Result<Option<usize>> {
        Ok(self.accepts(s)?.then_some(s.count))
    }

    pub(crate) fn accepts(&mut self, s: &Session) -> Result<bool> {
        let history = self.history.items;
        if s.owner != self.access.key_id {
            return Ok(false);
        }
        if !crate::native_cache::enabled()
            && (!self.request.tools.is_empty() || !text_history(history))
        {
            return Ok(false);
        }
        let (full, thread) = match self.digests {
            Some(d) => d,
            None => {
                let d = (settings(self.request)?, thread_settings(self.request)?);
                self.digests = Some(d);
                d
            }
        };
        if !s.matches_settings(self.request, full, thread) {
            // A shared key alone says nothing about which conversation changed.
            if self.request.client_session.is_some()
                && self.request.client_session == s.client_session
                && self.request.reuse_allowed
                && s.reusable
                && s.recovery.is_none()
                && s.settings != full
            {
                self.stage = self.stage.max(Stage::Settings);
            }
            return Ok(false);
        }
        self.stage = self.stage.max(Stage::Length);
        // A shorter or edited window can invalidate the tool-result offset.
        // Only explain it after all candidates have failed exact matching.
        if self.request.client_session.is_some()
            && !self.request.scoped_fork
            && self.request.omitted.is_empty()
            && s.settings == full
            && s.recovery.is_none()
            && s.native_checkpoint.is_none()
        {
            self.windows.push(s.window);
        }
        // A new client request can repeat the exact input of a confirmed
        // pre-output timeout. Its tool replies are already in native history.
        // Recheck the full settings even though an appended user turn may
        // normally change effort. Still require the entire prefix below.
        let retry = history.len() == s.count
            && s.recovery == Some(super::Recovery::InitialTimeout)
            && s.settings == full
            && self.request.omitted.is_empty()
            && !self.request.compact;
        if history.len() <= s.count && !retry {
            // Codex may have installed an audio-budget edit, an explicit
            // checkpoint, or a user edit. None proves the new prefix matches
            // what app-server retained. Never answer an old callback from it.
            if history.len() < s.count
                && s.native_checkpoint.is_some()
                && self.request.client_session.is_some()
            {
                self.stage = self.stage.max(Stage::ShortenedAfterCompaction);
            }
            return Ok(false);
        }
        if s.calls.is_empty() {
            self.stage = self.stage.max(Stage::Suffix);
            if !retry && !appended_user_turn(&history[s.count..], self.request) {
                return Ok(false);
            }
        } else {
            self.stage = self.stage.max(Stage::ToolResults);
            if super::super::continuation::replies(self.request, s, history, s.count).is_none() {
                return Ok(false);
            }
        }
        let has_mail = history[s.count..]
            .iter()
            .any(|v| v["type"] == "agent_message");
        if has_mail && (s.recovery.is_some() || !distinct_appended_mail(history, s.count)) {
            return Ok(false);
        }
        self.stage = self.stage.max(Stage::Prefix);
        let prefix = self.history.prefix(s.count)?;
        let plain_reply = !has_mail
            && s.calls.is_empty()
            && s.native_checkpoint.is_none()
            && s.plain_reply == Some(prefix);
        if s.prefix != prefix && !plain_reply {
            return Ok(false);
        }
        self.stage = Stage::Matched;
        Ok(true)
    }
    pub(crate) fn matching_sessions(&mut self, sessions: Vec<Session>) -> Result<HashSet<Session>> {
        let mut matched = HashSet::new();
        for session in sessions {
            if self.accepts(&session)? {
                matched.insert(session);
            }
        }
        Ok(matched)
    }
}
