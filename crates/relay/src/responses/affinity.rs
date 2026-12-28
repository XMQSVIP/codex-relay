//! Stable local routing digests. Native thread reuse has separate, stricter validation.
use super::Request;
use crate::operations::SoftAffinity;
use serde_json::Value;
pub(crate) mod identity;
pub(super) type CompactionBranch = ([u8; 32], Option<[u8; 32]>);

pub(crate) fn apply(request: &mut Request, headers: identity::Headers) {
    let identity = request.identity.resolve(headers);
    request.client_session = identity.own;
    // Only an exact compaction lookup can use a shared tree hint. The child ID
    // remains in the settings digest and is still the sole routing identity.
    request.compaction_branch = identity
        .thread_cache_root
        .filter(|root| Some(*root) == request.routing_cache_key && Some(*root) != identity.own)
        .map(|root| (root, identity.parent));
    request.scoped_fork = identity.scoped_fork;
    request.reuse_allowed = identity.reusable;
    request.identity_issue = identity.issue;
}

pub(crate) fn parent(
    context: &crate::execution::RequestContext,
    request: &Request,
) -> Option<[u8; 32]> {
    if !crate::native_cache::enabled() || request.compact {
        return None;
    }
    let parent = request.identity.resolve(context.identity_headers).parent?;
    crate::profiles::warm::digest(&("native-session-v1", parent)).ok()
}

fn session_hint(identity: identity::Identity) -> Option<SoftAffinity> {
    let digest = crate::profiles::warm::digest(&("native-session-v1", identity.own?)).ok()?;
    // A derived fork or a child with only a borrowed identity is not an explicit thread.
    Some(if identity.reusable && !identity.scoped_fork {
        SoftAffinity::Conversation(digest)
    } else {
        SoftAffinity::Model(digest)
    })
}

// Compaction can prefer its own account, but must not inherit a parent or
// create an association based on a shared cache hint or a short prefix.
pub(crate) fn compaction_routing(identity: identity::Identity) -> Option<SoftAffinity> {
    if !crate::native_cache::enabled() || !identity.reusable {
        return None;
    }
    session_hint(identity)
}

/// A routing hint, never authorization to reuse a native conversation.
pub(crate) fn routing(
    context: &crate::execution::RequestContext,
    request: &Request,
    history: &[Value],
) -> Option<SoftAffinity> {
    if !crate::native_cache::enabled() {
        return continuation(request, history).map(SoftAffinity::Model);
    }
    let identity = request.identity.resolve(context.identity_headers);
    if request.compact {
        return compaction_routing(identity);
    }
    if identity.own.is_some() {
        return session_hint(identity);
    }
    if let Some(hint) = request.routing_cache_key {
        // A cache hint cannot masquerade as a parent's explicit identity.
        return crate::profiles::warm::digest(&("native-cache-hint-v1", hint))
            .ok()
            .map(SoftAffinity::Model);
    }
    let first = history
        .iter()
        .position(|item| item["type"] == "message" && item["role"] == "user")?;
    // Preserve the sorted JSON key order of the original routing digest.
    #[derive(serde::Serialize)]
    struct Prefix<'a> {
        kind: &'static str,
        prefix: &'a [Value],
        settings: [u8; 32],
    }
    crate::profiles::warm::digest(&Prefix {
        kind: "native-prefix-v1",
        prefix: &history[..=first],
        settings: super::reuse::thread_settings(request).ok()?,
    })
    .ok()
    .map(SoftAffinity::Model)
}

fn digest<'a>(request: &Request, history: impl IntoIterator<Item = &'a Value>) -> Option<[u8; 32]> {
    if request.compact || !request.tools.is_empty() {
        return None;
    }
    let mut messages = Vec::new();
    let mut assistant = false;
    for item in history {
        if item["type"] != "message" {
            return None;
        }
        let role = item["role"].as_str()?;
        if !matches!(role, "user" | "assistant" | "system" | "developer") {
            return None;
        }
        let mut text = std::borrow::Cow::Borrowed("");
        for part in item["content"].as_array()? {
            if !matches!(part["type"].as_str(), Some("input_text" | "output_text")) {
                return None;
            }
            let part = part["text"].as_str()?;
            if text.is_empty() {
                text = std::borrow::Cow::Borrowed(part);
            } else {
                text.to_mut().push_str(part);
            }
        }
        assistant |= role == "assistant" && !text.is_empty();
        messages.push((role, text));
    }
    if !assistant {
        return None;
    }
    crate::profiles::warm::digest(&(super::reuse::settings(request).ok()?, messages)).ok()
}

pub(super) fn continuation(request: &Request, history: &[Value]) -> Option<[u8; 32]> {
    let end = history
        .iter()
        .rposition(|m| m["type"] != "message" || m["role"] != "user")?
        + 1;
    if end == history.len() {
        return None;
    }
    // Validate the appended messages too: images/tools cannot create text affinity.
    digest(request, history)?;
    digest(request, &history[..end])
}

