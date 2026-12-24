"""Installed app-server, synthetic ChatGPT login and a loopback Responses provider."""
import json
from pathlib import Path
import subprocess


PRIVATE = "synthetic-private-id-"


def capture(headers, body):
    # Compare the header and body in memory. Never save authorization headers.
    metadata = body["client_metadata"]
    turn = json.loads(headers["x-codex-turn-metadata"])
    session = headers["session-id"]
    return {
        "client_id_forwarded": PRIVATE in json.dumps(body) or any(PRIVATE in v for v in headers.values()),
        "matching_turn": turn == json.loads(metadata["x-codex-turn-metadata"]),
        "matching_installation": turn["installation_id"] == metadata["x-codex-installation-id"],
        "installation": turn["installation_id"],
        "matching_session": session == headers["thread-id"] == turn["thread_id"] == turn["session_id"]
                            == metadata["thread_id"] == metadata["session_id"] == body["prompt_cache_key"],
        "session": session,
        "tag": turn.get("custom_tag"),
    }


def check(work, base, account, a, b, request, unblock, wire):
    def send(marker, key, *, websocket=False):
        unblock(marker)
        turn = {name: PRIVATE + marker for name in (
            "device_id", "deviceId", "installation_id", "installationId", "x-codex-installation-id",
            "session_id", "thread_id", "window_id", "turn_id")}
        turn["custom_tag"] = marker
        body = {"model": "gpt-6.1-sol", "input": marker,
                "client_metadata": {"x-codex-turn-metadata": json.dumps(turn)}}
        if websocket:
            script = Path(__file__).with_name("test_native_cache_websocket.mjs")
            subprocess.run(["node", str(script), base, key, "device-metadata", json.dumps(body)],
                           check=True, timeout=60, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        else:
            result = request("/v1/responses", body, key)
            assert result["status"] == "completed"

    send("concurrency-A", a)
    send("concurrency-B", b, websocket=True)
    for enabled in (False, True):
        request(f"/api/accounts/{account}/activation", {"revision": request("/api/operations")["revision"],
                                                        "enabled": enabled})
    send("concurrency-C", a)
    pids = [json.loads(line)["nativeProcessId"] for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
            if '"event":"request_preflight"' in line]
    assert len(pids) == 3 and all(pids) and pids[0] == pids[1] != pids[2], pids
    assert [row["tag"] for row in wire] == ["concurrency-A", "concurrency-B", "concurrency-C"]
    assert not any(row["client_id_forwarded"] for row in wire), "client identity reached the model provider"
    assert all(row["matching_turn"] and row["matching_installation"] and row["matching_session"] for row in wire)
    assert wire[0]["installation"] and len({row["installation"] for row in wire}) == 1
    assert all(row["session"] for row in wire) and len({row["session"] for row in wire}) == 3
    return {"synthetic_requests": len(wire), "transports": ["http", "websocket"], "shared_process_restarted": True,
            "stable_installation": True, "independent_sessions": True, "client_ids_forwarded": False}
