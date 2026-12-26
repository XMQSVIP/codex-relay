use super::*;
use crate::responses::ReservationPlan;

fn access() -> ClientAccess {
    ClientAccess {
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
        key_id: Uuid::new_v4(),
        group_id: Uuid::new_v4(),
        models: vec![],
    }
}

fn request(root_turn: &str) -> Request {
    Request::parse(json!({"model":"m","input":"first","client_metadata":{
        "x-codex-turn-metadata":json!({"root_turn_id":root_turn,"request_kind":"turn"}).to_string()
    }}))
    .unwrap()
}

fn output() -> Value {
    json!({"type":"message","id":"msg_fixture","role":"assistant","status":"completed",
        "phase":"final_answer","content":[{"type":"output_text","text":"answer","annotations":[],"logprobs":[]}]})
}

#[test]
fn interrupted_prefix_requires_same_owner_identity_settings_and_complete_items() {
    if !crate::native_cache::enabled() {
        return;
    }
    let owner = access();
    let mut first = request("start");
    first.client_session = Some([1; 32]);
    let mut session = Session::new(
        "native".into(),
        "fixture".into(),
        &owner,
        &first,
        &first.input,
        &[output()],
    )
    .unwrap();
    session.require_exact_continuation();
    let mut next = request("continue");
    next.client_session = first.client_session;
    let user = json!({"role":"user", "content":"continue"});
    let history =
        super::super::request::normalize_input(json!([first.input[0], output(), user])).unwrap();
    let matches = |key: &ClientAccess, request: &Request, items: &[Value]| {
        session.continuation(key, request, items).unwrap()
    };
    assert_eq!(matches(&owner, &next, &history), Some(2));
    assert_eq!(matches(&access(), &next, &history), None);
    assert_eq!(matches(&owner, &next, &history[..2]), None);
    let mut changed = history.clone();
    changed[1].as_object_mut().unwrap().remove("id");
    assert_eq!(matches(&owner, &next, &changed), None);
    let mut changed = history.clone();
    changed[0]["content"][0]["text"] = json!("edited");
    assert_eq!(matches(&owner, &next, &changed), None);
    next.client_session = Some([2; 32]);
    assert_eq!(matches(&owner, &next, &history), None);
    next.client_session = first.client_session;
    next.reasoning["effort"] = json!("high");
    assert_eq!(matches(&owner, &next, &history), None);
}

#[test]
fn steered_transcript_requires_the_exact_addition_before_the_reply() {
    let owner = access();
    let first = request("root");
    let extra = super::super::request::normalize_input(json!("added")).unwrap();
    let session = Session::new(
        "native".into(),
        "fixture".into(),
        &owner,
        &first,
        first.input.iter().chain(&extra),
        &[output()],
    )
    .unwrap();
    let matches = |access: &ClientAccess, history| {
        let history = super::super::request::normalize_input(history).unwrap();
        session.continuation(access, &first, &history).unwrap()
    };
    let next = json!({"role":"user","content":"next"});
    let full = json!([first.input[0], extra[0], output(), next]);
    assert_eq!(matches(&owner, full.clone()), Some(3));
    assert_eq!(matches(&access(), full), None);
    for changed in [
        json!([first.input[0], output(), next]),
        json!([first.input[0], next, output(), next]),
        json!([first.input[0], output(), extra[0], next]),
    ] {
        assert_eq!(matches(&owner, changed), None);
    }
}

#[test]
fn explicit_compaction_can_only_hint_one_exact_idle_transcript() {
    if !crate::native_cache::enabled() {
        return;
    }
    let owner = access();
    let thread = Uuid::new_v4();
    let parse = |input: Value| {
        let mut request = Request::parse(json!({"model":"m","input":input,
            "client_metadata":{"thread_id":"client"},"prompt_cache_key":"client"}))
        .unwrap();
        super::super::affinity::apply(&mut request, Default::default());
        request
    };
    let first = parse(json!("first"));
    let mut session = Session::new(
        thread.to_string(),
        "fixture".into(),
        &owner,
        &first,
        &first.input,
        &[output()],
    )
    .unwrap();
    let compact = parse(json!([first.input[0],output(),{"type":"compaction_trigger"}]));
    session.use_responses_lite = true;
    let lookup = |s: &Session, access: &ClientAccess, r: &Request| {
        Session::compaction_hint(std::slice::from_ref(s), access, r, &r.input)
            .unwrap()
            .map(|h| {
                assert!(h.use_responses_lite);
                h.thread
            })
    };
    assert_eq!(lookup(&session, &owner, &compact), Some(thread));
    let mut endpoint = compact.clone();
    endpoint.input.pop();
    endpoint.compact_endpoint = true;
    assert_eq!(lookup(&session, &owner, &endpoint), Some(thread));
    assert!(
        session
            .continuation(&owner, &compact, &compact.input)
            .unwrap()
            .is_none()
    );
    let moved = ClientAccess {
        group_id: Uuid::new_v4(),
        ..owner.clone()
    };
    let other = ClientAccess {
        key_id: Uuid::new_v4(),
        ..owner.clone()
    };
    for foreign in [&moved, &other] {
        assert!(lookup(&session, foreign, &compact).is_none());
    }
    let mut second = session.clone();
    second.thread = Uuid::new_v4().to_string();
    assert!(
        Session::compaction_hint(&[session.clone(), second], &owner, &compact, &compact.input)
            .unwrap()
            .is_none()
    );
    for mutate in [
        (|r: &mut Request| r.model = "other".into()) as fn(&mut Request),
        |r| r.instructions = Some("new".into()),
        |r| r.input[0]["content"][0]["text"] = json!("edited"),
        |r| r.input[1]["id"] = json!("other"),
        |r| r.routing_cache_key = None,
        |r| r.client_session = Some([8; 32]),
        |r| r.reuse_allowed = false,
        |r| r.scoped_fork = true,
        |r| r.compact = false,
    ] {
        let mut changed = compact.clone();
        mutate(&mut changed);
        assert!(lookup(&session, &owner, &changed).is_none());
    }
    let mut changed = session.clone();
    changed.native_checkpoint = Some([9; 32]);
    assert!(lookup(&changed, &owner, &compact).is_none());
    changed.native_checkpoint = None;
    changed.calls.push(crate::responses::continuation::Call {
        id: "call".into(),
        rpc_id: "rpc".into(),
        name: "echo".into(),
        namespace: None,
        custom: false,
        arguments: [0; 32],
    });
    assert!(lookup(&changed, &owner, &compact).is_none());
}

