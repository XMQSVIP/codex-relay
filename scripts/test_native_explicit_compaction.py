"""Installed auth process + direct compaction acceptance. Synthetic upstream only."""
import concurrent.futures
import gzip
import json
import os
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

CANARY = "SYNTHETIC_NO_DISK_COMPACT"
CIPHER = "SYNTHETIC_DIRECT_CIPHER"


def respond(handler, body, wire, lock):
    headers = {name: handler.headers[name] for name in (
        "session-id", "thread-id", "x-client-request-id", "x-codex-window-id",
        "x-codex-turn-metadata", "x-codex-beta-features", "accept-encoding",
        "originator", "user-agent", "x-codex-routing-hint",
    ) if name in handler.headers}
    with lock:
        wire.append({"body": body, "path": handler.path, "headers": headers})
        index = len(wire)
    assert handler.path == "/v1/responses"
    assert body["store"] is False
    compact = any(item.get("type") == "compaction_trigger" for item in body["input"])
    if compact and any(item.get("type") in ("custom_tool_call", "tool_search_call")
                       and item.get("id", "").startswith("fc_") for item in body["input"]):
        handler.send_response(400)
        handler.end_headers()
        return
    serialized = json.dumps(body)
    if "TEST_OVER_CONTEXT" in serialized:
        handler.send_response(400)
        handler.send_header("Content-Type", "application/json")
        handler.end_headers()
        handler.wfile.write(json.dumps({"error": {
            "code": "context_length_exceeded", "message": CANARY}}).encode())
        return
    if "TEST_HOLD" in serialized:
        time.sleep(3)
    if "TEST_HTTP_FAILURE" in serialized:
        handler.send_response(429)
        # Leave time for the next independent check within the queue deadline.
        # The default backoff and default queue timeout are both 30 seconds.
        handler.send_header("Retry-After", "1")
        handler.end_headers()
        return
    item = ({"type": "compaction", "id": "cmp_direct", "encrypted_content": CIPHER}
            if compact else {"type":"message","id":f"msg_direct_{index}","role":"assistant",
                             "content":[{"type":"output_text","text":"continued","annotations":[]}]})
    events = [{"type":"response.output_item.done","output_index":0,"item":item}]
    if "TEST_TRUNCATED" in serialized:
        events.insert(0, {"type": "response.created", "response": {
            "id": f"resp_direct_{index}", "status": "in_progress", "output": []}})
    else:
        events.append({"type":"response.completed","response":{"id":f"resp_direct_{index}",
            "object":"response", "created_at":1234567890,"status":"completed", "output":[item],
            "usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}})
    if "TEST_TERMINAL_ONLY" in serialized:
        events = events[-1:]
    if "TEST_FAILED_USAGE" in serialized:
        events[-1]["type"] = "response.failed"
        events[-1]["response"]["status"] = "failed"
        events[-1]["response"]["error"] = {"message":CANARY}
    handler.send_response(200)
    handler.send_header("Content-Type", "text/event-stream")
    data = "".join("data: "+json.dumps(event)+"\n\n" for event in events).encode()
    if "TEST_TRUNCATED" in serialized:
        data += b"data: [DONE]\n\n"
    if compact and "gzip" in headers.get("accept-encoding", ""):
        handler.send_header("Content-Encoding", "gzip")
        data = gzip.compress(data)
    handler.end_headers()
    try:
        handler.wfile.write(data)
    except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
        pass


def check_continuity(post, admin, wire, account, key, other_key):
    """One process slot, two keys, same client identity. Observe actual model requests."""
    policy = {"enabled": True, "groupIds": ["00000000-0000-0000-0000-000000000000"]}
    def set_limit(limit):
        admin(f"/api/accounts/{account}/policy", {**policy, "maxConcurrency": limit,
                                                 "revision": admin("/api/operations")["revision"]})

    def send(token, history, path="/v1/responses"):
        before = len(wire)
        result = post(path, {"model": "gpt-6.1-sol", "input": history,
                            "client_metadata": {"thread_id": "shared-client-id"},
                            "prompt_cache_key": "shared-client-id"}, token)
        assert len(wire) == before + 1, "One model submission per request"
        prompt = wire[-1]["body"]["prompt_cache_key"]
        assert prompt and prompt != "shared-client-id"
        return result["output"], prompt

    def user(text):
        return {"role": "user", "content": text}

    def check_scope(expected, effort="low"):
        headers, sent = wire[-1]["headers"], wire[-1]["body"]
        assert headers["session-id"] == headers["thread-id"] == sent["prompt_cache_key"] == expected
        assert headers["x-codex-window-id"] == expected + ":0"
        assert sent["reasoning"]["effort"] == effort
        assert sum(item["type"] == "compaction_trigger" for item in sent["input"]) == 1

    set_limit(1)
    first = [user("first user before replacement")]
    second = [user("independent second user")]
    a, a_key = send(key, first)
    b, b_key = send(other_key, second)
    assert a_key != b_key
    trigger = [{"type": "compaction_trigger"}]
    compacted, _ = send(key, first + a + trigger)
    check_scope(a_key)
    send(key, first + a, "/v1/responses/compact")
    check_scope(a_key)
    _, edited_hint = send(key, [user("edited")] + a + trigger)
    _, foreign_hint = send(other_key, first + a + trigger)
    assert len({edited_hint, foreign_hint, a_key, b_key}) == 4
    _, continued = send(other_key, second + b + [user("still here")])
    assert continued == b_key, "Compaction displaced another user's cached thread"
    replacement = compacted + [user("new question")]
    answer, new_key = send(key, replacement)
    assert new_key not in (a_key, b_key)
    sent = wire[-1]["body"]["input"]
    assert sum(item["type"] == "compaction" for item in sent) == 1
    assert "first user before replacement" not in json.dumps(sent)
    _, next_key = send(key, replacement + answer + [user("continue")])
    assert next_key == new_key, "Subsequent turns must reuse the rebuilt thread"
    # A child can share its parent's cache key, but not the parent's transcript.
    child = {"model": "gpt-6.1-sol", "prompt_cache_key": "root-id",
             "client_metadata": {"session_id": "root-id", "thread_id": "child-id"},
             "input": [user("child history")]}
    answer = post("/v1/responses", {**child, "reasoning": {"effort": "high"}})["output"]
    child_key = wire[-1]["body"]["prompt_cache_key"]
    child["input"] += answer
    post("/v1/responses/compact", child)
    check_scope(child_key, "high")
    post("/v1/responses", {**child, "input": child["input"] + trigger})
    check_scope(child_key, "high")
    for change in ({"reasoning": {"effort": "none"}},
                   {"client_metadata": {"session_id": "root-id", "thread_id": "sibling"}}):
        post("/v1/responses/compact", {**child, **change})
        assert wire[-1]["headers"].get("session-id") != child_key
        assert wire[-1]["body"].get("prompt_cache_key") is None
        assert wire[-1]["body"]["reasoning"]["effort"] == "low"
    assert admin("/api/operations")["active"] == 0
    set_limit(2)


def check_desktop_prefix(native, settings, wire):
    from probe_native_context_management import finish_turn
    thread = native.call("thread/start", {**settings, "baseInstructions": "Synthetic base",
        "developerInstructions": "Synthetic developer"})["result"]["thread"]["id"]

    def turn(text):
        assert "result" in native.call("turn/start", {"threadId": thread,
            "input": [{"type": "text", "text": text, "text_elements": []}]})
        finish_turn(native, thread)

    before = len(wire)
    turn("First turn")
    turn("Before compaction")
    assert "result" in native.call("thread/compact/start", {"threadId": thread})
    finish_turn(native, thread)
    turn("After replacement")
    turn("One more turn")
    first, previous, compact, rebuilt, following = wire[before:]
    for header in ("session-id", "thread-id", "x-codex-window-id"):
        assert first["headers"][header] == previous["headers"][header] == compact["headers"][header]
        assert rebuilt["headers"][header] == following["headers"][header] != compact["headers"][header]
    old, sent = previous["body"], compact["body"]
    for name in ("prompt_cache_key", "reasoning", "parallel_tool_calls", "tools", "instructions"):
        assert old.get(name) == sent.get(name), name
    # Native item IDs are per worker. WS may additionally carry an opaque
    # assistant metadata field, which must not be stripped to force a match.
    def prefix(items):
        return [{k: v for k, v in item.items() if k not in
                 ("id", "internal_chat_message_metadata_passthrough")} for item in items]
    assert old["input"][0]["type"] == "additional_tools"
    assert prefix(old["input"]) == prefix(sent["input"][:len(old["input"])])
    assert sent["input"][-1]["type"] == "compaction_trigger"
    assert sum(i.get("encrypted_content") == CIPHER for i in rebuilt["body"]["input"]) == 1


def check(work, base, key, other_key, admin, wire, account):
    cache_enabled = os.environ.get("BRIDGE_NATIVE_CACHE_REUSE") != "0"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    def post(path, body, bearer=key):
        req = urllib.request.Request(base+path, data=json.dumps(body).encode(),
            headers={"Authorization":"Bearer "+bearer,"Content-Type":"application/json"})
        with opener.open(req, timeout=90) as response:
            data = response.read()
            if "text/event-stream" in response.headers.get("content-type", ""):
                events = [json.loads(line[6:]) for line in data.decode().splitlines() if line.startswith("data: ")]
                return next(e["response"] for e in events if e["type"]=="response.completed")
            return json.loads(data)
    body = {"model":"gpt-6.1-sol", "input":[{"role":"user","content":CANARY}]}
    client = {"prompt_cache_key":"fixture-session", "client_metadata":{
        "thread_id":"fixture-session", "originator":"untrusted-client",
        "x-codex-installation-id":"private-installation",
        "x-codex-turn-metadata":json.dumps({"request_kind":"compaction","window_number":2,
            "compaction":{"trigger":"manual","reason":"user_requested"}})}}
    result = post("/v1/responses/compact", body)
    assert result["object"] == "response.compaction"
    expected = {"type":"compaction","id":"cmp_direct","encrypted_content":CIPHER}
    assert result["output"] == [expected]
    assert "input_tokens_details" not in result["usage"]
    assert "instructions" not in wire[-1]["body"] and "tools" not in wire[-1]["body"]
    assert "session-id" not in wire[-1]["headers"]
    for stream in (False, True):
        result = post("/v1/responses", {**body, **client, "stream":stream, "input":body["input"]+[{"type":"compaction_trigger"}]})
        assert result["output"] == [expected]
        headers, sent = wire[-1]["headers"], wire[-1]["body"]
        assert headers["accept-encoding"] == "zstd,gzip"
        assert headers["x-codex-beta-features"] == "remote_compaction_v2"
        assert headers["originator"] == sent["client_metadata"]["originator"]
        assert headers["user-agent"] and "x-codex-routing-hint" not in headers
        assert not any(v in json.dumps(wire[-1]) for v in ("untrusted-client","private-installation","fixture-session"))
        assert headers["x-codex-turn-metadata"] == sent["client_metadata"]["x-codex-turn-metadata"]
        turn = json.loads(headers["x-codex-turn-metadata"])
        assert turn["request_kind"] == "compaction" and turn["compaction"]["trigger"] == "manual"
        if os.environ.get("BRIDGE_NATIVE_CACHE_REUSE") != "0":
            assert headers["session-id"] == headers["thread-id"] == sent["prompt_cache_key"] == turn["thread_id"]
            assert headers["x-codex-window-id"] == turn["window_id"] == headers["session-id"] + ":2"
        else:
            assert "session-id" not in headers and "prompt_cache_key" not in sent
    assert len(wire) == 3
    assert wire[1]["headers"].get("session-id") == wire[2]["headers"].get("session-id")
    assert wire[1]["headers"]["x-client-request-id"] != wire[2]["headers"]["x-client-request-id"]
    # Existing caller histories can contain an fc_ ID from a function/custom
    # adaptation. The real upstream rejects that typed ID during compaction.
    legacy = [{"type":"custom_tool_call","id":"fc_legacy","call_id":"call_legacy",
               "name":"exec","input":CANARY},
              {"type":"custom_tool_call_output","id":"ctco_legacy",
               "call_id":"call_legacy","output":"client result"}]
    recovered = post("/v1/responses/compact", {**body,"input":legacy})
    assert recovered["output"] == [expected]
    assert "id" not in wire[-1]["body"]["input"][0]
    assert wire[-1]["body"]["input"][0]["call_id"] == "call_legacy"
    assert wire[-1]["body"]["input"][1] == legacy[1]
    continued = post("/v1/responses", {**body, "input":[expected,{"role":"user","content":"continue"}]})
    assert continued["status"] == "completed"
    before = len(wire)
    # Full client-supplied history may be imported into another authorized Key's
    # scope. It starts a new request; it does not claim the owner's live thread.
    imported = post("/v1/responses/compact", {**body, **client, "input":[expected]}, other_key)
    assert imported["output"] == [expected]
    assert len(wire)==before+1, "Imported history must be dispatched exactly once"
    assert wire[-1]["body"]["input"][0] == expected
    if os.environ.get("BRIDGE_NATIVE_CACHE_REUSE") != "0":
        assert wire[-1]["headers"]["session-id"] != wire[1]["headers"]["session-id"]
    before = len(wire)
    ws = subprocess.run(["node",str(Path(__file__).with_name("test_native_cache_websocket.mjs")),base,key,"compact-direct"],
        capture_output=True,text=True,encoding="utf-8",timeout=120,creationflags=getattr(subprocess,"CREATE_NO_WINDOW",0))
    assert ws.returncode==0,ws.stdout+ws.stderr
    assert len(wire)==before+3
    assert wire[-1]["body"]["input"][0]==expected
    for marker in ("TEST_TRUNCATED", "TEST_HTTP_FAILURE"):
        before = len(wire)
        try:
            post("/v1/responses/compact", {**body,"input":CANARY+marker})
            raise AssertionError("Failed compaction must not succeed")
        except urllib.error.HTTPError as error:
            if marker == "TEST_HTTP_FAILURE":
                assert error.code == 429, error.code
                assert error.headers.get("Retry-After") == "1", error.headers.get("Retry-After")
        assert len(wire)==before+1, "Compaction was replayed"
    failed = post("/v1/responses/compact", {**body,"input":CANARY+"TEST_FAILED_USAGE"})
    assert failed["status"]=="failed" and failed["usage"]["total_tokens"]==12
    assert failed["output"]==[] and CANARY not in json.dumps(failed)
    # The installed official client invokes remote v2 through the relay, receives
    # the genuine item, installs it in RAM, then sends it in its next model request.
    from probe_native_output_limit import Native
    from probe_native_context_management import finish_turn
    # The relay refreshes its isolated installation when the desktop app updates.
    # Use that same executable instead of the potentially stale workspace cache.
    installation = json.loads((work / ".cache/launch-config.json").read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="remote-client-",dir=work) as directory:
        native = Native(Path(directory), int(base.rsplit(":",1)[1]), installation=installation)
        try:
            assert "result" in native.call("initialize",{"clientInfo":installation["nativeClientInfo"],"capabilities":{"experimentalApi":True}})
            native.send({"method":"initialized"})
            settings = {"model":"gpt-6.1-sol","modelProvider":"synthetic",
                "cwd":str(native.cwd),"ephemeral":True,"approvalPolicy":"untrusted","sandbox":"read-only",
                "dynamicTools":[],"environments":[],"runtimeWorkspaceRoots":[],"selectedCapabilityRoots":[],
                "baseInstructions":"","developerInstructions":"", "config":{
                    "model_providers.synthetic.base_url":base+"/v1",
                    "model_providers.synthetic.experimental_bearer_token":key,
                    "model_providers.synthetic.supports_websockets":True,
                    "model_providers.synthetic.capabilities.remote_compaction":"v2"}}
            start = native.call("thread/start", settings)
            thread = start["result"]["thread"]["id"]
            native.call("thread/inject_items",{"threadId":thread,"items":[{"type":"message","role":"user","content":[{"type":"input_text","text":CANARY}]}]})
            before = len(wire)
            assert "result" in native.call("thread/compact/start",{"threadId":thread})
            finish_turn(native,thread)
            assert len(wire)==before+1
            assert json.loads(wire[-1]["headers"]["x-codex-turn-metadata"])["request_kind"] == "compaction"
            assert thread not in json.dumps(wire[-1]["body"]["client_metadata"])
            native.call("turn/start",{"threadId":thread,"input":[{"type":"text","text":"continue","text_elements":[]}]})
            finish_turn(native,thread)
            assert len(wire)==before+2
            assert any(i.get("encrypted_content")==CIPHER for i in wire[-1]["body"]["input"])
            if cache_enabled:
                check_desktop_prefix(native, settings, wire)

            def failed_compact(thread_id, marker):
                native.call("thread/inject_items", {"threadId": thread_id, "items": [{"type": "message",
                    "role": "user", "content": [{"type": "input_text", "text": marker}]}]})
                before = len(wire)
                assert "result" in native.call("thread/compact/start", {"threadId": thread_id})
                deadline = time.monotonic() + 10
                while True:
                    event = native.receive(timeout=max(.1, deadline - time.monotonic()))
                    assert time.monotonic() < deadline, "Compaction rejection stalled"
                    if event.get("method") == "turn/completed" and event["params"]["threadId"] == thread_id:
                        turn = event["params"]["turn"]
                        assert turn["status"] == "failed", turn
                        assert len(wire) == before + 1, "Rejected compaction was replayed"
                        error = turn["error"]
                        assert "stream closed before response.completed" not in error["message"], error
                        assert CANARY not in str(error) and CIPHER not in str(error)
                        return error

            # Preserve the WebSocket HTTP status. On SSE, check the client sees
            # the diagnostic after an item and a typed rejection before any item.
            error = failed_compact(thread, "TEST_HTTP_FAILURE")
            assert error["codexErrorInfo"]["responseTooManyFailedAttempts"]["httpStatusCode"] == 429, error
            settings["config"]["model_providers.synthetic.supports_websockets"] = False
            thread = native.call("thread/start", settings)["result"]["thread"]["id"]
            error = failed_compact(thread, "TEST_TRUNCATED")
            assert "远程压缩" in error["message"] and "请求 ID" in error["message"], error
            settings["config"]["model_providers.synthetic.stream_max_retries"] = 1
            thread = native.call("thread/start", settings)["result"]["thread"]["id"]
            error = failed_compact(thread, "TEST_OVER_CONTEXT")
            assert error["codexErrorInfo"] == "contextWindowExceeded", error

            thread = native.call("thread/start", settings)["result"]["thread"]["id"]
            native.call("thread/inject_items", {"threadId": thread, "items": [{"type": "message",
                "role": "user", "content": [{"type": "input_text", "text": "TEST_TERMINAL_ONLY"}]}]})
            before = len(wire)
            assert "result" in native.call("thread/compact/start", {"threadId": thread})
            finish_turn(native, thread)
            assert len(wire) == before + 1
        finally:
            native.close()
    assert admin("/api/operations")["active"] == 0
    # The installed-client continuity exercise brings this run above 20 requests.
    records = admin("/api/statistics?pageSize=50")["records"]
    assert any(row.get("errorCode") == "UPSTREAM_CONTEXT_LENGTH_EXCEEDED" for row in records)
    compact_records = [row for row in records if row.get("inputTokens") is not None and not row.get("nativeThreadId")]
    assert len(compact_records) == 11 + int(cache_enabled)
    assert all(row["action"] == "responses.compact" for row in compact_records)
    assert all(row["action"] == "responses" for row in records if row.get("nativeThreadId"))
    assert all(row["inputTokens"]==10 and row["outputTokens"]==2 and row.get("cachedInputTokens") is None for row in compact_records)
    if cache_enabled:
        check_continuity(post, admin, wire, account, key, other_key)
    # Scan service-owned data/logs while alive. The harness writes its synthetic
    # capture only after this check; production must never write either marker.
    found = []
    for path in work.rglob("*"):
        if path.is_file() and path.stat().st_size < 64*1024*1024:
            try:
                data = path.read_bytes()
                if CANARY.encode() in data or CIPHER.encode() in data:
                    found.append(str(path.relative_to(work)))
            except OSError:
                pass  # native .lock files are not readable while running
    assert not found, found
    # Explicit compaction uses the authenticated HTTP route, outside the RPC turn.
    admin(f"/api/accounts/{account}/location", {
        "revision": admin("/api/operations")["revision"],
        "config": {"enabled": True, "source": "custom", "custom": {
            "timezone": "America/New_York", "country": "US", "city": "New York"}}})
    for _ in range(300):
        state = admin("/api/operations")
        if state["accounts"][0]["proxyStatus"]["state"] == "applied" and state["active"] == 0:
            break
        time.sleep(.05)
    else:
        raise AssertionError("Location setup did not settle")
    before = len(wire)
    assert post("/v1/responses/compact", body)["output"] == [expected]
    assert len(wire) == before + 1
    items = wire[-1]["body"]["input"]
    assert items[-1]["type"] == "compaction_trigger"
    assert "America/New_York" in items[-2]["content"][0]["text"]
    before = len(wire)
    sessions = set(work.rglob("*.jsonl"))
    with concurrent.futures.ThreadPoolExecutor() as pool:
        pending=pool.submit(post,"/v1/responses/compact",{**body,"input":CANARY+"TEST_HOLD"})
        for _ in range(300):
            if len(wire)>before: break
            time.sleep(.05)
        assert len(wire)==before+1
        admin(f"/api/accounts/{account}/stop",{})
        try:
            value=pending.result(timeout=15)
            assert value.get("status")=="failed", value
        except urllib.error.HTTPError:
            pass
    assert admin("/api/operations")["active"]==0
    assert len(wire) == before + 1, "Cancelled compaction was replayed"
    assert not set(work.rglob("*.jsonl")) - sessions, "Cancelled compaction left a persistent thread"
    return {"http_json_sse_websocket":"passed","official_remote_compaction_and_continue":"passed",
            "shared_host_and_scoped_cache_hint": "passed" if cache_enabled else "disabled",
            "official_sse_compaction_failure_and_context_limit":"passed",
            "location_and_cancelled_thread_cleanup":"passed",
            "translated_item_ids_and_existing_history":"passed",
            "no_replay_failure_and_account_stop":"passed","body_disk_scan":"passed"}
