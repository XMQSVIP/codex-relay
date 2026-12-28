"""Probe official RPC alternatives for exporting remote compaction without disk.

All inputs and ciphertext are synthetic and the only upstream is localhost.
The file scan checks whether the isolated app-server persisted either canary.
"""
import http.server
import argparse
import json
import shlex
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

from probe_native_context_management import Model, finish_turn
from probe_native_output_limit import INSTALL, Native, ROOT

CANARY = "SYNTHETIC_NO_DISK_COMPACTION_CANARY_12876"
CIPHER = "SYNTHETIC_CONTEXT_COMPACTION"


def contains_cipher(value):
    return CIPHER in json.dumps(value)


def inspect_response(response):
    if "error" in response:
        return {"error":str(response["error"])[:512]}
    return {"ok":True,"cipherExposed":contains_cipher(response)}


def canary_files(root):
    found, unreadable = [], []
    for path in root.rglob("*"):
        if not path.is_file():
            continue
        try:
            if path.stat().st_size >= 64 * 1024 * 1024:
                unreadable.append(str(path.relative_to(root)))
                continue
            data = path.read_bytes()
            if any(marker.encode() in data for marker in [CANARY,CIPHER]):
                found.append(str(path.relative_to(root)))
        except OSError:
            unreadable.append(str(path.relative_to(root)))
    return {"matches":found,"unreadable":unreadable}


def run_case(root, server, label, memory=False, inject=False, paginated=False,
             raw=True, remote="v2", old_flag=False):
    root.mkdir()
    overrides = [
        'experimental_thread_store={type="in_memory",id="synthetic-compaction-audit"}'
    ] if memory else []
    if old_flag:
        overrides.append('features.remote_compaction_v2=true')
    native = Native(root, server.server_port, config_overrides=overrides)
    case = {"case":label,"remoteCompaction":remote,"rawEvents":raw,"deprecatedFlag":old_flag}
    try:
        init = native.call("initialize", {"clientInfo":INSTALL["nativeClientInfo"],
            "capabilities":{"experimentalApi":True}})
        assert "result" in init, init
        native.send({"method":"initialized"})
        started = native.call("thread/start", {"model":"gpt-6.1-sol","modelProvider":"synthetic",
            "cwd":str(native.cwd),"ephemeral":not memory,"historyMode":"paginated" if paginated else "legacy",
            "approvalPolicy":"untrusted","sandbox":"read-only","dynamicTools":[],"environments":[],
            "runtimeWorkspaceRoots":[],"selectedCapabilityRoots":[],"baseInstructions":"","developerInstructions":"",
            "experimentalRawEvents":raw,"config":{"model_providers.synthetic.capabilities.remote_compaction":remote}})
        case["start"] = inspect_response(started)
        if "result" not in started:
            return case
        thread = started["result"]["thread"]["id"]
        items = [{"type":"message","role":"user","content":[{"type":"input_text","text":CANARY}]}]
        if inject:
            items.append({"type":"compaction_trigger"})
        case["inject"] = inspect_response(native.call("thread/inject_items", {"threadId":thread,"items":items}))
        before = len(server.seen)
        started = native.call("turn/start", {"threadId":thread,"input":[]}) if inject else native.call("thread/compact/start", {"threadId":thread})
        case["execute"] = inspect_response(started)
        events = []
        if "result" in started:
            while True:
                event = native.receive(timeout=35)
                events.append(event)
                if event.get("method")=="turn/completed":
                    case["turnStatus"] = event["params"]["turn"]["status"]
                    turn = event["params"]["turn"]["id"]
                    break
            case["allEventsExposeCipher"] = contains_cipher(events)
            case["eventMethods"] = sorted({event.get("method", "") for event in events})
            case["modelRequests"] = server.seen[before:]
            for method, params in [
                ("thread/read", {"threadId":thread,"includeTurns":True}),
                ("thread/turns/list", {"threadId":thread}),
                ("thread/items/list", {"threadId":thread}),
                ("thread/resume", {"threadId":thread,"excludeTurns":False}),
            ]:
                case[method] = inspect_response(native.call(method,params))
            compactions = [event["params"]["item"]["id"] for event in events
                if event.get("method")=="item/completed" and event["params"]["item"]["type"]=="contextCompaction"]
            if compactions:
                case["thread/items/read"] = inspect_response(native.call("thread/items/read", {
                    "threadId":thread,"turnId":turn,"itemIds":compactions}))
            if memory:
                case["memoryFork"] = inspect_response(native.call("thread/fork", {"threadId":thread,"ephemeral":True,"excludeTurns":True}))
    except Exception as error:
        case["probeError"] = str(error)[:512]
    finally:
        try:
            case["canaryFilesWhileRunning"] = canary_files(root)
        finally:
            native.close()
        case["canaryFiles"] = canary_files(root)
    return case