#[test]
fn compaction_inherits_only_missing_effort_on_one_exact_child_branch() {
    if !crate::native_cache::enabled() {
        return;
    }
    let owner = access();
    let parse = |thread: &str, root: &str, effort: Value, compact: bool| {
        let mut items = vec![json!({"role":"user","content":"same"})];
        if compact {
            items.extend([output(), json!({"type":"compaction_trigger"})]);
        }
        let mut req = Request::parse(json!({"model":"m","input":items,
            "client_metadata":{"thread_id":thread,"session_id":root},"prompt_cache_key":root,
            "reasoning":{"effort":effort}}))
        .unwrap();
        super::super::affinity::apply(&mut req, Default::default());
        let mut input = std::mem::take(&mut req.input);
        req.resolve_client_history(&mut input).unwrap();
        req.input = input;
        req
    };
    let open = |child, effort: &str| {
        let req = parse(child, "parent", json!(effort), false);
        Session::new(
            Uuid::new_v4().to_string(),
            "fixture".into(),
            &owner,
            &req,
            &req.input,
            &[output()],
        )
        .unwrap()
    };
    let high = open("one", "high");
    let sibling = open("two", "high");
    let query = |sessions: &[Session], r: &Request| {
        Session::compaction_hint(sessions, &owner, r, &r.input).unwrap()
    };
    let compact = parse("one", "parent", Value::Null, true);
    let found = query(&[sibling.clone(), high.clone()], &compact).unwrap();
    assert_eq!(found.thread.to_string(), high.thread);
    assert_eq!(found.inherited_effort.as_deref(), Some("high"));
    assert_eq!(compact.reasoning["effort"], "low");
    assert!(query(&[sibling], &compact).is_none());
    assert!(query(&[high.clone(), open("one", "low")], &compact).is_none());
    let mut summary = compact.clone();
    summary.reasoning["summary"] = json!("auto");
    let mut tier = compact.clone();
    tier.service_tier = Some("priority".into());
    let mut tool = compact.clone();
    tool.tools.push(json!({"type":"function","name":"other"}));
    for other in [
        summary,
        tier,
        tool,
        parse("parent", "parent", Value::Null, true),
        parse("one", "another", Value::Null, true),
        parse("one", "parent", json!("none"), true),
        parse("one", "parent", json!("medium"), true),
    ] {
        assert!(query(std::slice::from_ref(&high), &other).is_none());
    }
    let exact = parse("one", "parent", json!("high"), true);
    assert!(query(&[high], &exact).unwrap().inherited_effort.is_none());
}

