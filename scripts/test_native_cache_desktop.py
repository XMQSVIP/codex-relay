"""Installed Codex client -> relay -> installed app-server -> synthetic localhost model.

Called by test_account_concurrency.py --desktop-cache-only. All homes, keys,
messages and upstreams are isolated fixtures; no real model is contacted.
"""
import base64
import json
import wave
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading
import time
import urllib.error
import urllib.request

from probe_native_output_limit import INSTALL, Native
from native_cache_audit_cases import CODE_MODE_CASES, FALLBACK_CASES, TOOL_CASES
import native_request_parity


def audio_fixture(recording):
    with wave.open(str(recording), "wb") as wav:
        wav.setparams((1, 2, 16000, 0, "NONE", "NONE"))
        wav.writeframes(b"\0\0" * 8000)
    return "data:audio/wav;base64," + base64.b64encode(recording.read_bytes()).decode()


def check_mapped_media(work, group, key, request, model_wire):
    source, target = "gpt-6.3-astra", "gpt-6.1-sol"
    restricted = request("/api/api-keys", {"name": "only-source", "groupIds": [group], "models": [source]})["secret"]

    def catalog(token):
        return {m["id"]: m.get("input_modalities", []) for m in request("/v1/models", key=token)["data"]}

    def mappings(rules):
        request("/api/settings/model-mappings", {"revision": request("/api/operations")["revision"], "modelMappings": rules})

    def send(token, content):
        return request("/v1/responses", {"model": source, "input": content}, token)

    assert "audio" in catalog(restricted)[source]
    assert "audio" not in catalog(key)[target]
    audio = audio_fixture(work / "mapped.wav")
    prompt = [{"role": "user", "content": [{"type": "input_text", "text": "concurrency-desktop"},
                                            {"type": "input_audio", "audio_url": audio}]}]
    mappings([{"source": source, "target": target}])
    mapped = catalog(key)
    assert mapped[source] == mapped[target] and "audio" not in mapped[source]
    assert source not in catalog(restricted)
    for token, content, status, code in [(restricted, "concurrency-desktop", 403, "MODEL_NOT_ALLOWED"),
                                         (key, prompt, 400, "INVALID_INPUT")]:
        try:
            send(token, content)
        except urllib.error.HTTPError as error:
            assert error.code == status and json.load(error)["error"]["code"] == code
        else:
            raise AssertionError("forbidden or unsupported mapped request succeeded")
        assert not model_wire, "rejected requests must not reach the model"
    assert send(key, "concurrency-desktop")["status"] == "completed"
    mappings([])
    assert send(restricted, prompt)["status"] == "completed"
    assert [entry["body"]["model"] for entry in model_wire] == [target, source]
    assert audio in json.dumps(model_wire[1]["body"]["input"])
    return {"mapped_modalities": mapped[source], "unauthorized_blocked": True, "unsupported_audio_blocked": True,
            "unmapped_audio_preserved": True}


def strip_fork_identity(body, headers):
    # Simulate codex-proxy-rs cross-account cleanup on an actual client request.
    metadata = body["client_metadata"]
    field = "x-codex-turn-metadata"
    turn = json.loads(metadata[field])
    if "forked_from_thread_id" not in turn:
        return
    assert turn["thread_id"] == metadata["thread_id"] == body["prompt_cache_key"]
    assert turn["session_id"] == metadata["session_id"]
    for obj in (body, metadata, turn):
        for name in ("thread_id", "session_id", "window_id", "codexWindowId", "x-codex-window-id"):
            obj.pop(name, None)
    metadata[field] = json.dumps(turn)
    for name in list(headers):
        if name.lower().replace("_", "-") in ("thread-id", "session-id", "x-codex-window-id"):
            del headers[name]
        elif name.lower() == field:
            headers[name] = metadata[field]


def check_scoped_forks(native, parent, work, ingress, model_wire):
    from probe_native_context_management import finish_turn

    def send(thread, text):
        result = native.call("turn/start", {"threadId": thread, "effort": "xhigh", "input": [
            {"type": "text", "text": "concurrency-desktop " + text, "text_elements": []}]})
        assert "result" in result, result
        finish_turn(native, thread)

    send(parent, "shared")
    children = []
    for _ in range(2):
        fork = native.call("thread/fork", {"threadId": parent, "excludeTurns": True, "ephemeral": False})
        children.append(fork["result"]["thread"]["id"])
    for suffix in ("first", "next"):
        for index, child in enumerate(children):
            send(child, f"sibling-{index}-{suffix}")
    events = [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
              if '"event":"request_preflight"' in line]
    reused = [event["reusedNativeThread"] for event in events]
    assert len(ingress) == len(model_wire) == len(events) == 5
    assert all(event.get("nativeIdentitySource") == "scoped_fork" for event in events[1:]), [
        event.get("nativeIdentityIssue") for event in events]
    assert reused == [False, False, False, True, True], reused
    keys = [entry["body"]["prompt_cache_key"] for entry in model_wire]
    assert len(set(keys[:3])) == 3 and keys[1:3] == keys[3:]
    assert set(keys).isdisjoint(entry["body"]["prompt_cache_key"] for entry in ingress)
    for i, entry in enumerate(model_wire[3:]):
        prefix = model_wire[i + 1]["body"]["input"]
        assert entry["body"]["input"][:len(prefix)] == prefix
        history = json.dumps(entry["body"]["input"])
        assert f"sibling-{i}-first" in history and f"sibling-{i}-next" in history
        assert f"sibling-{1-i}-" not in history
    evidence = {"case": "scoped_fork", "model_requests": len(model_wire), "reused_threads": reused,
                "isolated_siblings": True}
    (work / "desktop-result.json").write_text(json.dumps(evidence), encoding="utf-8")
    return evidence


