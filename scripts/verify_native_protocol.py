"""Export and check this installation's native schema. No login or inference."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile


def tool_reply_properties(schema):
    """Require both fields in a single accepted reply, including local union refs."""
    variants = schema.get("anyOf") or schema.get("oneOf") or [schema]
    for variant in variants:
        ref = variant.get("$ref", "")
        if ref.startswith("#/definitions/"):
            variant = schema["definitions"][ref.split("/")[-1]]
        fields = variant.get("properties", {})
        if (fields.get("success", {}).get("type") == "boolean"
                and fields.get("contentItems", {}).get("type") == "array"
                and {"success", "contentItems"} <= set(variant.get("required", []))):
            return fields
    raise AssertionError("DynamicToolCallResponse must accept success and contentItems together")


ROOT = Path(__file__).resolve().parent.parent
CACHE = Path(os.environ.get("BRIDGE_NATIVE_TEST_CACHE", ROOT / ".cache"))
installation = json.loads((CACHE / "launch-config.json").read_bytes())
executable = Path(installation["appServerExecutable"])
with executable.open("rb") as binary:
    digest = hashlib.file_digest(binary, "sha256").hexdigest()
assert digest == installation["appServerSha256"], "Run prepare again after a native update."
checks = {
    "v1/InitializeParams.json": ["clientInfo", "capabilities"],
    "v2/GetAccountParams.json": ["refreshToken"],
    "v2/AccountLoginCompletedNotification.json": ["loginId", "success", "error"],
    "v2/CancelLoginAccountParams.json": ["loginId"],
    "v2/ThreadStartParams.json": ["dynamicTools", "experimentalRawEvents", "ephemeral", "config"],
    "v2/TurnStartParams.json": ["threadId", "input", "effort"],
    "v2/TurnInterruptParams.json": ["threadId", "turnId"],
    "DynamicToolCallParams.json": ["threadId", "turnId", "callId", "tool", "arguments"],
    "DynamicToolCallResponse.json": ["success", "contentItems"],
    "ChatgptAuthTokensRefreshParams.json": ["previousAccountId", "reason"],
    "ChatgptAuthTokensRefreshResponse.json": ["accessToken", "chatgptAccountId"],
    "AttestationGenerateResponse.json": ["token"],
}
with tempfile.TemporaryDirectory(prefix="native-schema-", dir=CACHE) as directory:
    subprocess.run([str(executable), "app-server", "generate-json-schema", "--experimental", "--out", directory], check=True, timeout=30, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    schemas = Path(directory)
    # Check only this export. A prior version may have left files in the cache.
    client = json.loads((schemas / "ClientRequest.json").read_bytes())
    client_methods = {method for variant in client["oneOf"]
                      for method in variant["properties"]["method"]["enum"]}
    required = {"initialize", "account/read", "account/login/start", "thread/start", "turn/start", "turn/interrupt"}
    assert required <= client_methods, f"Missing native methods: {sorted(required - client_methods)}"
    auth_exported = "getAuthStatus" in client_methods
    requests = json.loads((schemas / "ServerRequest.json").read_text())
    methods = {method for variant in requests["oneOf"]
               for method in variant["properties"]["method"]["enum"]}
    assert {"item/tool/call", "attestation/generate", "account/chatgptAuthTokens/refresh"} <= methods
    host_time = "currentTime/read" in methods
    if host_time:
        checks["CurrentTimeReadParams.json"] = ["threadId"]
        checks["CurrentTimeReadResponse.json"] = ["currentTimeAt"]
    hashes = {}
    for name, fields in checks.items():
        raw = (schemas / name).read_bytes()
        schema = json.loads(raw)
        properties = (tool_reply_properties(schema) if name == "DynamicToolCallResponse.json"
                      else schema.get("properties", {}))
        assert set(fields) <= properties.keys(), f"Native fields changed: {name}"
        hashes[name] = hashlib.sha256(raw).hexdigest()
    initialize = json.loads((schemas / "v1/InitializeParams.json").read_text())
    attestation = initialize["definitions"]["InitializeCapabilities"]["properties"]["requestAttestation"]
    assert attestation["type"] == "boolean" and attestation["default"] is False
    if host_time:
        time_response = json.loads((schemas / "CurrentTimeReadResponse.json").read_text())
        assert time_response["properties"]["currentTimeAt"]["type"] == "integer"
        assert time_response["properties"]["currentTimeAt"]["format"] == "int64"
    params_raw = (schemas / "AttestationGenerateParams.json").read_bytes()
    params = json.loads(params_raw)
    assert params["type"] == "object" and not params.get("properties")
    hashes["AttestationGenerateParams.json"] = hashlib.sha256(params_raw).hexdigest()
    login = json.loads((schemas / "v2/LoginAccountParams.json").read_text())
    variants = {item["properties"]["type"]["enum"][0]: item for item in login["oneOf"]}
    assert {"chatgpt", "chatgptDeviceCode", "chatgptAuthTokens"} <= variants.keys()
    assert {"codexStreamlinedLogin", "useHostedLoginSuccessPage"} <= variants["chatgpt"]["properties"].keys()
    assert {"accessToken", "chatgptAccountId"} <= set(variants["chatgptAuthTokens"]["required"])
    hashes["v2/LoginAccountParams.json"] = hashlib.sha256((schemas / "v2/LoginAccountParams.json").read_bytes()).hexdigest()
    # Replace only individual generated schema files, never installation or account data.
    export = CACHE / "native-protocol"
    for source in schemas.rglob("*.json"):
        target = export / source.relative_to(schemas)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(source.read_bytes())
report = {
    "appServerVersion": installation["appServerVersion"],
    "appServerSha256": digest,
    "hostTimeCallback": host_time,
    "schemas": hashes,
    "getAuthStatusExported": auth_exported,
}
(CACHE / "native-protocol-check.json").write_text(json.dumps(report, indent=2) + "\n")
print(f"PASS: {len(hashes)} installed native schemas; ChatGPT login, external tokens, refresh, tools, turns and attestation. currentTime/read: {host_time}.")
print(f"getAuthStatus exported: {auth_exported}. Runtime support requires the synthetic OAuth test.")