#[test]
fn namespace_description_tails_participate_in_reuse_and_resource_accounting() {
    let access = access();
    let tools = json!([{"type":"namespace","name":"notes","description":format!("{}ORIGINAL_TAIL", "🌍".repeat(1024)),
        "tools":[{"type":"function","name":"read_file"}]}]);
    let first = Request::parse(json!({"model":"m","input":"first","tools":tools})).unwrap();
    let session = Session::new(
        "native".into(),
        "fixture".into(),
        &access,
        &first,
        &first.input,
        &[output()],
    )
    .unwrap();
    let injected =
        super::super::tool_catalog::native_input(&first.input, false, &first.tools, None);
    let expected = serde_json::to_vec(&first.dynamic_tools()).unwrap().len()
        + injected
            .iter()
            .map(|item| serde_json::to_vec(item).unwrap().len())
            .sum::<usize>();
    assert_eq!(
        ReservationPlan::new(&access, &first, &first.input)
            .bytes(None, None)
            .unwrap(),
        expected
    );
    assert!(injected[0].to_string().contains("ORIGINAL_TAIL"));
    let mut history = first.input.clone();
    history.extend([output(), json!({"role":"user","content":"next"})]);
    let next = Request::parse(json!({"model":"m","input":history,"tools":tools})).unwrap();
    if crate::native_cache::enabled() {
        assert_eq!(
            session.continuation(&access, &next, &next.input).unwrap(),
            Some(2)
        );
        assert_eq!(
            ReservationPlan::new(&access, &next, &next.input)
                .bytes(None, Some(&session))
                .unwrap(),
            serde_json::to_vec(&next.input[2]).unwrap().len()
        );
    }
    let mut changed = tools.clone();
    changed[0]["description"] = json!(format!("{}CHANGED_TAIL", "🌍".repeat(1024)));
    for catalog in [changed, json!([])] {
        let altered = Request::parse(json!({"model":"m","input":history,"tools":catalog})).unwrap();
        if !altered.tools.is_empty() {
            assert_eq!(
                first.dynamic_tools(),
                altered.dynamic_tools(),
                "only the unregistered tail changed"
            );
        }
        assert!(
            session
                .continuation(&access, &altered, &altered.input)
                .unwrap()
                .is_none()
        );
        assert!(
            matching_sessions(&access, &altered, &altered.input, vec![session.clone()])
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn resource_reservation_counts_only_new_history_on_continuation() {
    let access = access();
    let r = Request::parse(json!({"model":"m","input":"long history ".repeat(1024)})).unwrap();
    let session = Session::new(
        "native".into(),
        "fixture".into(),
        &access,
        &r,
        &r.input,
        &[output()],
    )
    .unwrap();
    let mut history = r.input.clone();
    history.push(output());
    let next =
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]});
    history.push(next.clone());
    let request = Request::parse(json!({"model":"m","input":history})).unwrap();
    let mut plan = ReservationPlan::new(&access, &request, &history);
    let delta = plan.bytes(None, Some(&session)).unwrap();
    assert_eq!(delta, serde_json::to_vec(&next).unwrap().len());
    let full = plan.bytes(None, None).unwrap();
    assert!(full > delta + 10_000);
    assert_eq!(plan.bytes(None, Some(&session)).unwrap(), delta);
    // A replacement session can have the same thread id but a different ledger.
    let mut changed = session.clone();
    changed.prefix[0] ^= 1;
    assert_eq!(plan.bytes(None, Some(&changed)).unwrap(), full - 2); // no dynamic tools array
    assert_eq!(plan.bytes(None, None).unwrap(), full);
}

#[test]
fn reservation_rechecks_the_current_backend_location() {
    let access = access();
    let request =
        Request::parse(json!({"model":"m","input":"search","tools":[{"type":"web_search"}]}))
            .unwrap();
    let mut plan = ReservationPlan::new(&access, &request, &request.input);
    let (rpc, _frames) = crate::rpc::Rpc::new();
    let base = plan.bytes(None, None).unwrap();
    rpc.set_location(Some(crate::account_location::Location {
        country: "JP".into(),
        region: "Tokyo".into(),
        city: "Tokyo".into(),
        timezone: "Asia/Tokyo".into(),
    }));
    let item = rpc.location_search_item(&request.tools, false).unwrap();
    assert_eq!(
        plan.bytes(Some(&rpc), None).unwrap(),
        base + serde_json::to_vec(&item).unwrap().len()
    );
    rpc.set_location(None);
    assert_eq!(plan.bytes(Some(&rpc), None).unwrap(), base);
}

#[test]
fn logical_threads_isolate_identical_histories_and_unsafe_sessions_cannot_be_claimed() {
    if !crate::native_cache::enabled() {
        return;
    }
    let access = access();
    let make = |metadata: Value| {
        let mut r = Request::parse(json!({"model":"m","input":"first","client_metadata":metadata}))
            .unwrap();
        crate::responses::affinity::apply(&mut r, Default::default());
        r
    };
    let root = make(json!({"thread_id":"root"}));
    let session = Session::new(
        "native-root".into(),
        "fixture".into(),
        &access,
        &root,
        &root.input,
        &[output()],
    )
    .unwrap();
    let mut history = root.input.clone();
    history.extend([
        output(),
        json!({"type":"message","role":"user","content":"next"}),
    ]);
    let next = make(json!({"thread_id":"root"}));
    assert_eq!(
        session.continuation(&access, &next, &history).unwrap(),
        Some(2)
    );
    for metadata in [
        json!({"thread_id":"child","parent_thread_id":"root"}),
        json!({"thread_id":"fork","forked_from_thread_id":"root"}),
        json!({"subagent_kind":"thread_spawn"}),
        json!({"parent_thread_id":"root"}),
    ] {
        let child = make(metadata);
        assert!(
            session
                .continuation(&access, &child, &history)
                .unwrap()
                .is_none()
        );
        assert!(
            matching_sessions(&access, &child, &history, vec![session.clone()])
                .unwrap()
                .is_empty()
        );
    }
    let unsafe_request = make(json!({"subagent_kind":"thread_spawn"}));
    let unsafe_session = Session::new(
        "unsafe".into(),
        "fixture".into(),
        &access,
        &unsafe_request,
        &root.input,
        &[output()],
    )
    .unwrap();
    let anonymous = make(json!({}));
    assert!(
        unsafe_session
            .continuation(&access, &anonymous, &history)
            .unwrap()
            .is_none()
    );
}

