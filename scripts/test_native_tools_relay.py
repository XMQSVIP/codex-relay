"""Isolated relay -> original app-server -> local tool provider regression."""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from email.parser import BytesParser
from email.policy import default
import http.server
import json
import os
from pathlib import Path
import queue
import shutil
import socket
import subprocess
import tempfile
import threading
import time

import httpx
from test_native_standalone_tools import Fixture, MODEL, PNG, ROOT, connection_pid

from relay_fixture import disable_automatic_probes


class Provider(Fixture):
    def do_POST(self):
        if self.path == "/api/codex/statsig/bootstrap":
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            return self.reply({})
        if self.server.case == "search_partial":
            return self.partial_search()
        if self.server.case not in ("masked", "sized", "invalid_background", "direct_search"):
            return super().do_POST()
        try:
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            assert self.headers["Authorization"] == "Bearer " + self.server.synthetic_token, "Direct auth must use the native account credential"
            if self.server.case == "direct_search":
                assert self.path == "/v1/alpha/search"
                self.server.requests.append({"case":"direct_search", "path":self.path, "body":json.loads(raw)})
                return self.reply({"output":"direct search"})
            assert self.path.startswith("/v1/images/")
            if self.server.case == "masked":
                parsed = BytesParser(policy=default).parsebytes(b"Content-Type: " + self.headers["Content-Type"].encode() + b"\r\n\r\n" + raw)
                fields = {p.get_param("name", header="content-disposition"): p.get_payload(decode=True) for p in parsed.iter_parts()}
                assert fields["mask"] == PNG and fields["image[]"] == PNG
            elif self.server.case == "invalid_background":
                assert json.loads(raw)["background"] is True
            else:
                assert json.loads(raw)["size"] == "1024x1024"
            pid = connection_pid(self.client_address[1], self.server.server_port)
            if os.name == "nt":
                assert pid == self.server.native_pid, "Unsupported parameters must use relay direct transport"
            self.server.requests.append({"case": self.server.case, "path": self.path, "pid": pid})
            if self.server.case == "invalid_background":
                return self.reply({"error": {"message": "Invalid background type"}}, 400)
            self.reply({"created": 1, "data": [{"b64_json": base64.b64encode(PNG).decode()}], "usage": {"input_tokens": 7, "output_tokens": 11}})
        except Exception as error:
            self.server.failures.put(repr(error))
            self.reply({"error": {"message": "Fixture failed"}}, 400)

    def partial_search(self):
        if self.path in ("/codex/analytics", "/codex/events", "/events"):
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            return self.reply({})
        try:
            assert self.headers["Authorization"] == "Bearer SYNTHETIC_NATIVE_TOOLS"
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.server.requests.append({"case": "search_partial", "path": self.path, "body": body})
            count = sum(r["case"] == "search_partial" and r["path"] == self.path for r in self.server.requests)
            if self.path == "/v1/alpha/search":
                assert count <= 2, "Failed search must not be replayed"
                if count == 1:
                    return self.reply({"output":"First search succeeded","results":[{"url":"https://example.test"}]})
                return self.reply({"error":{"message":"PRIVATE SEARCH DETAIL", "param":"commands.search_query"}}, 400)
            assert self.path == "/v1/responses" and count <= 3
            if count < 3:
                item = {"type":"function_call","id":f"fc_partial_{count}","call_id":f"partial_{count}",
                        "namespace":"web","name":"run","arguments":json.dumps({"search_query":[{"q":f"fixture {count}"}]})}
            else:
                item = {"type":"message","id":"msg_partial","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":"Done despite failed search"}]}
            events = [{"type":"response.output_item.done","output_index":0,"item":item},
                      {"type":"response.completed","response":{"id":f"resp_partial_{count}","status":"completed", "output":[item],
                       "usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}}]
            self.reply("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode(), content_type="text/event-stream")
        except Exception as error:
            self.server.failures.put(repr(error))
            self.reply({"error":{"message":"Partial search fixture failed"}}, 400)


def check_search_policy(admin, fixture, headers, native):
    fixture.case = "direct_search"
    count = len(fixture.requests)
    tool = {"type":"web_search", "filters":{"blocked_domains":["private.example"]}}
    for body in [{"input":"search", "tools":[tool]},
                 {"input":[{"type":"additional_tools", "role":"developer", "tools":[tool]},
                           {"role":"user", "content":"search"}]}]:
        rejected = admin.post("/v1/responses", json={"model":MODEL, **body}, headers=headers)
        assert rejected.status_code == 400 and "blocked_domains" in rejected.text, rejected.text
        assert "private.example" not in rejected.text
    papers = {"literature_search_query":[{"q":"papers"}]}
    denied = admin.post("/v1/alpha/search", json={**native, "commands":papers}, headers=headers)
    assert denied.status_code == 400 and "literature_search_query" in denied.text, denied.text
    assert len(fixture.requests) == count, "An unsupported restriction or bound command reached the provider"
    for i, commands in enumerate([papers, {"open":[{"ref_id":"https://example.test/document"}]},
                                  {"find":[{"ref_id":"https://example.test/document","pattern":"needle"}]},
                                  {"search_query":[{"q":"limited", "domains":["example.org"]}]}]):
        result = admin.post("/v1/alpha/search", headers=headers,
                            json={"id":f"exact-{i}","model":MODEL,"commands":commands})
        assert result.status_code == 200 and result.headers["x-codex-relay-upstream-transport"] == "direct-http", result.text
        assert len(fixture.requests) == count+i+1 and fixture.requests[-1]["body"]["commands"] == commands
    print("PASS domain exclusions rejected before inference and precise commands preserved on direct searches", flush=True)


def check_separate_windows(admin, fixture, headers, first, first_ref, first_id, second, query):
    def send(window, commands):
        return admin.post("/v1/alpha/search", json={**window, "commands":commands}, headers=headers)

    def begin(case):
        with fixture.lock:
            fixture.requests.clear()
            fixture.case = case

    def search_id():
        calls = [r["body"]["id"] for r in fixture.requests if r["path"] == "/v1/alpha/search"]
        assert len(calls) == 1, calls
        return calls[0]

    begin("search")
    reply = send(second, query)
    assert reply.status_code == 200, reply.text
    second_ref = reply.json()["results"][0]["ref_id"]
    second_id = search_id()
    assert second_ref != first_ref and second_id != first_id
    prompt = json.dumps(next(r["body"]["input"] for r in fixture.requests if r["path"] == "/v1/responses"))
    assert "after gap" in prompt and "shared question" not in prompt
    begin("search")
    third = {**second, "input":[{"role":"user", "content":value} for value in ("third", "fourth")]}
    assert send(third, query).status_code == 409 and not fixture.requests
    for window, own, foreign, expected in [(first, first_ref, second_ref, first_id),
                                           (second, second_ref, first_ref, second_id)]:
        begin("open")
        assert send(window, {"open":[{"ref_id":foreign}]}).status_code == 409
        assert not fixture.requests
        reply = send(window, {"open":[{"ref_id":own}]})
        assert reply.status_code == 200 and search_id() == expected, reply.text
    print("PASS disjoint Desktop search windows keep separate live threads and references", flush=True)

    # The fixture deliberately executes a plain query in place of the bound URL.
    begin("search")
    mismatch = send(second, {"open":[{"ref_id":"https://private.example/document"}]})
    assert mismatch.status_code == 502 and mismatch.json()["error"]["code"] == "UPSTREAM_INVALID_RESPONSE", mismatch.text
    assert "private.example" not in mismatch.text and "Native search output" not in mismatch.text
    assert search_id() == second_id
    row = next(r for r in admin.get("/api/statistics").json()["records"] if r["id"] == mismatch.headers["x-request-id"])
    assert row["status"] == "failed" and row["inputTokens"] == 20 and row["outputTokens"] == 4, row
    begin("open")
    assert send(second, {"open":[{"ref_id":second_ref}]}).status_code == 409 and not fixture.requests
    reply = send(first, {"open":[{"ref_id":first_ref}]})
    assert reply.status_code == 200 and search_id() == first_id, reply.text
    print("PASS rewritten web.run arguments fail without replay and retain usage and sibling references", flush=True)


def run(binary, installation_path):
    fixture = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    fixture.daemon_threads = True
    fixture.direct_calls = True
    fixture.lock, fixture.failures = threading.Lock(), queue.Queue()
    fixture.requests, fixture.case = [], ""
    fixture.entered, fixture.release = threading.Event(), threading.Event()
    serving = threading.Thread(target=fixture.serve_forever, daemon=True)
    serving.start()
    installation = json.loads(installation_path.read_text(encoding="utf-8-sig"))
    fixture.native_executable = installation["appServerExecutable"]
    try:
        with tempfile.TemporaryDirectory(prefix="relay-official-tools-") as temporary:
            root = Path(temporary)
            (root / ".cache").mkdir()
            (root / "web").mkdir()
            (root / "web/index.html").write_text("isolated native tools")
            (root / "home").mkdir()
            shutil.copyfile(installation_path, root / ".cache/launch-config.json")
            claims = {"email": "fixture@example.test", "sub": "fixture", "exp": int(time.time()) + 3600,
                      "https://api.openai.com/auth": {"chatgpt_account_id": "fixture", "chatgpt_user_id": "fixture", "chatgpt_plan_type": "pro"}}
            token = "e30." + base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip("=") + ".synthetic"
            fixture.synthetic_token = token
            (root / "home/auth.json").write_text(json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None,
                "tokens": {"access_token": token, "id_token": token, "refresh_token": "synthetic", "account_id": "fixture"},
                "last_refresh": datetime.now(timezone.utc).isoformat()}), encoding="utf-8")
            with socket.socket() as probe:
                probe.bind(("127.0.0.1", 0))
                port = probe.getsockname()[1]
            (root / "home/config.toml").write_text(f'''model="{MODEL}"
model_provider="native_fixture"
cli_auth_credentials_store="file"
chatgpt_base_url="http://127.0.0.1:{fixture.server_port}"
[analytics]
enabled=false
[features]
remote_models=false
secret_auth_storage=false
respect_system_proxy=false
system_proxy_fallback=false
enable_request_compression=false
[model_providers.native_fixture]
name="OpenAI"
base_url="http://127.0.0.1:{fixture.server_port}/v1"
wire_api="responses"
requires_openai_auth=true
supports_standalone_web_search=true
supports_websockets=false
request_max_retries=0
stream_max_retries=0
experimental_bearer_token="SYNTHETIC_NATIVE_TOOLS"
''', encoding="utf-8")
            env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("CODEX_", "OPENAI_", "CHATGPT_", "ANTHROPIC_", "AZURE_OPENAI_"))}
            for name in list(env):
                if name.upper() in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"):
                    del env[name]
            env["CODEX_HOME"] = str(root / "home")
            env["NO_PROXY"] = "127.0.0.1,localhost,::1"
            with (root / "service.log").open("wb") as log, httpx.Client(base_url=f"http://127.0.0.1:{port}", trust_env=False, timeout=150) as admin:
                service = subprocess.Popen([str(binary.resolve()), "serve", "--port", str(port), "--web-dir", str(root / "web")],
                    cwd=root, env=env, stdout=log, stderr=log, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
                fixture.native_pid = service.pid
                try:
                    for _ in range(150):
                        assert service.poll() is None, "Relay exited"
                        try:
                            if admin.get("/healthz").is_success:
                                break
                        except httpx.HTTPError:
                            pass
                        time.sleep(0.1)

                    def post(path, body):
                        response = admin.post(path, json=body)
                        assert response.is_success, (path, response.text)
                        return response.json()

                    disable_automatic_probes(admin.get("/api/operations").json(), post)
                    account = post("/api/accounts", {"name": "Native tool fixture", "nativeConfig": True})
                    revision = admin.get("/api/operations").json()["revision"]
                    post(f"/api/accounts/{account['id']}/route", {"revision": revision, "enabled": True})
                    key = post("/api/api-keys", {"name": "Native tools", "groupIds": ["00000000-0000-0000-0000-000000000000"]})
                    headers = {"Authorization": "Bearer " + key["secret"]}
                    image = {"model": "gpt-image-2", "prompt": "fixture", "background": "transparent", "quality": "auto", "size": "auto", "output_format": "png"}
                    settings = {"search_context_size":"high", "filters":{"allowed_domains":["example.com"]},
                                "user_location":{"type":"approximate","country":"US","city":"Boston","timezone":"America/New_York"}}
                    for case in ("generate", "edit", "search", "open", "image_error", "masked", "sized", "invalid_background"):
                        fixture.case = case
                        if case == "masked":
                            response = admin.post("/v1/images/edits", data={"model": "gpt-image-2", "prompt": "edit"},
                                files=[("image[]", ("image.png", PNG, "image/png")), ("mask", ("mask.png", PNG, "image/png"))], headers=headers)
                        elif case in ("search", "open"):
                            commands = {"search_query": [{"q": "native fixture"}]} if case == "search" else {"open": [{"ref_id": "turn0search0"}]}
                            search = {"id": "native-session", "model": MODEL, "input": [], "commands": commands,
                                      "settings": settings, "max_output_tokens": 4321}
                            if case == "search":
                                search["reasoning"] = {}
                                search["settings"] = {**settings, "image_settings": None,
                                                      "filters": {**settings["filters"], "blocked_domains": None}}
                            response = admin.post("/v1/alpha/search", json=search, headers=headers)
                        else:
                            body = {**image, "prompt": case}
                            if case == "edit":
                                body["images"] = ["data:image/png;base64," + base64.b64encode(PNG).decode()]
                            if case == "sized":
                                body["size"] = "1024x1024"
                            if case == "invalid_background":
                                body["background"] = True
                            response = admin.post("/v1/images/edits" if case == "edit" else "/v1/images/generations", json=body, headers=headers)
                        if not fixture.failures.empty():
                            raise AssertionError(fixture.failures.get())
                        if case in ("image_error", "invalid_background"):
                            assert not response.is_success, response.text
                            if case == "invalid_background":
                                assert response.status_code == 400, response.text
                                assert response.headers["x-codex-relay-upstream-transport"] == "direct-http"
                        else:
                            assert response.status_code == 200, (case, response.text)
                            assert response.headers["x-codex-relay-upstream-transport"] == ("direct-http" if case in ("masked", "sized") else "native-tools")
                            if case in ("search", "open"):
                                assert response.json()["output"] == "Native search output with turn0search0"
                                assert response.json()["results"][0]["ref_id"] == "turn0search0"
                                assert "encrypted_output" not in response.json()
                                assert response.json()["usage"]["total_tokens"] == 24
                                assert response.json()["native_usage"]["totalTokens"] == 24
                                upstream = next(r["body"] for r in fixture.requests if r["case"] == case and r["path"] == "/v1/alpha/search")
                                assert upstream.get("max_output_tokens") == 4321, upstream.get("max_output_tokens")
                                sent = upstream["settings"]
                                assert sent["search_context_size"] == "high", sent
                                assert sent["filters"]["allowed_domains"] == ["example.com"], sent
                                assert sent["user_location"]["city"] == "Boston", sent
                            else:
                                assert base64.b64decode(response.json()["data"][0]["b64_json"]) == PNG
                        record = next(r for r in admin.get("/api/statistics").json()["records"] if r["id"] == response.headers["x-request-id"])
                        direct_field = {"masked": "mask", "sized": "size", "invalid_background": "background"}.get(case)
                        if direct_field:
                            assert record["upstreamTransport"] == "http" and direct_field in record["directReason"], record
                        else:
                            assert record["upstreamTransport"] == "native" and record["directReason"] is None, record
                        requests = [r for r in fixture.requests if r["case"] == case]
                        if case == "invalid_background":
                            assert all(r["path"] != "/v1/responses" for r in requests), "Invalid background must not start a native turn"
                        assert sum(r["path"] != "/v1/responses" for r in requests) == 1, requests
                        for model_request in (r for r in requests if r["path"] == "/v1/responses"):
                            tool_specs = list(model_request["body"].get("tools", []))
                            for item in model_request["body"]["input"]:
                                if item["type"] == "additional_tools":
                                    tool_specs.extend(item["tools"])
                            expected = "web" if case in ("search", "open") else "image_gen"
                            assert [(t["type"], t["name"]) for t in tool_specs] == [("namespace", expected)], "Unexpected host tools exposed"
                        if case == "open":
                            ids = [r["body"]["id"] for r in fixture.requests if r["path"] == "/v1/alpha/search"]
                            assert len(set(ids)) == 1
                        print("PASS relay " + case, flush=True)
                        if case == "open":
                            count = len(fixture.requests)
                            for change in ({"settings": {"external_web_access": False}}, {"max_output_tokens": 4322}):
                                changed = admin.post("/v1/alpha/search", json={**search, **change}, headers=headers)
                                assert changed.status_code == 409 and changed.json()["error"]["code"] == "SEARCH_SESSION_EXPIRED"
                                assert len(fixture.requests) == count, "Changed search settings must not start another model turn"
                            print("PASS changed search settings preserve the original session boundary", flush=True)
                            check_search_policy(admin, fixture, headers, search)
                    fixture.case = "direct_search"
                    upstream_id = None
                    for options, cause in [({"filters":{"blocked_domains":["private.example"]}}, "blocked_domains"),
                                           ({}, "沿用搜索会话")]:
                        direct = {"id":"direct-session", "model":MODEL, "commands":{}, "settings":options}
                        response = admin.post("/v1/alpha/search", json=direct, headers=headers)
                        assert response.is_success and response.headers["x-codex-relay-upstream-transport"] == "direct-http"
                        sent = fixture.requests[-1]["body"]
                        if upstream_id is None:
                            upstream_id = sent["id"]
                            assert upstream_id and upstream_id != direct["id"]
                        assert sent == {**direct, "id": upstream_id}, sent
                        record = next(r for r in admin.get("/api/statistics").json()["records"] if r["id"] == response.headers["x-request-id"])
                        assert record["upstreamTransport"] == "http" and cause in record["directReason"]
                        assert "private.example" not in record["directReason"]
                    print("PASS direct search preserves domain restrictions and session bindings", flush=True)
                    fixture.case = "search_partial"
                    partial = admin.post("/v1/alpha/search", json={"id":"partial-session","model":MODEL,
                        "commands":{"search_query":[{"q":"fixture"}]}}, headers=headers)
                    assert partial.status_code == 400, partial.text
                    assert partial.json()["error"]["code"] == "UPSTREAM_REQUEST_REJECTED", partial.text
                    assert partial.json()["error"]["param"] == "commands.search_query", partial.text
                    content = admin.get(f"/api/requests/{partial.headers['x-request-id']}/content").json()
                    assert content["response"]["statusCode"] == 400 and content["response"]["body"] == partial.json(), content
                    assert "PRIVATE SEARCH DETAIL" not in json.dumps(content)
                    record = next(r for r in admin.get("/api/statistics").json()["records"] if r["id"] == partial.headers["x-request-id"])
                    assert record["status"] == "failed" and record["errorCode"] == "UPSTREAM_REQUEST_REJECTED", record
                    assert record["inputTokens"] == 30 and record["outputTokens"] == 6, record
                    print("PASS partial search failure preserves confirmed usage without success or replay", flush=True)
                    for r in fixture.requests:
                        if r["case"] == "search_partial" and r["path"] == "/v1/alpha/search":
                            settings = r["body"]["settings"]
                            assert "filters" not in settings and "user_location" not in settings, settings
                    count = len(fixture.requests)
                    old_ref = {"id":"partial-session", "model":MODEL, "commands":{"open":[{"ref_id":"turn0search0"}]}}
                    expired = admin.post("/v1/alpha/search", json=old_ref, headers=headers)
                    assert expired.status_code == 409 and expired.json()["error"]["code"] == "SEARCH_SESSION_EXPIRED", expired.text
                    assert len(fixture.requests) == count, "Expired reference must not start another model turn"
                    budgets = [r["body"].get("max_output_tokens") for r in fixture.requests
                               if r["case"] == "search_partial" and r["path"] == "/v1/alpha/search"]
                    assert len(budgets) == 2 and all(b and b > 0 for b in budgets), budgets
                    print(f"PASS native search limits: explicit 4321, automatic {budgets}", flush=True)
                    # Desktop keeps the chat ID and includes visible messages after cleanup.
                    with fixture.lock:
                        fixture.requests.clear()
                    fixture.case = "search"
                    def user_message(text):
                        return {"type":"message", "role":"user", "content":[{"type":"input_text", "text":text}]}

                    history = [user_message("fixture context"),
                               {"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"previous result turn0search0"}]},
                               user_message("shared question")]
                    chat = {"id":"partial-session", "model":MODEL, "input":history}
                    for commands in ({}, old_ref["commands"]):
                        rejected = admin.post("/v1/alpha/search", json={**chat, "commands":commands}, headers=headers)
                        assert rejected.status_code == 409 and rejected.json()["error"]["code"] == "SEARCH_SESSION_EXPIRED"
                    assert not fixture.requests, "A context-only follow-up or expired reference started a model turn"
                    query = {"search_query":[{"q":"native fixture"}]}
                    renewed = admin.post("/v1/alpha/search", json={**chat, "commands":query}, headers=headers)
                    assert renewed.status_code == 200, renewed.text
                    assert renewed.headers["x-codex-relay-upstream-transport"] == "native-tools"
                    assert sum(r["path"] == "/v1/alpha/search" for r in fixture.requests) == 1
                    model_input = next(r["body"]["input"] for r in fixture.requests if r["path"] == "/v1/responses")
                    assert "fixture context" in json.dumps(model_input) and "previous result turn0search0" in json.dumps(model_input)
                    ref = renewed.json()["results"][0]["ref_id"]
                    assert ref != "turn0search0" and ref in renewed.json()["output"]
                    count = len(fixture.requests)
                    assert admin.post("/v1/alpha/search", json={**chat, "commands":old_ref["commands"]}, headers=headers).status_code == 409
                    assert admin.post("/v1/alpha/search", json={**chat, "input":history[1:], "commands":query}, headers=headers).status_code == 409
                    # Advance from A,B to B,C while the original worker is still live.
                    window = [history[-1], {"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"second answer"}]},
                              user_message("new question")]
                    advanced = {**chat, "input":window}
                    reference = {"open":[{"ref_id":ref}]}
                    for commands in ({}, reference, {**query, **reference}):
                        rejected = admin.post("/v1/alpha/search", json={**advanced, "commands":commands}, headers=headers)
                        assert rejected.status_code == 409 and rejected.json()["error"]["code"] == "SEARCH_SESSION_EXPIRED"
                    assert len(fixture.requests) == count, "An old reference or changed live context reached the replacement session"
                    fixture.case = "open"
                    follow = admin.post("/v1/alpha/search", json={**chat, "commands":reference}, headers=headers)
                    assert follow.status_code == 200, follow.text
                    ids = [r["body"]["id"] for r in fixture.requests if r["path"] == "/v1/alpha/search"]
                    assert len(ids) == 2 and ids[0] == ids[1], "Rejected window must leave the old thread usable"
                    print("PASS native search recovers in the same chat with context and fresh references", flush=True)
                    with fixture.lock:
                        fixture.requests.clear()
                    fixture.case = "search"
                    shifted = admin.post("/v1/alpha/search", json={**advanced, "commands":query}, headers=headers)
                    assert shifted.status_code == 200, shifted.text
                    assert shifted.headers["x-codex-relay-upstream-transport"] == "native-tools"
                    new_ref = shifted.json()["results"][0]["ref_id"]
                    assert new_ref not in (ref, "turn0search0") and new_ref in shifted.json()["output"]
                    model_input = json.dumps(next(r["body"]["input"] for r in fixture.requests if r["path"] == "/v1/responses"))
                    assert "shared question" in model_input and "new question" in model_input and "fixture context" not in model_input
                    new_ids = [r["body"]["id"] for r in fixture.requests if r["path"] == "/v1/alpha/search"]
                    assert len(new_ids) == 1 and new_ids[0] != ids[0], "The new window must search once in a fresh thread"
                    count = len(fixture.requests)
                    for late in (chat, advanced):
                        stale = admin.post("/v1/alpha/search", json={**late, "commands":reference}, headers=headers)
                        assert stale.status_code == 409 and stale.json()["error"]["code"] == "SEARCH_SESSION_EXPIRED"
                    assert len(fixture.requests) == count, "The old reference reached the new thread"
                    fixture.case = "open"
                    follow = admin.post("/v1/alpha/search", json={**advanced, "commands":{"open":[{"ref_id":new_ref}]}}, headers=headers)
                    assert follow.status_code == 200, follow.text
                    assert [r["body"]["id"] for r in fixture.requests if r["path"] == "/v1/alpha/search"] == new_ids * 2
                    print("PASS sliding search window isolates context and references without replay", flush=True)
                    gap = {**chat, "input":[user_message("different turn"), user_message("after gap")]}
                    check_separate_windows(admin, fixture, headers, advanced, new_ref, new_ids[0], gap, query)
                    assert fixture.failures.empty(), list(fixture.failures.queue)
                    fixture.case = "cancel"
                    with ThreadPoolExecutor(max_workers=1) as executor:
                        pending = executor.submit(admin.post, "/v1/images/generations", json=image, headers=headers)
                        assert fixture.entered.wait(60)
                        post(f"/api/api-keys/{key['key']['id']}", {"revision": key['key']['revision'], "state": "revoked"})
                        cancelled = pending.result(timeout=15)
                        assert not cancelled.is_success
                    fixture.release.set()
                    assert admin.get("/api/operations").json()["active"] == 0
                    print("PASS relay revocation cancels native image and releases lease", flush=True)
                except Exception:
                    log.flush()
                    (ROOT / ".cache/native-tools-relay-requests.json").write_text(json.dumps(fixture.requests, ensure_ascii=False), encoding="utf-8")
                    print((root / "service.log").read_text(encoding="utf-8", errors="replace")[-3500:], flush=True)
                    raise
                finally:
                    fixture.release.set()
                    try:
                        admin.post("/api/service/stop", json={})
                    except httpx.HTTPError:
                        pass
                    try:
                        service.wait(timeout=15)
                    except subprocess.TimeoutExpired:
                        if os.name == "nt":
                            subprocess.run(["taskkill", "/PID", str(service.pid), "/T", "/F"], check=False,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW)
                        else:
                            service.terminate()
                        service.wait(timeout=10)
    finally:
        fixture.release.set()
        fixture.shutdown()
        fixture.server_close()
        serving.join(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--relay-binary", type=Path, default=ROOT / "target/debug/codex-relay.exe")
    parser.add_argument("--installation", type=Path, default=ROOT / ".cache/launch-config.json")
    args = parser.parse_args()
    run(args.relay_binary, args.installation)
