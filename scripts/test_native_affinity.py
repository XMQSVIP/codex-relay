"""Admission affinity and identity acceptance using isolated installed app-servers."""
import json
import subprocess
from pathlib import Path


def check_affinity(work, base, key, request, pool, wait, seen, unblock, wire, account_id):
    group = "00000000-0000-0000-0000-000000000000"
    second = request("/api/accounts", {"name": "affinity-second", "nativeConfig": True})["id"]
    # The harness already enabled the first route. Re-enabling it during
    # prewarming races its maintenance lease and can return HTTP 429.
    ops = request("/api/operations")
    request(f"/api/accounts/{second}/route", {"revision": ops["revision"], "enabled": True})
    for account in (account_id, second):
        ops = request("/api/operations")
        request(f"/api/accounts/{account}/policy", {"revision": ops["revision"], "enabled": True,
                "groupIds": [group], "maxConcurrency": 1})

    def both_ready():
        events = (work / "gateway.log").read_text(encoding="utf-8").splitlines()
        ready = {json.loads(line)["accountId"] for line in events if '"event":"native_standby_ready"' in line}
        return {account_id, second} <= ready and request("/api/operations")["active"] == 0

    wait(both_ready)

    def records():
        return [row for row in request("/api/statistics")["records"] if row["action"] == "responses"]

    def send(marker, thread, parent=None, history=None, *, model="gpt-6.1-sol", effort=None):
        turn = {"session_id": thread, "thread_id": thread, "window_id": thread + ":0"}
        metadata = {"thread_id": thread, "x-codex-turn-metadata": json.dumps(turn)}
        if parent:
            metadata["parent_thread_id"] = parent
        body = {"model": model, "input": history or marker, "client_metadata": metadata,
                "prompt_cache_key": thread, "stream": False}
        if effort:
            body["reasoning"] = {"effort": effort}
        return request("/v1/responses", body, key)

    def latest_new(before):
        added = [row for row in records() if row["id"] not in before]
        assert len(added) == 1, added
        return added[0]

    first = pool.submit(send, "concurrency-A", "root")
    wait(lambda: seen("concurrency-A"))
    root_record = records()[0]
    home = root_record["accountId"]
    before = {row["id"] for row in records()}
    spill = pool.submit(send, "concurrency-B", "root")
    wait(lambda: seen("concurrency-B"))
    assert not first.done(), "binding must exist before the first response completes"
    unblock("concurrency-B")
    spill.result(timeout=60)
    spill_record = latest_new(before)
    assert spill_record["accountId"] != home
    assert spill_record["waitMs"] >= 4900, "default affinity wait was bypassed"
    # Both requests name the same client thread. Each account must use its
    # own app-server session and cache key, even during concurrent spillover.
    assert len(wire) == 2
    for field in ("session_id", "thread_id", "x-codex-window-id"):
        values = {entry["body"]["client_metadata"][field] for entry in wire}
        assert len(values) == 2 and not values.intersection({"root", "root:0", None}), field
    assert wire[0]["session"] != wire[1]["session"]
    assert wire[0]["body"]["prompt_cache_key"] != wire[1]["body"]["prompt_cache_key"]

    before = {row["id"] for row in records()}
    child = pool.submit(send, "concurrency-C", "child", "root")
    wait(lambda: seen("concurrency-C"))
    unblock("concurrency-C")
    child_answer = child.result(timeout=60)
    child_record = latest_new(before)
    assert child_record["accountId"] != home, "child must spill over after the parent wait"
    assert child_record["waitMs"] >= 4900, "new child bypassed the default affinity wait"

    # A sibling whose parent becomes available during the wait inherits that
    # account, without claiming the parent's native thread or another slot.
    before = {row["id"] for row in records()}
    sibling = pool.submit(send, "concurrency-D", "sibling", "root", effort="disabled")
    wait(lambda: request("/api/operations")["queued"] == 1)
    assert not seen("concurrency-D") and request("/api/operations")["active"] == 1
    unblock("concurrency-A")
    root_answer = first.result(timeout=60)
    wait(lambda: seen("concurrency-D"))
    unblock("concurrency-D")
    sibling.result(timeout=60)
    sibling_record = latest_new(before)
    assert sibling_record["accountId"] == home
    assert sibling_record["scheduling"]["mode"] == "softAffinity"
    assert wire[-1]["body"]["reasoning"]["effort"] == "disabled"

    before = {row["id"] for row in records()}
    root_history = [{"role": "user", "content": "concurrency-A"}, *root_answer["output"],
                    {"role": "user", "content": "concurrency-A"}]
    answer = send("concurrency-A", "root", history=root_history)
    returned = latest_new(before)
    root_record = next(row for row in records() if row["id"] == root_record["id"])
    assert returned["accountId"] == home
    assert returned["nativeThreadId"] == root_record["nativeThreadId"]
    assert sibling_record["nativeThreadId"] != root_record["nativeThreadId"]

    before = {row["id"] for row in records()}
    child_history = [{"role": "user", "content": "concurrency-C"}, *child_answer["output"],
                     {"role": "user", "content": "concurrency-C"}]
    send("concurrency-C", "child", "root", child_history)
    child_returned = latest_new(before)
    assert child_returned["accountId"] == child_record["accountId"]
    assert child_returned["nativeThreadId"] == child_record["nativeThreadId"]

    # A fresh child inherits the available parent, but cannot take its thread.
    before = {row["id"] for row in records()}
    send("concurrency-A", "fork", "root", root_history)
    fork = latest_new(before)
    assert fork["accountId"] == home
    assert fork["nativeThreadId"] != returned["nativeThreadId"]
    assert len(wire) == 7, "a model request must be sent exactly once per HTTP request"
    for marker in ("concurrency-A", "concurrency-C"):
        entries = [entry for entry in wire if entry["marker"] == marker][:2]
        assert entries[0]["session"] == entries[1]["session"]
        assert entries[0]["body"]["prompt_cache_key"] == entries[1]["body"]["prompt_cache_key"]
        prefix = entries[0]["body"]["input"]
        assert entries[1]["body"]["input"][:len(prefix)] == prefix

    # Check the scheduling decision too: round-robin could pick the same account by chance.
    for model in ("gpt-6-luna", "gpt-6.1-sol"):
        before = {row["id"] for row in records()}
        root_history.extend([*answer["output"], {"role": "user", "content": "concurrency-A"}])
        answer = send("concurrency-A", "root", history=root_history, model=model, effort="low")
        switched = latest_new(before)
        assert switched["scheduling"]["mode"] == "softAffinity", switched["scheduling"]
        assert switched["accountId"] == home
        assert switched["nativeThreadId"] == root_record["nativeThreadId"]
        assert wire[-1]["body"]["model"] == model
    assert len(wire) == 9

    unblock("concurrency-desktop")
    result = subprocess.run(["node", str(Path(__file__).with_name("test_native_cache_websocket.mjs")),
                             base, key, "identity"], capture_output=True, text=True, encoding="utf-8", timeout=150,
                            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    assert result.returncode == 0, result.stdout + result.stderr
    assert len(wire) == 12
    return {"first_admission_and_spillover": "passed", "independent_child_home": "passed",
            "child_spillover_wait_ms": child_record["waitMs"], "child_inherited_after_release": "passed",
            "spillover_wait_ms": spill_record["waitMs"], "model_switch_and_return": "passed",
            "parent_inheritance_and_thread_isolation": "passed", "websocket_frame_identity": "passed",
            "model_requests": len(wire), "real_model_calls": 0}
