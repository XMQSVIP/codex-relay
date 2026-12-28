"""Installed app-server acceptance; invoked by test_account_concurrency.py.

Only loopback synthetic model traffic. Native checkpoints leave the client
history intact until the client requests its own HTTP compaction. Captured cache IDs prove continuity, not a
real token cache hit-rate improvement.
"""
import copy
import json
import re
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path


PREFIX_ARRIVED = threading.Event()
PREFIX_RELEASE = threading.Event()


def respond(handler, body, wire, lock):
    compact = any(item.get("type") == "compaction_trigger" for item in body["input"])
    cache = body.get("prompt_cache_key")
    assert cache or (compact and handler.headers.get("x-client-request-id"))
    with lock:
        previous = [entry for entry in wire if entry["cache"] == cache]
        generation = sum(not entry["compact"] for entry in previous) + 1
        markers = re.findall(r"fixture-compact:([a-z-]+):[0-9]+", json.dumps(body["input"]))
        scene = markers[-1] if markers else previous[-1]["scene"]
        assert len(wire) < 100, "unexpected native retry/compaction loop"
        entry = {"scene": scene, "cache": cache, "compact": compact, "body": body, "request_id": handler.headers.get("x-client-request-id"),
                 "session": handler.headers.get("session-id") or handler.headers.get("session_id")}
        wire.append(entry)
    if scene == "cancelled":
        PREFIX_ARRIVED.set()
        assert PREFIX_RELEASE.wait(20)
        return
    if compact:
        items = [{"type": "compaction", "id": "cmp_" + uuid.uuid4().hex,
                  "encrypted_content": "SYNTHETIC_COMPACT_" + scene + "_" + uuid.uuid4().hex}]
    elif scene == "tools" and generation in (2, 3):
        items = [{"type": "function_call", "id": f"fc_{generation}_{index}", "call_id": f"compact-call-{generation}-{index}",
                  "namespace": "functions", "name": "client_echo", "arguments": json.dumps({"index": index})}
                 for index in range(2)]
    else:
        items = [{"type": "message", "id": "msg_" + uuid.uuid4().hex, "role": "assistant", "status": "completed",
                  "content": [{"type": "output_text", "text": f"fixture-answer:{scene}:{generation}", "annotations": []}]}]
    tokens = 10 if compact else (10000 if generation in (1, 3) or (scene == "tools" and generation == 2) else 40)
    if scene == "usage":
        # Each provider count would trigger premature outer compaction. Only
        # the third answer should take the actual client history past 16k.
        if not compact and generation == 3:
            items[0]["content"][0]["text"] += " tail" * 14000
        tokens = 250000 if compact else 167530
    if scene == "tools" and generation == 3:
        tokens = 40
    events = [{"type": "response.output_item.done", "output_index": index, "item": item}
              for index, item in enumerate(items)]
    events.append({"type": "response.completed", "response": {"id": "resp_" + uuid.uuid4().hex,
                  "status": "completed", "output": items,
                  "usage": {"input_tokens": tokens, "output_tokens": 2, "total_tokens": tokens + 2,
                            "input_tokens_details": {"cached_tokens": 0}}}})
    if scene == "rejected":
        events = [{"type": "response.failed", "response": {"status": "failed", "usage": events[-1]["response"]["usage"],
                   "error": {"code": "context_length_exceeded", "message": "PRIVATE_ERROR"}}}]
    data = "".join("data: " + json.dumps(event) + "\n\n" for event in events).encode()
    handler.send_response(200)
    handler.send_header("Content-Type", "text/event-stream")
    handler.send_header("Content-Length", str(len(data)))
    handler.end_headers()
    handler.wfile.write(data)


