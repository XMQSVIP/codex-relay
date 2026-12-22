"""Installed app-server startup using the console's TOML and synthetic localhost accounts."""
import base64
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import time

from native_tools_client import Native, ROOT


def render(base, key, fast, ws):
    # Keep the fixture key out of argv and use the exact generator copied by the UI.
    script = """
        import { buildCodexConfig } from './web/src/codexConfig.ts';
        import { readFileSync } from 'node:fs';
        process.stdout.write(buildCodexConfig(JSON.parse(readFileSync(0, 'utf8'))));
    """
    options = {"baseUrl": base + "/v1", "secret": key, "model": "gpt-6.3-astra", "websocketEnabled": ws}
    if not fast:
        options["relayOnly"] = False
    return subprocess.check_output(
        ["node", "--import", "tsx", "--input-type=module", "-e", script], cwd=ROOT,
        input=json.dumps(options), text=True, encoding="utf-8")


def synthetic_login():
    claims = {"email": "test@example.test", "sub": "fixture", "exp": int(time.time()) + 3600,
              "https://api.openai.com/auth": {"chatgpt_account_id": "fixture", "chatgpt_user_id": "fixture",
                                             "chatgpt_plan_type": "pro"}}
    token = "e30." + base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip("=") + ".synthetic"
    return json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "last_refresh": datetime.now(timezone.utc).isoformat(),
                       "tokens": {"access_token": token, "id_token": token, "account_id": "fixture",
                                  "refresh_token": "synthetic"}}).encode()


def check(work, base, key, wire):
    assert base.startswith("http://127.0.0.1:")
    installation = json.loads((work / ".cache/launch-config.json").read_text(encoding="utf-8"))
    calls = []

    class Settings(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            if self.path.split("?")[0].endswith("/settings/user"):
                calls.append(time.monotonic())
                time.sleep(0.6)
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"commit_attribution_enabled":false}')

    results = []
    server = ThreadingHTTPServer(("127.0.0.1", 0), Settings)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        for ws in (False, True):
            for saved_login, fast in ((False, False), (False, True), (True, False), (True, True)):
                with tempfile.TemporaryDirectory(dir=work) as temp:
                    home = Path(temp)
                    workspace = home / "workspace"
                    workspace.mkdir()
                    auth = home / "auth.json"
                    login = synthetic_login() if saved_login else None
                    if login is not None:
                        auth.write_bytes(login)
                    cfg = render(base, key, fast, ws)
                    (home / "config.toml").write_text(
                        f'chatgpt_base_url="http://127.0.0.1:{server.server_port}"\n' + cfg +
                        'secret_auth_storage=false\nenable_request_compression=false\n', encoding="utf-8")
                    before = len(calls)
                    previous = len(wire)
                    client = Native(installation, home, workspace, subprocess.DEVNULL, isolated=True, timeout=30)
                    try:
                        client.start(installation, workspace, "gpt-6.3-astra", "OpenAI",
                                     {"features.skip_host_skill_discovery": False, "web_search": "disabled"})
                        start = time.monotonic()
                        client.begin("concurrency-desktop")
                        turn = client.finish()
                        elapsed = round((time.monotonic() - start) * 1000)
                        assert turn["status"] == "completed", turn["status"]
                    finally:
                        client.close()
                    assert (auth.read_bytes() if auth.exists() else None) == login
                    assert len(wire) == previous + 1 and wire[-1]["body"]["model"] == "gpt-6.3-astra"
                    count = len(calls) - before
                    # Assert the actual dependency, without imposing a machine-specific timing limit.
                    assert count == int(saved_login and not fast), (ws, saved_login, fast, count)
                    results.append({"websocket": ws, "saved_login": saved_login, "relay_only": fast,
                                    "settings_requests": count, "turn_ms": elapsed})
    finally:
        server.shutdown()
        server.server_close()
    return results
