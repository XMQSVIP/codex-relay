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


def respond(handler, body, wire, lock):
    if "STOP_SECOND" not in json.dumps(body["input"][-1]):
        return complete(handler, body, wire, lock)
    release = threading.Event()
    with lock:
        wire.append({"body": body, "release": release, "headers": {name: handler.headers[name]
                     for name in ("session-id", "thread-id", "x-codex-window-id")}})
    handler.send_response(200)
    handler.send_header("Content-Type", "text/event-stream")
    handler.end_headers()
    events = [
        {"type": "response.created", "response": {"id": "resp_stop", "object": "response",
                                                  "status": "in_progress", "output": []}},
        {"type": "response.output_item.added", "output_index": 0, "item": {"type": "message",
         "id": "msg_stop", "role": "assistant", "content": [], "status": "in_progress"}},
        {"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
         "item_id": "msg_stop", "delta": "UNFINISHED_PARTIAL"},
    ]
    handler.wfile.write("".join(f"data: {json.dumps(e)}\n\n" for e in events).encode())
    handler.wfile.flush()
    release.wait(20)


def check(work, base, key, admin, wire):
    installation = json.loads((work / ".cache/launch-config.json").read_bytes())
    reuse = os.environ.get("BRIDGE_NATIVE_CACHE_REUSE", "1") != "0"
    result = {}
    for mode in ("explicit", "ws_disconnect", "sse_disconnect"):
        start = len(wire)
        with tempfile.TemporaryDirectory(dir=work) as directory:
            home = Path(directory)
            workspace = home / "workspace"
            workspace.mkdir()
            config = render(base, key, True, mode != "sse_disconnect")
            if mode == "ws_disconnect":
                config = config.replace("interrupt_on_cancel = true", "interrupt_on_cancel = false")
            (home / "config.toml").write_text(config + "enable_request_compression=false\n", encoding="utf-8")
            client = Native(installation, home, workspace, subprocess.DEVNULL, isolated=True, timeout=20)
            try:
                client.start(installation, workspace, "gpt-6.1-sol", "OpenAI", {
                    "features.skip_host_skill_discovery": False, "web_search": "disabled",
                    "features.image_generation": False})
                client.begin("FIRST_TURN")
                assert client.finish()["status"] == "completed"
                client.begin("STOP_SECOND")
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
        assert len(rows) == 4, "No resubmission on interrupt"
        keys = [r["body"]["prompt_cache_key"] for r in rows]
        for row, cache_key in zip(rows, keys):
            headers = row["headers"]
            assert cache_key == headers["thread-id"] == headers["session-id"]
            assert headers["x-codex-window-id"] == cache_key + ":0"
        assert (keys[1] == keys[2]) == reuse, (mode, len(set(keys)))
        if reuse:
            assert keys[0] == keys[1] and keys[2] == keys[3]
        for row in rows[2:]:
            history = json.dumps(row["body"]["input"])
            assert "UNFINISHED_PARTIAL" not in history
            for marker in ("FIRST_TURN", "STOP_SECOND", "<turn_aborted>", "CONTINUE_THIRD"):
                assert history.count(marker) == 1, marker
        records = [r for r in admin("/api/statistics")["records"] if r["action"] == "responses"][:4]
        assert sorted(r["status"] for r in records) == ["cancelled"] + ["succeeded"] * 3
        assert any(r.get("errorCode") == "REQUEST_INTERRUPTED" for r in records) == (mode == "explicit")
        assert admin("/api/operations")["active"] == 0
        result[mode] = {"native_threads": len(set(keys)), "reused_after_stop": keys[1] == keys[2]}
    return result