pub(super) fn completed(
    request: &Request,
    history: &[Value],
    response: &Value,
) -> Option<[u8; 32]> {
    if response["status"] != "completed" {
        return None;
    }
    let output = response["output"].as_array()?;
    if output
        .iter()
        .any(|item| !matches!(item["type"].as_str(), Some("message" | "reasoning")))
    {
        return None;
    }
    // Plain-text clients send public assistant text back, without opaque reasoning.
    // Re-submitted opaque items are handled by the response-chain binding first.
    digest(
        request,
        history
            .iter()
            .chain(output.iter().filter(|item| item["type"] == "message")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_explicit_independent_identities_get_conversation_affinity() {
        if !crate::native_cache::enabled() {
            return;
        }
        let context = crate::execution::RequestContext::default();
        let hint = |metadata: Value, model: &str| {
            let request = Request::parse(json!({
                "model":model, "input":"hello", "client_metadata":metadata
            }))
            .unwrap();
            routing(&context, &request, &request.input).unwrap()
        };
        for metadata in [
            json!({"thread_id":"thread"}),
            json!({"session_id":"session"}),
            json!({"thread_id":"child", "parent_thread_id":"parent"}),
        ] {
            let first = hint(metadata.clone(), "first");
            assert!(matches!(first, SoftAffinity::Conversation(_)));
            assert_eq!(first, hint(metadata, "second"));
        }
        for metadata in [
            json!({}),
            json!({"thread_id":"parent", "parent_thread_id":"parent"}),
            json!({"session_id":"one", "conversation_id":"two"}),
        ] {
            assert!(matches!(hint(metadata, "first"), SoftAffinity::Model(_)));
        }
    }

    #[test]
    fn compact_follows_only_the_callers_own_explicit_identity() {
        let context = crate::execution::RequestContext::default();
        let normal =
            Request::parse(json!({"model":"m","input":"hello","thread_id":"client"})).unwrap();
        let mut body = json!({"model":"other","input":[{"type":"compaction_trigger"}],
            "prompt_cache_key":"client"});
        let hint = |value: &Value| {
            let r = Request::parse(value.clone()).unwrap();
            routing(&context, &r, &r.input)
        };
        assert!(hint(&body).is_none());
        body["thread_id"] = json!("client");
        let expected = routing(&context, &normal, &normal.input);
        assert_eq!(expected.is_some(), crate::native_cache::enabled());
        assert_eq!(hint(&body), expected);
        body["client_metadata"] = json!({"thread_id":"client","parent_thread_id":"client"});
        assert!(hint(&body).is_none());
    }

    #[test]
    fn routing_identity_is_stable_for_tool_turns_and_header_order_is_explicit() {
        let context = crate::execution::RequestContext::default();
        let tools = json!([{"type":"function","name":"echo","parameters":{"type":"object","properties":{}}}]);
        let first = Request::parse(json!({"model":"m","input":"hello","tools":tools})).unwrap();
        let next=Request::parse(json!({"model":"m","input":[{"role":"user","content":"hello"},{"role":"assistant","content":"answer"},{"role":"user","content":"next"}],"tools":tools})).unwrap();
        if crate::native_cache::enabled() {
            let keyed = Request::parse(
                json!({"model":"m","input":"hello","prompt_cache_key":"explicit-key"}),
            )
            .unwrap();
            let keyed_next = Request::parse(
                json!({"model":"m","input":"different history","prompt_cache_key":"explicit-key"}),
            )
            .unwrap();
            assert!(matches!(
                routing(&context, &keyed, &keyed.input),
                Some(SoftAffinity::Model(_))
            ));
            assert_eq!(
                routing(&context, &keyed, &keyed.input),
                routing(&context, &keyed_next, &keyed_next.input)
            );
            assert_ne!(
                routing(&context, &keyed, &keyed.input),
                routing(&context, &first, &first.input)
            );
            let header_context = crate::execution::RequestContext {
                identity_headers: identity::Headers::parse(&{
                    let mut h = axum::http::HeaderMap::new();
                    h.insert("session-id", "primary".parse().unwrap());
                    h
                }),
                ..Default::default()
            };
            assert!(matches!(
                routing(&header_context, &keyed, &keyed.input),
                Some(SoftAffinity::Conversation(_))
            ));
            assert_eq!(
                routing(&header_context, &keyed, &keyed.input),
                routing(&header_context, &keyed_next, &keyed_next.input)
            );
            assert_ne!(
                routing(&header_context, &keyed, &keyed.input),
                routing(&context, &keyed, &keyed.input)
            );
            assert!(routing(&context, &first, &first.input).is_some());
            assert_eq!(
                routing(&context, &first, &first.input),
                routing(&context, &next, &next.input)
            );
            let other = Request::parse(json!({"model":"m","input":"other","tools":tools})).unwrap();
            assert_ne!(
                routing(&context, &first, &first.input),
                routing(&context, &other, &other.input)
            );
        }
    }
    #[test]
    fn complete_text_history_and_settings_must_match() {
        let first = Request::parse(json!({"model":"m","input":"first"})).unwrap();
        let response = json!({"status":"completed","output":[{"type":"reasoning","encrypted_content":"opaque"},{"type":"message","role":"assistant","id":"out","content":[{"type":"output_text","text":"answer","annotations":[]}]}]});
        let saved = completed(&first, &first.input, &response).unwrap();
        let body = json!({"model":"m","input":[{"role":"user","content":"first"},{"role":"assistant","content":"answer"},{"role":"user","content":"next"}]});
        let next = Request::parse(body.clone()).unwrap();
        assert_eq!(continuation(&next, &next.input), Some(saved));
        for (field, value) in [
            ("instructions", json!("changed")),
            ("reasoning", json!({"effort":"high"})),
            ("model", json!("other")),
        ] {
            let mut changed = body.clone();
            changed[field] = value;
            let request = Request::parse(changed).unwrap();
            assert_ne!(continuation(&request, &request.input), Some(saved));
        }
        let mut changed = next.input.clone();
        changed[0]["content"][0]["text"] = json!("different conversation");
        assert_ne!(continuation(&next, &changed), Some(saved));
        assert_eq!(continuation(&first, &first.input), None);
        changed[0] = json!({"type":"reasoning","encrypted_content":"opaque"});
        assert_eq!(continuation(&next, &changed), None);
    }
}
