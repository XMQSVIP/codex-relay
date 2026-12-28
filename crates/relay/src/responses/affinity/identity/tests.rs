use super::*;
use serde_json::json;

#[test]
fn compaction_trigger_requires_consistent_per_request_metadata() {
    use CompactionTrigger::*;
    let turn =
        |details: Value| json!({"request_kind":"compaction","compaction":details}).to_string();
    let body = |raw: String| json!({"client_metadata":{"x-codex-turn-metadata":raw}});
    let auto =
        turn(json!({"trigger":"auto","reason":"context_window_exceeded","phase":"mid_turn"}));
    let manual = body(turn(json!({"trigger":"manual","reason":"user_requested"})));
    let mut headers = HeaderMap::new();
    headers.insert("x-codex-turn-metadata", auto.parse().unwrap());
    let http = Headers::parse(&headers);
    assert_eq!(http.compaction_trigger(&Value::Null), Auto);
    assert_eq!(http.compaction_trigger(&body(auto.clone())), Auto);
    assert_eq!(http.compaction_trigger(&manual), Unknown);
    headers.insert("upgrade", "websocket".parse().unwrap());
    let ws = Headers::parse(&headers);
    assert_eq!(ws.compaction_trigger(&Value::Null), Unknown);
    assert_eq!(ws.compaction_trigger(&manual), Manual);
    for reason in ["context_limit", "context_window_exceeded"] {
        let request = body(turn(json!({"reason":reason})));
        assert_eq!(ws.compaction_trigger(&request), Auto);
        assert_eq!(ws.compaction_metadata(&request).1, json!({"reason":reason}));
    }
    assert_eq!(http.compaction_metadata(&manual).1, json!({}));
    assert_eq!(ws.compaction_metadata(&Value::Null).1, json!({}));
    for raw in [
        "{".to_owned(),
        " ".repeat(16 * 1024) + &auto,
        turn(json!({"trigger":"other"})),
        turn(json!({"trigger":"manual","reason":"context_window_exceeded"})),
        turn(json!({"trigger":"manual","reason":"context_limit"})),
        json!({"request_kind":"turn","compaction":{"trigger":"manual"}}).to_string(),
    ] {
        let request = body(raw);
        assert_eq!(ws.compaction_trigger(&request), Unknown);
        assert_eq!(ws.compaction_metadata(&request).1, json!({}));
    }
    headers.remove("upgrade");
    headers.append("x-codex-turn-metadata", auto.parse().unwrap());
    assert_eq!(
        Headers::parse(&headers).compaction_trigger(&body(auto)),
        Unknown
    );
}

fn digest(value: &str) -> Option<Digest> {
    crate::profiles::warm::digest(&value).ok()
}
fn headers() -> Headers {
    let mut headers = HeaderMap::new();
    headers.insert("session-id", "cache-route".parse().unwrap());
    headers.insert("thread-id", "header-thread".parse().unwrap());
    headers.insert(
        "x-codex-turn-metadata",
        r#"{"thread_id":"connection-thread","session_id":"connection-session"}"#
            .parse()
            .unwrap(),
    );
    Headers::parse(&headers)
}