def check_compact_prefix(case, phase, model_wire, records, compact_effort):
    from test_native_explicit_compaction import CIPHER

    assert len(model_wire) == (8 if compact_effort else 6)
    previous, compact, resumed = model_wire[3:6]
    old, sent = previous["body"], compact["body"]
    windows = 2 if compact_effort else 1
    assert [r["compactionTrigger"] for r in records if r["action"] == "responses.compact"] == ["auto"] * windows
    # The fixture returns the same ciphertext on its second compression. Only
    # the first installs a new summary, regardless of history length or phase.
    ordered = sorted(records, key=lambda r: r["startedAt"])
    after = [ordered[i + 1]["nativeExecution"] for i, r in enumerate(ordered) if r["action"] == "responses.compact"]
    assert all(n and n["thread"] == "rebuilt" for n in after), after
    assert after[0]["reason"] == "client_compaction", after
    if windows == 2:
        assert after[1]["reason"] != "client_compaction", after
    assert any(i["type"] == "function_call_output" for i in old["input"])
    assert any(i["type"] == "reasoning" and i.get("encrypted_content") == "synthetic-reasoning-state"
               for i in old["input"])
    # The client joins assistant parts before a replay. Verify the original
    # multipart message on the live thread, then compare the full replay below.
    live = model_wire[2]["body"] if compact_effort == "rebuild" else old
    note, = [i for i in live["input"] if i.get("phase") == "commentary"]
    assert len(note["content"]) == (2 if case == "custom" else 1)
    assert note["content"][-1]["logprobs"] == []
    if phase == "mid_turn":
        assert [i["type"] for i in sent["input"] if i.get("call_id") == "audit-mid"] == [
            "function_call", "function_call_output"]
    check_window(previous, compact, resumed, CIPHER)
    if compact_effort:
        def effort(body):
            return body["reasoning"]["effort"], [i["reasoning"]["effort"] for i in body["input"]
                                                if i["type"] == "configuration_update"]

        assert effort(model_wire[2]["body"]) == ("high", ["xhigh"])
        rebuilt = compact_effort == "rebuild"
        assert (model_wire[2]["session"] != previous["session"]) == rebuilt
        assert effort(old) == (("xhigh", []) if rebuilt else ("high", ["xhigh"]))
        assert resumed["session"] != previous["session"]
        assert effort(resumed["body"]) == ("xhigh", [])
        check_window(*model_wire[5:8], CIPHER)
    return {"case": case, "auto_compaction": True, "phase": phase, "matched_items": len(old["input"]),
            "matched_bytes": len(json.dumps(old["input"]).encode()), "windows": windows, "status": "passed"}


def check_window(previous, compact, resumed, cipher):
    old, sent = previous["body"], compact["body"]
    assert previous["session"] == compact["headers"]["session-id"] == old["prompt_cache_key"]
    # Correlation values differ for compaction, but the same fields must appear.
    assert list(old) == list(sent), "native request field order diverged"
    assert sent["input"][-1]["type"] == "compaction_trigger"
    # Compare every item, including IDs, arguments, status and per-item attribution.
    assert old["input"] == sent["input"][:len(old["input"])], "automatic compaction prefix diverged"
    # Python JSON parsing keeps key order. Compare the complete nested layout,
    # including schema properties, without printing any message or identifier.
    for index, (before, after) in enumerate(zip(old["input"], sent["input"])):
        assert json.dumps(before) == json.dumps(after), f"serialization order diverged at item {index}"
    for name in ("model", "tools", "tool_choice", "parallel_tool_calls", "reasoning", "store", "stream",
                 "include", "service_tier", "prompt_cache_key", "prompt_cache_options", "text", "instructions"):
        assert json.dumps(old.get(name)) == json.dumps(sent.get(name)), name
    assert sum(i.get("encrypted_content") == cipher for i in resumed["body"]["input"]) == 1


def interruption_history():
    # Cross 1,024 history items while keeping tool identities within the
    # separate bounded cache. Each old custom call needs its native pair of IDs.
    meta = "internal_chat_message_metadata_passthrough"
    stamp = {"turn_id": "01a00000-0000-7000-8000-000000000001", "create_time": 1234567890.5}
    history = [{"type": "message", "role": "user", "id": "msg_previous",
                "content": [{"type": "input_text", "text": "archived task"}],
                meta: {**stamp, "content_item_kinds": ["unknown"]}}]
    for i in range(337):
        history.extend([
            {"type": "custom_tool_call", "name": "exec", "namespace": "functions", "status": "completed",
             "id": f"ctc_prior_{i}", "call_id": f"prior_{i}", "input": 'text("sample")', meta: stamp},
            {"type": "custom_tool_call_output", "id": f"ctco_prior_{i}", "call_id": f"prior_{i}", meta: stamp,
             "output": [{"type": "input_text", "text": "header"}, {"type": "input_text", "text": "simulated"}]},
        ])
    history.extend({"type": "reasoning", "id": f"rs_prior_{i}", "summary": [], "content": None,
                    "encrypted_content": f"fixture-{i}", meta: {"turn_id": stamp["turn_id"]}} for i in range(395))
    return history