def probe_hooks(root, server):
    """Exercise the installed hooks only in this fixture's empty CODEX_HOME."""
    root = root.resolve()
    helper = root / "observe.py"
    log = root / "fields.jsonl"
    # Keep only field names and presence checks, never the input or model output.
    helper.write_text('''import json, sys
payload = json.load(sys.stdin)
row = {"event": payload.get("hook_event_name"), "trigger": payload.get("trigger"),
       "kind": payload.get("kind"), "fields": sorted(payload),
       "hasTranscript": bool(payload.get("transcript_path")),
       "cipherExposed": sys.argv[2] in json.dumps(payload)}
with open(sys.argv[1], "a", encoding="utf-8") as stream:
    print(json.dumps(row), file=stream)
print("{}")
''', encoding="utf-8")
    argv = [sys.executable, "-I", str(helper), str(log), CIPHER]
    handlers = [{"hooks": [{"type": "command", "command": shlex.join(argv),
                            "commandWindows": subprocess.list2cmdline(argv), "timeout": 10, "async": False}]}]
    names = ("PreCompact", "PostCompact", "PreModelRequest", "PostModelRequest")
    native = Native(root, server.server_port, enabled_features=("hooks",))
    try:
        def call(method, params):
            response = native.call(method, params)
            if "result" not in response:
                raise RuntimeError(f"{method} failed in isolated hook probe")
            return response["result"]

        call("initialize", {"clientInfo": INSTALL["nativeClientInfo"], "capabilities": {"experimentalApi": True}})
        native.send({"method": "initialized"})
        call("config/batchWrite", {"edits": [{"keyPath": "hooks." + name, "value": handlers,
                                              "mergeStrategy": "upsert"} for name in names], "reloadUserConfig": True})
        listed = call("hooks/list", {"cwds": [str(native.cwd)]})
        commands = {shlex.join(argv), subprocess.list2cmdline(argv)}
        hooks = [h for group in listed["data"] for h in group["hooks"] if h.get("command") in commands]
        assert len(hooks) == len(names), "Expected four fixture hooks"
        trusted = {h["key"]: {"trusted_hash": h["currentHash"]} for h in hooks}
        call("config/batchWrite", {"edits": [{"keyPath": "hooks.state", "value": trusted,
                                              "mergeStrategy": "upsert"}], "reloadUserConfig": True})
        thread = call("thread/start", {
            "model": "gpt-6.1-sol", "modelProvider": "synthetic", "cwd": str(native.cwd),
            "ephemeral": True, "approvalPolicy": "untrusted", "sandbox": "read-only", "dynamicTools": [],
            "environments": [], "runtimeWorkspaceRoots": [], "selectedCapabilityRoots": [],
            "baseInstructions": "", "developerInstructions": "", "experimentalRawEvents": True,
            "config": {"model_providers.synthetic.capabilities.remote_compaction": "v2",
                       "model_auto_compact_token_limit": 1000, "model_auto_compact_token_limit_scope": "total",
                       "model_post_turn_compact_threshold_percent": 0}})["thread"]["id"]
        events = []
        for prompt in (CANARY, "continue", None):
            if prompt is None:
                call("thread/compact/start", {"threadId": thread})
            else:
                call("turn/start", {"threadId": thread, "input": [{"type": "text", "text": prompt, "text_elements": []}]})
            events.extend(finish_turn(native, thread))
        rows = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()]
        # Do not report a negative result if any hook failed to run.
        for name in names[:2]:
            assert {r["trigger"] for r in rows if r["event"] == name} == {"auto", "manual"}, name
        for name in names[2:]:
            assert sum(r["event"] == name and r["kind"] == "foreground_compaction" for r in rows) == 2, name
        assert [r["compactionRequest"] for r in server.seen] == [False, True, False, True]
        assert server.seen[2]["hasCompactedInput"]
        return {"case": "ephemeral_hooks", "allEventsExposeCipher": contains_cipher(events),
                "hooksExposeCipher": any(r["cipherExposed"] for r in rows), "hooks": rows}
    finally:
        native.close()


def main():
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--flags-only", action="store_true", help="compare remote capability and raw event switches")
    mode.add_argument("--hooks-only", action="store_true", help="inspect manual and automatic compaction hook fields")
    args = parser.parse_args()
    server = http.server.ThreadingHTTPServer(("127.0.0.1",0),Model)
    server.seen = []
    threading.Thread(target=server.serve_forever,daemon=True).start()
    report = {"nativeVersion":INSTALL["appServerVersion"],"realModelRequests":0,"cases":[]}
    try:
        with tempfile.TemporaryDirectory(prefix="memory-compaction-",dir=ROOT/".cache") as directory:
            cases = [("remote_raw_off",{"raw":False}), ("remote_raw_on",{}),
                     ("remote_deprecated_flag_on",{"old_flag":True}),
                     ("local_summary_raw_on",{"remote":"unsupported"})] if args.flags_only else [
                ("ephemeral_manual",{}),("ephemeral_injected_trigger",{"inject":True}),
                ("memory_store_legacy",{"memory":True}),
                ("memory_store_paginated",{"memory":True,"paginated":True})]
            if args.hooks_only:
                case = probe_hooks(Path(directory), server)
                report["cases"].append(case)
                print(json.dumps(case), flush=True)
                cases = []
            for label, options in cases:
                case = run_case(Path(directory)/label,server,label,**options)
                report["cases"].append(case)
                print(json.dumps(case),flush=True)
    finally:
        server.shutdown()
        server.server_close()
    report["syntheticModelRequests"] = len(server.seen)
    target = ROOT/".cache"/("native-compaction-flags.json" if args.flags_only else "native-memory-compaction.json")
    if args.hooks_only:
        target = ROOT/".cache"/"native-compaction-hooks.json"
    target.write_text(json.dumps(report,indent=2),encoding="utf-8")
    print(json.dumps({"report":str(target),"syntheticModelRequests":len(server.seen)}))


if __name__=="__main__":
    main()
