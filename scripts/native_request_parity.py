"""Compare a synthetic official client's exact HTTP body with the model-side body.

The recording proxy is the client's configured Responses endpoint. Snapshot the
request there, before any fixture edits, so both legs use the same IDs, clock,
environment, attachments and answers without submitting a second model turn.
"""
import copy
import json


CASES = {"text", "long_text", "custom", "namespace", "function", "media", "reasoning_summary",
         "turn_effort", "turn_tier", "split_catalog", "partial_tool_catalog", "exec_options",
         "repeated_catalog", "repeated_tool_catalog", "desktop_context"}


def equal(left, right, path):
    """Fail on any unclassified change. Diagnostics contain paths, not content."""
    assert type(left) is type(right), f"{path} type changed"
    if isinstance(left, dict):
        assert left.keys() == right.keys(), f"{path} changed keys {left.keys() ^ right.keys()}"
        for key in left:
            equal(left[key], right[key], f"{path}.{key}")
    elif isinstance(left, list):
        assert len(left) == len(right), f"{path} length {len(left)} -> {len(right)}"
        for index, pair in enumerate(zip(left, right)):
            equal(*pair, f"{path}[{index}]")
    else:
        assert left == right, f"{path} changed"


def check_metadata(client, native, path):
    # The app-server owns these identities. Do not let a comparison mask a
    # forwarded client identity, or drop every field in the nested metadata.
    def independent(a, b, fields):
        for key in fields:
            if key in a or key in b:
                old, new = a.pop(key, None), b.pop(key, None)
                assert old and new and old != new, f"{path}.{key} missing or reused"

    independent(client, native, ["prompt_cache_key"])
    a, b = client["client_metadata"], native["client_metadata"]
    independent(a, b, ["session_id", "thread_id", "turn_id", "root_turn_id",
                       "x-codex-installation-id", "x-codex-window-id"])
    for meta in (a, b):
        assert meta.pop("originator")
        meta["x-codex-turn-metadata"] = json.loads(meta["x-codex-turn-metadata"])
    a, b = a["x-codex-turn-metadata"], b["x-codex-turn-metadata"]
    independent(a, b, ["session_id", "thread_id", "turn_id", "root_turn_id", "installation_id",
                       "window_id", "context_window_id"])
    for turn in (a, b):
        assert isinstance(turn.pop("turn_started_at_unix_ms"), int)


def tool_name(namespace, name):
    return name if namespace == "functions" else f"{namespace}__{name}"


def check_catalog(client, native, path):
    # Compare every function in order against the original, including input
    # schemas. Only the registered custom wrapper has a different wire type.
    original, actual = client.pop("tools"), native.pop("tools")
    client.pop("id", None)
    native.pop("id", None)
    assert len(actual) == 1, f"{path} unexpected namespace count"
    members = iter(actual[0].pop("tools"))
    equal(actual[0], {"name": "functions", "type": "namespace", "description": ""}, path)
    for group in original:
        assert set(group) == {"type", "name", "description", "tools"} and group["type"] == "namespace"
        for index, tool in enumerate(group["tools"]):
            member = next(members, None)
            assert member is not None, f"{path} lost a tool"
            tool["name"] = tool_name(group["name"], tool["name"])
            if not index and group["description"]:
                tool["description"] = f'{group["name"]} tools: {group["description"]}\n' + tool["description"]
            if tool["type"] == "custom":
                schema = member.pop("parameters")
                prop = schema["properties"]["input"]
                assert prop.pop("description")
                equal(schema, {"type": "object", "properties": {"input": {"type": "string"}},
                               "required": ["input"], "additionalProperties": False}, path)
                assert member.pop("strict") is False and member.pop("type") == "function"
                tool.pop("type")
                description = member.pop("description")
                source = tool.pop("description")
                if tool["name"] == "exec":
                    source = source.replace(
                        "- Accepts raw JavaScript source text, not JSON, quoted strings, or markdown code fences.",
                        "- The decoded input string contains raw JavaScript without extra quotes or Markdown fences.", 1)
                    assert '{"input":"// @exec:' in description
                assert source in description and '{"input":"..."}' in description
                grammar = tool.pop("format")
                assert grammar["type"] == "grammar" and grammar["definition"] in description
                assert grammar["syntax"] in description
            equal(tool, member, f'{path}.{tool["name"]}')
    assert next(members, None) is None, f"{path} unexpected host tool"


def compare(direct, model_wire):
    assert len(direct) == len(model_wire) > 0
    for index, (original, capture) in enumerate(zip(direct, model_wire)):
        left, right = copy.deepcopy(original), copy.deepcopy(capture["body"])
        path = f"request[{index}]"
        check_metadata(left, right, path)
        assert left["input"][0]["type"] == right["input"][0]["type"] == "additional_tools"
        check_catalog(left["input"][0], right["input"][0], path + ".catalog")
        assert len(left["input"]) == len(right["input"]), f"{path}.input length changed"
        for position, (a, b) in enumerate(zip(left["input"], right["input"])):
            kind = a["type"]
            item_path = f"{path}.input[{position}]"
            equal(kind.replace("custom_tool_call", "function_call"), b.get("type"), item_path + ".type")
            if kind in ("function_call", "custom_tool_call"):
                a["name"] = tool_name(a.pop("namespace", "functions"), a["name"])
                assert b.pop("namespace", "functions") == "functions"
            if kind == "custom_tool_call":
                a["type"] = "function_call"
                a["arguments"] = {"input": a.pop("input")}
                assert isinstance(b.get("arguments"), str), f"{item_path}.arguments missing"
                b["arguments"] = json.loads(b["arguments"])
            if kind == "custom_tool_call_output":
                a["type"] = "function_call_output"
            if kind in ("function_call_output", "custom_tool_call", "custom_tool_call_output"):
                # Recreated items get their own typed IDs. call_id stays exact.
                a.pop("id", None)
                b.pop("id", None)
            if a.get("role") == "assistant":
                for part in a["content"]:
                    if part.get("logprobs") == []:
                        part.pop("logprobs")
        equal(left, right, path)
    return len(direct)