#[test]
fn desktop_turn_metadata_is_forwarded_without_invalidating_session() {
    let expected = crate::native_cache::enabled().then_some(2);
    let access = access();
    let previous = request("turn-1");
    let session = Session::new(
        "t".into(),
        "fixture".into(),
        &access,
        &previous,
        &previous.input,
        &[output()],
    )
    .unwrap();
    let mut next = request("turn-2");
    let mut history = previous.input.clone();
    history.extend([
        output(),
        json!({"type":"message","role":"user","content":"next"}),
    ]);
    assert_ne!(previous.client_metadata, next.client_metadata);
    assert_eq!(
        session.continuation(&access, &next, &history).unwrap(),
        expected
    );
    assert_eq!(
        matching_sessions(&access, &next, &history, vec![session.clone()])
            .unwrap()
            .contains(&session),
        expected.is_some()
    );
    let mut params = json!({});
    next.apply_turn(&mut params);
    assert_eq!(
        params["responsesapiClientMetadata"]["root_turn_id"],
        "turn-2"
    );
    next.client_metadata = None;
    assert_eq!(
        session.continuation(&access, &next, &history).unwrap(),
        expected
    );
    next.client_session = Some([1; 32]);
    assert_eq!(
        session.continuation(&access, &next, &history).unwrap(),
        None
    );
}

#[test]
fn desktop_replay_may_omit_message_provenance_but_not_context() {
    let expected = crate::native_cache::enabled().then_some(2);
    let access = access();
    let request = request("turn-1");
    let mut answer = output();
    answer["internal_chat_message_metadata_passthrough"] = json!({
        "turn_id":"native-turn","create_time":123.5,
        "content_item_kinds":["output_text"],"content_item_metadata":[{"source":"model"}]
    });
    let session = Session::new(
        "t".into(),
        "fixture".into(),
        &access,
        &request,
        &request.input,
        &[answer],
    )
    .unwrap();
    let mut history = request.input.clone();
    history.extend([
        output(),
        json!({"type":"message","role":"user","content":"next"}),
    ]);
    assert_eq!(
        session.continuation(&access, &request, &history).unwrap(),
        expected
    );
    assert_eq!(
        matching_sessions(&access, &request, &history, vec![session.clone()])
            .unwrap()
            .contains(&session),
        expected.is_some()
    );
    for (field, value) in [
        ("content", json!([{"type":"output_text","text":"edited"}])),
        ("phase", json!("commentary")),
        ("encrypted_content", json!("changed opaque content")),
        (
            "internal_chat_message_metadata_passthrough",
            json!({"unknown_field":"different"}),
        ),
        (
            "internal_chat_message_metadata_passthrough",
            json!({"cell_id":"another tool execution"}),
        ),
        (
            "internal_chat_message_metadata_passthrough",
            json!({"executed_tool_calls":[{"name":"other"}]}),
        ),
        (
            "internal_chat_message_metadata_passthrough",
            json!({"tool_calls_complete":true}),
        ),
    ] {
        let mut changed = history.clone();
        changed[1][field] = value;
        assert_eq!(
            session.continuation(&access, &request, &changed).unwrap(),
            None,
            "{field}"
        );
    }
    let mut changed = history;
    changed[0]["content"][0]["text"] = json!("edited question");
    assert_eq!(
        session.continuation(&access, &request, &changed).unwrap(),
        None
    );
}

#[test]
fn removing_tool_execution_metadata_or_encrypted_history_still_prevents_reuse() {
    let access = access();
    let request = request("turn-1");
    for extra in [
        json!({"encrypted_content":"opaque-native-output"}),
        json!({"internal_chat_message_metadata_passthrough":{"turn_id":"native","cell_id":"cell"}}),
        json!({"internal_chat_message_metadata_passthrough":{"turn_id":"native","executed_tool_calls":[]}}),
        json!({"internal_chat_message_metadata_passthrough":{"turn_id":"native","tool_calls_complete":false}}),
    ] {
        let mut answer = output();
        answer
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let session = Session::new(
            "t".into(),
            "fixture".into(),
            &access,
            &request,
            &request.input,
            &[answer],
        )
        .unwrap();
        let mut history = request.input.clone();
        history.extend([
            output(),
            json!({"type":"message","role":"user","content":"next"}),
        ]);
        assert_eq!(
            session.continuation(&access, &request, &history).unwrap(),
            None
        );
    }
}

