"""Installed Codex -> relay -> installed Codex -> synthetic localhost SSE only."""
import json
import os
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from native_tools_client import Native
from test_codex_client_startup import render
from test_native_explicit_compaction import respond as complete

PNG = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC"


def respond(handler, body, wire, lock):
    last = body["input"][-1]
    prompt = json.dumps(last)
    silent = "SILENT_TOOL_RESULT" in json.dumps(body["input"])
    if silent and any(r.get("silent") for r in wire):
        return complete(handler, body, wire, lock)
    if any(i.get("id") == "msg_state" for i in body["input"]):
        # Some app-server versions append a second, native-only command status.
        if "CONTINUE_AFTER_QUEUE" in json.dumps(body["input"]):
            return complete(handler, body, wire, lock)
        prompt = "STOP_SECOND_STATE"
    replay = last.get("encrypted_content") == "REPLAY_REASONING"
    if not replay and "STOP_SECOND" not in prompt and last.get("call_id") != "call_stop":
        return complete(handler, body, wire, lock)
    row = {"body": body, "headers": {name: handler.headers[name]
           for name in ("session-id", "thread-id", "x-codex-window-id")}}
    with lock:
        wire.append(row)
    handler.send_response(200)
    handler.send_header("Content-Type", "text/event-stream")
    handler.end_headers()
    if "STOP_SECOND_WITH_TOOL" in prompt or "STOP_SECOND_QUEUE_TOOL" in prompt:
        item = {"type": "function_call", "id": "fc_stop", "call_id": "call_stop",
                "namespace": "functions", "name": "exec", "status": "completed",
                "arguments": json.dumps({"input": 'text("SYNTHETIC_RESULT");'})}
        if "STOP_SECOND_QUEUE_TOOL" in prompt:
            item.update(name="client_echo", arguments="{}")
        elif "STOP_SECOND_WITH_TOOL_screen" in prompt:
            item.update(name="__relay_client_computer_preview", arguments=json.dumps({
                "action": {"type": "screenshot"}, "pending_safety_checks": [{"id": "check1", "message": "review"}]}))
        elif "STOP_SECOND_WITH_TOOL_video" in prompt:
            item.update(name="__relay_client_video_read", arguments=json.dumps({
                "video_id": "clip", "start_seconds": 1, "end_seconds": 2, "modalities": ["frames", "audio"],
                "frames": {"fps": 1, "size": {"width": 16, "height": 16}}}))
        elif "STOP_SECOND_WITH_TOOL_shell" in prompt:
            item.update(name="__relay_client_shell", arguments=json.dumps({"action": {"commands": ["test"]}}))
        events = [{"type": "response.output_item.done", "output_index": 0, "item": item},
                  {"type": "response.completed", "response": {"id": "resp_before_stop", "status": "completed",
                   "output": [item], "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}}}]
        handler.wfile.write("".join(f"data: {json.dumps(e)}\n\n" for e in events).encode())
        return
    row["release"] = release = threading.Event()
    if silent:
        row["silent"] = True
        handler.wfile.write(b': waiting\n\n')
        handler.wfile.flush()
        release.wait(50)
        return
    events = [
        {"type": "response.created", "response": {"id": "resp_stop", "object": "response",
                                                  "status": "in_progress", "output": []}},
        {"type": "response.output_item.added", "output_index": 0, "item": {"type": "message",
         "id": "msg_stop", "role": "assistant", "content": [], "status": "in_progress"}},
        {"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
         "item_id": "msg_stop", "delta": "UNFINISHED_PARTIAL"},
    ]
    if replay:
        # An upstream item being sampled is not a completed RPC tool callback.
        events[1:] = [{"type": "response.output_item.added", "output_index": 0,
                       "item": {"type": "function_call", "id": "fc_partial", "name": "echo",
                                "call_id": "unpublished", "arguments": "", "status": "in_progress"}}]
    handler.wfile.write("".join(f"data: {json.dumps(e)}\n\n" for e in events).encode())
    handler.wfile.flush()
    release.wait(50 if "STOP_SECOND_TIMEOUT" in prompt else 20)


def check_timeout_retry(key, admin, wire):
    # A parked call has already consumed the result when sampling stalls.
    # A second client request must not re-inject it or answer the callback again.
    opts = {"model": "gpt-6.3-astra", "client_metadata": {"thread_id": "timeout-retry"},
            "tools": [{"type": "custom", "name": "exec", "format": {"type": "text"}}]}
    history = [{"role": "user", "content": "STOP_SECOND_WITH_TOOL_timeout"}]
    start = len(wire)
    history.extend(admin("/v1/responses", {**opts, "input": history}, key)["output"])
    history.append({"type": "custom_tool_call_output", "call_id": "call_stop", "output": [
        {"type": "input_text", "text": text} for text in ("SILENT_TOOL_RESULT", "stdout", "exit 0")]})
    try:
        with admin("/v1/responses", {**opts, "stream": True, "input": history}, key, streaming=True) as stream:
            data = stream.read()
        assert b"UPSTREAM_TIMEOUT" in data and b"response.failed" in data
        assert len(wire) == start + 2, "relay retried the timed-out request"
    finally:
        for row in wire[start:]:
            if "release" in row:
                row.pop("release").set()
    assert admin("/v1/responses", {**opts, "input": history}, key)["status"] == "completed"
    first, failed, retried = [r["body"] for r in wire[start:]]
    records = [r for r in admin("/api/statistics")["records"] if r["action"] == "responses"][:3]
    assert [r["status"] for r in records] == ["succeeded", "failed", "succeeded"]
    assert records[1]["nativeExecution"]["reason"] == "reused_tool"
    execution = records[0]["nativeExecution"]
    assert execution["reason"] == "reused_thread", execution
    assert first["prompt_cache_key"] == failed["prompt_cache_key"] == retried["prompt_cache_key"]
    assert failed["input"] == retried["input"]
    assert json.dumps(retried["input"]).count("SILENT_TOOL_RESULT") == 1
    return execution["reason"]


def check_timeout_rebuild(key, admin, wire):
    opts = {"model": "gpt-6.3-astra", "client_metadata": {"thread_id": "timeout-rebuild"}}
    history = [{"role": "user", "content": "FIRST_TIMEOUT"}]
    start = len(wire)
    history.extend(admin("/v1/responses", {**opts, "input": history}, key)["output"])
    history.append({"role": "user", "content": "STOP_SECOND_TIMEOUT"})
    try:
        with admin("/v1/responses", {**opts, "stream": True, "input": history}, key, streaming=True) as stream:
            data = stream.read()
        assert b"UPSTREAM_TIMEOUT" in data and b"response.failed" in data
    finally:
        for row in wire[start:]:
            if "release" in row:
                row.pop("release").set()
    history.append({"role": "user", "content": "CONTINUE_AFTER_TIMEOUT"})
    assert admin("/v1/responses", {**opts, "input": history}, key)["status"] == "completed"
    first, failed, rebuilt = [row["body"] for row in wire[start:]]
    assert first["prompt_cache_key"] == failed["prompt_cache_key"] != rebuilt["prompt_cache_key"]
    assert "UNFINISHED_PARTIAL" not in json.dumps(rebuilt["input"])
    records = [r for r in admin("/api/statistics")["records"] if r["action"] == "responses"][:3]
    assert [r["status"] for r in records] == ["succeeded", "failed", "succeeded"]
    execution = records[0]["nativeExecution"]
    assert execution["thread"] == "rebuilt" and execution["reason"] == "timeout_thread_closed", execution
    return execution["reason"]


def check_reasoning_replay(key, admin, wire, reuse):
    # The desktop retries with the last sealed reasoning item after a stream
    # failure, then appends its own abort marker and a user message on resume.
    history = [{"role": "user", "content": "REPLAY_FIRST"},
               {"type": "configuration_update", "reasoning": {"effort": "high"}},
               {"role": "assistant", "id": "msg_comment", "phase": "commentary", "content": "checking"},
               {"type": "function_call", "name": "echo", "call_id": "prior", "arguments": "{}"},
               {"type": "function_call_output", "call_id": "prior", "output": [{"type": "input_text", "text": "done"}]},
               {"type": "reasoning", "id": "rs_retry", "summary": [], "encrypted_content": "REPLAY_REASONING"}]
    opts = {"model": "gpt-6.1-sol", "client_metadata": {"thread_id": "reasoning-replay"},
            "tools": [{"type": "function", "name": "echo", "parameters": {"type": "object"}}]}
    start = len(wire)
    deadline = time.monotonic() + 20
    with admin("/v1/responses", {**opts, "stream": True, "input": history}, key, streaming=True) as stream:
        assert stream.status == 200
        while len(wire) == start or "release" not in wire[start]:
            assert time.monotonic() < deadline, "Replay did not reach the model"
            time.sleep(.05)
    try:
        while admin("/api/operations")["active"]:
            assert time.monotonic() < deadline, "Disconnected replay not released"
            time.sleep(.05)
    finally:
        wire[start].pop("release").set()
    history.extend([{"role": "developer", "content": "<turn_aborted>stopped</turn_aborted>"},
                    {"role": "user", "content": "CONTINUE_AFTER_REPLAY"}])
    assert admin("/v1/responses", {**opts, "input": history}, key)["status"] == "completed"
    assert len(wire) == start + 2, "Unexpected model submission"
    before, after = [row["body"] for row in wire[start:]]
    assert (before["prompt_cache_key"] == after["prompt_cache_key"]) == reuse, "Lost replay thread"
    if reuse:
        assert after["input"][:len(before["input"])] == before["input"]
    sent = json.dumps(after["input"])
    assert "unpublished" not in sent and sent.count("REPLAY_REASONING") == sent.count("<turn_aborted>") == 1
    records = admin("/api/statistics")["records"][:2]
    assert [r["status"] for r in records] == ["succeeded", "cancelled"]
    if reuse:
        assert records[0]["nativeExecution"]["reason"] == "reused_thread"
    return {"reused_after_stop": reuse}


def disconnect_after_partial(key, admin, wire, start, opts, history):
    try:
        with admin("/v1/responses", {**opts, "stream": True, "input": history}, key, streaming=True) as stream:
            assert any(b"UNFINISHED_PARTIAL" in line for line in stream), "missing partial output"
        deadline = time.monotonic() + 15
        while admin("/api/operations")["active"]:
            assert time.monotonic() < deadline, "cancelled turn did not release its lease"
            time.sleep(.05)
    finally:
        for row in wire[start:]:
            if "release" in row:
                row.pop("release").set()


def check_media_interrupt(key, admin, wire, case, audio):
    # A desktop steer closes the old SSE request and sends the same history
    # with a new user message, without necessarily adding an abort marker.
    start = len(wire)
    opts = {"model": "gpt-6.3-astra", "client_metadata": {"thread_id": "media-" + case},
            "tools": [{"type": "custom", "name": "exec", "format": {"type": "text"}}]}
    if case == "audio_effort":
        opts["reasoning"] = {"effort": "medium"}
    history = [{"role": "user", "content": "STOP_SECOND_WITH_TOOL"}]
    yielded = admin("/v1/responses", {**opts, "input": history}, key)
    assert yielded["output"][-1]["type"] == "custom_tool_call" and yielded["output"][-1]["call_id"] == "call_stop"
    history.extend(yielded["output"])
    image = {"type": "input_image", "image_url": PNG}
    if case != "default_image":
        image["detail"] = "original"
    parts = []
    if case not in ("audio", "audio_effort"):
        parts.extend([{"type": "input_text", "text": "first"}, {"type": "input_text", "text": "second"}, image])
    if case in ("audio", "audio_effort", "mixed"):
        parts.append({"type": "input_audio", "audio_url": audio})
    history.append({"type": "custom_tool_call_output", "call_id": "call_stop", "output": parts})
    disconnect_after_partial(key, admin, wire, start, opts, history)
    if case == "edited_detail":
        image.pop("detail")
    if case == "audio_effort":
        opts["reasoning"] = {"effort": "high"}
    history.append({"role": "user", "content": "CONTINUE_AFTER_MEDIA"})
    assert admin("/v1/responses", {**opts, "input": history}, key)["status"] == "completed"
    assert len(wire) == start + 3, "unexpected model replay"
    first, before, after = [r["body"] for r in wire[start:]]
    assert first["prompt_cache_key"] == before["prompt_cache_key"]
    if case == "audio_effort":
        assert before["reasoning"]["effort"] == "medium" and after["reasoning"]["effort"] == "high"
    reuse = case != "edited_detail"
    assert (before["prompt_cache_key"] == after["prompt_cache_key"]) == reuse, case
    if reuse:
        assert after["input"][:len(before["input"])] == before["input"], case
    assert "UNFINISHED_PARTIAL" not in json.dumps(after["input"])
    outputs = [i["output"] for i in after["input"] if i.get("call_id") == "call_stop" and "output" in i]
    assert len(outputs) == 1 and len(outputs[0]) == len(parts), case
    for actual, expected in zip(outputs[0], parts):
        if expected["type"] == "input_image":
            # Responses Lite omits detail on the wire, even for original images.
            assert actual["type"] == "input_image" and actual["image_url"] == expected["image_url"]
        else:
            assert actual == expected, case
    records = [r for r in admin("/api/statistics")["records"] if r["action"] == "responses"][:3]
    assert [r["status"] for r in records] == ["succeeded", "cancelled", "succeeded"]
    reason = records[0]["nativeExecution"]["reason"]
    assert reason == ("reused_thread" if reuse else "history_changed"), (case, reason)
    return reason


def check_mixed_interrupt(key, admin, wire, case, audio):
    start = len(wire)
    opts = {"model": "gpt-6.3-astra", "client_metadata": {"thread_id": "mixed-" + case}}
    history = []
    image = {"type": "input_image", "image_url": PNG}
    recording = {"type": "input_audio", "audio_url": audio}
    if case in ("screen", "video", "shell", "queued"):
        prompt = [{"type": "input_text", "text": "STOP_SECOND_WITH_TOOL_" + case}]
        if case == "screen":
            tool = {"type": "computer_use_preview", "display_width": 16, "display_height": 16, "environment": "browser"}
            result = {"type": "computer_call_output", "acknowledged_safety_checks": [{"id": "check1"}],
                      "output": {"type": "computer_screenshot", "image_url": PNG}}
        elif case == "video":
            tool = {"type": "video_read", "execution": "client"}
            prompt.append({"type": "input_video_reference", "execution": "client", "video_id": "clip"})
            result = {"type": "video_read_call_output", "execution": "client", "status": "completed",
                      "output": {"frames": [{"timestamp_seconds": 1, "image_url": PNG}],
                                 "audio": {"start_seconds": 1, "audio_url": audio}}}
        elif case == "shell":
            tool = {"type": "shell", "environment": {"type": "local"}}
            result = {"type": "shell_call_output", "output": [
                {"stdout": "result", "stderr": "warning", "outcome": {"type": "exit", "exit_code": 0}}]}
        else:
            tool = {"type": "custom", "name": "exec", "format": {"type": "text"}}
            result = {"type": "custom_tool_call_output", "output": "queued result"}
        opts["tools"] = [tool]
        history.append({"role": "user", "content": prompt})
        yielded = admin("/v1/responses", {**opts, "input": history}, key)
        assert yielded["output"][-1]["type"] + "_output" == result["type"], case
        history.extend(yielded["output"])
        history.append({**result, "call_id": "call_stop"})
    if case in ("image", "audio", "mixed", "queued", "edited"):
        parts = [{"type": "input_text", "text": "STOP_SECOND_USER"}]
        if case != "audio":
            parts.append(image)
        if case != "image":
            parts.append(recording)
        history.append({"role": "user", "content": parts})
    disconnect_after_partial(key, admin, wire, start, opts, history)
    if case == "edited":
        parts.reverse()
    history.append({"role": "user", "content": "CONTINUE_AFTER_MIXED"})
    assert admin("/v1/responses", {**opts, "input": history}, key)["status"] == "completed"
    rows = wire[start:]
    with_tool = "tools" in opts
    assert len(rows) == 2 + int(with_tool), case
    before, after = [r["body"] for r in rows[-2:]]
    reuse = case != "edited"
    assert (before["prompt_cache_key"] == after["prompt_cache_key"]) == reuse, case
    if reuse:
        assert after["input"][:len(before["input"])] == before["input"], case
    sent = json.dumps(after["input"])
    assert "UNFINISHED_PARTIAL" not in sent and sent.count("CONTINUE_AFTER_MIXED") == 1
    assert sent.count(PNG) == int(case not in ("audio", "shell")), case
    assert sent.count(audio) == int(case not in ("image", "screen", "shell")), case
    records = [r for r in admin("/api/statistics")["records"] if r["action"] == "responses"][:2]
    assert [r["status"] for r in records] == ["succeeded", "cancelled"]
    if with_tool:
        assert records[1]["nativeExecution"]["reason"] == "reused_tool", case
    reason = records[0]["nativeExecution"]["reason"]
    assert reason == ("reused_thread" if reuse else "history_changed"), (case, reason)
    return reason


def check_queued_interrupt(key, admin, wire, case):
    # Submit the callback and desktop command state together. Stop before the
    # assistant finishes, then replay exactly what the client actually saw.
    start = len(wire)
    opts = {"model": "gpt-6.1-sol", "client_metadata": {"thread_id": "queue-" + case},
            "tools": [{"type": "function", "name": "client_echo", "parameters": {"type": "object"}}]}
    history = [{"role": "user", "content": "STOP_SECOND_QUEUE_TOOL"}]
    yielded = admin("/v1/responses", {**opts, "input": history}, key)
    assert yielded["status"] == "completed" and yielded["output"][-1]["call_id"] == "call_stop"
    history.extend(yielded["output"])
    history.append({"type": "function_call_output", "call_id": "call_stop", "output": "QUEUE_RESULT"})
    state = {"type": "message", "id": "msg_state", "role": "developer",
             "content": [{"type": "input_text", "text": "STOP_SECOND_STATE"}],
             "internal_chat_message_metadata_passthrough": {"turn_id": "prior", "create_time": 1234.5}}
    if case == "command_state":
        state["content"][0]["text"] = "<command_sessions>running 17</command_sessions>"
        state["internal_chat_message_metadata_passthrough"].update(
            content_item_kinds=["exec.command_sessions"],
            content_item_metadata=[{"provenance": {"type": "harness", "hook": False}}])
    history.append(state)
    if case == "user":
        history.append({"role": "user", "content": "STOP_SECOND_QUEUED_USER"})
    if case == "mail":
        history.append({"type": "agent_message", "id": "mail", "author": "/root/a", "recipient": "/root",
                        "content": [{"type": "input_text", "text": "update"},
                                    {"type": "encrypted_content", "encrypted_content": "opaque-update"}]})
    if case == "unverified":
        # No raw input echo exists for a settings change. A cancelled turn
        # containing one must close, even if all the visible text was echoed.
        history.append({"type": "configuration_update", "reasoning": {"effort": "low"}})
    disconnect_after_partial(key, admin, wire, start, opts, history)
    if case == "edited":
        state["content"][0]["text"] = "EDITED_STATE"
    history.extend([{"role": "developer", "content": "<turn_aborted>stopped</turn_aborted>"},
                    {"role": "user", "content": "CONTINUE_AFTER_QUEUE"}])
    assert admin("/v1/responses", {**opts, "input": history}, key)["status"] == "completed"
    rows = wire[start:]
    assert len(rows) == 3, "unexpected model replay"
    first, before, after = [row["body"] for row in rows]
    assert first["prompt_cache_key"] == before["prompt_cache_key"]
    # A native-only status after msg_state cannot be treated as a client echo.
    extra_status = case == "command_state" and before["input"][-1].get("id") != "msg_state"
    reuse = case not in ("edited", "unverified") and not extra_status
    records = [r for r in admin("/api/statistics")["records"] if r["action"] == "responses"][:3]
    assert [r["status"] for r in records] == ["succeeded", "cancelled", "succeeded"]
    reason = records[0]["nativeExecution"]["reason"]
    expected = "history_changed" if case == "edited" else "reused_thread" if reuse else "interrupted_thread_closed"
    assert reason == expected, (case, reason)
    assert (before["prompt_cache_key"] == after["prompt_cache_key"]) == reuse, case
    if reuse:
        assert after["input"][:len(before["input"])] == before["input"]
    sent = json.dumps(after["input"])
    assert "UNFINISHED_PARTIAL" not in sent and sent.count("QUEUE_RESULT") == sent.count("<turn_aborted>") == 1
    assert sent.count(state["content"][0]["text"]) == 1
    assert sent.count("STOP_SECOND_QUEUED_USER") == int(case == "user")
    assert sent.count("opaque-update") == int(case == "mail")
    return reason


def check(work, base, key, admin, wire):
    installation = json.loads((work / ".cache/launch-config.json").read_bytes())
    reuse = os.environ.get("BRIDGE_NATIVE_CACHE_REUSE", "1") != "0"
    result = {"reasoning_replay": check_reasoning_replay(key, admin, wire, reuse)}
    if reuse:
        from test_native_cache_desktop import audio_fixture
        audio = audio_fixture(work / "interrupt.wav")
        result["mixed"] = {case: check_mixed_interrupt(key, admin, wire, case, audio)
                           for case in ("image", "audio", "mixed", "queued", "edited", "screen", "video", "shell")}
        result["media_after_tool"] = {case: check_media_interrupt(key, admin, wire, case, audio)
                                      for case in ("default_image", "original_image", "audio", "audio_effort", "mixed", "edited_detail")}
        if os.environ.get("BRIDGE_NATIVE_OUTPUT_IDLE_SECS") == "30":
            result["timeout_retry"] = check_timeout_retry(key, admin, wire)
            result["timeout_rebuild"] = check_timeout_rebuild(key, admin, wire)
        result["queued_after_tool"] = {case: check_queued_interrupt(key, admin, wire, case)
                                       for case in ("state", "user", "mail", "edited", "unverified", "command_state")}
    modes = ("explicit", "ws_disconnect", "sse_disconnect",
             "tool_explicit", "tool_ws_disconnect", "tool_sse_disconnect")
    # With reuse disabled there is no retained compressed window to interrupt.
    for mode in modes + (tuple("compact_" + m for m in modes) if reuse else ()):
        compact = mode.startswith("compact_")
        tool = "tool_" in mode
        start = len(wire)
        with tempfile.TemporaryDirectory(dir=work) as directory:
            home = Path(directory)
            workspace = home / "workspace"
            workspace.mkdir()
            config = render(base, key, True, not mode.endswith("sse_disconnect"))
            if mode.endswith("ws_disconnect"):
                config = config.replace("interrupt_on_cancel = true", "interrupt_on_cancel = false")
            (home / "config.toml").write_text(config + "enable_request_compression=false\n", encoding="utf-8")
            client = Native(installation, home, workspace, subprocess.DEVNULL, isolated=True, timeout=20)
            try:
                client.start(installation, workspace, "gpt-6.1-sol", "OpenAI", {
                    "features.skip_host_skill_discovery": False, "web_search": "disabled",
                    "features.image_generation": False, "features.code_mode_host": tool,
                    "features.code_mode": {"enabled": tool}})
                # Exceed only the inner process's pre-sampling compaction limit.
                client.begin("FIRST_TURN" + (" fixture" * 40000 if compact else ""))
                assert client.finish()["status"] == "completed"
                client.begin("STOP_SECOND_WITH_TOOL" if tool else "STOP_SECOND")
                deadline = time.monotonic() + 15
                while not any(e.get("method") == "item/agentMessage/delta" for e in client.events):
                    client.next(deadline - time.monotonic())
                client.rpc("turn/interrupt", {"threadId": client.thread, "turnId": client.turn})
                assert client.finish()["status"] == "interrupted"
                for prompt in ("CONTINUE_THIRD", "CONTINUE_FOURTH"):
                    client.begin(prompt)
                    assert client.finish()["status"] == "completed"
            finally:
                for row in wire[start:]:
                    if "release" in row:
                        row.pop("release").set()
                client.close()
        rows = wire[start:]
        if compact:
            assert rows[0]["body"]["input"][-1]["type"] == "compaction_trigger"
            assert rows[0]["body"]["prompt_cache_key"] == rows[1]["body"]["prompt_cache_key"]
            rows = rows[1:]
        assert len(rows) == (5 if tool else 4), (mode, "unexpected resubmission or compaction", len(rows))
        keys = [r["body"]["prompt_cache_key"] for r in rows]
        for row, cache_key in zip(rows, keys):
            headers = row["headers"]
            assert cache_key == headers["thread-id"] == headers["session-id"]
            assert headers["x-codex-window-id"] == cache_key + (":1" if compact else ":0")
            if compact:
                assert sum(i["type"] == "compaction" for i in row["body"]["input"]) == 1
        assert (keys[-3] == keys[-2]) == reuse, (mode, len(set(keys)))
        if reuse:
            assert len(set(keys)) == 1
            before = rows[-3]["body"]["input"]
            assert rows[-2]["body"]["input"][:len(before)] == before
        for row in rows[-2:]:
            if tool:
                results = [v for v in row["body"]["input"] if v.get("call_id") == "call_stop"]
                assert len(results) == 2 and "SYNTHETIC_RESULT" in json.dumps(results[1]["output"])
            history = json.dumps(row["body"]["input"])
            assert "UNFINISHED_PARTIAL" not in history
            for marker in ("FIRST_TURN", "STOP_SECOND", "<turn_aborted>", "CONTINUE_THIRD"):
                assert history.count(marker) == 1, marker
        records = [r for r in admin("/api/statistics")["records"] if r["action"] == "responses"][:len(rows)]
        assert sorted(r["status"] for r in records) == ["cancelled"] + ["succeeded"] * (len(rows) - 1)
        # The compressed window is inherited, not compacted again on each request.
        native = [r["nativeExecution"] for r in reversed(records)]
        assert [n["autoCompaction"] for n in native] == [compact] + [False] * (len(rows) - 1), (mode, native)
        if reuse:
            assert [n["thread"] for n in native] == ["new"] + ["reused"] * (len(rows) - 1), (mode, native)
        assert any(r.get("errorCode") == "REQUEST_INTERRUPTED" for r in records) == mode.endswith("explicit")
        assert admin("/api/operations")["active"] == 0
        result[mode] = {"native_threads": len(set(keys)), "reused_after_stop": keys[-3] == keys[-2]}
    return result
