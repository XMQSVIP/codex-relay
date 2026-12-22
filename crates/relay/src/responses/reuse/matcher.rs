//! A single read-only match pass over snapshots. A later claim still verifies
//! the exact session and current authorization before sending any input.
use super::{
    Request, Session, appended_user_turn, settings, text_history, thread_settings, transcript,
};
use crate::{error::Result, operations::ClientAccess};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Empty,
    Settings,
    Length,
    Suffix,
    ToolResults,
    Prefix,
    Matched,
}

pub(crate) struct Matcher<'a> {
    access: &'a ClientAccess,
    request: &'a Request,
    history: &'a [Value],
    digests: Option<([u8; 32], [u8; 32])>,
    prefixes: HashMap<usize, [u8; 32]>,
    stage: Stage,
}

impl<'a> Matcher<'a> {
    pub(crate) fn new(
        access: &'a ClientAccess,
        request: &'a Request,
        history: &'a [Value],
    ) -> Self {
        Self {
            access,
            request,
            history,
            digests: None,
            prefixes: HashMap::new(),
            stage: Stage::Empty,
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
        match self.stage {
            Stage::Empty => "no_candidate",
            Stage::Settings => "settings_or_identity_changed",
            Stage::Length => "history_not_extended",
            Stage::Suffix => "not_user_append",
            Stage::ToolResults => "tool_results_mismatch",
            Stage::Prefix => "history_changed",
            Stage::Matched => "matched_not_acquired",
        }
    }

    pub(crate) fn accepts(&mut self, s: &Session) -> Result<bool> {
        if s.owner != self.access.key_id {
            return Ok(false);
        }
        self.stage = self.stage.max(Stage::Settings);
        if !crate::native_cache::enabled()
            && (!self.request.tools.is_empty() || !text_history(self.history))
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
            return Ok(false);
        }
        self.stage = self.stage.max(Stage::Length);
        if self.history.len() <= s.count {
            return Ok(false);
        }
        if s.calls.is_empty() {
            self.stage = self.stage.max(Stage::Suffix);
            if !appended_user_turn(&self.history[s.count..], self.request) {
                return Ok(false);
            }
        } else {
            self.stage = self.stage.max(Stage::ToolResults);
            if super::super::continuation::replies(self.request, s, self.history, s.count).is_none()
            {
                return Ok(false);
            }
        }
        self.stage = self.stage.max(Stage::Prefix);
        let prefix = match self.prefixes.entry(s.count) {
            std::collections::hash_map::Entry::Occupied(e) => *e.get(),
            std::collections::hash_map::Entry::Vacant(e) => {
                *e.insert(transcript::fingerprint(&self.history[..s.count], &[], false)?.exact)
            }
        };
        if s.prefix != prefix
            && !(s.calls.is_empty()
                && s.native_checkpoint.is_none()
                && s.plain_reply == Some(prefix))
        {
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