#[test]
fn desktop_reasoning_content_absent_null_and_empty_are_equivalent() {
    let access = access();
    let request = request("turn-1");
    let reasoning =
        json!({"type":"reasoning","id":"rs_fixture","summary":[],"encrypted_content":"opaque"});
    let forms = [None, Some(Value::Null), Some(json!([]))];
    for saved in &forms {
        let mut original = reasoning.clone();
        if let Some(content) = saved {
            original["content"] = content.clone();
        }
        let session = Session::new(
            "t".into(),
            "fixture".into(),
            &access,
            &request,
            &request.input,
            &[original, output()],
        )
        .unwrap();
        for replayed in &forms {
            let mut replay = reasoning.clone();
            if let Some(content) = replayed {
                replay["content"] = content.clone();
            }
            let mut history = request.input.clone();
            history.extend([
                replay,
                output(),
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}),
            ]);
            let expected = (crate::native_cache::enabled() || saved == replayed).then_some(3);
            assert_eq!(
                session.continuation(&access, &request, &history).unwrap(),
                expected,
                "saved={saved:?} replayed={replayed:?}"
            );
            assert_eq!(
                matching_sessions(&access, &request, &history, vec![session.clone()])
                    .unwrap()
                    .contains(&session),
                expected.is_some()
            );
        }
    }
}

#[test]
fn reasoning_replay_cannot_change_or_omit_meaningful_content() {
    let access = access();
    let request = request("turn-1");
    for content in [
        json!([{"type":"reasoning_text","text":"preserve this"}]),
        json!([{"type":"text","text":"preserve this"}]),
    ] {
        let reasoning = json!({"type":"reasoning","id":"rs_fixture","summary":[{"type":"summary_text","text":"summary"}],"content":content,"encrypted_content":"opaque"});
        let session = Session::new(
            "t".into(),
            "fixture".into(),
            &access,
            &request,
            &request.input,
            &[reasoning.clone(), output()],
        )
        .unwrap();
        let mut history = request.input.clone();
        history.extend([
            reasoning,
            output(),
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}),
        ]);
        assert_eq!(
            session.continuation(&access, &request, &history).unwrap(),
            Some(3)
        );
        for (field, value) in [
            ("content", Value::Null),
            ("content", json!([])),
            (
                "content",
                json!([{"type":"reasoning_text","text":"edited"}]),
            ),
            ("summary", json!([])),
            ("encrypted_content", json!("different opaque content")),
            ("encrypted_content", Value::Null),
        ] {
            let mut changed = history.clone();
            changed[1][field] = value;
            assert_eq!(
                session.continuation(&access, &request, &changed).unwrap(),
                None,
                "{field}"
            );
        }
        let mut changed = history;
        changed[1].as_object_mut().unwrap().remove("content");
        assert_eq!(
            session.continuation(&access, &request, &changed).unwrap(),
            None
        );
    }
}

#[test]
fn equivalent_native_settings_preserve_reuse_without_mutating_request() {
    let access = access();
    let base = json!({"model":"m","input":"first"});
    let original = Request::parse(base.clone()).unwrap();
    let session = Session::new(
        "t".into(),
        "fixture".into(),
        &access,
        &original,
        &original.input,
        &[output()],
    )
    .unwrap();
    let mut history = original.input.clone();
    history.extend([
        output(),
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}),
    ]);
    let mut original_params = json!({});
    original.apply_thread(&mut original_params);
    original.apply_turn(&mut original_params);
    for (field, value) in [
        ("reasoning", json!({"effort":null,"summary":null})),
        ("text", json!({"verbosity":null})),
        ("instructions", json!("")),
        ("service_tier", json!("auto")),
        ("parallel_tool_calls", json!(true)),
        ("parallel_tool_calls", json!(false)),
    ] {
        let mut body = base.clone();
        body[field] = value;
        let request = Request::parse(body).unwrap();
        let mut params = json!({});
        request.apply_thread(&mut params);
        request.apply_turn(&mut params);
        assert_eq!(
            params, original_params,
            "native settings must be equivalent: {field}"
        );
        if crate::native_cache::enabled() {
            let context = crate::execution::RequestContext::default();
            assert_eq!(
                super::super::affinity::routing(&context, &original, &original.input),
                super::super::affinity::routing(&context, &request, &request.input),
                "fallback account affinity must also remain stable: {field}"
            );
        }
        let expected = crate::native_cache::enabled().then_some(2);
        assert_eq!(
            session.continuation(&access, &request, &history).unwrap(),
            expected,
            "{field}"
        );
        assert_eq!(
            matching_sessions(&access, &request, &history, vec![session.clone()])
                .unwrap()
                .contains(&session),
            expected.is_some(),
            "{field}"
        );
        let mut after = json!({});
        request.apply_thread(&mut after);
        request.apply_turn(&mut after);
        assert_eq!(
            params, after,
            "fingerprinting must not mutate RPC parameters"
        );
    }
    for (field, value) in [
        ("reasoning", json!({"effort":"low"})),
        ("reasoning", json!({"summary":"auto"})),
        ("text", json!({"verbosity":"low"})),
        ("instructions", json!("different")),
        ("service_tier", json!("default")),
        ("service_tier", json!("priority")),
        ("model", json!("different")),
    ] {
        let mutable =
            crate::native_cache::enabled() && matches!(field, "service_tier" | "reasoning");
        let mut body = base.clone();
        body[field] = value;
        let request = Request::parse(body).unwrap();
        assert_eq!(
            session.continuation(&access, &request, &history).unwrap(),
            mutable.then_some(2),
            "{field}"
        );
    }
}

