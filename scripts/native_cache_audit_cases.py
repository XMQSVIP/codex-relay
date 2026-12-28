"""Synthetic response variants for installed-client cache roundtrip validation."""
import copy
import json
import uuid

CASES = (
    "desktop_context", "split_catalog", "partial_tool_catalog", "exec_options",
    "text", "long_text", "repeated_catalog", "repeated_tool_catalog", "message_null_cipher", "message_empty_metadata", "message_parts", "compact_replay",
    "reasoning_missing", "reasoning_null", "reasoning_empty", "reasoning_summary",
    "reasoning_plain", "reasoning_text", "message_cipher", "function", "parallel", "serial_violation",
    "namespace", "image_result", "error_result", "custom", "command_sessions", "settings_null", "settings_auto",
    "tool_agent_mail", "turn_agent_mail", "tool_output_defaults",
    "turn_effort", "turn_tier", "turn_model", "settings_reset", "tool_turn_settings", "tool_settings_changed",
    "identity_header_rotation", "identity_thread_change", "identity_conflict", "identity_anonymous_child", "scoped_fork",
)
FALLBACK_CASES = {"message_cipher", "identity_thread_change", "exec_options"}
CODE_MODE_CASES = {"custom", "command_sessions", "exec_options"}
TOOL_CASES = CODE_MODE_CASES | {
    "partial_tool_catalog",
    "repeated_tool_catalog", "function", "compact_replay", "parallel", "serial_violation", "namespace",
    "image_result", "media", "error_result", "tool_turn_settings", "tool_settings_changed",
    "tool_agent_mail", "tool_output_defaults",
}


def compact_response_items(case, call_index, message, model_body, phase):
    if phase == "mid_turn" and call_index == 4:
        call, = response_items(case, 1, message, model_body)
        call["call_id"] = "audit-mid"
        return [call]
    if call_index != 1:
        return [message]

    call, = response_items(case, 1, message, model_body)
    note = copy.deepcopy(message)
    note["phase"] = "commentary"
    note["internal_chat_message_metadata_passthrough"]["content_item_kinds"] = ["synthetic"]
    note["content"] = [{"type": "output_text", "text": "Synthetic note", "logprobs": []}]
    if case == "custom":
        note["content"] = [{"type": "output_text", "text": "Synthetic "},
                           {"type": "output_text", "text": "说明", "annotations": [], "logprobs": []}]
        call.pop("namespace", None)
        call["arguments"] = json.dumps(json.loads(call["arguments"]), indent=2)
    reasoning = {"type": "reasoning", "id": "rs_" + uuid.uuid4().hex, "summary": [],
                 "content": [], "encrypted_content": "synthetic-reasoning-state"}
    return [note, reasoning, call]


def response_items(case, call_index, message, model_body):
    """Only the first response varies; later turns prove recovery and continuity."""
    item = copy.deepcopy(message)
    if call_index != 1:
        return [item]
    if case == "message_null_cipher":
        item["encrypted_content"] = None
    elif case == "message_empty_metadata":
        item["internal_chat_message_metadata_passthrough"] = None
    elif case == "message_cipher":
        item["encrypted_content"] = "synthetic-message-cipher"
    elif case == "message_parts":
        text = item["content"][0]["text"]
        item["content"] = [{"type": "output_text", "text": text[:5]},
                           {"type": "output_text", "text": text[5:]}]
    elif case.startswith("reasoning_"):
        reasoning = {"type": "reasoning", "id": "rs_" + uuid.uuid4().hex,
                     "summary": [], "encrypted_content": "synthetic-reasoning-state"}
        if case == "reasoning_null":
            reasoning["content"] = None
        elif case == "reasoning_empty":
            reasoning["content"] = []
        elif case == "reasoning_summary":
            reasoning["summary"] = [{"type": "summary_text", "text": "Synthetic summary"}]
        elif case in ("reasoning_plain", "reasoning_text"):
            reasoning["content"] = [{"type": "reasoning_text" if case == "reasoning_plain" else "text",
                                     "text": "Synthetic reasoning content"}]
        return [reasoning, item]
    elif case in TOOL_CASES:
        # Discover the registered name on the wire; namespaces may be escaped by the bridge.
        catalog = list(model_body.get("tools") or [])
        for entry in model_body.get("input", []):
            if entry.get("type") == "additional_tools":
                catalog.extend(entry["tools"])
        found = []
        for tool in catalog:
            if tool.get("type") == "namespace":
                found.extend((tool["name"], member) for member in tool["tools"])
            else:
                found.append((None, tool))
        tool_name = "exec" if case in CODE_MODE_CASES else ("audit_ns__unused_fixture_tool" if case == "namespace" else "unused_fixture_tool")
        namespace, tool = next((namespace, tool) for namespace, tool in found
                               if tool.get("name") == tool_name)
        arguments = {"case": case} if case not in CODE_MODE_CASES else {
            "input": 'text(await tools.unused_fixture_tool({case:"custom"}));'}
        if case == "exec_options":
            arguments.update(yield_time_ms=10000, max_output_tokens=1000)
        call = {"type": "function_call", "id": "fc_" + uuid.uuid4().hex,
                "call_id": "audit-call", "name": tool["name"], "arguments": json.dumps(arguments),
                "status": "completed", "encrypted_content": None}
        if namespace:
            call["namespace"] = namespace
        return [call, {**call, "id": "fc_" + uuid.uuid4().hex, "call_id": "audit-parallel"}] if case in ("parallel", "serial_violation") else [call]
    return [item]
