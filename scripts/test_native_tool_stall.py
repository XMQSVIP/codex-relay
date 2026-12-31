"""Installed app-server, synthetic local upstream, no live credentials or tool execution."""
import concurrent.futures
import json
import threading
import time


CASES = ("STALL_DIRECT", "STALL_AFTER_REASONING", "LONG_REASONING", "RECOVER")
STOP = threading.Event()


def respond(handler, body, wire, lock):
    case = next(c for c in CASES if c in json.dumps(body["input"]))
    with lock:
        wire.append(case)
    handler.send_response(200)
    handler.send_header("Content-Type", "text/event-stream")
    handler.end_headers()

    def send(kind, **params):
        event = {"type": "response." + kind, **params}
        handler.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        handler.wfile.flush()

    response_id = "resp_" + case
    send("created", response={"id": response_id, "status": "in_progress", "output": []})
    items = []
    if case in ("LONG_REASONING", "STALL_AFTER_REASONING"):
        reasoning = {"type": "reasoning", "id": "rs_" + case, "summary": []}
        send("output_item.added", output_index=0, item=reasoning)
        if case == "LONG_REASONING" and STOP.wait(130):
            return
        reasoning["encrypted_content"] = "synthetic"
        send("output_item.done", output_index=0, item=reasoning)
        items.append(reasoning)
    if case.startswith("STALL_"):
        item = {"type": "function_call", "id": "fc_" + case, "name": "echo",
                "call_id": "call_" + case, "arguments": ""}
        send("output_item.added", output_index=len(items), item=item)
        try:
            delta = '{"text":"PRIVATE_PARTIAL_ARGUMENT'
            while not STOP.wait(0.5):
                send("function_call_arguments.delta", item_id=item["id"], output_index=len(items), delta=delta)
                delta = "x" * 512
        except (BrokenPipeError, ConnectionResetError):
            pass
        return
    item = {"type": "message", "id": "msg_" + case, "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "ok", "annotations": []}]}
    send("output_item.done", output_index=len(items), item=item)
    send("completed", response={"id": response_id, "status": "completed", "output": [*items, item],
                                "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}})


def check(work, key, other_key, request, wire):
    def run(case):
        body = {"model": "gpt-6.1-sol", "input": case, "stream": True, "client_metadata": {"thread_id": case},
                "tools": [{"type": "function", "name": "echo", "parameters": {"type": "object"}}]}
        started = time.monotonic()
        events = []
        with request("/v1/responses", body, other_key if case == "LONG_REASONING" else key,
                     streaming=True, timeout=155) as stream:
            for line in stream:
                assert time.monotonic() - started < 150, case
                if line.startswith(b"data: {"):
                    events.append(json.loads(line[5:]))
        elapsed = time.monotonic() - started
        ends = [e for e in events if e["type"] in ("error", "response.failed", "response.completed")]
        assert len(ends) == 1 and ends[0] == events[-1], (case, ends)
        assert "PRIVATE_PARTIAL_ARGUMENT" not in str(events)
        if case.startswith("STALL_"):
            error = ends[0]["response"]["error"]
            assert error["code"] == "UPSTREAM_TIMEOUT" and 119 <= elapsed < 140, (case, error, elapsed)
            assert not any(e.get("item", {}).get("type") == "function_call" for e in events)
            if case == "STALL_DIRECT":
                assert "未收到完整调用" in error["message"], error
        else:
            assert ends[0]["type"] == "response.completed", ends
        return round(elapsed, 2)

    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        try:
            futures = {case: pool.submit(run, case) for case in CASES[:3]}
            times = {case: future.result(timeout=160) for case, future in futures.items()}
            times["RECOVER"] = run("RECOVER")
            assert times["LONG_REASONING"] >= 130 and sorted(wire) == sorted(CASES), wire
            assert request("/api/operations")["active"] == 0
            log = (work / "gateway.log").read_text(encoding="utf-8")
            assert "native_function_call_pending" in log and "PRIVATE_PARTIAL_ARGUMENT" not in log
            return times
        finally:
            STOP.set()


def check_ws(work, key, other_key, request):
    tools = [{"type": "namespace", "name": "functions", "description": "Synthetic tools", "tools": [
        {"type": "custom", "name": "exec", "description": "Synthetic only", "format": {"type": "text"}}]}]
    first = request("/v1/responses", {"model": "gpt-6.3-astra", "input": "WS_BEFORE", "tools": tools,
                    "client_metadata": {"thread_id": "WS_DELTA"}}, key)
    call, = [v for v in first["output"] if v["type"] == "custom_tool_call"]
    assert call["name"] == "exec" and call["input"] == 'text("sample")', call

    def run(case):
        body = {"model": "gpt-6.3-astra", "input": case, "stream": True, "client_metadata": {"thread_id": case},
                "tools": tools}
        if case == "WS_DELTA":
            body["input"] = [{"role": "user", "content": "WS_BEFORE"}, *first["output"],
                             {"type": "custom_tool_call_output", "call_id": call["call_id"], "output": case}]
        started = time.monotonic()
        with request("/v1/responses", body, other_key if case == "WS_QUIET" else key,
                     streaming=True, timeout=50) as stream:
            events = [json.loads(line[5:]) for line in stream if line.startswith(b"data: {")]
            assert events[-1]["response"]["error"]["code"] == "UPSTREAM_TIMEOUT", (case, events[-1])
            assert "PRIVATE_WS_ARGUMENT" not in str(events)
            assert 29 <= time.monotonic() - started < 48
            return stream.headers["x-request-id"]

    cases = ["WS_DELTA", "WS_DONE", "WS_QUIET"]
    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        ids = dict(zip(cases, pool.map(run, cases)))
    assert request("/api/operations")["active"] == 0
    log = (work / "gateway.log").read_text(encoding="utf-8")
    assert "PRIVATE_WS_ARGUMENT" not in log and "codex.websocket_request" not in log
    if '"nativeReuseReason":"reused_tool"' not in log:
        raise AssertionError("expected to resume the existing native tool turn")
    records = [json.loads(line) for line in log.splitlines() if '"event":"native_ws_tool_progress"' in line]
    assert len(records) == len(cases) and {r["requestId"] for r in records} == set(ids.values()), (records, ids)
    results = {case: next(r for r in records if r["requestId"] == ids[case]) for case in cases}
    live, done, quiet = (results[c] for c in cases)
    assert live["deltaCount"] >= 45 and live["lastDeltaAgoMs"] < 3000 and live["argumentsDoneCount"] == 0, live
    assert done["deltaCount"] == 2 and done["argumentsDoneCount"] == 1 and done["lastArgumentsDoneAgoMs"] > 20000, done
    assert quiet["wsRequestSeen"] and quiet["deltaCount"] == quiet["argumentsDoneCount"] == 0, quiet
    return results