#[test]
fn parallelism_still_distinguishes_declared_and_inherited_tools() {
    let tools = json!([{"type":"function","name":"echo"}]);
    let catalog = json!({"type":"additional_tools","role":"developer","tools":tools});
    for body in [
        json!({"model":"m","input":"first","tools":tools}),
        json!({"model":"m","input":"first","tools":tools,"tool_choice":"none"}),
        json!({"model":"m","input":[catalog,{"role":"user","content":"first"}]}),
    ] {
        let first = Request::parse(body).unwrap();
        let mut changed = first.clone();
        changed.parallel_tool_calls = Some(false);
        assert_ne!(
            thread_settings(&first).unwrap(),
            thread_settings(&changed).unwrap()
        );
        assert_ne!(
            pending_settings(&first).unwrap(),
            pending_settings(&changed).unwrap()
        );
        assert_ne!(settings(&first).unwrap(), settings(&changed).unwrap());
    }
}

#[test]
fn settings_normalization_preserves_nulls_inside_schemas() {
    for field in ["text", "tools"] {
        let schema = json!({"type":"object","properties":{"value":{"default":null}}});
        let mut body = json!({"model":"m","input":"first"});
        body[field] = if field == "text" {
            json!({"format":{"type":"json_schema","name":"result","schema":schema}})
        } else {
            json!([{"type":"function","name":"echo","parameters":schema}])
        };
        let original = Request::parse(body.clone()).unwrap();
        let property = if field == "text" {
            &mut body["text"]["format"]["schema"]["properties"]["value"]
        } else {
            &mut body["tools"][0]["parameters"]["properties"]["value"]
        };
        property.as_object_mut().unwrap().remove("default");
        let changed = Request::parse(body).unwrap();
        assert_ne!(settings(&original).unwrap(), settings(&changed).unwrap());
    }
}

#[test]
fn replay_defaults_and_plain_text_preserve_the_owned_transcript() {
    let owner = access();
    let enabled = crate::native_cache::enabled();
    let first = Request::parse(json!({"model":"m","input":"first"})).unwrap();
    let compact =
        json!({"role":"assistant","id":"msg_fixture","phase":"final_answer","content":"answer"});
    let plain = json!({"role":"assistant","phase":"final_answer","content":"answer"});
    for identity in [None, Some([7; 32])] {
        let mut request = first.clone();
        request.client_session = identity;
        let session = Session::new(
            "thread".into(),
            "dir".into(),
            &owner,
            &request,
            &request.input,
            &[output()],
        )
        .unwrap();
        let check = |reply: Value, expected: bool| {
            let mut next = Request::parse(json!({"model":"m","input":[
                first.input[0],reply,{"role":"user","content":"next"}]}))
            .unwrap();
            next.client_session = identity;
            let original = next.input.clone();
            let mut matcher = Matcher::new(&owner, &next, &next.input);
            assert_eq!(matcher.accepts(&session).unwrap(), expected);
            assert_eq!(
                session.continuation(&owner, &next, &next.input).unwrap(),
                expected.then_some(2)
            );
            assert_eq!(next.input, original);
            let other = access();
            let mut foreign = Matcher::new(&other, &next, &next.input);
            assert!(!foreign.accepts(&session).unwrap());
            if enabled {
                assert_eq!(foreign.reason(), "no_candidate");
                if !expected {
                    assert_eq!(matcher.reason(), "history_changed");
                }
            }
        };
        check(output(), true);
        check(compact.clone(), enabled);
        check(plain.clone(), enabled && identity.is_some());
        let mut nullable = output();
        nullable["content"][0]["annotations"] = Value::Null;
        nullable["content"][0]["logprobs"] = Value::Null;
        nullable["encrypted_content"] = Value::Null;
        check(nullable, enabled);
        for (key, value) in [
            ("id", json!("msg_different")),
            ("phase", json!("commentary")),
            ("status", json!("in_progress")),
            ("role", json!("developer")),
            ("content", json!("answer ")),
            ("encrypted_content", json!("opaque")),
            ("agent", json!({"name":"new"})),
        ] {
            let mut changed = compact.clone();
            changed[key] = value;
            check(changed, false);
        }
        for key in ["annotations", "logprobs"] {
            let mut changed = output();
            changed["content"][0][key] = json!([{"value":1}]);
            check(changed, false);
        }
    }
}

#[test]
fn missing_message_id_never_matches_opaque_or_checkpointed_history() {
    let owner = access();
    let mut request = Request::parse(json!({"model":"m","input":"first"})).unwrap();
    request.client_session = Some([3; 32]);
    let mut plain = output();
    plain.as_object_mut().unwrap().remove("id");
    for (checkpoint, extra) in [
        (true, None),
        (
            false,
            Some(json!({"type":"reasoning","summary":[],"encrypted_content":"opaque"})),
        ),
    ] {
        let mut history = request.input.clone();
        history.extend(extra);
        let mut session = Session::new(
            "thread".into(),
            "dir".into(),
            &owner,
            &request,
            &history,
            &[output()],
        )
        .unwrap();
        session.native_checkpoint = checkpoint.then_some([1; 32]);
        history.extend([
            plain.clone(),
            json!({"type":"message","role":"user","content":"next"}),
        ]);
        assert_eq!(
            session.continuation(&owner, &request, &history).unwrap(),
            None
        );
    }
}