def interrupt_before_compaction(body, headers, base, key, request, interrupted, prior):
    if any(item["type"] in ("compaction", "context_compaction") for item in body["input"]):
        return
    items = body["input"]
    start = next(i for i, item in enumerate(items) if "concurrency-desktop" in str(item))
    items[start:start] = prior
    result = next((i for i, item in enumerate(items) if item.get("call_id") == "call_stop"
                   and item["type"] == "custom_tool_call_output"), None)
    if result is None:
        return
    if not interrupted:
        # Keep the desktop identity headers when dropping only this SSE stream.
        call = urllib.request.Request(base + "/v1/responses", data=json.dumps(body).encode(),
                                      headers={**headers, "Authorization": "Bearer " + key})
        try:
            with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(call, timeout=15) as stream:
                assert any(b"UNFINISHED_PARTIAL" in line for line in stream)
            deadline = time.monotonic() + 15
            while request("/api/operations")["active"]:
                assert time.monotonic() < deadline, "interrupted request did not release its lease"
                time.sleep(.05)
        finally:
            for row in interrupted:
                if "release" in row:
                    row.pop("release").set()
    items.insert(result + 1, {**prior[0], "id": "msg_resume", "content": [
        {"type": "input_text", "text": "concurrency-desktop continue"}]})