def check_codex_usage(work, base, key, admin, wire, position):
    from probe_native_output_limit import Native
    from probe_native_context_management import finish_turn

    installation = json.loads((work / ".cache/launch-config.json").read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="usage-client-", dir=work) as directory:
        native = Native(Path(directory), int(base.rsplit(":", 1)[1]), installation=installation)
        try:
            assert "result" in native.call("initialize", {"clientInfo": installation["nativeClientInfo"],
                                                        "capabilities": {"experimentalApi": True}})
            native.send({"method": "initialized"})
            started = native.call("thread/start", {
                "model": "gpt-6.1-sol", "modelProvider": "synthetic", "cwd": str(native.cwd),
                "ephemeral": True, "approvalPolicy": "untrusted", "sandbox": "read-only",
                "dynamicTools": [], "environments": [], "runtimeWorkspaceRoots": [], "selectedCapabilityRoots": [],
                "baseInstructions": "", "developerInstructions": "", "config": {
                    "model_providers.synthetic.experimental_bearer_token": key,
                    "model_providers.synthetic.capabilities.remote_compaction": "v2",
                    "model_context_window": 372000, "model_auto_compact_token_limit": 16000,
                    "model_auto_compact_token_limit_scope": "total", "model_post_turn_compact_threshold_percent": 0,
                }})
            thread = started["result"]["thread"]["id"]
            for index, suffix in enumerate([" fixture" * 2000, " continue", " long answer", " check", " resume"]):
                before = {row["id"] for row in admin("/api/statistics")["records"]}
                offset = len(wire)
                prompt = f"fixture-compact:usage:{index}" + suffix
                assert "result" in native.call("turn/start", {"threadId": thread, "input": [
                    {"type": "text", "text": prompt, "text_elements": []}]})
                events = finish_turn(native, thread)
                compacted = [e for e in events if e.get("method") == "item/completed" and
                             e["params"]["item"]["type"] == "contextCompaction"]
                assert len(compacted) == int(index == 3), (index, len(compacted))
                if index < 3:
                    assert not any(e.get("method") == "thread/tokenUsage/updated" for e in events)
                steps = [entry["compact"] for entry in wire[offset:]]
                assert steps.count(False) == 1 and steps[-1] == (position == "after"), steps
                assert index or steps.count(True), "fixture did not exercise internal compaction"
                rows = [row for row in admin("/api/statistics")["records"] if row["id"] not in before]
                if compacted:
                    assert len(rows) == 2, [(r["action"],r["status"]) for r in rows]
                    assert any(r["action"] == "responses.compact" and r["status"] == "succeeded" for r in rows)
                    # The explicit client summary really replaces the long answer.
                    assert " tail" * 100 in json.dumps(wire[offset]["body"]["input"])
                    assert " tail" * 100 not in json.dumps(wire[offset + 1]["body"]["input"])
                    assert any(i["type"] == "compaction" for i in wire[offset + 1]["body"]["input"])
                    continue
                assert len(rows) == 1 and rows[0]["inputTokens"] == 167530 + 250000 * steps.count(True), steps
                assert rows[0]["outputTokens"] == 2 * len(steps)
                assert rows[0]["nativeExecution"]["autoCompaction"] == any(steps)
        finally:
            native.close()


def check_oversized_rebuild(base, key, admin, wire, position):
    history = []
    for index in range(2):
        history += [{"role": "user", "content": f"fixture-compact:rebuild:{index}"},
                    {"role": "assistant", "content": f"HISTORY_{index}" + " text" * 58000}]
    history.append({"role": "user", "content": "fixture-compact:rebuild:2 LIVE_INPUT"})
    body = {"model": "gpt-6.1-sol", "input": history, "client_metadata": {
        "x-codex-turn-metadata": json.dumps({"request_kind": "turn"})}}
    before = {row["id"] for row in admin("/api/statistics")["records"]}
    offset = len(wire)
    req = urllib.request.Request(base + "/v1/responses", data=json.dumps(body).encode(),
        headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=90) as response:
        result = json.load(response)
    assert result["status"] == "completed" and result["usage"] is None, result.get("error")
    calls = wire[offset:]
    # The relay compacts the old prefix once. The deliberately low 1k native
    # threshold then compacts the injected tail before turn/start.input is added.
    assert [c["compact"] for c in calls] == [True, True, False] + ([True] if position == "after" else [])
    head, tail, generation = (json.dumps(c["body"]["input"]) for c in calls[:3])
    assert "HISTORY_0" in head and "HISTORY_1" not in head and "LIVE_INPUT" not in head
    assert "HISTORY_0" not in tail and "HISTORY_1" in tail and "LIVE_INPUT" not in tail
    assert tail.count("SYNTHETIC_COMPACT_") == 1 and generation.count("SYNTHETIC_COMPACT_") == 1
    assert "HISTORY_0" not in generation and "HISTORY_1" not in generation
    assert generation.count("LIVE_INPUT") == 1 and calls[1]["cache"] == calls[2]["cache"]
    assert calls[2]["body"]["input"][-1]["content"][0]["text"] == history[-1]["content"]
    rows = [row for row in admin("/api/statistics")["records"] if row["id"] not in before]
    assert len(rows) == 1 and rows[0]["outputTokens"] == 2 * len(calls)
    assert calls[0]["request_id"] == rows[0]["id"], "prefix did not use the relay HTTP compaction path"
    # Two old messages are replaced by one summary, and the live user goes
    # through turn/start, outside of thread/inject_items.
    assert rows[0]["nativeExecution"]["rebuild"]["injectedItems"] == 3

    # A rejected prefix is terminal even when it reports usage. Never submit
    # the old history again, expose provider text or launch a generation.
    before = {row["id"] for row in admin("/api/statistics")["records"]}
    offset = len(wire)
    history[0]["content"] = "fixture-compact:rejected:0"
    req = urllib.request.Request(base + "/v1/responses", data=json.dumps(body).encode(),
        headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"})
    try:
        response = urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=90)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        failure = json.load(response)
    assert failure["error"]["code"] == "context_length_exceeded" and "PRIVATE_ERROR" not in str(failure)
    assert len(wire) == offset + 1 and wire[-1]["compact"]
    rows = [row for row in admin("/api/statistics")["records"] if row["id"] not in before]
    assert len(rows) == 1 and rows[0]["inputTokens"] == 10 and rows[0]["status"] == "failed"

    history[0]["content"] = "fixture-compact:cancelled:0"
    offset = len(wire)
    stream = admin("/v1/responses", {**body, "stream": True}, key, True)
    try:
        assert PREFIX_ARRIVED.wait(10), "missing HTTP prefix request"
        stream.close()
        deadline = time.monotonic() + 10
        while admin("/api/operations")["active"]:
            assert time.monotonic() < deadline, "cancelled HTTP compaction retained a lease"
            time.sleep(0.05)
        assert len(wire) == offset + 1 and wire[-1]["compact"]
    finally:
        stream.close()
        PREFIX_RELEASE.set()