#[test]
fn identical_catalog_can_be_appended_in_place_but_a_replacement_rebuilds() {
    let owner = access();
    let tools = json!([{"type":"function","name":"lookup","description":"original"}]);
    let first = Request::parse(json!({"model":"m","tools":tools,"input":"first"})).unwrap();
    let session = Session::new(
        "thread".into(),
        "dir".into(),
        &owner,
        &first,
        &first.input,
        &[output()],
    )
    .unwrap();
    for changed in [false, true] {
        let mut catalog = tools.clone();
        if changed {
            catalog[0]["description"] = json!("different");
        }
        let next = Request::parse(
            json!({"model":"m","tools":tools,"input":[first.input[0],output(),
            {"type":"additional_tools","role":"developer","tools":catalog},
            {"role":"user","content":"continue"}]}),
        )
        .unwrap();
        let offset = session.continuation(&owner, &next, &next.input).unwrap();
        assert_eq!(
            offset,
            (!changed && crate::native_cache::enabled()).then_some(2)
        );
        if offset.is_some() {
            assert!(next.isolated_tools());
            assert_eq!(next.native_input(&next.input, offset).len(), 1);
            assert_eq!(next.input[2]["type"], "additional_tools");
            assert_eq!(
                next.native_input(&next.input, offset),
                next.native_input(&next.input, None)[2..]
            );
        }
    }
}

#[test]
fn compact_tool_replay_requires_the_same_call_and_result_identity() {
    let owner = access();
    let tools = json!([{"type":"function","name":"lookup"}]);
    let first = Request::parse(json!({"model":"m","tools":tools,"input":"first"})).unwrap();
    let mut call = json!({"type":"function_call","id":"fc_1","name":"lookup","call_id":"c1",
        "arguments":"{}","status":"completed","encrypted_function_args":"encrypted"});
    let mut session = Session::new(
        "thread".into(),
        "dir".into(),
        &owner,
        &first,
        &first.input,
        &[call.clone()],
    )
    .unwrap();
    session.calls.push(crate::responses::continuation::Call {
        id: "c1".into(),
        rpc_id: "1".into(),
        name: "lookup".into(),
        namespace: None,
        custom: false,
        arguments: [1; 32],
    });
    call.as_object_mut().unwrap().remove("status");
    let check = |item: Value, id: &str, expected: bool| {
        let next = Request::parse(
            json!({"model":"m","tools":tools,"input":[first.input[0],item,
            {"type":"function_call_output","call_id":id,"output":"result"}]}),
        )
        .unwrap();
        assert_eq!(
            session.continuation(&owner, &next, &next.input).unwrap(),
            expected.then_some(2)
        );
    };
    check(call.clone(), "c1", crate::native_cache::enabled());
    check(call.clone(), "other", false);
    for key in [
        "id",
        "call_id",
        "arguments",
        "encrypted_function_args",
        "name",
    ] {
        let mut changed = call.clone();
        changed[key] = json!("different");
        check(changed, "c1", false);
    }
}

#[test]
fn desktop_projection_counts_registration_once_and_keeps_the_original_ledger() {
    let owner = access();
    let input = json!([
        {"type":"additional_tools","role":"developer","tools":[
            {"type":"namespace","name":"functions","description":"","tools":[{"type":"function","name":"video_view"}]}
        ]},
        {"role":"user","content":"first"}
    ]);
    let first = Request::parse(json!({"model":"m","input":input})).unwrap();
    assert!(first.isolated_tools());
    let initial = ReservationPlan::new(&owner, &first, &first.input)
        .bytes(None, None)
        .unwrap();
    assert_eq!(
        initial,
        crate::media::json_size(&first.dynamic_tools()).unwrap()
            + crate::media::json_size(&first.input[1]).unwrap()
    );
    let session = Session::new(
        "native".into(),
        "fixture".into(),
        &owner,
        &first,
        &first.input,
        &[output()],
    )
    .unwrap();
    let mut history = first.input.clone();
    history.extend([output(), json!({"role":"user","content":"next"})]);
    let next = Request::parse(json!({"model":"m","input":history})).unwrap();
    if crate::native_cache::enabled() {
        assert_eq!(
            session.continuation(&owner, &next, &next.input).unwrap(),
            Some(3)
        );
        assert_eq!(
            ReservationPlan::new(&owner, &next, &next.input)
                .bytes(None, Some(&session))
                .unwrap(),
            crate::media::json_size(&next.input[3]).unwrap()
        );
    }
    let other_key = ClientAccess {
        key_id: Uuid::new_v4(),
        ..owner.clone()
    };
    assert!(
        session
            .continuation(&other_key, &next, &next.input)
            .unwrap()
            .is_none()
    );
    history.insert(3, first.input[0].clone());
    history[3]["id"] = json!("repeated-catalog");
    let repeated = Request::parse(json!({"model":"m","input":history})).unwrap();
    assert!(repeated.isolated_tools());
    assert_eq!(repeated.input[3]["id"], "repeated-catalog");
    assert_eq!(repeated.native_input(&repeated.input, Some(3)).len(), 1);
    assert_eq!(
        session
            .continuation(&owner, &repeated, &repeated.input)
            .unwrap(),
        crate::native_cache::enabled().then_some(3)
    );
    assert!(
        session
            .continuation(&other_key, &repeated, &repeated.input)
            .unwrap()
            .is_none()
    );
    // A different earlier definition cannot be skipped even when the final
    // merged catalog is byte-for-byte identical to the original one.
    history[0]["tools"][0]["description"] = json!("older description");
    let updated = Request::parse(json!({"model":"m","input":history})).unwrap();
    assert_eq!(updated.tools, first.tools);
    assert!(!updated.isolated_tools());
    assert_ne!(
        thread_settings(&first).unwrap(),
        thread_settings(&updated).unwrap()
    );
    assert!(
        session
            .continuation(&owner, &updated, &updated.input)
            .unwrap()
            .is_none()
    );
}

