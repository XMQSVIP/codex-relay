"""Installed-native concurrency acceptance against localhost synthetic responses only.

Uses an isolated CODEX_HOME and gateway data directory; never reads real credentials.
Run after building: python scripts/test_account_concurrency.py --binary <codex-relay.exe>
Evidence and the isolated account remain under .cache/account-concurrency-native-*.
"""
import argparse
import concurrent.futures
import copy
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import urllib.error
import urllib.request
import uuid

from relay_fixture import disable_automatic_probes

ROOT = Path(__file__).resolve().parent.parent
GROUP = "00000000-0000-0000-0000-000000000000"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=ROOT / "target/debug/codex-relay.exe")
    parser.add_argument("--check-standby", action="store_true", help="also verify prewarming, 125s idle reuse and disabled-account cleanup")
    parser.add_argument("--capacity", action="store_true", help="also exercise 10 native accounts with 100 simultaneous synthetic requests")
    tool_wait = parser.add_mutually_exclusive_group()
    tool_wait.add_argument("--check-cache-expiry", action="store_true", help="verify full-history rebuilding with a short tool wait limit")
    tool_wait.add_argument("--check-long-tool-wait", action="store_true", help="verify the default preserves a live callback after five minutes")
    parser.add_argument("--upgrade-only", action="store_true", help="POSIX same-path replacement with active and parked turns")
    parser.add_argument("--native-session-only", action="store_true", help="test native controls and key-scoped media with local synthetic accounts")
    parser.add_argument("--desktop-cache-only", action="store_true", help="check turns from an installed native client through the relay")
    parser.add_argument("--desktop-auto-compact", nargs="?", const="pre_turn", choices=("pre_turn", "mid_turn"),
                        help="compare automatic compaction prefixes for desktop custom or function tools")
    parser.add_argument("--desktop-compact-effort", choices=("live", "rebuild"),
                        help="change effort and compare two compacted windows, optionally rebuilding the first thread")
    parser.add_argument("--desktop-compact-interrupt", action="store_true",
                        help="drop SSE after a tool result, resume and compare the complete automatic compaction prefix")
    parser.add_argument("--client-startup-only", action="store_true", help="verify generated client login settings on HTTP and WebSocket")
    parser.add_argument("--mapped-media-only", action="store_true", help="verify native model aliases, media capabilities and key permissions")
    parser.add_argument("--video-read-only", action="store_true", help="exercise client video_read through the installed app-server")
    parser.add_argument("--affinity-only", action="store_true", help="check two native accounts and per-frame thread isolation")
    parser.add_argument("--device-metadata-only", action="store_true", help="check installation and session isolation across keys and restarts")
    parser.add_argument("--thread-reclamation-only", action="store_true")
    parser.add_argument("--explicit-compact-only", action="store_true")
    parser.add_argument("--interrupt-only", action="store_true", help="verify explicit stop vs disconnect and resumed native history")
    parser.add_argument("--tool-stall-only", action="store_true", help="check hidden argument streams alongside long reasoning (130s)")
    parser.add_argument("--tool-ws-progress-only", action="store_true", help="check per-turn WebSocket tool diagnostics (30s)")
    parser.add_argument("--compaction-only", action="store_true", help="check native auto-compaction and retained thread/tool ownership")
    parser.add_argument("--compaction-position", choices=("before", "after"), default="before")
    parser.add_argument("--turn-settings-only", action="store_true", help="check native schema, summary, appended instructions and live tool-turn overrides")
    parser.add_argument("--mixed-models-only", action="store_true", help="check concurrent models share one host while histories and cancellation stay independent")
    parser.add_argument("--default-model-change-only", action="store_true", help="check native default model changes preserve explicit requests and route checks")
    parser.add_argument("--group-continuation-only", action="store_true", help="check authorized group moves preserve HTTP and WebSocket native continuations")
    parser.add_argument("--desktop-first-reasoning", action="store_true", help="include a reasoning item only in the first desktop reply")
    from native_cache_audit_cases import CASES, compact_response_items, response_items
    parser.add_argument("--desktop-case", choices=(*CASES, "persistent", "media"), default="text", help="installed client response roundtrip variant; persistent and media require GPT-6.3 Astra in the native catalog")
    args = parser.parse_args()
    if (args.check_cache_expiry or args.check_long_tool_wait) and os.environ.get("BRIDGE_NATIVE_CACHE_REUSE") == "0":
        parser.error("tool wait checks require native cache reuse")
    if args.desktop_auto_compact and (not args.desktop_cache_only or args.desktop_case not in ("function", "custom")):
        parser.error("--desktop-auto-compact requires --desktop-cache-only --desktop-case function or custom")
    if args.desktop_compact_effort and args.desktop_auto_compact != "mid_turn":
        parser.error("--desktop-compact-effort requires --desktop-auto-compact mid_turn")
    if args.desktop_compact_interrupt and (args.desktop_auto_compact != "mid_turn"
            or args.desktop_case != "custom" or args.desktop_compact_effort):
        parser.error("--desktop-compact-interrupt requires --desktop-case custom --desktop-auto-compact mid_turn without effort changes")
    binary = args.binary.resolve()
    assert binary.is_file()
    cache = Path(os.environ.get("BRIDGE_NATIVE_TEST_CACHE", ROOT / ".cache"))
    installation = cache / "launch-config.json"
    assert installation.is_file()
    work = cache / ("account-concurrency-native-" + uuid.uuid4().hex)
    work.mkdir()
    executable = work / binary.name
    # POSIX needs the executable mode as well as bytes in the isolated fixture.
    shutil.copy2(binary, executable)
    (work / ".cache").mkdir()
    shutil.copyfile(installation, work / ".cache/launch-config.json")
    home = work / "synthetic-home"
    home.mkdir()
    (work / "web").mkdir()
    (work / "web/index.html").write_text("synthetic fixture", encoding="utf-8")
    arrived, release = {}, {}
    lock = threading.Lock()
    calls = []
    tool_wire = []
    interrupted = [] if args.desktop_compact_interrupt else None

    class Model(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"data": [{"id": "gpt-6.1-sol"}]}).encode())

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if args.device_metadata_only and self.path == "/api/codex/statsig/bootstrap":
                # The synthetic ChatGPT login also triggers native feature discovery.
                self.send_response(204)
                self.end_headers()
                return
            assert self.headers.get("Authorization") == "Bearer " + expected_token
            if args.tool_stall_only:
                from test_native_tool_stall import respond
                return respond(self, body, tool_wire, lock)
            if args.thread_reclamation_only:
                from test_native_thread_reclamation import respond
                return respond(self, body, tool_wire, lock)
            if args.interrupt_only:
                from test_native_interrupt import respond
                return respond(self, body, tool_wire, lock)
            if interrupted is not None and body["input"][-1].get("call_id") == "call_stop":
                from test_native_interrupt import respond
                return respond(self, body, interrupted, lock)
            if args.explicit_compact_only or ((args.turn_settings_only or args.desktop_auto_compact)
                                              and any(item.get("type")=="compaction_trigger" for item in body.get("input", []))):
                from test_native_explicit_compaction import respond
                return respond(self, body, tool_wire, lock)
            if args.compaction_only:
                from test_native_compaction_reuse import respond
                return respond(self, body, tool_wire, lock)
            # Native environment messages also contain the temporary directory
            # name account-concurrency-native-*. Match only our input markers.
            markers = re.findall(r"concurrency-(?:[A-J]2?|rotation-(?:sibling|[0-9]+)|tool-[ABCD]|desktop)(?:-answer)?", json.dumps(body.get("input")))
            assert markers, "missing synthetic request marker"
            marker = markers[-1]
            allowed = {marker, marker + "-answer"}
            if marker.startswith("concurrency-tool-"):
                allowed.add(marker + "-answer")
            if marker == "concurrency-desktop":
                allowed.add(marker + "-answer")
            if marker in ("concurrency-D2", "concurrency-E2"):
                allowed.update({marker[:-1], marker[:-1] + "-answer"})
            assert set(markers) <= allowed, f"another conversation's history leaked: {set(markers) - allowed}"
            with lock:
                calls.append(marker)
                if args.device_metadata_only:
                    from test_native_device_metadata import capture
                    tool_wire.append(capture(self.headers, body))
                if args.affinity_only or args.turn_settings_only or args.mixed_models_only or args.group_continuation_only or marker.startswith("concurrency-tool-") or marker == "concurrency-desktop":
                    tool_wire.append({"marker": marker, "body": body, "session": self.headers.get("session-id") or self.headers.get("session_id")})
                started = arrived.setdefault(marker, threading.Event())
                gate = release.setdefault(marker, threading.Event())
            started.set()
            if args.native_session_only and len(calls) in (2, 4):
                time.sleep(1)
            assert gate.wait(90), "synthetic response was never released"
            item = {"type": "message", "id": "msg_" + uuid.uuid4().hex, "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": marker + "-answer", "annotations": []}]}
            if args.turn_settings_only or args.default_model_change_only:
                item["content"][0]["text"] = json.dumps({"value": marker + "-answer"})
            if args.turn_settings_only and "GUARDIAN_FIXTURE_" in str(body["input"]):
                from test_native_turn_settings import guardian_reply
                if not guardian_reply(self, body, item):
                    return
            if marker == "concurrency-desktop":
                item["phase"] = "final_answer"
                item["internal_chat_message_metadata_passthrough"] = {"turn_id": str(uuid.uuid4())}
            outputs = [v for v in body.get("input", []) if v.get("type") == "function_call_output"]
            if marker.startswith("concurrency-tool-") and not outputs:
                item = {"type": "function_call", "id": "fc_" + marker, "call_id": marker,
                        "namespace": "functions", "name": "client_echo", "arguments": json.dumps({"marker": marker})}
            items = [item]
            if marker == "concurrency-tool-A" and not outputs:
                items.append({**item, "id": item["id"] + "_parallel", "call_id": marker + "_parallel"})
            elif marker == "concurrency-tool-A" and len(outputs) == 2:
                items = [{"type": "function_call", "id": "fc_custom", "call_id": "custom_call",
                          "namespace": "test_ns", "name": "client_script", "arguments": json.dumps({"input": "real script"})}]
            if marker.startswith("concurrency-tool-"):
                for value in items:
                    value["internal_chat_message_metadata_passthrough"] = {"turn_id": str(uuid.uuid4())}
            if args.native_session_only:
                for scenario in ("structured", "failure"):
                    name = "callback-" + scenario
                    if name in str(body["input"]) and not any(v.get("call_id") == name for v in outputs):
                        items = [{"type":"function_call","id":"fc_"+scenario,"call_id":name,"namespace":"functions",
                                  "name":"get_data","arguments":"{}"}]
                        break
            if marker == "concurrency-desktop" and args.desktop_case != "text":
                if args.desktop_auto_compact:
                    items = compact_response_items(args.desktop_case, calls.count(marker), item, body, args.desktop_auto_compact)
                    if interrupted is not None and calls.count(marker) == 1:
                        from test_native_interrupt import PNG
                        call = items[-1]
                        call["call_id"] = "call_stop"
                        arguments = json.loads(call["arguments"])
                        arguments["input"] += f'image({json.dumps(PNG)}); text("after image");'
                        call["arguments"] = json.dumps(arguments, indent=2)
                else:
                    items = response_items(args.desktop_case, calls.count(marker), item, body)
            if args.video_read_only and len(outputs) < 2:
                arguments = {"video_id": "clip"}
                if outputs:
                    arguments.update(start_seconds=1, end_seconds=2, modalities=["frames", "audio"],
                                     frames={"fps": 1, "size": {"width": 16, "height": 16}})
                items = [{"type": "function_call", "id": f"fc_video_{len(outputs)}",
                          "call_id": f"read_{len(outputs)}", "namespace": "functions",
                          "name": "__relay_client_video_read", "arguments": json.dumps(arguments)}]
            if (args.desktop_first_reasoning or args.default_model_change_only) and marker == "concurrency-desktop" and calls.count(marker) == 1:
                items.insert(0, {"type": "reasoning", "id": "rs_" + uuid.uuid4().hex,
                    "summary": [], "encrypted_content": "synthetic-reasoning-state"})
            events = [{"type": "response.output_item.done", "output_index": index, "item": value}
                      for index, value in enumerate(items)]
            # The fourth generation ends with either a final answer or a second tool call.
            compact_at = (4, 5) if args.desktop_compact_effort else (4,)
            tokens = 335128 if args.desktop_auto_compact and calls.count(marker) in compact_at else 10
            events.append({"type": "response.completed", "response": {"id": "resp_" + uuid.uuid4().hex,
                       "status": "completed", "output": items, "usage": {"input_tokens": tokens, "output_tokens": 2, "total_tokens": tokens+2,
                       "input_tokens_details": {"cached_tokens": 8 if outputs else 0, "cache_write_tokens": 1}}}})
            try:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write("".join("data: " + json.dumps(event) + "\n\n" for event in events).encode())
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                pass  # Cancellation closes only this synthetic request's connection.

    ThreadingHTTPServer.request_queue_size = 128
    fixture = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=fixture.serve_forever, daemon=True).start()
    model_port = fixture.server_port
    expected_token = "SYNTHETIC_CONCURRENCY_ONLY"
    login_config = ''
    auth_config = 'env_key="SYNTHETIC_RELAY_KEY"\n'
    ws_model = None
    if args.tool_ws_progress_only:
        ws_model = subprocess.Popen(["node", str(ROOT / "scripts/test_native_ws_progress.mjs")],
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        model_port = int(ws_model.stdout.readline())
        auth_config += 'supports_websockets=true\nrequest_max_retries=0\nstream_max_retries=0\n'
    if args.device_metadata_only:
        from test_codex_client_startup import synthetic_login
        login = synthetic_login()
        (home / "auth.json").write_bytes(login)
        expected_token = json.loads(login)["tokens"]["access_token"]
        login_config = (f'chatgpt_base_url="http://127.0.0.1:{model_port}"\n'
                        'cli_auth_credentials_store="file"\nanalytics.enabled=false\n')
        auth_config = 'requires_openai_auth=true\nsupports_websockets=false\nrequest_max_retries=0\nstream_max_retries=0\n'
    # Native per-item metadata is gated by provider name. The address and key remain synthetic.
    provider_name = "OpenAI" if args.desktop_auto_compact else "Synthetic"
    (home / "config.toml").write_text(
        ('model_context_window=1000000\nmodel_auto_compact_token_limit=900000\n' if args.desktop_auto_compact else '') +
        login_config + 'model="gpt-6.1-sol"\nmodel_provider="synthetic"\n'
        + ('model_context_window=128000\n' if args.compaction_only else '')
        + (f'model_auto_compact_token_limit={32000 if args.interrupt_only else 1000}\nmodel_auto_compact_token_limit_scope="total"\n'
           f'model_post_turn_compact_threshold_percent={0 if args.compaction_position == "before" else 100}\n'
           if args.compaction_only or args.interrupt_only else '')
        + ('model_reasoning_effort="medium"\nservice_tier="priority"\n' if args.desktop_case == "settings_reset" else '') +
        ('model_reasoning_effort="low"\nmodel_reasoning_summary="concise"\nmodel_supports_reasoning_summaries=true\n' if args.turn_settings_only else '') +
        f'[model_providers.synthetic]\nname="{provider_name}"\nbase_url="http://127.0.0.1:{model_port}/v1"\n'
        'wire_api="responses"\n' + auth_config
        + ('capabilities.remote_compaction="v2"\nrequest_max_retries=0\nstream_max_retries=0\n'
           if args.compaction_only or args.interrupt_only else '') +
        ('capabilities.reasoning_summaries=true\n' if args.turn_settings_only else '') +
        '[features]\nenable_request_compression=false\n'
        + ('remote_models=false\nsecret_auth_storage=false\n' if args.device_metadata_only else ''), encoding="utf-8")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    base = f"http://127.0.0.1:{port}"
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("CODEX_", "OPENAI_", "CHATGPT_"))}
    env.update(CODEX_HOME=str(home), SYNTHETIC_RELAY_KEY="SYNTHETIC_CONCURRENCY_ONLY", NO_PROXY="127.0.0.1,localhost")
    if args.tool_stall_only:
        env.pop("BRIDGE_NATIVE_OUTPUT_IDLE_SECS", None)
    if args.tool_ws_progress_only:
        env.update(BRIDGE_NATIVE_WS_TOOL_DIAGNOSTICS="1", BRIDGE_NATIVE_OUTPUT_IDLE_SECS="30", BRIDGE_NATIVE_CACHE_REUSE="1")
    if args.check_cache_expiry:
        env["BRIDGE_NATIVE_TOOL_WAIT_SECS"] = "15"
    elif args.check_long_tool_wait:
        env.pop("BRIDGE_NATIVE_TOOL_WAIT_SECS", None)
    if args.thread_reclamation_only:
        env.update(BRIDGE_NATIVE_MAX_THREADS="3", BRIDGE_NATIVE_CONTEXT_BUDGET_MIB="32")
    if args.upgrade_only:
        from test_native_upgrade import prepare
        launcher = prepare(work, installation, executable, env)
    log = (work / "gateway.log").open("wb")
    process = subprocess.Popen([str(executable), "serve", "--port", str(port), "--web-dir", "web"], cwd=work,
                               env=env, stdout=log, stderr=log, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))

    def request(path, body=None, key=None, streaming=False, timeout=90):
        headers = {"Content-Type": "application/json"}
        if key:
            headers["Authorization"] = "Bearer " + key
        req = urllib.request.Request(base + path, data=None if body is None else json.dumps(body).encode(), headers=headers)
        response = urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=timeout)
        if streaming:
            return response
        with response:
            return json.load(response)

    def wait(predicate, timeout=40):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if predicate():
                return
            time.sleep(.05)
        raise AssertionError("timed out waiting for fixture state")

    def seen(marker):
        with lock:
            return marker in calls

    def unblock(marker):
        with lock:
            release.setdefault(marker, threading.Event()).set()

    def infer(marker, key, history=None, model="gpt-6.1-sol"):
        return request("/v1/responses", {"model": model, "input": history or marker, "stream": False}, key)

    pool = concurrent.futures.ThreadPoolExecutor(max_workers=4)
    report = {"real_model_calls": 0, "binary": str(binary), "evidence": str(work),
              "native_cache_reuse": os.environ.get("BRIDGE_NATIVE_CACHE_REUSE", "1") != "0"}
    try:
        for _ in range(150):
            try:
                request("/healthz")
                break
            except (OSError, urllib.error.URLError):
                time.sleep(.1)
        logs = request("/api/settings/service-log")
        request("/api/settings/service-log", {"revision": logs["revision"], "settings": {
            "level": "DEBUG", **{k: logs[k] for k in ("fileMiB", "retentionDays", "backups")}}})
        disable_automatic_probes(request("/api/operations"), request)
        account = request("/api/accounts", {"name": "parallel-native", "nativeConfig": True})
        account_id = account["id"]
        ops = request("/api/operations")
        try:
            request(f"/api/accounts/{account_id}/route", {"revision": ops["revision"], "enabled": True})
        except urllib.error.HTTPError as error:
            error.add_note(error.read(4096).decode("utf-8", errors="replace"))
            raise
        ops = request("/api/operations")
        request(f"/api/accounts/{account_id}/policy", {"revision": ops["revision"], "enabled": True,
                "groupIds": [GROUP], "maxConcurrency": 3 if args.tool_stall_only or args.tool_ws_progress_only else 2})
        a = request("/api/api-keys", {"name": "user-a", "groupIds": [GROUP]})["secret"]
        b = request("/api/api-keys", {"name": "user-b", "groupIds": [GROUP]})["secret"]
        if args.tool_ws_progress_only:
            from test_native_tool_stall import check_ws
            report["ws_tool_progress"] = check_ws(work, a, b, request)
            print(json.dumps(report))
            return
        if args.tool_stall_only:
            from test_native_tool_stall import check
            report["tool_stall"] = check(work, a, b, request, tool_wire)
            report["synthetic_upstream_requests"] = len(tool_wire)
            print(json.dumps(report))
            return
        if args.device_metadata_only:
            from test_native_device_metadata import check
            report["device_metadata"] = check(work, base, account_id, a, b, request, unblock, tool_wire)
            print(json.dumps(report))
            return
        if args.upgrade_only:
            from test_native_upgrade import check
            report["upgrade"] = check(work, launcher, request, wait, infer, seen, unblock, pool, a, calls, tool_wire)
            print(json.dumps(report))
            return
        if args.default_model_change_only:
            def standby_events():
                return [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
                        if '"event":"native_standby_ready"' in line]

            wait(lambda: bool(standby_events()) and request("/api/operations")["active"] == 0)
            initial_standbys = len(standby_events())

            def change_native_config(old, new):
                ops = request("/api/operations")
                request(f"/api/accounts/{account_id}/activation", {"revision": ops["revision"], "enabled": False})
                config = home / "config.toml"
                contents = config.read_text(encoding="utf-8")
                assert old in contents
                config.write_text(contents.replace(old, new), encoding="utf-8")
                ops = request("/api/operations")
                request(f"/api/accounts/{account_id}/activation", {"revision": ops["revision"], "enabled": True})

            change_native_config('model="gpt-6.1-sol"', 'model="gpt-6-luna"')
            # Activation retains the saved route. Prewarming must accept the
            # changed default without submitting a model request of its own.
            wait(lambda: len(standby_events()) > initial_standbys and request("/api/operations")["active"] == 0)
            assert not calls, "prewarming must not submit a model turn"
            unblock("concurrency-desktop")
            response = request("/v1/responses", {
                "model": "gpt-6.1-sol", "input": "concurrency-desktop", "store": False,
                "max_output_tokens": 4096, "reasoning": {"effort": "high"},
                "text": {"format": {"type": "json_object"}},
            }, a)
            assert response["status"] == "completed", response
            assert len(tool_wire) == 1, "the request must not be replayed"
            assert tool_wire[0]["body"]["model"] == "gpt-6.1-sol", "the explicit model must override the new default"
            assert tool_wire[0]["body"]["reasoning"]["effort"] == "high"
            ops = request("/api/operations")
            policy = next(account for account in ops["accounts"] if account["id"] == account_id)
            assert policy["route"]["model"] == "gpt-6.1-sol", "the saved route must not be rewritten per request"

            # Refresh the saved default as well. Protected history must keep
            # its account binding even when route metadata is refreshed.
            request(f"/api/accounts/{account_id}/route", {"revision": ops["revision"], "enabled": True})
            history = [{"role": "user", "content": "concurrency-desktop"}, *response["output"],
                       {"role": "user", "content": "concurrency-desktop"}]
            continued = request("/v1/responses", {
                "model": "gpt-6.1-sol", "input": history, "store": False,
                "reasoning": {"effort": "high"}, "text": {"format": {"type": "json_object"}},
            }, a)
            assert continued["status"] == "completed", continued
            assert len(tool_wire) == 2, "route metadata refresh must not replay a model turn"
            assert tool_wire[-1]["body"]["model"] == "gpt-6.1-sol"
            assert tool_wire[-1]["body"]["reasoning"]["effort"] == "high"

            tool_payload = {
                "model": "gpt-6.1-sol", "input": "concurrency-tool-C", "reasoning": {"effort": "high"},
                "tools": [{"type": "function", "name": "client_echo", "parameters": {"type": "object"}}],
            }
            unblock("concurrency-tool-C")
            pending = request("/v1/responses", tool_payload, a)
            call = next(item for item in pending["output"] if item["type"] == "function_call")
            config = home / "config.toml"
            contents = config.read_text(encoding="utf-8")
            assert 'model="gpt-6-luna"' in contents
            config.write_text(contents.replace('model="gpt-6-luna"', 'model="gpt-6-astra"'), encoding="utf-8")
            ops = request("/api/operations")
            if report["native_cache_reuse"]:
                for action, payload in [("route", {"revision": ops["revision"], "enabled": True}), ("start", {}), ("check", {})]:
                    try:
                        request(f"/api/accounts/{account_id}/{action}", payload, timeout=5)
                    except urllib.error.HTTPError as error:
                        rejected = json.load(error)
                        assert error.code == 409 and rejected["error"]["code"] == "BUSY", (action, rejected)
                    else:
                        raise AssertionError(f"{action} must refuse the live tool host instead of waiting for it to stop")
            tool_payload["input"] = [{"role": "user", "content": "concurrency-tool-C"}, *pending["output"],
                                     {"type": "function_call_output", "call_id": call["call_id"],
                                      "output": "DEFAULT_MODEL_CHANGE_RESULT"}]
            resumed = request("/v1/responses", tool_payload, a)
            assert resumed["status"] == "completed", resumed
            assert len(tool_wire) == 4, "default model changes must not replay a tool turn"
            if report["native_cache_reuse"]:
                assert tool_wire[-1]["session"] == tool_wire[-2]["session"], "the live tool thread must survive"
            assert tool_wire[-1]["body"]["model"] == "gpt-6.1-sol"

            change_native_config(f'base_url="http://127.0.0.1:{model_port}/v1"',
                                 f'base_url="http://127.0.0.1:{model_port}/changed/v1"')
            try:
                infer("concurrency-desktop", a)
            except urllib.error.HTTPError as error:
                rejected = json.load(error)
                assert rejected["error"]["code"] == "ROUTE_CHANGED", rejected
            else:
                raise AssertionError("a changed upstream route must still be rejected")
            assert len(calls) == 4, "route rejection must happen before any model turn"
            report["default_model_change"] = "passed"
            report["refreshed_default_preserves_protected_history"] = "passed"
            report["changed_default_preserves_live_tool_callback"] = "passed" if report["native_cache_reuse"] else "not applicable"
            report["inspection_does_not_stop_live_tool_host"] = "passed" if report["native_cache_reuse"] else "not applicable"
            report["explicit_model_and_reasoning"] = "passed"
            report["changed_upstream_rejected_before_dispatch"] = "passed"
            report["synthetic_upstream_requests"] = len(calls)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.group_continuation_only:
            # Group membership is immutable during account maintenance. Wait
            # for the asynchronous prewarm started by route activation.
            wait(lambda: '"event":"native_standby_ready"' in (work / "gateway.log").read_text(encoding="utf-8")
                 and request("/api/operations")["active"] == 0)
            for marker in ["concurrency-desktop", "concurrency-tool-C", "concurrency-tool-D"]:
                unblock(marker)
            result = subprocess.run(["node", str(ROOT / "scripts/test_native_cache_websocket.mjs"),
                base, a, "group-change", account_id], capture_output=True, text=True, encoding="utf-8", timeout=180,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            assert result.returncode == 0, result.stdout + result.stderr
            assert len(calls) == 7, "group moves or denied requests replayed a model turn"
            report["group_continuation"] = json.loads(result.stdout)
            report["synthetic_upstream_requests"] = len(calls)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.thread_reclamation_only:
            from test_native_thread_reclamation import check
            report["thread_reclamation"] = check(work, base, a, b, request, tool_wire, account_id)
            report["synthetic_upstream_requests"] = len(tool_wire)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.interrupt_only:
            from test_native_interrupt import check
            report["interrupt"] = check(work, base, a, request, tool_wire)
            report["synthetic_upstream_requests"] = len(tool_wire)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.explicit_compact_only:
            from test_native_explicit_compaction import check
            report["explicit_compaction"] = check(work, base, a, b, request, tool_wire, account_id)
            report["synthetic_upstream_requests"] = len(tool_wire)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.turn_settings_only:
            from test_native_turn_settings import check
            unblock("concurrency-desktop")
            unblock("concurrency-tool-C")
            report["turn_settings"] = check(work, base, a, request, tool_wire)
            report["synthetic_upstream_requests"] = len(calls)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.compaction_only:
            from test_native_compaction_reuse import check
            report["compaction"] = check(work, base, a, b, request, tool_wire, args.compaction_position)
            report["synthetic_upstream_requests"] = len(tool_wire)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.affinity_only:
            from test_native_affinity import check_affinity
            report["affinity"] = check_affinity(work, base, a, request, pool, wait, seen, unblock, tool_wire, account_id)
            report["synthetic_upstream_requests"] = len(calls)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.native_session_only:
            unblock("concurrency-desktop")
            limited = request("/api/api-keys", {"name":"limited", "groupIds":[GROUP], "models":["gpt-6.3-astra"]})["secret"]
            subprocess.run(["node", str(ROOT / "scripts/test_native_session_features.mjs")],
                           input=json.dumps([base, a, b, limited]), text=True, check=True, timeout=90)
            wait(lambda: request("/api/operations")["active"] == 0)
            assert tool_wire[-1]["body"]["model"] == "gpt-6.1-sol"
            assert all(entry["body"]["model"] == "gpt-6.3-astra" for entry in tool_wire[:-1])
            assert "input_audio" in json.dumps(tool_wire[0]["body"]["input"])
            assert "file-relay-" not in json.dumps(tool_wire)
            for entry in tool_wire:
                items = entry["body"]["input"]
                assert sum(item.get("type") == "additional_tools" for item in items) <= 1, "duplicate branch tools"
            assert "steered-media" in str(tool_wire[-2]["body"]["input"]), "lost original turn on revert"
            assert "synthetic-opaque" in str(tool_wire[-2]["body"]["input"])
            assert "structured-accepted" in str(tool_wire[-2]["body"]["input"])
            assert "synthetic-tool-error" in str(tool_wire[-2]["body"]["input"])
            assert any("input_audio" in str(e["body"]["input"]) and "input_image" in str(e["body"]["input"]) for e in tool_wire)
            assert any("steered-media" in str(e["body"]["input"]) for e in tool_wire)
            report["synthetic_upstream_requests"] = len(calls)
            print(json.dumps(report))
            return
        if args.client_startup_only:
            from test_codex_client_startup import check
            unblock("concurrency-desktop")
            report["client_startup"] = check(work, base, a, tool_wire)
            print(json.dumps(report, ensure_ascii=False))
            return
        if args.video_read_only:
            from test_native_cache_desktop import audio_fixture
            unblock("concurrency-desktop")
            recording = work / "video.wav"
            audio = audio_fixture(recording)
            hosted = {"model": "gpt-6.3-astra", "tools": [{"type": "video_read", "execution": "server"}],
                      "input": [{"role": "user", "content": [{"type": "input_video_reference",
                                 "execution": "server", "file_id": "file-hosted"}]}]}
            try:
                request("/v1/responses", hosted, a)
            except urllib.error.HTTPError as error:
                assert error.code == 400 and json.load(error)["error"]["code"] == "INVALID_INPUT"
            else:
                raise AssertionError("native route accepted a hosted file")
            assert not tool_wire, "hosted file must fail before contacting any model"
            subprocess.run(["node", str(ROOT / "scripts/test_native_cache_websocket.mjs"),
                            base, a, "video-read", str(recording)], check=True, timeout=180)
            assert len(tool_wire) == 6, "unexpected extra native submission"
            records = [row for row in request("/api/statistics")["records"]
                       if row["action"] == "responses" and row["status"] == "succeeded"]
            assert len(records) == 6 and all(row["upstreamTransport"] == "native" for row in records)
            if report["native_cache_reuse"]:
                assert len({row["nativeTurnId"] for row in records}) == 2
            for batch in (tool_wire[:3], tool_wire[3:]):
                if report["native_cache_reuse"]:
                    assert len({entry["session"] for entry in batch}) == 1
                for i, entry in enumerate(batch):
                    body = entry["body"]
                    assert body["model"] == "gpt-6.3-astra"
                    assert "__relay_client_video_read" in json.dumps(body)
                    assert 'input_video_reference' in json.dumps(body["input"])
                    results = [v for v in body["input"] if v["type"] == "function_call_output"]
                    assert [v["call_id"] for v in results] == [f"read_{j}" for j in range(i)]
                    if i == 2:
                        parts = results[1]["output"]
                        assert [v["type"] for v in parts] == ["input_text", "input_image", "input_text", "input_audio"]
                        assert parts[3]["audio_url"] == audio and "1" in parts[0]["text"]
            report["video_read"] = "native HTTP/SSE and WebSocket passed"
            print(json.dumps(report))
            return
        if args.mapped_media_only:
            from test_native_cache_desktop import check_mapped_media
            unblock("concurrency-desktop")
            report["mapped_media"] = check_mapped_media(work, GROUP, a, request, tool_wire)
            report["synthetic_upstream_requests"] = len(calls)
            print(json.dumps(report))
            return
        if args.desktop_cache_only:
            from test_native_cache_desktop import check_desktop
            unblock("concurrency-desktop")
            report["desktop_cache"] = check_desktop(work, base, a, request, tool_wire,
                                                  first_reasoning=args.desktop_first_reasoning, case=args.desktop_case,
                                                  auto_compact=args.desktop_auto_compact,
                                                  compact_effort=args.desktop_compact_effort, second_key=b,
                                                  interrupted=interrupted)
            report["synthetic_upstream_requests"] = len(tool_wire) + len(interrupted or []) if args.desktop_auto_compact else len(calls)
            print(json.dumps(report, ensure_ascii=False))
            return
        standby_pid = None
        def standby_events():
            return [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
                    if '"event":"native_standby_ready"' in line]
        if args.check_standby:
            ops = request("/api/operations")
            request(f"/api/accounts/{account_id}/activation", {"revision": ops["revision"], "enabled": True})
            wait(lambda: bool(standby_events()), timeout=60)
            standby_pid = standby_events()[-1]["nativeProcessId"]
            assert not calls, "prewarming must not submit a model request"
            print("standby ready; checking reuse after 125 seconds idle", flush=True)
            time.sleep(125)
            assert standby_events()[-1]["nativeProcessId"] == standby_pid
        first = pool.submit(infer, "concurrency-A", a)
        sibling_model = "gpt-6-luna" if args.mixed_models_only else "gpt-6.1-sol"
        second = pool.submit(infer, "concurrency-B", b, model=sibling_model)
        wait(lambda: seen("concurrency-A") and seen("concurrency-B"))
        assert request("/api/operations")["active"] == 2
        third = pool.submit(infer, "concurrency-C", a)
        wait(lambda: request("/api/operations")["queued"] == 1)
        assert not seen("concurrency-C")
        unblock("concurrency-A")
        answer_a = first.result(timeout=40)
        assert "concurrency-A-answer" in json.dumps(answer_a)
        wait(lambda: seen("concurrency-C"))
        assert not second.done(), "unrelated conversation must remain active"
        unblock("concurrency-B")
        unblock("concurrency-C")
        assert "concurrency-B-answer" in json.dumps(second.result(timeout=40))
        assert "concurrency-C-answer" in json.dumps(third.result(timeout=40))
        report["two_users_and_overflow_queue"] = "passed"

        # 同一密钥的两个独立对话也必须重叠到达上游，不能仅按密钥串行化。
        one = pool.submit(infer, "concurrency-D", a)
        two = pool.submit(infer, "concurrency-E", a)
        wait(lambda: seen("concurrency-D") and seen("concurrency-E"))
        unblock("concurrency-D")
        unblock("concurrency-E")
        answer_d, answer_e = one.result(timeout=40), two.result(timeout=40)
        report["one_user_two_conversations"] = "passed"
        # 完整历史续聊应找回各自的空闲线程；不同对话不能互相替换上下文。
        history_d = [{"role": "user", "content": "concurrency-D"}, *answer_d["output"], {"role": "user", "content": "concurrency-D2"}]
        history_e = [{"role": "user", "content": "concurrency-E"}, *answer_e["output"], {"role": "user", "content": "concurrency-E2"}]
        one = pool.submit(infer, "concurrency-D2", a, history_d)
        two = pool.submit(infer, "concurrency-E2", a, history_e)
        wait(lambda: seen("concurrency-D2") and seen("concurrency-E2"))
        unblock("concurrency-D2")
        unblock("concurrency-E2")
        assert "concurrency-D2-answer" in json.dumps(one.result(timeout=40))
        assert "concurrency-E2-answer" in json.dumps(two.result(timeout=40))
        report["independent_continuations"] = "passed"
        preflights = [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
                      if '"event":"request_preflight"' in line]
        assert sum(event.get("reusedNativeThread", False) for event in preflights) >= 2
        report["two_cached_threads_reused"] = "passed"
        pids = {event["nativeProcessId"] for event in preflights}
        assert len(pids) == 1 and None not in pids, "compatible concurrent conversations must share one process"
        if args.check_standby:
            assert pids == {standby_pid}, "first inference must reuse the prewarmed host after idle"
            assert all(event["reusedNativeProcess"] for event in preflights)
            report["prewarmed_host_survives_125s_idle"] = "passed"
        report["shared_process_for_concurrent_threads"] = "passed"
        report["thread_history_isolation"] = "passed"

        stream = request("/v1/responses", {"model": "gpt-6.1-sol", "input": "concurrency-F", "stream": True}, a, True)
        other = pool.submit(infer, "concurrency-G", b, model=sibling_model)
        wait(lambda: seen("concurrency-F") and seen("concurrency-G"))
        stream.close()
        wait(lambda: request("/api/operations")["active"] == 1)
        assert not other.done()
        next_request = pool.submit(infer, "concurrency-H", a)
        wait(lambda: seen("concurrency-H"))
        unblock("concurrency-G")
        unblock("concurrency-H")
        assert "concurrency-G-answer" in json.dumps(other.result(timeout=40))
        next_request.result(timeout=40)
        report["single_disconnect_isolated"] = "passed"
        preflights = [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
                      if '"event":"request_preflight"' in line]
        assert {event["nativeProcessId"] for event in preflights} == pids, "one cancellation must not restart the shared host"
        report["shared_host_survives_single_cancellation"] = "passed"

        if args.mixed_models_only:
            with lock:
                assert all(entry["body"]["model"] == "gpt-6-luna"
                           for entry in tool_wire if entry["marker"] in ("concurrency-B", "concurrency-G"))
                assert all(entry["body"]["model"] == "gpt-6.1-sol"
                           for entry in tool_wire if entry["marker"] not in ("concurrency-B", "concurrency-G"))
            report["concurrent_model_isolation"] = "passed"
            report["synthetic_upstream_requests"] = len(calls)
            unblock("concurrency-F")
            print(json.dumps(report, ensure_ascii=False))
            return

        # Retained ephemeral contexts are bounded; rotate at request boundaries.
        # All replies are synthetic, and the cancelled fixture request is released.
        unblock("concurrency-F")
        draining = pool.submit(infer, "concurrency-rotation-sibling", b)
        wait(lambda: seen("concurrency-rotation-sibling"))
        for index in range(34):
            marker = f"concurrency-rotation-{index}"
            unblock(marker)
            assert marker + "-answer" in json.dumps(infer(marker, a))
        assert not draining.done(), "retirement must wait for the old generation's active thread"
        unblock("concurrency-rotation-sibling")
        assert "concurrency-rotation-sibling-answer" in json.dumps(draining.result(timeout=40))
        preflights = [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
                      if '"event":"request_preflight"' in line]
        assert len({event["nativeProcessId"] for event in preflights}) == (1 if report["native_cache_reuse"] else 2), "shared contexts must use the selected reclamation policy"
        report["bounded_context_lifecycle"] = "passed"
        report["rotation_preserves_inflight_sibling"] = "passed"

        tools = [{"type": "function", "name": "client_echo", "parameters": {"type": "object"}},
                 {"type": "namespace", "name": "test_ns", "description": "Synthetic tools", "tools": [{"type": "custom", "name": "client_script", "format": {"type": "text"}}]}]
        def tool_request(marker, key, history=None):
            replay = copy.deepcopy(history) if history else marker
            if isinstance(replay, list):
                for item in replay:
                    item.pop("internal_chat_message_metadata_passthrough", None)
            return request("/v1/responses", {"model": "gpt-6.1-sol", "input": replay, "tools": tools,
                "client_metadata": {"x-codex-turn-metadata": json.dumps({"root_turn_id": str(uuid.uuid4())})}}, key)
        tool_a = pool.submit(tool_request, "concurrency-tool-A", a)
        tool_b = pool.submit(tool_request, "concurrency-tool-B", b)
        def tools_started():
            for future in (tool_a, tool_b):
                if future.done():
                    try:
                        future.result()
                    except urllib.error.HTTPError as error:
                        raise AssertionError(error.read().decode()) from error
            return seen("concurrency-tool-A") and seen("concurrency-tool-B")
        wait(tools_started)
        unblock("concurrency-tool-A")
        first_tool = tool_a.result(timeout=40)
        assert any(item.get("call_id") == "concurrency-tool-A" for item in first_tool["output"])
        assert not tool_b.done(), "ending one tool request must not interrupt another thread"
        unblock("concurrency-tool-B")
        first_tool_b = tool_b.result(timeout=40)
        assert any(item.get("call_id") == "concurrency-tool-B" for item in first_tool_b["output"])
        report["concurrent_tool_callbacks_isolated"] = "passed"

        wait(lambda: request("/api/operations")["active"] == 0)
        history = [{"role": "user", "content": "concurrency-tool-A"}, *first_tool["output"]]
        for item in first_tool["output"]:
            if item.get("type") == "function_call":
                history.append({"type": "function_call_output", "call_id": item["call_id"], "namespace": "functions",
                                "output": "Error: actual tool result"})
        with lock:
            release["concurrency-tool-A"].clear()
        continuing = pool.submit(tool_request, "concurrency-tool-A", a, history)
        wait(lambda: sum(r["marker"] == "concurrency-tool-A" for r in tool_wire) == 2)
        if os.environ.get("BRIDGE_NATIVE_CACHE_REUSE", "1") != "0":
            try:
                tool_request("concurrency-tool-A", a, history)
                raise AssertionError("a competing continuation must return HTTP 409")
            except urllib.error.HTTPError as error:
                assert error.code == 409 and "RESPONSE_CONTINUATION_BUSY" in error.read().decode()
            report["competing_tool_continuation_returns_409"] = "passed"
        unblock("concurrency-tool-A")
        second_tool = continuing.result(timeout=40)
        custom = next(item for item in second_tool["output"] if item["type"] == "custom_tool_call")
        assert custom["namespace"] == "test_ns"
        history.extend(second_tool["output"])
        history.append({"type": "custom_tool_call_output", "call_id": custom["call_id"], "output": [
            {"type": "input_text", "text": "CLIENT_IMAGE_RESULT"},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC"}]})
        tool_answer = tool_request("concurrency-tool-A", a, history)
        assert "concurrency-tool-A-answer" in json.dumps(tool_answer)
        assert first_tool["usage"]["input_tokens"] == second_tool["usage"]["input_tokens"] == tool_answer["usage"]["input_tokens"] == 10
        assert tool_answer["usage"]["input_tokens_details"]["cached_tokens"] == 8
        with lock:
            wire = [r for r in tool_wire if r["marker"] == "concurrency-tool-A"]
        assert len(wire) == 3, "one model call per client request; no automatic replay"
        if os.environ.get("BRIDGE_NATIVE_CACHE_REUSE", "1") != "0":
            assert len({r["body"]["prompt_cache_key"] for r in wire}) == 1
            assert len({r["session"] for r in wire}) == 1 and wire[0]["session"]
            for before, after in zip(wire, wire[1:]):
                prefix = before["body"]["input"]
                assert after["body"]["input"][:len(prefix)] == prefix, "model-visible prefix changed"
            assert "aborted" not in json.dumps(wire)
            report["stable_native_cache_identity_and_prefix"] = "passed"
        report["parallel_tools_custom_namespace_image"] = "passed"
        report["tool_wait_releases_admission_and_usage_is_per_request"] = "passed"

        history.extend(tool_answer["output"])
        history.append({"role": "user", "content": "concurrency-tool-A"})
        assert "concurrency-tool-A-answer" in json.dumps(tool_request("concurrency-tool-A", a, history))
        if os.environ.get("BRIDGE_NATIVE_CACHE_REUSE", "1") != "0":
            with lock:
                latest = [r for r in tool_wire if r["marker"] == "concurrency-tool-A"]
            assert len(latest) == 4
            assert latest[-1]["body"]["prompt_cache_key"] == wire[0]["body"]["prompt_cache_key"]
            report["completed_tool_chain_accepts_next_user_on_same_thread"] = "passed"

        if args.check_cache_expiry or args.check_long_tool_wait:
            delay = 17 if args.check_cache_expiry else 302
            print(f"checking tool continuation after {delay}s", flush=True)
            time.sleep(delay)
            wait(lambda: request("/api/operations")["active"] == 0)
            b_history = [{"role": "user", "content": "concurrency-tool-B"}, *first_tool_b["output"],
                         {"type": "function_call_output", "call_id": "concurrency-tool-B", "output": "late result"}]
            assert "concurrency-tool-B-answer" in json.dumps(tool_request("concurrency-tool-B", b, b_history))
            with lock:
                b_wire = [r for r in tool_wire if r["marker"] == "concurrency-tool-B"]
            assert len(b_wire) == 2
            before, after = b_wire
            # No other requests use B between the parked call and its result.
            records = [row for row in request("/api/statistics")["records"]
                       if row.get("keyName") == "user-b" and row["action"] == "responses"]
            pair = sorted(records, key=lambda row: row["startedAt"])[-2:]
            assert len(pair) == 2
            for field in ("nativeThreadId", "nativeTurnId"):
                assert all(row.get(field) for row in pair)
                assert (pair[0][field] == pair[1][field]) == args.check_long_tool_wait, field
            if args.check_cache_expiry:
                assert pair[1]["nativeExecution"]["reason"] == "tool_wait_expired", pair[1]["nativeExecution"]
                assert before["body"]["prompt_cache_key"] != after["body"]["prompt_cache_key"]
                report["expired_tool_wait_rebuilds_once_from_complete_history"] = "passed"
            else:
                assert before["session"] and before["session"] == after["session"]
                assert before["body"]["prompt_cache_key"] == after["body"]["prompt_cache_key"]
                prefix = before["body"]["input"]
                assert after["body"]["input"][:len(prefix)] == prefix
                assert "aborted" not in json.dumps(after)
                report["long_tool_wait_keeps_native_callback"] = "passed"

        unblock("concurrency-tool-C")
        subprocess.run(["node", str(ROOT / "scripts/test_native_cache_websocket.mjs"), base, a], cwd=ROOT,
                       check=True, timeout=130, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        with lock:
            ws_wire = [r for r in tool_wire if r["marker"] == "concurrency-tool-C"]
        assert len(ws_wire) == 3
        assert ws_wire[2]["body"]["reasoning"]["effort"] == "high"
        assert ws_wire[2]["body"]["service_tier"] == "priority"
        if report["native_cache_reuse"]:
            assert len({r["body"]["prompt_cache_key"] for r in ws_wire}) == 1
            assert len({r["session"] for r in ws_wire}) == 1 and ws_wire[0]["session"]
            for before, after in zip(ws_wire, ws_wire[1:]):
                prefix = before["body"]["input"]
                assert after["body"]["input"][:len(prefix)] == prefix
        report["responses_websocket_previous_response_tool_chain"] = "passed"
        report["responses_websocket_next_turn_parameters"] = "passed"

        revoked = request("/api/api-keys", {"name": "tool-wait-revocation", "groupIds": [GROUP]})
        unblock("concurrency-tool-D")
        revoked_first = tool_request("concurrency-tool-D", revoked["secret"])
        request(f"/api/api-keys/{revoked['key']['id']}", {"revision": revoked["key"]["revision"], "state": "revoked"})
        revoked_history = [{"role": "user", "content": "concurrency-tool-D"}, *revoked_first["output"],
                           {"type": "function_call_output", "call_id": "concurrency-tool-D", "output": "must not be dispatched"}]
        try:
            tool_request("concurrency-tool-D", revoked["secret"], revoked_history)
            raise AssertionError("revoked key resumed a retained native callback")
        except urllib.error.HTTPError as error:
            assert error.code in (401, 403)
        wait(lambda: request("/api/operations")["active"] == 0)
        with lock:
            assert sum(marker == "concurrency-tool-D" for marker in calls) == 1
        report["revoked_key_cannot_resume_pending_tool"] = "passed"

        stop_a = pool.submit(infer, "concurrency-I", a)
        stop_b = pool.submit(infer, "concurrency-J", b)
        wait(lambda: seen("concurrency-I") and seen("concurrency-J"))
        preflights = [json.loads(line) for line in (work / "gateway.log").read_text(encoding="utf-8").splitlines()
                      if '"event":"request_preflight"' in line]
        expected_hosts = 3 if args.check_cache_expiry else 2
        assert len({event["nativeProcessId"] for event in preflights}) <= expected_hosts, "concurrent preparation must not duplicate a compatible host"
        report["compatible_host_startup_is_single_flight"] = "passed"
        request(f"/api/accounts/{account_id}/stop", {})
        wait(lambda: request("/api/operations")["active"] == 0)
        for future in (stop_a, stop_b):
            try:
                stopped = future.result(timeout=10)
                # If a terminal native event beats the HTTP cancellation path,
                # Responses can return its failed/incomplete terminal document.
                assert stopped.get("status") in ("failed", "incomplete"), f"stopped request unexpectedly completed: {stopped}"
            except urllib.error.HTTPError:
                pass
        report["account_stop_all_requests"] = "passed"
        unblock("concurrency-I")
        unblock("concurrency-J")
        if args.check_standby:
            ops = request("/api/operations")
            request(f"/api/accounts/{account_id}/activation", {"revision": ops["revision"], "enabled": False})
            count = len(standby_events())
            print("account disabled; checking standby stays stopped", flush=True)
            time.sleep(35)
            assert len(standby_events()) == count, "disabled account must not respawn"
            report["disabled_account_does_not_respawn"] = "passed"
        if args.capacity:
            print("checking native capacity: 10 accounts x 10 concurrent requests", flush=True)
            account_ids = [account_id]
            for index in range(9):
                extra = request("/api/accounts", {"name": f"capacity-{index}", "nativeConfig": True})["id"]
                ops = request("/api/operations")
                request(f"/api/accounts/{extra}/route", {"revision": ops["revision"], "enabled": True})
                account_ids.append(extra)
            for identifier in account_ids:
                ops = request("/api/operations")
                request(f"/api/accounts/{identifier}/policy", {"revision": ops["revision"], "enabled": True,
                        "groupIds": [GROUP], "maxConcurrency": 10})
            markers = [f"concurrency-rotation-{1000 + index}" for index in range(100)]
            # Hold every model response until all requests have reached the
            # synthetic upstream. Report that wait separately from delivery.
            barrier = threading.Barrier(len(markers), timeout=60)

            def timed_inference(marker):
                barrier.wait()
                start = time.monotonic()
                reply = infer(marker, a)
                return reply, start, time.monotonic()

            with concurrent.futures.ThreadPoolExecutor(max_workers=len(markers)) as load_pool:
                jobs = [load_pool.submit(timed_inference, marker) for marker in markers]
                try:
                    wait(lambda: all(seen(marker) for marker in markers), timeout=75)
                    snapshot = request("/api/operations")
                    assert snapshot["active"] == 100, snapshot["active"]
                    active = [account["active"] for account in snapshot["accounts"] if account["id"] in account_ids]
                    assert active == [10] * len(account_ids), active
                    assert snapshot["queued"] == 0
                finally:
                    released = time.monotonic()
                    for marker in markers:
                        unblock(marker)
                starts, ends = [], []
                for marker, job in zip(markers, jobs):
                    result, start, end = job.result(timeout=45)
                    assert result["status"] == "completed", result["status"]
                    assert [part["text"] for item in result["output"] if item["type"] == "message"
                            for part in item["content"] if part["type"] == "output_text"] == [marker + "-answer"]
                    starts.append(start)
                    ends.append(end)
            wait(lambda: request("/api/operations")["active"] == 0)
            final = request("/api/operations")
            assert final["queued"] == 0 and all(not account["active"] for account in final["accounts"])
            with lock:
                assert all(calls.count(marker) == 1 for marker in markers), "missing or repeated upstream request"

            def distribution(intervals):
                samples = sorted(round(seconds * 1000, 2) for seconds in intervals)
                return {"p50": samples[49], "p95": samples[94], "p99": samples[98], "max": samples[-1]}

            report["capacity"] = {
                "completed": len(ends), "active_at_barrier": snapshot["active"], "active_by_account": active,
                "final_active": final["active"], "final_queued": final["queued"], "upstream_per_request": 1,
                "time_to_release_ms": round((released - min(starts)) * 1000, 2),
                "delivery_after_release_ms": distribution(end - released for end in ends),
                "total_including_barrier_ms": distribution(end - start for start, end in zip(starts, ends)),
            }
            report["ten_native_accounts_100_simultaneous_requests"] = "passed"
        report["synthetic_upstream_requests"] = len(calls)
        print(json.dumps(report, ensure_ascii=False))
    finally:
        with lock:
            for gate in release.values():
                gate.set()
        if process.poll() is None:
            try:
                request("/api/service/stop", {})
                process.wait(timeout=20)
            except (OSError, urllib.error.URLError, subprocess.TimeoutExpired):
                process.kill()
                process.wait(timeout=10)
        pool.shutdown(wait=True, cancel_futures=True)
        fixture.shutdown()
        if ws_model is not None:
            ws_model.stdin.close()
            assert ws_model.wait(timeout=5) == 0
        log.close()
        # Only synthetic fixture bodies and session IDs; never live credentials.
        (work / "tool-wire.json").write_text(json.dumps(tool_wire, indent=2, ensure_ascii=False), encoding="utf-8")
        (work / "result.json").write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")


if __name__ == "__main__":
    main()
