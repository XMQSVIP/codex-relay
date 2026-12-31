//! These are synthetic client inputs, never saved accounts or real conversation logs.
use super::*;
use serde_json::json;

pub(super) fn desktop(kind: &str, stream: bool) -> Value {
    // Optional locally generated desktop-backend fixtures exercise the same router
    // as the deterministic test. The mock account is limited to test-model.
    let mut body: Value = if let Some(dir) = std::env::var_os("BRIDGE_TEST_DESKTOP_FIXTURES") {
        let path = std::path::PathBuf::from(dir).join(format!("{kind}.json"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    } else {
        json!({"input":[
            {"type":"additional_tools","role":"developer","id":"wire-canary-9475-id","tools":[
                {"type":"namespace","name":"functions","description":"Caller tools", "tools":[
                    {"type":"custom","name":"exec","description":"Run in client","format":{"type":"text"}},
                    {"type":"function","name":"wait","parameters":{"type":"object","properties":{"device_id":{"type":"string"}}}}
                ]}
            ]},
            {"type":"message","role":"developer","id":"wire-canary-9475-id","content":"keep caller instructions"},
            {"type":"message","role":"user","id":"wire-canary-9475-id","content":[{"type":"input_text","text":"test-input-24688","annotations":[{"device_id":"wire-canary-9475-annotation"}]}],
              "agent":{"session_id":"wire-canary-9475-agent"},"internal_chat_message_metadata_passthrough":{"user":"wire-canary-9475-tag"}}
        ],"client_metadata":{"x-codex-installation-id":"wire-canary-9475-install","x-codex-window-id":"wire-canary-9475-window","session_id":"wire-canary-9475-session","x-codex-turn-metadata":"{\"thread_id\":\"wire-canary-9475-thread\"}"},
        "metadata":{"client":"wire-canary-9475-metadata"},"prompt_cache_key":"wire-canary-9475-cache","tool_choice":"auto","parallel_tool_calls":false})
    };
    body["model"] = json!("test-model");
    body["stream"] = json!(stream);
    if kind == "ws" {
        body["type"] = json!("response.create");
    }
    body
}

pub(super) fn assert_desktop_wire(body: &Value) {
    let text = body.to_string();
    assert!(text.contains("test-input-24688"));
    assert!(!text.contains("wire-canary-9475-"));
    assert_eq!(
        body["prompt_cache_key"],
        body["client_metadata"]["session_id"]
    );
    for key in ["metadata", "session_id", "thread_id"] {
        assert!(body.get(key).is_none());
    }
    assert!(
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["type"] != "additional_tools" && i.get("id").is_none())
    );
    let tools = body["tools"].as_array().unwrap();
    let groups = tools
        .iter()
        .filter(|t| t["name"] == "functions")
        .collect::<Vec<_>>();
    assert_eq!(groups.len(), 1);
    let members = groups[0]["tools"].as_array().unwrap();
    assert!(
        members
            .iter()
            .any(|t| t["type"] == "custom" && t["name"] == "exec")
    );
    assert!(
        members
            .iter()
            .any(|t| t["type"] == "function" && t["name"] == "wait")
    );
    if let Some(dir) = std::env::var_os("BRIDGE_TEST_DESKTOP_FIXTURES") {
        assert_eq!(
            body["reasoning"],
            json!({"effort":"low","context":"all_turns"})
        );
        assert_eq!(body["text"], json!({"verbosity":"low"}));
        for file in ["http.json", "ws.json"] {
            let source: Value = serde_json::from_slice(
                &std::fs::read(std::path::Path::new(&dir).join(file)).unwrap(),
            )
            .unwrap();
            let ids = [
                "session_id",
                "thread_id",
                "turn_id",
                "root_turn_id",
                "x-codex-window-id",
                "x-codex-installation-id",
            ]
            .into_iter()
            .filter_map(|field| source["client_metadata"][field].as_str())
            .chain(
                source["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|i| i["id"].as_str()),
            );
            for id in ids {
                assert!(!text.contains(id), "client identifier reached the wire");
            }
        }

        assert_eq!(tools.len(), 3);
        assert_eq!(
            tools
                .iter()
                .map(|g| g["tools"].as_array().unwrap().len())
                .sum::<usize>(),
            11
        );
    } else {
        assert!(text.contains("keep caller instructions"));
        assert!(text.contains("device_id")); // business schema property, not a device ID
    }
}

#[test]
fn catalog_updates_respect_selectors_and_do_not_reintroduce_history_tools() {
    let mut raw = json!({"model":"test-model", "input":[
        {"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"group","description":"Tools","tools":[
            {"type":"function","name":"selected","description":"old"}, {"type":"function","name":"hidden"}]}]},
        {"role":"user", "content":"hello"},
        {"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"group","description":"Tools","tools":[
            {"type":"function","name":"selected","description":"new"}]}]},
        {"type":"function_call","namespace":"group","name":"selected","call_id":"call_keep","id":"wire-canary-9475-call","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_keep","id":"wire-canary-9475-output","output":[{"type":"input_text","text":"result"}]},
        {"type":"reasoning","id":"wire-canary-9475-reasoning","summary":[{"type":"summary_text","text":"summary","session_id":"wire-canary-9475-session"}],"encrypted_content":"opaque"}
    ]});
    for choice in [
        json!({"type":"function","namespace":"group","name":"selected","client_metadata":{"window_id":"wire-canary-9475-selector"}}),
        json!("none"),
        json!("auto"),
    ] {
        raw["tool_choice"] = choice.clone();
        let req = Request::parse(raw.clone()).unwrap();
        let resolved = req.with_history(&req.input).unwrap();
        let options = protocol::Options::new(&resolved);
        let turn = identity::Turn::fresh(Uuid::new_v4());
        let provider = protocol::provider("http://127.0.0.1".into(), Default::default());
        let encoded = options.frame(&provider, &req.input, None, &turn).unwrap();
        assert!(encoded.starts_with(
            r#"{"type":"response.create","model":"test-model","stream":true,"input":"#
        ));
        let frame: Value = serde_json::from_str(&encoded).unwrap();
        assert!(!encoded.contains("wire-canary-9475-"));
        assert_eq!(frame["input"][1]["call_id"], "call_keep");
        assert_eq!(frame["input"][2]["output"][0]["text"], "result");
        assert_eq!(frame["input"][3]["encrypted_content"], "opaque");
        assert_eq!(frame["input"][3]["summary"][0]["text"], "summary");
        assert_eq!(req.input.len(), 6);
        if choice == "none" {
            assert_eq!(frame["tools"], json!([]));
        } else {
            let members = frame["tools"][0]["tools"].as_array().unwrap();
            assert_eq!(members.len(), if choice == "auto" { 2 } else { 1 });
            assert_eq!(members[0]["description"], "new");
        }
        let delta: Value = serde_json::from_str(
            &options
                .frame(&provider, &req.input[4..], Some("upstream"), &turn)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(delta["input"][0]["call_id"], "call_keep");
        assert_eq!(delta["previous_response_id"], "upstream");
    }
}