const FORK_PARENT: &str = "01900000-0100-7000-8000-000000000001";
const FORK_LEFT: &str = "01900000-0102-7000-8000-000000000003";
const FORK_RIGHT: &str = "01900000-0102-7000-8000-000000000004";

fn stripped_fork(key: &str, tools: Value) -> Request {
    let turn = json!({"forked_from_thread_id":FORK_PARENT, "forked_from_ordinal_exclusive":28,
        "context_window_id":"01900000-0101-7000-8000-000000000002"});
    let mut request = Request::parse(json!({"model":"m","input":"first","tools":tools,
        "prompt_cache_key":key, "client_metadata":{"x-codex-turn-metadata":turn.to_string()}}))
    .unwrap();
    crate::responses::affinity::apply(&mut request, Default::default());
    request
}

#[test]
fn scoped_fork_requires_same_key_branch_and_exact_identifiable_output() {
    if !crate::native_cache::enabled() {
        return;
    }
    let owner = access();
    let first = stripped_fork(FORK_LEFT, json!([]));
    let sibling = stripped_fork(FORK_RIGHT, json!([]));
    let inherited = stripped_fork(FORK_PARENT, json!([]));
    assert!(first.scoped_fork && sibling.scoped_fork && !inherited.reuse_allowed);
    let session = |reply| {
        Session::new(
            "native".into(),
            "fixture".into(),
            &owner,
            &first,
            &first.input,
            &[reply],
        )
        .unwrap()
    };
    let saved = session(output());
    let mut history = first.input.clone();
    history.extend([
        output(),
        json!({"type":"message","role":"user","content":"next"}),
    ]);
    assert_eq!(
        saved.continuation(&owner, &first, &history).unwrap(),
        Some(2)
    );
    for branch in [&sibling, &inherited] {
        assert!(
            matching_sessions(&owner, branch, &history, vec![saved.clone()])
                .unwrap()
                .is_empty()
        );
    }
    assert!(
        saved
            .continuation(&access(), &first, &history)
            .unwrap()
            .is_none()
    );
    history[1]["id"] = json!("msg_other_branch");
    assert!(
        saved
            .continuation(&owner, &first, &history)
            .unwrap()
            .is_none()
    );
    history[1].as_object_mut().unwrap().remove("id");
    assert!(
        saved
            .continuation(&owner, &first, &history)
            .unwrap()
            .is_none()
    );
    let unmarked = session(history[1].clone());
    assert!(
        unmarked
            .continuation(&owner, &first, &history)
            .unwrap()
            .is_none()
    );
    history[1] = output();
    history[0] = json!({"type":"message","role":"user","content":"changed"});
    assert!(
        saved
            .continuation(&owner, &first, &history)
            .unwrap()
            .is_none()
    );
}

#[test]
fn scoped_fork_tool_callback_is_exclusive_even_with_identical_history() {
    if !crate::native_cache::enabled() {
        return;
    }
    let owner = access();
    let tools = json!([{"type":"function","name":"lookup"}]);
    let first = stripped_fork(FORK_LEFT, tools.clone());
    let sibling = stripped_fork(FORK_RIGHT, tools);
    let call = json!({"type":"function_call","name":"lookup","call_id":"c1","arguments":"{}"});
    let mut session = Session::new(
        "native".into(),
        "fixture".into(),
        &owner,
        &first,
        &first.input,
        std::slice::from_ref(&call),
    )
    .unwrap();
    session.calls.push(crate::responses::continuation::Call {
        id: "c1".into(),
        rpc_id: "1".into(),
        name: "lookup".into(),
        namespace: None,
        custom: false,
        arguments: [1; 32],
    });
    let mut history = first.input.clone();
    history.extend([
        call,
        json!({"type":"function_call_output","call_id":"c1","output":"ok"}),
    ]);
    let matches = |branch: &Request, history: &[Value]| {
        session.continuation(&owner, branch, history).unwrap()
    };
    assert_eq!(matches(&first, &history), Some(2));
    assert_eq!(matches(&sibling, &history), None);
    history[2]["call_id"] = json!("c2");
    assert_eq!(matches(&first, &history), None);
}