def check(work, base, key, other_key, admin, wire, position):
    check_codex_usage(work, base, key, admin, wire, position)
    check_oversized_rebuild(base, key, admin, wire, position)
    tools = [{"type": "function", "name": "client_echo", "parameters": {"type": "object"}}]

    def send(history, identity, token=key, streaming=False, catalog=None):
        before = {row["id"] for row in admin("/api/statistics")["records"]}
        offset = len(wire)
        body = {"model": "gpt-6.1-sol", "input": history, "stream": streaming,
                "client_metadata": {"thread_id": identity}, "tools": catalog or []}
        req = urllib.request.Request(base + "/v1/responses", data=json.dumps(body).encode(),
            headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=90) as response:
            if streaming:
                events = [json.loads(line[6:]) for line in response.read().decode().splitlines()
                          if line.startswith("data: ") and line != "data: [DONE]"]
                assert not any(event["type"] in ("error", "response.failed", "response.incomplete") for event in events), events
                result = next(event["response"] for event in events if event["type"] == "response.completed")
            else:
                result = json.load(response)
        assert result["status"] == "completed", result
        assert result["usage"]["input_tokens_details"]["cached_tokens"] == 0, result["usage"]
        rows = [row for row in admin("/api/statistics")["records"] if row["id"] not in before]
        assert len(rows) == 1, rows
        steps = [entry["compact"] for entry in wire[offset:]]
        assert rows[0]["nativeExecution"]["autoCompaction"] == any(steps), (steps, rows[0]["nativeExecution"])
        return result, rows[0]

    def user(scene, index):
        return {"role": "user", "content": f"fixture-compact:{scene}:{index}"}

    history, text_records, text_compactions = [], [], []
    for index in range(4):
        history.append(user("text", index))
        result, row = send(history, "compact-text", streaming=index % 2 == 1)
        assert row["nativeExecution"]["thread"] == ("reused" if index else "new")
        history.extend(result["output"])
        text_records.append(row)
        text_compactions.append(sum(entry["compact"] for entry in wire if entry["scene"] == "text"))
    assert len({row["nativeThreadId"] for row in text_records}) == 1, text_records
    text = [entry for entry in wire if entry["scene"] == "text"]
    assert 2 <= text_compactions[-1] <= 8, text_compactions
    assert text_compactions[0] == (1 if position == "after" else 0), text_compactions
    generations = [entry for entry in text if not entry["compact"]]
    assert len(generations) == 4
    assert len({entry["cache"] for entry in text}) == len({entry["session"] for entry in text}) == 1
    assert all(any(item["type"] == "compaction" for item in entry["body"]["input"]) for entry in generations[1:])
    prefix = generations[1]["body"]["input"]
    assert generations[2]["body"]["input"][:len(prefix)] == prefix, "compressed prefix changed without compaction"
    for entry in generations:
        questions = [item for item in entry["body"]["input"] if item.get("role") == "user"]
        assert len({json.dumps(item, sort_keys=True) for item in questions}) == len(questions), "history injected twice"

    # A confirmed native compaction never weakens the external transcript scope.
    for identity, token, edited in [("compact-fork", key, False), ("compact-text", other_key, False),
                                    ("compact-text", key, True)]:
        changed = copy.deepcopy(history) + [user("text", 4)]
        if edited:
            changed[0]["content"] += " edited"
        _, row = send(changed, identity, token=token)
        assert row["nativeThreadId"] != text_records[-1]["nativeThreadId"]
        assert row["nativeExecution"]["thread"] == "rebuilt"
        if edited:
            assert row["nativeExecution"]["reason"] == "history_changed", row["nativeExecution"]

    # The first answer fills the client transcript to 1024 items. Native
    # compaction shortens the model input, not the client's replay ledger.
    history = [{"role": "user" if i % 2 == 0 else "assistant", "content": f"prior-{i}"} for i in range(1022)]
    # A pre-turn compact sees only prior history. Identify the synthetic
    # tool scenario even before the first live message has entered the window.
    history[0]["content"] = "fixture-compact:tools:0 prior-0"
    history.append(user("tools", 0))
    warm, root = send(history, "compact-tools", catalog=tools)
    history.extend(warm["output"])
    assert len(history) == 1024
    history.append(user("tools", 1))
    yielded, waiting = send(history, "compact-tools", streaming=True, catalog=tools)
    assert waiting["nativeThreadId"] == root["nativeThreadId"]
    for batch in range(2):
        calls = [item for item in yielded["output"] if item["type"] == "function_call"]
        assert len(calls) == 2, yielded
        assert admin("/api/operations")["active"] == 0, "waiting tools still occupy request capacity"
        history.extend(yielded["output"])
        history.extend({"type": "function_call_output", "call_id": call["call_id"],
                        "output": "ACTUAL_COMPACT_TOOL_RESULT_" + call["call_id"]} for call in calls)
        if batch == 1:
            # A desktop user can send another message while tools are running.
            follow_up = "SYNTHETIC_AFTER_ALL_TOOL_RESULTS"
            history.append({"type": "message", "role": "user", "id": "msg_" + uuid.uuid4().hex,
                            "content": [{"type": "input_text", "text": follow_up}],
                            "internal_chat_message_metadata_passthrough": {
                                "turn_id": str(uuid.uuid4()), "create_time": 1234.5,
                                "content_item_kinds": ["text"], "content_item_metadata": [{}]}})
        start = len(wire)
        yielded, resumed = send(history, "compact-tools", catalog=tools)
        assert resumed["nativeExecution"]["reason"] == "reused_tool", resumed["nativeExecution"]
        assert resumed["nativeThreadId"] == root["nativeThreadId"]
        assert waiting["nativeTurnId"] == resumed["nativeTurnId"], "tool callback restarted its native turn"
        if batch == 1:
            items = wire[start]["body"]["input"]
            messages = [i for i, item in enumerate(items) if item.get("role") == "user" and follow_up in json.dumps(item)]
            assert len(messages) == 1, "user input dropped or repeated"
            for call in calls:
                results = [i for i, item in enumerate(items) if item.get("type") == "function_call_output"
                           and item.get("call_id") == call["call_id"]]
                assert len(results) == 1 and results[0] < messages[0], "user input overtook a tool result"
    history.extend(yielded["output"])
    history.append(user("tools", 2))
    _, continued = send(history, "compact-tools", catalog=tools)
    assert continued["nativeThreadId"] == root["nativeThreadId"]
    tool_entries = [entry for entry in wire if entry["scene"] == "tools"]
    assert len([entry for entry in tool_entries if not entry["compact"]]) == 5
    assert 2 <= len([entry for entry in tool_entries if entry["compact"]]) <= 8
    assert len({entry["cache"] for entry in tool_entries}) == len({entry["session"] for entry in tool_entries}) == 1
    returned = [item for entry in tool_entries for item in entry["body"]["input"] if item["type"] == "function_call_output"]
    assert returned
    for item in returned:
        assert item["output"].startswith("ACTUAL_COMPACT_TOOL_RESULT_"), item
    for entry in tool_entries:
        ids = [item["call_id"] for item in entry["body"]["input"] if item["type"] == "function_call_output"]
        assert len(ids) == len(set(ids)), "duplicate tool result"

    result = subprocess.run(["node", str(Path(__file__).with_name("test_native_cache_websocket.mjs")), base, key, "compaction"],
        capture_output=True, text=True, encoding="utf-8", timeout=150,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    assert result.returncode == 0, result.stdout + result.stderr
    ws = [entry for entry in wire if entry["scene"] == "websocket"]
    assert len([entry for entry in ws if not entry["compact"]]) == 3
    assert any(entry["compact"] for entry in ws)
    assert len({entry["cache"] for entry in ws}) == len({entry["session"] for entry in ws}) == 1
    assert any(item["type"] == "compaction" for item in ws[-1]["body"]["input"])
    return {"position": position, "codex_context_and_accounting": "passed", "http_rebuild": "passed",
            "json_sse_text": "passed", "tool_callback_and_next_user": "passed",
            "edited_history_and_scope_isolation": "passed", "websocket_previous_response": "passed",
            "text_compactions_after_each_response": text_compactions,
            "synthetic_requests": len(wire), "real_model_calls": 0}