#[test]
fn unsupported_or_empty_catalog_requests_are_not_silently_stripped() {
    for kind in ["mcp", "tool_search", "file_search"] {
        let tool = json!({"type":kind});
        assert!(!wire::client_catalog(std::slice::from_ref(&tool)));
        assert!(!wire::supported(
            &json!({"type":"additional_tools","role":"developer","tools":[tool]})
        ));
    }
    assert!(!wire::has_input(&[json!({"type":"additional_tools"})]));
    assert!(!wire::supported(
        &json!({"type":"message","role":"user","content":[{"type":"input_image"}]})
    ));
    assert!(!wire::supported(
        &json!({"type":"function_call","execution":"server"})
    ));
}

#[test]
fn both_transports_preserve_explicit_controls_without_fabricating_defaults() {
    let schema = json!({"type":"json_schema","name":"answer","schema":{"type":"object","properties":{"id":{"type":"string"}}},"strict":false});
    for (context, expected) in [("all_turns", "high"), ("current_turn", "low")] {
        let request = Request::parse(json!({
            "model":"test-model", "input":[
                {"role":"user","content":"hello"},
                {"type":"configuration_update","reasoning":{"effort":"medium"}},
                {"type":"configuration_update","reasoning":{"effort":"high"}},
                {"role":"user","content":"again"}
            ],
            "instructions":"keep this", "reasoning":{"context":context, "effort":"low", "summary":"concise"},
            "text":{"format":schema, "verbosity":"low"}, "client_metadata":{"originator":"caller-app", "x-codex-turn-state":"caller-state"}
        })).unwrap();
        let resolved = request.with_history(&request.input).unwrap();
        let turn = identity::Turn::fresh(Uuid::new_v4());
        let options = protocol::Options::new(&resolved);
        let provider = protocol::provider("http://127.0.0.1".into(), Default::default());
        let post = options.post(&provider, &request.input, &turn).unwrap();
        assert!(post.timeout.is_none());
        let Some(RequestBody::EncodedJson(encoded)) = post.body else {
            panic!("expected encoded JSON")
        };
        let body: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
        assert!(
            encoded
                .as_bytes()
                .starts_with(br#"{"model":"test-model","stream":true,"input":"#)
        );
        let mut ws: Value = serde_json::from_str(
            &options
                .frame(&provider, &request.input, None, &turn)
                .unwrap(),
        )
        .unwrap();
        ws.as_object_mut().unwrap().remove("type");
        assert_eq!(ws, body);
        assert_eq!(body["reasoning"]["effort"], expected);
        assert_eq!(body["reasoning"]["summary"], "concise");
        assert_eq!(
            body["reasoning"]["context"].as_str(),
            (context == "all_turns").then_some(context)
        );
        assert_eq!(body["text"]["format"], schema);
        assert_eq!(body["text"]["verbosity"], "low");
        assert_eq!(body["instructions"], "keep this");
        assert!(body["client_metadata"].get("originator").is_none());
        assert!(body["client_metadata"].get(identity::TURN_STATE).is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(request.input.len(), 4);
        assert!(!wire::has_input(&request.input[1..3]));
    }
}

#[test]
fn numeric_efforts_use_the_sdk_wire_type_for_both_transports_and_compaction() {
    for (effort, expected) in [
        (json!(2048), 2048u64),
        (json!("2048"), 2048),
        (json!(u64::MAX), u64::MAX),
    ] {
        let request=Request::parse(json!({"model":"test-model","input":[
            {"role":"user","content":"test"}, {"type":"configuration_update","reasoning":{"effort":effort}}
        ],"reasoning":{"effort":"low","context":"all_turns","summary":"concise"}})).unwrap();
        let resolved = request.with_history(&request.input).unwrap();
        let turn = identity::Turn::fresh(Uuid::new_v4());
        let options = protocol::Options::new(&resolved);
        let api = protocol::provider("http://127.0.0.1".into(), Default::default());
        let post = options.post(&api, &request.input, &turn).unwrap();
        let Some(RequestBody::EncodedJson(encoded)) = post.body else {
            panic!("expected encoded JSON")
        };
        let http: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
        let ws: Value =
            serde_json::from_str(&options.frame(&api, &request.input, None, &turn).unwrap())
                .unwrap();
        let mut compact = json!({});
        assert!(standalone::project_compaction(&resolved, &request.input, &mut compact).is_some());
        let sdk = serde_json::to_value(crate::profiles::responses_wire::reasoning_controls(
            &resolved.reasoning,
        ))
        .unwrap();
        for wire in [&http, &ws, &compact] {
            assert_eq!(wire["reasoning"]["effort"], expected);
            assert_eq!(wire["reasoning"]["effort"], sdk["effort"]);
            assert_eq!(wire["reasoning"]["summary"], "concise");
        }
        assert_eq!(http["input"].as_array().unwrap().len(), 1);
        assert_eq!(ws["input"], http["input"]);
    }
}

#[test]
fn agent_messages_round_trip_with_the_pinned_protocol_across_transports() {
    use codex_protocol::models::ResponseItem;
    let agent = json!({
        "type":"agent_message", "author":"worker", "recipient":"parent",
        "content":[{"type":"input_text","text":"ready"},
                   {"type":"encrypted_content","encrypted_content":"opaque-data"}]
    });
    let mut source = agent.clone();
    source["id"] = json!("private-id");
    source["agent"] = json!({"session_id":"private-worker"});
    source["internal_chat_message_metadata_passthrough"] = json!({"turn_id":"private-turn"});
    source["content"][0]["device_id"] = json!("private-device");
    let req = Request::parse(json!({"model":"test-model", "input":[source]})).unwrap();
    assert!(supported_input(&req, &req.input));
    assert!(plan::validate(&req, &req.input).is_err());
    let provider = protocol::provider("http://127.0.0.1".into(), Default::default());
    let turn = identity::Turn::fresh(Uuid::new_v4());
    let options = protocol::Options::new(&req);
    let Some(RequestBody::EncodedJson(encoded)) =
        options.post(&provider, &req.input, &turn).unwrap().body
    else {
        panic!("expected encoded JSON");
    };
    let post: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    let frame: Value = serde_json::from_str(
        &options
            .frame(&provider, &req.input, Some("prior"), &turn)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(frame["previous_response_id"], "prior");
    let mut compact = json!({});
    let layout = standalone::project_compaction(&req, &req.input, &mut compact).unwrap();
    let compact = serde_json::to_value(wire::CompactBody {
        layout,
        options: &compact,
        input: &[std::borrow::Cow::Borrowed(&req.input[0])],
    })
    .unwrap();
    for body in [post, frame, compact] {
        assert_eq!(body["input"][0], agent);
        let typed: ResponseItem = serde_json::from_value(body["input"][0].clone()).unwrap();
        assert!(matches!(typed, ResponseItem::AgentMessage { .. }));
        assert_eq!(serde_json::to_value(typed).unwrap(), agent);
    }
    assert_eq!(req.input[0], source);
    let mut invalid = agent.clone();
    invalid["content"][0]["type"] = json!("input_image");
    assert!(!wire::supported(&invalid));
}

#[test]
fn client_actions_filter_nested_metadata_only_in_outgoing_copies() {
    let shell = json!({"type":"shell","environment":{"type":"local","deviceId":"private-host"},
        "client_metadata":{"session_id":"private-session"}});
    let schema = json!({"type":"object", "properties":{"user_id":{"type":"string"},"metadata":{"type":"object"}}});
    let input = json!([
        {"type":"web_search_call","status":"completed","action":{"type":"search","query":"keep", "user_id":"private-id"}},
        {"type":"local_shell_call","call_id":"l","status":"completed","action":{"type":"exec","command":["echo"],"user":"build","env":{"email":"application-data"},"device_id":"private-device"}},
        {"type":"local_shell_call_output","call_id":"l","output":"ok"},
        {"type":"shell_call","call_id":"s","action":{"commands":["test"],"metadata":"private-action"}},
        {"type":"shell_call_output","call_id":"s","output":[{"stdout":"result","stderr":"","outcome":{"type":"exit","exit_code":0,"session_id":"private-exit"}}]},
        {"type":"tool_search_call","call_id":"t","execution":"client","arguments":{"user_id":"query"}},
        {"type":"tool_search_output","call_id":"t","execution":"client","tools":[shell]},
        {"role":"user","content":"continue"}
    ]);
    let req = Request::parse(json!({"model":"test-model", "input":input,
        "tools":[{"type":"function","name":"check","parameters":schema}]}))
    .unwrap();
    assert!(supported_input(&req, &req.input));
    let provider = protocol::provider("http://127.0.0.1".into(), Default::default());
    let turn = identity::Turn::fresh(Uuid::new_v4());
    let options = protocol::Options::new(&req);
    let original = serde_json::to_value(&options).unwrap();
    assert!(original.to_string().contains("private-host"));
    let Some(RequestBody::EncodedJson(encoded)) =
        options.post(&provider, &req.input, &turn).unwrap().body
    else {
        panic!("expected encoded JSON");
    };
    let post: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    let frame: Value =
        serde_json::from_str(&options.frame(&provider, &req.input, None, &turn).unwrap()).unwrap();
    for body in [post, frame] {
        assert!(!body.to_string().contains("private-"));
        let tools = body["tools"].as_array().unwrap();
        let shell = tools.iter().find(|t| t["type"] == "shell").unwrap();
        assert_eq!(shell["environment"], json!({"type":"local"}));
        assert_eq!(
            tools.iter().find(|t| t["name"] == "check").unwrap()["parameters"],
            schema
        );
        let items = &body["input"];
        assert_eq!(items[0]["action"]["query"], "keep");
        assert_eq!(items[1]["action"]["user"], "build");
        assert_eq!(items[1]["action"]["env"], input[1]["action"]["env"]);
        assert_eq!(
            items[4]["output"][0]["outcome"],
            json!({"type":"exit","exit_code":0})
        );
        assert_eq!(items[5]["arguments"], input[5]["arguments"]);
        assert_eq!(items[6]["tools"][0], *shell);
    }
    assert_eq!(serde_json::to_value(&options).unwrap(), original);
    assert_eq!(req.input[6]["tools"][0], shell);
}

#[test]
fn lite_preserves_batches_effort_updates_and_opaque_history_across_transports() {
    use std::borrow::Cow;
    let raw = json!({"model":tests_steer::LITE, "reasoning":{"context":"all_turns","effort":"low"},
    "include":["output.encrypted_content","other"],
    "tools":[{"type":"function","name":"initial","parameters":{"type":"object","properties":{"device_id":{"type":"string"}}}}],
    "input":[
        {"role":"user","content":"first"},
        {"type":"additional_tools","role":"developer","id":"private-batch","agent":{"id":"private-session"},"tools":[
            {"type":"namespace","name":"group","description":"client", "tools":[{"type":"function","name":"lookup","defer_loading":true}]}]},
        {"type":"configuration_update","reasoning":{"effort":"medium"}},
        {"type":"configuration_update","reasoning":{"effort":"high"}},
        {"type":"function_call","name":"lookup","namespace":"group","arguments":"{}","call_id":"c1","id":"private-id","encrypted_content":"call-opaque","encrypted_function_args":["arg1","arg2"]},
        {"type":"function_call_output","call_id":"c1","output":"one"},
        {"role":"assistant","content":"reply","encrypted_content":"message-opaque","agent":{"id":"private-agent"}},
        {"role":"user","content":"second"},
        {"type":"configuration_update","reasoning":{"effort":"medium"}},
        {"type":"tool_search_call","call_id":"s1","execution":"client","arguments":{},"encrypted_content":"search-opaque"},
        {"type":"tool_search_output","call_id":"s1","execution":"client","tools":[{"type":"custom","name":"late","format":{"type":"text"}}]},
        {"type":"custom_tool_call","call_id":"c2","name":"late","input":"text","encrypted_content":"custom-opaque"},
        {"type":"custom_tool_call_output","call_id":"c2","output":"two"}
    ]});
    let req = Request::parse(raw).unwrap();
    let resolved = req.with_history(&req.input).unwrap();
    assert!(supported_input(&resolved, &req.input));
    assert!(req.input.iter().all(valid_encryption));
    let opts = protocol::Options::for_history(&resolved, &req.input);
    let api = protocol::provider("http://127.0.0.1".into(), Default::default());
    let turn = identity::Turn::fresh(Uuid::new_v4());
    let Some(RequestBody::EncodedJson(encoded)) = opts.post(&api, &req.input, &turn).unwrap().body
    else {
        panic!("missing JSON")
    };
    let http: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    let frame = |items, previous| {
        serde_json::from_str::<Value>(&opts.frame(&api, items, previous, &turn).unwrap()).unwrap()
    };
    let mut ws = frame(&req.input, None);
    ws.as_object_mut().unwrap().remove("type");
    assert_eq!(http, ws);
    assert!(http.get("tools").is_none());
    assert_eq!(
        http["include"],
        json!(["reasoning.encrypted_content", "output.encrypted_content"])
    );
    assert_eq!(http["parallel_tool_calls"], false);
    assert_eq!(
        http["reasoning"],
        json!({"effort":"low","context":"all_turns"})
    );
    assert_eq!(resolved.reasoning["effort"], "medium");
    assert!(!http.to_string().contains("private-"));
    let items = http["input"].as_array().unwrap();
    assert_eq!(items.len(), 13);
    assert_eq!(
        items[0]["tools"][0]["parameters"]["properties"]["device_id"]["type"],
        "string"
    );
    assert_eq!(items[2]["tools"][0]["tools"][0]["defer_loading"], true);
    assert_eq!(items[3]["reasoning"]["effort"], "high");
    assert_eq!(items[4]["encrypted_function_args"], json!(["arg1", "arg2"]));
    assert_eq!(items[4]["encrypted_content"], "call-opaque");
    assert_eq!(items[6]["encrypted_content"], "message-opaque");
    assert_eq!(items[8]["reasoning"]["effort"], "medium");
    assert_eq!(items[9]["encrypted_content"], "search-opaque");
    assert_eq!(items[10]["tools"][0]["name"], "late");
    assert_eq!(items[11]["encrypted_content"], "custom-opaque");
    for i in [0, 2, 3, 4, 6, 8, 11] {
        let _: codex_protocol::models::ResponseItem =
            serde_json::from_value(items[i].clone()).unwrap();
    }
    let delta = frame(&req.input[7..], Some("prev"));
    assert_eq!(delta["input"].as_array().unwrap(), &items[7..]);
    let mut options = json!({});
    let layout = standalone::project_compaction(&resolved, &req.input, &mut options).unwrap();
    assert!(layout.inline());
    options.as_object_mut().unwrap().remove("tools");
    let input: Vec<_> = req.input.iter().map(Cow::Borrowed).collect();
    let compact = serde_json::to_value(wire::CompactBody {
        layout,
        options: &options,
        input: &input,
    })
    .unwrap();
    for key in [
        "input",
        "tools",
        "reasoning",
        "include",
        "parallel_tool_calls",
    ] {
        assert_eq!(http.get(key), compact.get(key), "{key}");
    }
}

#[test]
fn lite_preserves_explicit_controls_and_no_repeated_catalog_or_unauthorized_updates() {
    let tools = json!([{"type":"function","name":"lookup"}]);
    for (model, choice, updates) in [
        (tests_steer::LITE, "auto", true),
        ("gpt-5.6-sol", "auto", false),
        (tests_steer::LITE, "none", true),
    ] {
        let req=Request::parse(json!({"model":model,"tools":tools,"tool_choice":choice,"parallel_tool_calls":true,
            "reasoning":{"context":"all_turns","effort":"low"},"input":[
            {"type":"additional_tools","role":"developer","tools":tools},
            {"role":"user","content":"go"},{"type":"configuration_update","reasoning":{"effort":"high"}}]})).unwrap();
        let resolved = req.with_history(&req.input).unwrap();
        let options = protocol::Options::for_history(&resolved, &req.input);
        let api = protocol::provider("http://127.0.0.1".into(), Default::default());
        let frame: Value = serde_json::from_str(
            &options
                .frame(
                    &api,
                    &req.input,
                    None,
                    &identity::Turn::fresh(Uuid::new_v4()),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(frame["parallel_tool_calls"], true);
        assert_eq!(
            frame["reasoning"]["effort"],
            if updates { "low" } else { "high" }
        );
        let items = frame["input"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .filter(|i| i["type"] == "additional_tools")
                .count(),
            usize::from(choice == "auto")
        );
        assert_eq!(
            items.iter().any(|i| i["type"] == "configuration_update"),
            updates
        );
        assert_eq!(frame.to_string().contains("lookup"), choice == "auto");
    }
    for args in [json!("raw"), json!(["a", null]), json!([{"x":1}])] {
        assert!(!valid_encryption(
            &json!({"type":"function_call","encrypted_function_args":args})
        ));
    }
    assert!(!valid_encryption(
        &json!({"type":"message","encrypted_content":{"secret":"invalid"}})
    ));
}

#[test]
fn lite_default_context_does_not_override_explicit_controls_or_activate_deferred_tools() {
    for context in [None, Some("current_turn")] {
        let req = Request::parse(json!({"model":tests_steer::LITE,
            "reasoning":{"effort":"high","context":context},
            "tools":[{"type":"namespace","name":"n","description":"tools","tools":[{"type":"function","name":"deferred","defer_loading":true}]}],
            "input":[{"role":"user","content":"go"},
                {"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"extra"}]},
                {"type":"configuration_update","reasoning":{"effort":"low"}}]})).unwrap();
        let options = protocol::Options::for_history(&req, &req.input);
        assert!(!options.layout.inline());
        assert!(!options.layout.updates);
        let settings = serde_json::to_value(options).unwrap();
        assert_eq!(
            settings["reasoning"]["context"].as_str(),
            context.is_none().then_some("all_turns")
        );
        assert_eq!(settings["reasoning"]["effort"], "high");
        assert_eq!(settings["tools"][0]["tools"][0]["defer_loading"], true);
        assert_eq!(settings["include"], json!(["reasoning.encrypted_content"]));
    }
}
