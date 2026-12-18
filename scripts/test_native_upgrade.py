"""Swap only an isolated forwarding executable. All inference stays on localhost."""
import hashlib
import json
import os
import shlex
import subprocess
import urllib.error


def replace(work, target, revision):
    stage = work / "codex.next"
    stage.write_text(f'#!/bin/sh\n# fixture {revision}\nexec {shlex.quote(target)} "$@"\n', encoding="utf-8")
    stage.chmod(0o700)
    executable = work / "codex"
    stage.replace(executable)
    return executable, hashlib.sha256(executable.read_bytes()).hexdigest()


def prepare(work, installation, relay, env):
    if os.name != "posix":
        raise RuntimeError("This same-path upgrade fixture requires a POSIX launcher")
    target = json.loads(installation.read_text())["appServerExecutable"]
    path, digest = replace(work, target, 1)
    subprocess.run([str(relay), "prepare", "--codex-path", str(path)], cwd=work,
                   env=env, check=True, stdout=subprocess.DEVNULL, timeout=30)
    return target, digest


def check(work, launcher, request, wait, infer, seen, unblock, pool, key, calls, wire):
    target, old = launcher
    overview = lambda: request("/api/overview")
    clients = lambda: overview()["accounts"][0]["clients"]
    wait(lambda: clients() and request("/api/operations")["active"] == 0)
    initial = overview()
    assert initial["installation"]["appServerSha256"] == old
    marker = "concurrency-tool-B"
    unblock(marker)
    tool = {"model": "gpt-6.1-sol", "tools": [
        {"type": "function", "name": "client_echo", "parameters": {"type": "object"}}]}
    first = request("/v1/responses", dict(tool, input=marker), key)
    assert any(item.get("call_id") == marker for item in first["output"])
    active = pool.submit(infer, "concurrency-A", key)
    wait(lambda: seen("concurrency-A"))
    original = {c["pid"] for c in clients()}
    _, new = replace(work, target, 2)
    wait(lambda: overview()["installation"]["appServerSha256"] == new)
    updated = overview()
    assert updated["installationCheckedAt"] > initial["installationCheckedAt"]
    assert updated["installationError"] is None and updated["installation"]["manuallyConfigured"]
    assert updated["installation"]["appServerVersion"] == initial["installation"]["appServerVersion"]
    assert not active.done() and original <= {c["pid"] for c in clients()}
    unblock("concurrency-B")
    assert "concurrency-B-answer" in json.dumps(infer("concurrency-B", key))
    assert any(c["appServerSha256"] == new for c in clients())
    history = [{"role": "user", "content": marker}, *first["output"],
               {"type": "function_call_output", "call_id": marker, "output": "tool answer"}]
    reply = request("/v1/responses", dict(tool, input=history), key)
    assert marker + "-answer" in json.dumps(reply)
    assert len(wire) == 2 and wire[0]["session"] and wire[0]["session"] == wire[1]["session"]
    unblock("concurrency-A")
    assert "concurrency-A-answer" in json.dumps(active.result(timeout=30))
    wait(lambda: not original.intersection(c["pid"] for c in clients()))
    caps = lambda: request("/api/operations")["accounts"][0]["capabilities"]
    wait(lambda: caps()["installation"] == new and not caps()["stale"], timeout=65)
    assert caps()["models"] and calls == [marker, "concurrency-A", "concurrency-B", marker]
    # A well-formed but unadvertised extension must not reach the model.
    try:
        request("/v1/responses", {"model": "gpt-6.1-sol", "input": "concurrency-B",
                "reasoning": {"effort": "not-advertised"}}, key)
    except urllib.error.HTTPError as error:
        assert error.code == 400 and json.load(error)["error"]["code"] == "REASONING_EFFORT_UNAVAILABLE"
    else:
        raise AssertionError("Unadvertised reasoning effort was dispatched")
    assert len(calls) == 4
    # An interrupted update must keep the saved manual choice and retry when
    # the same path comes back. No request is sent while the file is absent.
    launcher_path = work / "codex"
    backup = work / "codex.saved"
    launcher_path.replace(backup)
    try:
        wait(lambda: overview()["installationError"] is not None)
        rejected = overview()
        assert rejected["installation"]["appServerSha256"] == new
        assert rejected["installation"]["manuallyConfigured"]
    finally:
        backup.replace(launcher_path)
    wait(lambda: overview()["installationError"] is None)
    assert overview()["installation"]["appServerSha256"] == new
    assert len(calls) == 4
    return "passed"
