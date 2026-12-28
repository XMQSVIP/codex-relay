//! Evidence for explaining a rejected client history. These lossy markers
//! must never authorize reuse, complete a callback or select a cache key.
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Window {
    summary: Option<[u8; 32]>,
    entries: usize,
    identities: [u8; 32],
    audio: usize,
}

fn summary(item: &Value) -> Option<[u8; 32]> {
    if !matches!(
        item["type"].as_str(),
        Some("compaction" | "context_compaction")
    ) {
        return None;
    }
    let content = item["encrypted_content"]
        .as_str()
        .filter(|s| !s.is_empty())?;
    Some(Sha256::digest(content.as_bytes()).into())
}

#[derive(Default)]
pub(super) struct Builder {
    summary: Option<[u8; 32]>,
    entries: usize,
    identities: Sha256,
    audio: usize,
}

impl Builder {
    pub(super) fn observe(&mut self, item: &Value) {
        if let Some(marker) = summary(item) {
            self.summary = Some(marker);
        }
        self.observe_media(item);
    }

    // Reasoning items may disappear together with old audio. Align only
    // identified inputs, without copying media, message bodies or call IDs.
    fn observe_media(&mut self, item: &Value) {
        let (kind, id, parts) = match item["type"].as_str() {
            Some("function_call_output") => (0, &item["call_id"], &item["output"]),
            Some("custom_tool_call_output") => (1, &item["call_id"], &item["output"]),
            Some("message") if item["role"] == "user" => (2, &item["id"], &item["content"]),
            _ => return,
        };
        let Some(id) = id.as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        self.entries += 1;
        self.identities.update([kind]);
        self.identities.update(id.len().to_le_bytes());
        self.identities.update(id.as_bytes());
        if let Some(parts) = parts.as_array() {
            self.audio += parts.iter().filter(|p| p["type"] == "input_audio").count();
        }
    }

    pub(super) fn finish(self) -> Window {
        Window {
            summary: self.summary,
            entries: self.entries,
            identities: self.identities.finalize().into(),
            audio: self.audio,
        }
    }
}

pub(super) fn change(windows: &[Window], history: &[Value]) -> Option<&'static str> {
    if windows.is_empty() {
        return None;
    }
    let current = history.iter().rev().find_map(summary);
    let same = windows.iter().filter(|w| w.summary == current);
    let Some(old) = same.clone().max_by_key(|w| w.entries) else {
        return current.map(|_| "client_compaction");
    };
    // Do not let a stale shorter snapshot, tied candidates or newly appended
    // audio obscure what changed in the old part of the transcript.
    if old.audio == 0 || same.filter(|w| w.entries == old.entries).any(|w| w != old) {
        return None;
    }
    let mut prefix = Builder::default();
    for item in history {
        prefix.observe_media(item);
        if prefix.entries == old.entries {
            let new = prefix.finish();
            return (new.identities == old.identities && new.audio < old.audio)
                .then_some("client_audio_trimmed");
        }
    }
    None
}