#[test]
fn precedence_and_thread_identity_ignore_cache_header_changes() {
    let mut body = json!({"thread_id":"body-thread", "client_metadata": {
        "thread_id":"explicit-thread", "x-codex-turn-metadata": r#"{"thread_id":"frame-thread"}"#}});
    for expected in [
        "explicit-thread",
        "frame-thread",
        "body-thread",
        "connection-thread",
    ] {
        let id = Body::parse(&body).resolve(headers());
        assert_eq!(id.own, digest(expected));
        assert!(id.reusable);
        match expected {
            "explicit-thread" => {
                body["client_metadata"]
                    .as_object_mut()
                    .unwrap()
                    .remove("thread_id");
            }
            "frame-thread" => {
                body["client_metadata"]
                    .as_object_mut()
                    .unwrap()
                    .remove("x-codex-turn-metadata");
            }
            "body-thread" => {
                body.as_object_mut().unwrap().remove("thread_id");
            }
            _ => {}
        }
    }
    let body = Body::parse(&json!({"client_metadata":{"thread_id":"stable"}}));
    assert_eq!(
        body.resolve(headers()).own,
        body.resolve(Headers::default()).own
    );
    assert_eq!(
        Body::parse(&json!({"session_id":"stable"}))
            .resolve(Headers::default())
            .own,
        body.resolve(headers()).own
    );
}

#[test]
fn explicit_parent_and_fork_are_hints_and_anonymous_children_cannot_reuse() {
    assert!(
        !Body::parse(&json!({"client_metadata":{"subagent_kind":"worker"}}))
            .resolve(headers())
            .reusable
    );
    for field in [
        "parent_thread_id",
        "forked_from_thread_id",
        "forked_from_id",
    ] {
        let child = Body::parse(&json!({"client_metadata":{"thread_id":"child",field:"parent"}}))
            .resolve(headers());
        assert_eq!(child.own, digest("child"));
        assert_eq!(child.parent, digest("parent"));
        assert!(child.reusable);
    }
    for body in [
        json!({"client_metadata":{"subagent_kind":"worker"}}),
        json!({"parent_thread_id":"parent"}),
        json!({"thread_id":"parent","parent_thread_id":"parent"}),
        json!({"client_metadata":{"session_id":"parent","subagent_kind":"worker"}}),
    ] {
        let child = Body::parse(&body).resolve(Headers::default());
        assert!(!child.reusable, "{body}");
        assert!(child.parent.is_none());
    }
    let mut plain = HeaderMap::new();
    plain.insert("session-id", "parent".parse().unwrap());
    plain.insert("x-openai-subagent", "worker".parse().unwrap());
    assert!(!Body::default().resolve(Headers::parse(&plain)).reusable);
}

#[test]
fn conflicts_disable_reuse_but_lower_priority_connection_fields_do_not_override_frames() {
    let body = json!({"turn_metadata":r#"{"thread_id":"one"}"#,
        "client_metadata":{"x-codex-turn-metadata":r#"{"thread_id":"two","parent_thread_id":"parent"}"#}});
    let identity = Body::parse(&body).resolve(headers());
    assert!(!identity.reusable);
    assert!(identity.own.is_none() && identity.parent.is_none());
    let mut plain = HeaderMap::new();
    plain.append("thread-id", "one".parse().unwrap());
    plain.append("thread-id", "two".parse().unwrap());
    assert!(!Body::default().resolve(Headers::parse(&plain)).reusable);
    let frame = Body::parse(&json!({"thread_id":"frame"})).resolve(Headers::parse(&plain));
    assert!(frame.reusable);
    assert_eq!(frame.own, digest("frame"));
}

#[test]
fn only_bounded_explicit_identity_is_used() {
    assert_eq!(
        Body::parse(&json!({"session_id":"frame-session"}))
            .resolve(headers())
            .own,
        digest("frame-session")
    );
    for value in [
        json!(null),
        json!(42),
        json!(" "),
        json!("x\n"),
        json!("x".repeat(513)),
    ] {
        assert!(
            Body::parse(&json!({"thread_id":value}))
                .resolve(Headers::default())
                .own
                .is_none()
        );
    }
    let body = json!({"input":"session_id: forged", "request_id":"request", "turn_id":"turn",
        "client_metadata":{"root_turn_id":"root","agent_name":"worker","turn_metadata":" ".repeat(16385)}});
    let id = Body::parse(&body).resolve(Headers::default());
    assert!(id.own.is_none() && id.parent.is_none() && id.reusable);
    assert_eq!(
        Body::parse(&json!({"thread_id":" stable "}))
            .resolve(Headers::default())
            .own,
        digest("stable")
    );
}

#[test]
fn blocked_identity_reports_field_sources_without_values_or_hashes() {
    let mut header = HeaderMap::new();
    header.insert(
        "x-codex-parent-thread-id",
        "sensitive-header".parse().unwrap(),
    );
    let raw = json!({"thread_id":"sensitive-child", "forked_from_thread_id":"sensitive-child"});
    let body = json!({"client_metadata": {
        "session_id":"sensitive-session", "thread_id":"sensitive-child",
        "x-codex-turn-metadata":raw.to_string()
    }});
    let id = Body::parse(&body).resolve(Headers::parse(&header));
    assert!(!id.reusable);
    assert_eq!(
        serde_json::to_value(id.issue).unwrap(),
        json!({
            "reason":"child_matches_parent",
            "sessionSource":"client_metadata",
            "threadSource":"client_metadata",
            "parentSource":"body_turn_metadata",
            "parentField":"forked_from_thread_id"
        })
    );
    let distinct = Body::parse(&json!({"thread_id":"child"})).resolve(Headers::parse(&header));
    assert!(distinct.reusable && distinct.issue.is_none());
}

#[test]
fn identity_diagnostics_distinguish_conflicts_and_missing_child_identity() {
    for (body, reason) in [
        (
            json!({"session_id":"a","conversation_id":"b"}),
            "session_conflict",
        ),
        (
            json!({"parent_thread_id":"a","forked_from_id":"b"}),
            "parent_conflict",
        ),
        (json!({"parent_thread_id":"p"}), "child_missing_identity"),
        (
            json!({"session_id":"s","subagent_kind":"worker"}),
            "child_ambiguous_session",
        ),
    ] {
        let id = Body::parse(&body).resolve(Headers::default());
        assert!(!id.reusable);
        assert_eq!(id.issue.unwrap().reason, reason);
    }
    let child = Body::parse(&json!({"parent_thread_id":"parent"})).resolve(headers());
    assert_eq!(
        child.issue.unwrap().reason,
        "child_only_connection_identity"
    );
    let mut duplicate = HeaderMap::new();
    duplicate.append("thread-id", "first".parse().unwrap());
    duplicate.append("thread-id", "second".parse().unwrap());
    let blocked = Body::default()
        .resolve(Headers::parse(&duplicate))
        .issue
        .unwrap();
    assert_eq!(blocked.reason, "thread_conflict");
    assert_eq!(blocked.thread_source, Some("headers"));
    let frame = Body::parse(&json!({"thread_id":"frame"})).resolve(Headers::parse(&duplicate));
    assert!(frame.reusable && frame.issue.is_none());
}

const PARENT: &str = "01900000-0100-7000-8000-000000000001";
const WINDOW: &str = "01900000-0101-7000-8000-000000000002";
const CHILD: &str = "01900000-0102-7000-8000-000000000003";

fn fork_turn() -> Value {
    json!({"forked_from_thread_id":PARENT, "forked_from_ordinal_exclusive":28,
           "context_window_id":WINDOW})
}

fn stripped_fork(key: &str, turn: &Value) -> Value {
    json!({"prompt_cache_key":key, "client_metadata":{"x-codex-turn-metadata":turn.to_string()}})
}

#[test]
fn scoped_fork_is_stable_but_cannot_claim_named_or_sibling_threads() {
    let parse = |body: &Value| Body::parse(body).resolve(Headers::default());
    let mut turn = fork_turn();
    let mut body = stripped_fork(CHILD, &turn);
    let fork = parse(&body);
    assert!(fork.reusable && fork.scoped_fork && fork.issue.is_none());
    assert!(matches!(
        super::super::session_hint(fork),
        Some(crate::operations::SoftAffinity::Model(_))
    ));
    assert_eq!(fork.parent, digest(PARENT));
    assert!(fork.own.is_some());
    turn["turn_id"] = json!("next");
    assert_eq!(parse(&stripped_fork(CHILD, &turn)).own, fork.own);
    let other = "01900000-0102-7000-8000-000000000004";
    assert_ne!(parse(&stripped_fork(other, &turn)).own, fork.own);
    for (key, new) in [
        ("context_window_id", json!(other)),
        ("forked_from_ordinal_exclusive", json!(29)),
        ("forked_from_thread_id", json!(WINDOW)),
    ] {
        let mut changed = turn.clone();
        changed[key] = new;
        assert_ne!(parse(&stripped_fork(CHILD, &changed)).own, fork.own);
    }
    body["client_metadata"]["thread_id"] = json!(CHILD);
    let named = parse(&body);
    assert!(named.reusable && !named.scoped_fork);
    assert_eq!(named.own, digest(CHILD));
    assert_ne!(named.own, fork.own);
}

#[test]
fn scoped_fork_rejects_shared_keys_incomplete_and_conflicting_evidence() {
    let parse = |body: &Value| Body::parse(body).resolve(Headers::default());
    let turn = fork_turn();
    let body = stripped_fork(CHILD, &turn);
    for key in [
        PARENT,
        WINDOW,
        "01900000-0099-7000-8000-000000000001",
        "01900000-0100-7000-8000-000000000005",
        "01900000-0102-4000-8000-000000000005",
        "shared",
        "",
    ] {
        let id = parse(&stripped_fork(key, &turn));
        assert!(!id.reusable && id.own.is_none() && id.parent.is_none());
        let issue = serde_json::to_value(id.issue).unwrap();
        assert!(issue["forkRejection"].is_string());
        assert!(!issue.to_string().contains("01900000"));
    }
    for (key, value) in [
        ("forked_from_thread_id", json!("parent")),
        ("forked_from_ordinal_exclusive", json!(-1)),
        ("context_window_id", Value::Null),
        ("subagent_kind", json!("thread_spawn")),
        ("thread_id", json!("\n")),
        ("window_id", json!("unknown")),
    ] {
        let mut changed = turn.clone();
        changed[key] = value;
        assert!(!parse(&stripped_fork(CHILD, &changed)).reusable, "{key}");
    }
    let mut conflict = body.clone();
    conflict["parent_thread_id"] = json!("other-parent");
    assert!(!parse(&conflict).reusable);
    let mut conflict = body.clone();
    let mut other_turn = turn.clone();
    other_turn["forked_from_ordinal_exclusive"] = json!(27);
    conflict["turn_metadata"] = json!(other_turn.to_string());
    assert_eq!(
        parse(&conflict).issue.unwrap().fork_rejection,
        Some("conflicting_fork_metadata")
    );
    assert!(!Body::parse(&body).resolve(headers()).reusable);
    let mut header = HeaderMap::new();
    header.insert("x-codex-turn-metadata", turn.to_string().parse().unwrap());
    let header_only =
        Body::parse(&json!({"prompt_cache_key":CHILD})).resolve(Headers::parse(&header));
    assert!(!header_only.reusable && header_only.own.is_none());
}