def check_desktop(work, base, key, request, model_wire, first_reasoning=False, case="text", auto_compact=False,
                  compact_effort=None, second_key=None, interrupted=None):
    assert base.startswith("http://127.0.0.1:")
    prior = interruption_history() if interrupted is not None else []
    ingress = []
    direct = []
    callbacks = []
    command_state = {"type": "message", "id": "msg_command_state", "role": "developer", "content": [
        {"type": "input_text", "text": "<command_sessions>running 1000</command_sessions>"}]}
    # The desktop also sends provenance when its provider accepts it. The
    # synthetic model provider strips that metadata on outbound requests.
    command_provenance = {"turn_id": "01a00000-0000-7000-8000-000000000001", "create_time": 1234567890.5,
                          "content_item_kinds": ["exec.command_sessions"],
                          "content_item_metadata": [{"provenance": {"type": "harness", "hook": False}}]}
    mail = [{"type": "agent_message", "id": "agent_mail_1", "author": "/root/worker", "recipient": "/root",
             "content": [{"type": "input_text", "text": "Synthetic progress"}]},
            {"type": "agent_message", "id": "agent_mail_2", "author": "/root/worker", "recipient": "/root",
             "content": [{"type": "input_text", "text": "Synthetic result"},
                         {"type": "encrypted_content", "encrypted_content": "opaque-worker-result"}]}]

    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            assert self.path == "/v1/responses"
            assert self.headers.get("Authorization") == "Bearer SYNTHETIC_LIMIT_PROBE"
            data = self.rfile.read(int(self.headers["Content-Length"]))
            body = json.loads(data)
            if case in native_request_parity.CASES:
                direct.append(json.loads(data))
            # Controlled wire variants prove native-equivalent settings also
            # match. Response/history cases use the unmodified official client.
            if case == "split_catalog":
                catalog = body["input"][0]
                default, *other = catalog["tools"]
                assert default["name"] == "functions" and len(default["tools"]) > 1
                body["input"][:1] = [
                    {**catalog, "tools": [{**default, "tools": default["tools"][:1]}]},
                    {**catalog, "id": "at_second", "tools": [{**default, "tools": default["tools"][1:]}, *other]},
                ]
            if case in ("repeated_catalog", "repeated_tool_catalog", "partial_tool_catalog"):
                # A client can repeat its full catalog between turns or in front of
                # a pending tool result. Keep past repetitions in the next request.
                catalog = body["input"][0]
                assert catalog["type"] == "additional_tools"
                if case == "partial_tool_catalog":
                    group = catalog["tools"][0]
                    member = next(t for t in group["tools"] if t["name"] == "unused_fixture_tool")
                    catalog = {**catalog, "tools": [{**group, "tools": [member]}]}
                expanded = []
                for index, item in enumerate(body["input"]):
                    if item.get("role") == "assistant" or item["type"] == "function_call":
                        expanded.extend([item, {**catalog, "id": f"catalog_{index}"}])
                    else:
                        expanded.append(item)
                body["input"] = expanded
            if case in ("parallel", "serial_violation"):
                # The installed client may default to false. Send the same two
                # model calls with each policy and verify both outcomes.
                body["parallel_tool_calls"] = case == "parallel"
            elif case == "command_sessions" and ingress:
                # Preserve the client's world-state append in this and all subsequent histories.
                index = next(i for i, item in enumerate(body["input"]) if item["type"] == "custom_tool_call_output")
                body["input"].insert(index + 1, {**command_state,
                    "internal_chat_message_metadata_passthrough": command_provenance})
            elif case == "tool_agent_mail" and ingress:
                index = next(i for i, item in enumerate(body["input"]) if item["type"] == "function_call_output")
                body["input"][index + 1:index + 1] = mail
            elif case == "tool_output_defaults" and len(ingress) == 2:
                for item in body["input"]:
                    if item["type"] == "function_call_output":
                        item.setdefault("name", None)
                        item.setdefault("namespace", None)
            elif case == "compact_replay":
                # SDKs often omit output-only defaults on input. Preserve IDs,
                # ciphertext, function arguments and nonempty annotations.
                for item in body["input"]:
                    if item["type"] == "function_call" or item.get("role") == "assistant":
                        if item.get("status") == "completed":
                            item.pop("status")
                        for part in item.get("content", []):
                            for field in ("annotations", "logprobs"):
                                if part.get(field) == []:
                                    part.pop(field)
            elif case == "settings_null":
                body["reasoning"].pop("effort", None)
                body["text"].pop("verbosity", None)
                if ingress:
                    body["reasoning"].update(effort=None, summary=None)
                    body["text"]["verbosity"] = None
                    body["instructions"] = ""
            elif case == "settings_auto" and ingress:
                body["service_tier"] = "auto"
            elif case == "settings_reset":
                body["input"] = [item for item in body["input"] if item["type"] != "configuration_update"]
                body["reasoning"]["effort"] = ["low", "high", None][len(ingress)]
                body["service_tier"] = ["priority", "default", "auto"][len(ingress)]
            elif case == "tool_settings_changed" and len(ingress) == 1:
                body["reasoning"]["effort"] = "high"
            if case.startswith("identity_"):
                metadata = body.setdefault("client_metadata", {})
                if case == "identity_header_rotation":
                    metadata["thread_id"] = "logical-stable"
                elif case == "identity_thread_change":
                    metadata["thread_id"] = "logical-child" if ingress else "logical-parent"
                    if ingress:
                        metadata["parent_thread_id"] = "logical-parent"
                elif case == "identity_conflict":
                    # Put both thread IDs at the same source priority. The
                    # installed client also emits a higher-priority direct ID.
                    metadata.pop("thread_id", None)
                    turn_metadata = json.loads(metadata["x-codex-turn-metadata"])
                    turn_metadata["thread_id"] = "original"
                    metadata["x-codex-turn-metadata"] = json.dumps(turn_metadata)
                    body["turn_metadata"] = json.dumps({"thread_id": "conflicting"})
                elif case == "identity_anonymous_child":
                    turn_metadata = json.loads(metadata["x-codex-turn-metadata"])
                    for field in ("session_id", "thread_id", "parent_thread_id"):
                        metadata.pop(field, None)
                        turn_metadata.pop(field, None)
                    turn_metadata["subagent_kind"] = "thread_spawn"
                    metadata["x-codex-turn-metadata"] = json.dumps(turn_metadata)
            headers = {name: value for name, value in self.headers.items()
                       if name.lower() not in ("authorization", "host", "content-length", "connection")}
            if case == "scoped_fork":
                strip_fork_identity(body, headers)
            if interrupted is not None:
                interrupt_before_compaction(body, headers, base, key, request, interrupted, prior)
            data = json.dumps(body).encode()
            if case == "identity_header_rotation":
                headers = {name: value for name, value in headers.items()
                           if name.lower() not in ("session-id", "session_id")}
                headers["session-id"] = "cache-route-" + str(len(ingress))
            entry = {"body": body, "headers": headers}
            ingress.append(entry)
            # Switch fixture keys after the effort update to require fresh
            # native history injection without modifying the desktop payload.
            rebuild = compact_effort == "rebuild" and len(ingress) > 3
            headers["Authorization"] = "Bearer " + (second_key if rebuild else key)
            call = urllib.request.Request(base + self.path, data=data, headers=headers)
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            try:
                response = opener.open(call, timeout=90)
            except urllib.error.HTTPError as error:
                response = error
            with response:
                answer = response.read()
                self.send_response(response.status)
                self.send_header("Content-Type", response.headers.get("Content-Type", "application/json"))
                self.send_header("Content-Length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)
                entry["response"] = answer.decode()

    proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    root = work / "desktop-client"
    root.mkdir()
    if case == "media":
        recording = root / "attachment.wav"
        audio_url = audio_fixture(recording)

    class Client(Native):
        def receive(self, timeout=30):
            message = self.messages.get(timeout=timeout)
            if message.get("process_exited"):
                raise RuntimeError("Native process exited")
            if "id" in message and "method" in message:
                assert message["method"] == "item/tool/call" and case in TOOL_CASES, message
                assert message["params"]["tool"] == "unused_fixture_tool", message
                if case == "namespace":
                    assert message["params"]["namespace"] == "audit_ns", message
                callbacks.append(message["params"]["callId"])
                content = [{"type": "inputText", "text": "Error: synthetic tool result" if case == "error_result" else "Synthetic tool result"}]
                if case in ("image_result", "media"):
                    content.append({"type": "inputImage", "imageUrl": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC"})
                if case == "media":
                    content.append({"type": "inputAudio", "audioUrl": audio_url})
                self.send({"id": message["id"], "result": {"contentItems": content, "success": True}})
            return message

    overrides = ['model_providers.synthetic.name="OpenAI"', 'model_providers.synthetic.capabilities.remote_compaction="v2"',
                 'model_context_window=372000', 'model_auto_compact_token_limit=334800',
                 'model_auto_compact_token_limit_scope="total"', 'model_post_turn_compact_threshold_percent=0',
                 'features.async_compaction=false'] if auto_compact else []
    native = Client(root, proxy.server_port, enabled_features=("code_mode_host",) if case in CODE_MODE_CASES else (),
                    config_overrides=overrides)
    try:
        initialized = native.call("initialize", {"clientInfo": INSTALL["nativeClientInfo"],
            "capabilities": {"experimentalApi": True}})
        assert "result" in initialized, initialized
        native.send({"method": "initialized"})
        tools = [{"name": "unused_fixture_tool", "description": "Synthetic callback only",
                  "inputSchema": {"type": "object", "properties": {"case": {"type": "string"}}}}]
        if case == "namespace":
            tools = [{"type": "namespace", "name": "audit_ns", "description": "Synthetic namespace", "tools": [{"type": "function", **tools[0]}]}]
        model = "gpt-6.3-astra" if auto_compact or case in ("persistent", "media") else "gpt-6.1-sol"
        started = native.call("thread/start", {"model": model, "modelProvider": "synthetic",
            "cwd": str(native.cwd), "ephemeral": case != "scoped_fork", "approvalPolicy": "never", "sandbox": "read-only",
            "baseInstructions": "Answer the synthetic fixture without using tools.",
            "developerInstructions": "FIXTURE_DEVELOPER" if case == "desktop_context" else "",
            "dynamicTools": tools,
            "config": {"features.code_mode": {"direct_only_tool_namespaces": ["functions", "audit_ns"]}} if case in TOOL_CASES - CODE_MODE_CASES else {},
            "environments": [], "runtimeWorkspaceRoots": [], "selectedCapabilityRoots": []})
        assert "result" in started, started
        thread = started["result"]["thread"]["id"]
        if case == "desktop_context":
            # Harness-looking text is client content, even if identical or
            # adjacent to a compaction. It cannot be removed by tag matching.
            instructions = "# AGENTS.md instructions for /client\n<INSTRUCTIONS>FIXTURE_RULE</INSTRUCTIONS>"
            items = [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": instructions}]},
                     {"type": "context_compaction", "encrypted_content": "synthetic-checkpoint"},
                     {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "FIXTURE_DEVELOPER"}]}]
            assert "result" in native.call("thread/inject_items", {"threadId": thread, "items": items})
        if case == "scoped_fork":
            return check_scoped_forks(native, thread, work, ingress, model_wire)
        turns = 4 if auto_compact == "pre_turn" or compact_effort else 10 if case == "long_text" else 3
        prompts = []
        for index in range(turns):
            if case == "turn_agent_mail" and index == 1:
                result = native.call("thread/inject_items", {"threadId": thread, "items": mail})
                assert "result" in result, result
            overrides = {"effort": ["low", "high", "low"][index]} if case in {"turn_effort", "tool_turn_settings"} else {"effort": "low"}
            if compact_effort:
                overrides = {"effort": "high" if index == 0 else "xhigh", "serviceTierForTurn": "priority"}
            if case == "persistent":
                overrides["effort"] = "persistent"
            if case == "turn_model":
                overrides["model"] = ["gpt-6.1-sol", "gpt-6-luna", "gpt-6.1-sol"][index]
            if case in {"turn_tier", "tool_turn_settings"}:
                overrides["serviceTierForTurn"] = ["priority", "default", "priority"][index]
            prompt = "concurrency-desktop"
            if auto_compact and index < 3:
                prompt += " alpha beta gamma delta" * 26500
            if case == "long_text":
                prompt += f" chapter-{index:02d} " + ("The quick brown fox jumps over the lazy dog. " * 160) + f"end-{index:02d}"
                prompts.append(prompt)
            parts = [{"type": "text", "text": prompt, "text_elements": []}]
            if case == "media" and index == 0:
                parts.append({"type": "localAudio", "path": str(recording)})
            turn = native.call("turn/start", {"threadId": thread, **overrides, "input": parts})
            assert "result" in turn, turn
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                message = native.receive(max(.1, deadline - time.monotonic()))
                if message.get("method") == "turn/completed" and message["params"]["threadId"] == thread:
                    if case == "serial_violation":
                        assert message["params"]["turn"]["status"] == "failed", message
                        assert len(ingress) == len(model_wire) == 1
                        frames = [json.loads(line[6:]) for line in ingress[0]["response"].splitlines()
                                  if line.startswith("data: {")]
                        assert frames[-1]["type"] == "response.failed"
                        error = frames[-1]["response"]["error"]
                        assert error["code"] == "UPSTREAM_INVALID_RESPONSE"
                        assert "parallel_tool_calls=false" in error["message"]
                        assert "audit-parallel" not in ingress[0]["response"]
                        assert "audit-parallel" not in callbacks
                        evidence = {"case": case, "status": "passed", "model_requests": len(model_wire),
                                    "extra_call_blocked": True}
                        (work / "desktop-result.json").write_text(json.dumps(evidence), encoding="utf-8")
                        return evidence
                    assert message["params"]["turn"]["status"] == "completed", message
                    break
            else:
                raise TimeoutError("desktop turn")
        records = request("/api/statistics")["records"]
        if auto_compact:
            assert len(callbacks) == (2 if auto_compact == "mid_turn" else 1)
            events = [json.loads(line) for line in (work / "gateway.log").read_text().splitlines()
                      if '"event":"compaction_preflight"' in line]
            assert [event["phase"] for event in events] == ([auto_compact, "pre_turn"] if compact_effort else [auto_compact])
            for index, event in enumerate(events):
                assert event["ledgerCheck"]["reason"] == "matched"
                assert event["filteredInjectedUpdates"] == int(index == 0 and compact_effort == "rebuild")
                comparison = event["rpcComparison"]
                assert comparison["checked"] > 0 and comparison["different"] == 0, comparison
                assert comparison["differentByKind"] == {}
                # Compare the diagnostic boundary to the input received by the
                # simulated model, independently of the relay's session count.
                prefix = comparison["prefix"]
                previous = model_wire[3 + 2 * index]["body"]["input"]
                assert comparison["effortMatchesFirstTurn"] is True, comparison
                assert prefix["items"] == len(previous), comparison
                assert prefix["checked"] + prefix["unchecked"] == len(previous)
                assert prefix["different"] == 0 and prefix["matchingFromStart"] <= prefix["checked"]
                assert comparison["injectedChecked"] > 0
                assert comparison["checked"] + comparison["unchecked"] == event["wireItems"] - 1
                if interrupted is not None:
                    assert comparison["injectionLimitReached"] and not comparison["liveLimitReached"]
                    assert comparison["injectedChecked"] == prefix["firstUnchecked"] == 1024
                    assert prefix["checked"] > 1024 and prefix["uncheckedBlocks"][0] == 32
                elif compact_effort == "rebuild" or index == 1:
                    assert prefix["matchingFromStart"] == len(previous), comparison
                    assert prefix["firstUnchecked"] is None
            if interrupted is not None:
                assert len(interrupted) == 1
                assert events[0]["initialInjectedItems"] >= len(prior)
                assert events[0]["restoredItemIds"] >= 2 * 337
                assert events[0]["cacheKeySource"] == "native_thread"
                stopped, = [r for r in records if r["status"] == "cancelled"]
                assert stopped["nativeExecution"]["reason"] == "reused_tool"
                old, sent = model_wire[3]["body"], model_wire[4]["body"]
                assert interrupted[0]["body"]["prompt_cache_key"] == old["prompt_cache_key"]
                assert "UNFINISHED_PARTIAL" not in json.dumps(sent["input"])
                result, = [item for item in sent["input"] if item.get("call_id") == "call_stop"
                           and item["type"] == "function_call_output"]
                assert any(part["type"] == "input_image" and "detail" not in part for part in result["output"])
            return check_compact_prefix(case, auto_compact, model_wire, records, compact_effort)
        records = sorted((row for row in records if row["action"] == "responses"), key=lambda row: row["startedAt"])
        preflights = [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
                      if '"event":"request_preflight"' in line]
        evidence = {"case": case, "client_requests": len(ingress), "model_requests": len(model_wire),
                    "first_reply_contains_reasoning": first_reasoning or case.startswith("reasoning_"),
                    "callback_count": len(callbacks),
                    "native_threads": [row["nativeThreadId"] for row in records],
                    "reused_threads": [event["reusedNativeThread"] for event in preflights]}
        (work / "desktop-result.json").write_text(json.dumps(evidence, indent=2), encoding="utf-8")
        print(json.dumps(evidence), flush=True)
        expected_calls = 4 if case in TOOL_CASES else turns
        assert len(ingress) == len(model_wire) == len(records) == expected_calls, evidence
        if case in native_request_parity.CASES:
            if case == "desktop_context":
                initial = json.dumps(direct[0]["input"])
                assert "FIXTURE_RULE" in initial and "synthetic-checkpoint" in initial
                assert initial.count("FIXTURE_DEVELOPER") == 2
            evidence["compared_requests"] = native_request_parity.compare(direct, model_wire)
        if case == "long_text":
            for index, wire in enumerate(model_wire):
                items = wire["body"]["input"]
                user_texts = [part["text"] for item in items if item.get("role") == "user"
                              for part in item["content"] if part.get("type") == "input_text"
                              and "chapter-" in part["text"]]
                assert user_texts == prompts[:index + 1], f"lost, reordered or repeated text at turn {index + 1}"
                assert sum(item.get("role") == "assistant" for item in items) == index
            evidence.update(exact_user_history=True, text_characters=sum(map(len, prompts)))
        if case in ("repeated_catalog", "repeated_tool_catalog", "split_catalog", "partial_tool_catalog"):
            minimum = 2 if case == "split_catalog" else 3
            assert sum(item["type"] == "additional_tools" for item in ingress[-1]["body"]["input"]) >= minimum
            counts = [sum(item["type"] == "additional_tools" for item in wire["body"]["input"])
                      for wire in model_wire]
            assert counts == [1] * expected_calls, counts
            if case in ("repeated_tool_catalog", "partial_tool_catalog"):
                assert preflights[1]["nativeReuseReason"] == "reused_tool"
            evidence.update(single_tool_catalog=True)
        if case in ("text", "long_text", "media", "namespace", "custom", "function", "parallel"):
            for client, server in zip(ingress, model_wire):
                counts = []
                for body in (client["body"], server["body"]):
                    catalogs = [item for item in body["input"] if item["type"] == "additional_tools"]
                    assert len(catalogs) == 1, "expected one desktop tool catalog"
                    members = [tool for group in catalogs[0]["tools"] for tool in group["tools"]]
                    counts.append(len(members))
                    if case == "media":
                        assert sum(tool["name"] == "unused_fixture_tool" for tool in members) == 1
                    environments = [part for item in body["input"] if item.get("role") == "user"
                                    for part in item["content"] if "<environment_context>" in part.get("text", "")]
                    assert len(environments) == 1, "expected one desktop environment"
                assert counts[0] == counts[1] > 0, counts
            evidence.update(single_tool_catalog=True, single_environment=True)
        if case in ("turn_agent_mail", "tool_agent_mail"):
            for wire in model_wire[1:]:
                items = wire["body"]["input"]
                assert [item for item in items if item["type"] == "agent_message"] == mail
                if case == "tool_agent_mail":
                    index = next(i for i, item in enumerate(items) if item["type"] == "function_call_output")
                    assert items[index + 1:index + 3] == mail
            evidence.update(mail_preserved=True)
        if case in ("command_sessions", "tool_agent_mail"):
            assert records[0]["nativeTurnId"] and records[0]["nativeTurnId"] == records[1]["nativeTurnId"]
            evidence.update(same_tool_turn=True)
        if case == "command_sessions":
            for wire in model_wire[1:]:
                items = wire["body"]["input"]
                index = next(i for i, item in enumerate(items) if item["type"] == "function_call_output")
                assert items[index + 1] == command_state and items.count(command_state) == 1, items[index:]
            evidence.update(command_state_after_result=True)
        if case in ("compact_replay", "command_sessions", "tool_agent_mail", "tool_output_defaults"):
            assert [event["nativeReuseReason"] for event in preflights] == [
                "no_candidate", "reused_tool", "reused_thread", "reused_thread"]
        if case == "persistent":
            def developer_messages(body):
                return [item["content"] for item in body["input"]
                        if item["type"] == "message" and item.get("role") == "developer"]

            for incoming, outgoing in zip(ingress, model_wire):
                original, forwarded = incoming["body"], outgoing["body"]
                assert original["model"] == forwarded["model"] == model
                assert original["reasoning"]["effort"] in ("persistent", "disabled")
                assert forwarded["reasoning"].get("summary") == original["reasoning"].get("summary"), (
                    "reusing a thread must not enable reasoning summaries")
                if original["reasoning"]["effort"] == "disabled":
                    assert forwarded["reasoning"]["effort"] == "disabled"
                    modes = json.dumps(original["input"]).count("<persistent_mode>")
                    assert modes and json.dumps(forwarded["input"]).count("<persistent_mode>") == modes
                    # This fixture has no extra output or tool-choice instructions.
                    # The official client has already rendered its developer context.
                    assert developer_messages(forwarded) == developer_messages(original), (
                        "native context changed or gained a duplicate tool instruction")
        if case == "turn_model":
            expected_models = ["gpt-6.1-sol", "gpt-6-luna", "gpt-6.1-sol"]
            assert [entry["body"]["model"] for entry in model_wire] == expected_models
            assert [row["model"] for row in records] == expected_models
            evidence["upstream_models"] = expected_models
        if case in {"turn_effort", "turn_tier", "settings_reset", "tool_turn_settings", "tool_settings_changed"}:
            efforts = [entry["body"]["reasoning"]["effort"] for entry in model_wire]
            tiers = [entry["body"].get("service_tier") for entry in model_wire]
            expected_efforts = {
                "turn_effort": ["low", "high", "low"], "turn_tier": ["low"] * 3,
                "settings_reset": ["low", "high", "low"],
                "tool_turn_settings": ["low", "low", "high", "low"],
                "tool_settings_changed": ["low", "high", "low", "low"],
            }[case]
            expected_tiers = {
                "turn_effort": [None] * 3, "turn_tier": ["priority", None, "priority"],
                "settings_reset": ["priority", None, "priority"],
                "tool_turn_settings": ["priority", "priority", None, "priority"],
                "tool_settings_changed": [None] * 4,
            }[case]
            assert efforts == expected_efforts, (efforts, expected_efforts)
            assert tiers == expected_tiers, (tiers, expected_tiers)
            evidence.update(upstream_efforts=efforts, upstream_tiers=tiers)
        expected_callbacks = (2 if case == "parallel" else 1) if case in TOOL_CASES else 0
        assert len(callbacks) == len(set(callbacks)) == expected_callbacks, callbacks
        if case in TOOL_CASES:
            results = [item for item in model_wire[1]["body"]["input"] if item["type"] == "function_call_output"]
            assert len(results) == (2 if case == "parallel" else 1), results
            assert {item["call_id"] for item in results} == ({"audit-call", "audit-parallel"} if case == "parallel" else {"audit-call"})
            assert "Synthetic tool result" in json.dumps(results) or "Error: synthetic tool result" in json.dumps(results)
            if case == "image_result":
                assert any(part["type"] == "input_image" for item in results for part in item["output"])
            if case == "media":
                for index, (client, server) in enumerate(zip(ingress, model_wire)):
                    for body in (client["body"], server["body"]):
                        assert body["model"] == model
                        attachments = [part for item in body["input"] if item.get("role") == "user"
                                       for part in item["content"] if part["type"] == "input_audio"]
                        assert attachments == [{"type": "input_audio", "audio_url": audio_url}]
                    if index:
                        def media_result(body):
                            return next(item["output"] for item in body["input"]
                                        if item["type"] == "function_call_output" and item["call_id"] == "audit-call")
                        received = media_result(server["body"])
                        assert received == media_result(client["body"])
                        assert [part["type"] for part in received] == ["input_text", "input_image", "input_audio"]
                        assert received[-1]["audio_url"] == audio_url
                evidence.update(attachment_preserved=True, video_tool_media_preserved=True)
            if case == "error_result":
                assert results[0]["output"] == "Error: synthetic tool result"
        if first_reasoning:
            events = [json.loads(line[6:]) for line in ingress[0]["response"].splitlines() if line.startswith("data: {")]
            output = next(event["response"]["output"] for event in events if event["type"] == "response.completed")
            original = next(item for item in output if item["type"] == "reasoning")
            replay = next(item for item in ingress[1]["body"]["input"] if item["type"] == "reasoning")
            assert "content" not in original and "content" in replay and replay["content"] is None
            assert original["encrypted_content"] == replay["encrypted_content"] == "synthetic-reasoning-state"
        metadata = [json.loads(entry["body"]["client_metadata"]["x-codex-turn-metadata"]) for entry in ingress]
        assert len({entry["root_turn_id"] for entry in metadata}) == turns, "native client must vary its turn identity"
        assert len({entry["body"]["prompt_cache_key"] for entry in ingress}) == 1
        for client, row, wire in zip(ingress, records, model_wire):
            cached = 8 if any(item["type"] == "function_call_output" for item in wire["body"]["input"]) else 0
            assert (row["inputTokens"], row["outputTokens"], row["cachedInputTokens"]) == (10, 2, cached)
            events = [json.loads(line[6:]) for line in client["response"].splitlines() if line.startswith("data: {")]
            usage = next(event["response"]["usage"] for event in events if event["type"] == "response.completed")
            assert usage["input_tokens_details"] == {"cached_tokens": cached, "cache_write_tokens": 1}, usage
        if case in ("identity_conflict", "identity_anonymous_child"):
            assert evidence["reused_threads"] == [False] * expected_calls, evidence
            assert len({row["nativeThreadId"] for row in records}) == expected_calls, evidence
            evidence.update(status="passed", unsafe_identity_does_not_reuse=True)
            (work / "desktop-result.json").write_text(json.dumps(evidence, indent=2), encoding="utf-8")
            return evidence
        if case == "exec_options":
            # The original native callback contains a different object. Rebuild
            # once from the actual client-visible call instead of answering it.
            call = next(i for i in ingress[1]["body"]["input"] if i["type"] == "custom_tool_call")
            pragma, source = call["input"].split("\n", 1)
            assert pragma.startswith("// @exec: ")
            assert json.loads(pragma.removeprefix("// @exec: ")) == {"yield_time_ms": 10000, "max_output_tokens": 1000}
            assert source == 'text(await tools.unused_fixture_tool({case:"custom"}));'
            replay = next(i for i in model_wire[1]["body"]["input"] if i["type"] == "function_call")
            assert json.loads(replay["arguments"]) == {"input": call["input"]}
            assert replay["call_id"] == call["call_id"] == "audit-call"
            evidence.update(pragma_restored=True)
        if case in FALLBACK_CASES:
            assert evidence["reused_threads"] == [False, False] + [True] * (expected_calls - 2), evidence
            assert len({row["nativeThreadId"] for row in records}) == 2, evidence
            evidence.update(status="passed", expected_fallback=True)
            (work / "desktop-result.json").write_text(json.dumps(evidence, indent=2), encoding="utf-8")
            return evidence
        assert len({row["nativeThreadId"] for row in records}) == 1, evidence
        assert evidence["reused_threads"] == [False] + [True] * (expected_calls - 1), evidence
        assert len({entry["body"]["prompt_cache_key"] for entry in model_wire}) == 1
        assert len({entry["session"] for entry in model_wire}) == 1
        assert model_wire[0]["session"]
        for previous, current in zip(model_wire, model_wire[1:]):
            prefix = previous["body"]["input"]
            assert current["body"]["input"][:len(prefix)] == prefix, "model-visible prefix changed"
        evidence.update(status="passed", stable_cache_key=True, stable_session_header=True,
                        model_prefix_preserved=True, per_request_usage_preserved=True)
        (work / "desktop-result.json").write_text(json.dumps(evidence, indent=2), encoding="utf-8")
        return evidence
    finally:
        native.close()
        proxy.shutdown()
        proxy.server_close()
        if not auto_compact:
            (work / "desktop-wire.json").write_text(json.dumps(ingress, indent=2), encoding="utf-8")
