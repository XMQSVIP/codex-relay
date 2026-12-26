//! Wire settings for a single remote compaction. Never copy caller credentials,
//! raw thread identifiers, installation metadata or internal routing headers.
use super::WireScope;
use crate::{error::Result, inference::RequestJob, responses::Request};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};

// This is an upstream correlation scope only. It grants no thread reuse or
// response access. Ambiguous identities and anonymous subagents have no scope.
pub(in crate::profiles) fn session(job: &RequestJob, request: &Request) -> Result<Option<String>> {
    let Some(identity) = request.client_session.filter(|_| request.reuse_allowed) else {
        return Ok(None);
    };
    let digest = crate::profiles::warm::digest(&(
        "compaction-session-v1",
        job.access.key_id,
        job.access.group_id,
        job.account,
        job.provider.route_identity(),
        &job.model,
        identity,
    ))?;
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Ok(Some(
        uuid::Builder::from_custom_bytes(bytes)
            .into_uuid()
            .to_string(),
    ))
}

fn compaction_metadata(request: &Request) -> Option<Value> {
    let raw = request.compaction_body.as_ref()?["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .filter(|s| s.len() <= 16 * 1024)?;
    let value: Value = serde_json::from_str(raw).ok()?;
    (value["request_kind"] == "compaction").then_some(value)
}

pub(super) fn native_scope(request: &Request, hint: Option<uuid::Uuid>) -> Option<WireScope> {
    // A matched thread has no internal checkpoint, so its native window starts
    // at zero even when the client's local window number is already higher.
    let thread = hint
        .filter(|_| request.native_compaction_candidate())?
        .to_string();
    Some(WireScope {
        session: thread.clone(),
        thread,
        number: 0,
        context_window: None,
    })
}

pub(super) fn prepare(
    job: &RequestJob,
    request: &Request,
    options: &mut Value,
    account: HeaderMap,
    scope: Option<WireScope>,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-codex-exclude-stream-fields",
        HeaderValue::from_static("delta.sequence_number,reasoning.added.encrypted_content"),
    );
    headers.insert("x-codex-exclude", HeaderValue::from_static("tools"));
    headers.insert(
        "x-codex-beta-features",
        HeaderValue::from_static("remote_compaction_v2"),
    );

    let source = compaction_metadata(request).unwrap_or_default();
    let mut turn = json!({"request_kind":"compaction", "turn_id":job.request_id});
    let mut metadata = json!({"turn_id":job.request_id});
    if let Some(originator) = account.get("originator").and_then(|v| v.to_str().ok()) {
        metadata["originator"] = json!(originator);
    }
    // Only keep known protocol values. In particular never infer a manual
    // trigger for a client's automatic compaction.
    let mut details = json!({"implementation":"responses_compaction_v2"});
    for (key, allowed) in [
        ("trigger", &["manual", "auto"][..]),
        ("reason", &["user_requested", "context_window_exceeded"][..]),
        (
            "phase",
            &["standalone_turn", "pre_turn", "mid_turn", "post_turn"][..],
        ),
        ("strategy", &["memento"][..]),
    ] {
        if let Some(value) = source["compaction"][key]
            .as_str()
            .filter(|v| allowed.contains(v))
        {
            details[key] = json!(value);
        }
    }
    turn["compaction"] = details;
    let (ids, number, cache_hint) = if let Some(scope) = scope {
        if let Some(window) = scope.context_window {
            turn["context_window_id"] = json!(window);
        }
        (
            Some((scope.session, scope.thread)),
            Some(scope.number),
            true,
        )
    } else {
        let number = source["window_number"]
            .as_u64()
            .filter(|n| *n <= u32::MAX as u64);
        (
            session(job, request)?.map(|id| (id.clone(), id)),
            number,
            request.session_cache_hint(),
        )
    };
    if let Some((session, thread)) = ids {
        for (key, id) in [("session_id", &session), ("thread_id", &thread)] {
            turn[key] = json!(id);
            metadata[key] = json!(id);
        }
        headers.insert("session-id", session.parse().unwrap());
        headers.insert("thread-id", thread.parse().unwrap());
        if let Some(number) = number {
            let window = format!("{thread}:{number}");
            headers.insert("x-codex-window-id", window.parse().unwrap());
            metadata["x-codex-window-id"] = json!(window);
            turn["window_id"] = json!(window);
            turn["window_number"] = json!(number);
        }
        if cache_hint {
            options["prompt_cache_key"] = json!(session);
        }
    }
    let turn = turn.to_string();
    headers.insert("x-codex-turn-metadata", turn.parse().unwrap());
    metadata["x-codex-turn-metadata"] = json!(turn);
    options["client_metadata"] = metadata;
    headers.insert(
        "x-client-request-id",
        job.request_id.to_string().parse().unwrap(),
    );
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.extend(account);
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{operations::ClientAccess, provider::Provider, responses::affinity};
    use uuid::Uuid;

    fn job() -> RequestJob {
        RequestJob {
            request_id: Uuid::new_v4(),
            account: Uuid::new_v4(),
            access: ClientAccess {
                key_id: Uuid::new_v4(),
                group_id: Uuid::new_v4(),
                models: vec![],
                alternatives: vec![],
                group_models: vec![],
                denied_models: vec![],
                fast_mode: false,
            },
            provider: Provider {
                execution: Default::default(),
                id: "local".into(),
                model: "m".into(),
                base_url: "https://example.test/v1".into(),
                auth: "none".into(),
                forward_headers: vec![],
                required_headers: vec![],
                mcp_servers: vec![],
            },
            model: "m".into(),
        }
    }

    #[test]
    fn compaction_scope_is_bound_to_authorized_route_and_unambiguous_identity() {
        let mut request = Request::parse(json!({
            "model":"m", "input":[{"type":"compaction_trigger"}],
            "client_metadata":{"thread_id":"client-thread"},
            "prompt_cache_key":"unrelated-hint",
            "instructions":"", "tools":[]
        }))
        .unwrap();
        affinity::apply(&mut request, Default::default());
        let mut job = job();
        let id = session(&job, &request).unwrap().unwrap();
        let mut body = super::super::payload(&request, &request.input);
        let headers = prepare(
            &job,
            &request,
            &mut body.options,
            HeaderMap::new(),
            native_scope(&request, Some(Uuid::new_v4())),
        )
        .unwrap();
        assert_eq!(headers["thread-id"], id);
        assert_ne!(id, "client-thread");
        assert_eq!(body.options["tools"], json!([]));
        assert_eq!(body.options["instructions"], "");
        assert!(body.options.get("prompt_cache_key").is_none());
        job.request_id = Uuid::new_v4();
        assert_eq!(session(&job, &request).unwrap().unwrap(), id);
        let mut scopes = std::collections::HashSet::from([id]);
        for change in 0..5 {
            match change {
                0 => job.access.key_id = Uuid::new_v4(),
                1 => job.access.group_id = Uuid::new_v4(),
                2 => job.account = Uuid::new_v4(),
                3 => job.provider.base_url.push_str("/other"),
                _ => job.model = "another-model".into(),
            }
            assert!(scopes.insert(session(&job, &request).unwrap().unwrap()));
        }
        request.reuse_allowed = false;
        assert!(session(&job, &request).unwrap().is_none());
    }

    #[test]
    fn native_window_comes_from_the_matched_worker_not_the_client() {
        let mut request = Request::parse(json!({"model":"m", "input":[{"type":"compaction_trigger"}],
            "prompt_cache_key":"client", "client_metadata":{"thread_id":"client",
                "x-codex-turn-metadata":json!({"request_kind":"compaction", "window_number":42}).to_string()}})).unwrap();
        affinity::apply(&mut request, Default::default());
        let id = Uuid::new_v4();
        let mut options = json!({});
        let headers = prepare(
            &job(),
            &request,
            &mut options,
            HeaderMap::new(),
            native_scope(&request, Some(id)),
        )
        .unwrap();
        assert_eq!(headers["session-id"], id.to_string());
        assert_eq!(headers["thread-id"], id.to_string());
        assert_eq!(headers["x-codex-window-id"], format!("{id}:0"));
        assert_eq!(options["prompt_cache_key"], json!(id));
        let turn: Value =
            serde_json::from_str(headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        assert_eq!(turn["window_number"], 0);
        assert_eq!(turn["thread_id"], json!(id));
        assert_eq!(options["client_metadata"]["session_id"], json!(id));
        request.scoped_fork = true;
        assert!(native_scope(&request, Some(id)).is_none());
    }

    #[test]
    fn anonymous_compaction_ignores_foreign_metadata_and_preserves_account_auth() {
        let request = Request::parse(json!({
            "model":"m","input":[{"type":"compaction_trigger"}],"prompt_cache_key":"private",
            "client_metadata":{
                "originator":"private","x-codex-routing-hint":"private",
                "x-codex-turn-metadata":json!({"request_kind":"compaction",
                    "installation_id":"private", "window_number":12,
                    "compaction":{"trigger":"private", "reason":"private","extra":"private"}
                }).to_string()
            }
        }))
        .unwrap();
        let mut account = HeaderMap::new();
        account.insert(
            "authorization",
            HeaderValue::from_static("Bearer synthetic"),
        );
        account.insert("originator", HeaderValue::from_static("app-server"));
        let mut options = json!({});
        let headers = prepare(
            &job(),
            &request,
            &mut options,
            account,
            native_scope(&request, Some(Uuid::new_v4())),
        )
        .unwrap();
        assert_eq!(headers["authorization"], "Bearer synthetic");
        assert_eq!(options["client_metadata"]["originator"], "app-server");
        assert!(!options.to_string().contains("private"));
        assert!(options.get("prompt_cache_key").is_none());
        for name in [
            "session-id",
            "thread-id",
            "x-codex-window-id",
            "x-codex-routing-hint",
        ] {
            assert!(!headers.contains_key(name));
        }
    }
}
