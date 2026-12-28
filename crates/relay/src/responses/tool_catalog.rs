//! Responses declarations stay in history; the current catalog registers native callbacks.
//! app-server dynamic tools accept JSON functions, so freeform tools use an input string.
use super::client_actions;
use crate::error::Error;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod history;
mod isolated;
pub(super) use isolated::Layout;
mod registration;
#[cfg(test)]
mod tests;
#[cfg(test)]
use registration::parse;

pub(super) use history::native_input;
#[cfg(test)]
pub(super) use history::{native_history, native_history_with_catalog};
pub(super) use registration::{functions, is_custom, parse_owned, resolve};

pub(super) const SEARCH_NAME: &str = "__relay_tool_search";

// Match the client contract from core/src/tools/code_mode/execute_spec.rs.
// An unrelated custom tool called exec need not accept a JavaScript pragma.
pub(super) fn accepts_exec_pragma(tools: &[Value]) -> bool {
    const GRAMMAR: &str = r#"start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/"#;
    tools.iter().any(|group| {
        group["type"] == "namespace"
            && group["name"] == "functions"
            && group["tools"].as_array().is_some_and(|members| {
                members.iter().any(|tool| {
                    registration::code_mode_exec(tool)
                        && tool["format"]["definition"].as_str().map(str::trim) == Some(GRAMMAR)
                })
            })
    })
}

const DEFERRED_NAMESPACE: &str = "relay_deferred";
const NATIVE_NAMESPACE_DESCRIPTION_CHARS: usize = 1024;

/// Diagnose identities without echoing tool arguments, code, or arbitrary model text.
pub(super) fn scope_error(reason: &str, namespace: Option<&str>, name: &str) -> Error {
    fn identifier(value: &str, limit: usize) -> &str {
        if !value.is_empty()
            && value.len() <= limit
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            value
        } else {
            "<invalid>"
        }
    }
    let namespace = namespace.map_or("<none>", |ns| identifier(ns, 64));
    let name = identifier(name, 128);
    Error::new(
        "NATIVE_TOOL_SCOPE",
        &format!("{reason}（namespace={namespace}, name={name}）"),
    )
}

#[derive(Clone)]
struct Identity {
    namespace: Option<String>,
    name: String,
    native_namespace: Option<String>,
    native_name: String,
}
fn identities(tools: &[Value]) -> Vec<Identity> {
    let mut result = vec![];
    for tool in tools {
        let (namespace, members) = if tool["type"] == "namespace" {
            (
                tool["name"].as_str(),
                tool["tools"].as_array().unwrap().as_slice(),
            )
        } else {
            (None, std::slice::from_ref(tool))
        };
        for member in members {
            let name = if member["type"] == "tool_search" {
                SEARCH_NAME
            } else if let Some(action) = client_actions::definition(member) {
                action.name
            } else if let Some(name) = member["name"].as_str() {
                name
            } else {
                continue;
            };
            result.push(Identity {
                namespace: namespace.map(str::to_owned),
                name: name.into(),
                native_namespace: namespace.map(|ns| native_name(ns, true)).or_else(|| {
                    (member["defer_loading"] == true).then(|| DEFERRED_NAMESPACE.into())
                }),
                native_name: member_name(name, namespace.is_none()),
            });
        }
    }
    result
}

// app-server reserves these namespaces and the mcp prefix. Escape our own prefix
// too, so a caller cannot collide with an escaped name. Names are stable across turns.
fn member_name(name: &str, bare: bool) -> String {
    if (bare && matches!(name, "exec_command" | "shell_command")) || name.contains('.') {
        alias(name)
    } else {
        native_name(name, false)
    }
}

fn alias(name: &str) -> String {
    format!(
        "relay_{}",
        &hex::encode(Sha256::digest(name.as_bytes()))[..48]
    )
}

fn native_name(name: &str, namespace: bool) -> String {
    let reserved = name == "mcp"
        || name.starts_with("mcp__")
        || name.starts_with("relay_")
        || (namespace
            && [
                "api_tool",
                "browser",
                "computer",
                "container",
                "file_search",
                "functions",
                "image_gen",
                "multi_tool_use",
                "python",
                "python_user_visible",
                "submodel_delegator",
                "terminal",
                "tool_search",
                "web",
                "clock",
                "collaboration",
            ]
            .contains(&name));
    if reserved {
        alias(name)
    } else {
        name.to_owned()
    }
}

fn native_declarations(tools: &[Value]) -> Vec<Value> {
    let mut result = vec![];
    merge(&mut result, declarations(tools, true));
    result
}
fn declarations(tools: &[Value], top_level: bool) -> Vec<Value> {
    functions(tools, None)
        .into_iter()
        .map(|mut tool| {
            if let Some(name) = tool["name"].as_str() {
                tool["name"] = json!(if tool["type"]=="namespace" {native_name(name,true)} else {member_name(name,top_level)});
            }
            if tool["type"] == "namespace" {
                tool["tools"] = declarations(tool["tools"].as_array().unwrap(), false).into();
            } else if top_level && tool["defer_loading"]==true {
                // One namespace entry per declaration preserves declaration order;
                // merged registration below combines members of this namespace.
                return json!({"type":"namespace","name":DEFERRED_NAMESPACE,"description":"Deferred caller tools","tools":[tool]});
            }
            tool
        })
        .collect()
}

pub(super) fn native(tools: &[Value]) -> Vec<Value> {
    let mut catalog = vec![];
    merge(&mut catalog, native_declarations(tools));
    // app-server bounds namespace descriptions at registration. Keep the full
    // descriptions in the caller catalog and injected history, where the model
    // still needs them; only shorten the dynamic callback registration copy.
    for tool in &mut catalog {
        if tool["type"] == "namespace"
            && let Some(description) = tool["description"].as_str()
            && let Some((end, _)) = description
                .char_indices()
                .nth(NATIVE_NAMESPACE_DESCRIPTION_CHARS)
        {
            tool["description"] = json!(&description[..end]);
        }
    }
    crate::protocol_tools::native(&catalog)
}

pub(super) fn client_identity(
    tools: &[Value],
    namespace: Option<&str>,
    name: &str,
) -> Option<(Option<String>, String)> {
    identities(tools)
        .into_iter()
        .find(|entry| {
            entry.native_name == name
                && match entry.native_namespace.as_deref() {
                    Some(ns) => namespace == Some(ns),
                    None => matches!(namespace, None | Some("functions")),
                }
        })
        .map(|entry| (entry.namespace, entry.name))
}

/// Instructions can retain caller names even though dynamic registration needs
/// aliases. Raw model output may use either spelling; callbacks still require
/// the registered native identity. Prefer native aliases to preserve their mapping.
pub(super) fn output_identity(
    tools: &[Value],
    namespace: Option<&str>,
    name: &str,
) -> Option<(Option<String>, String)> {
    client_identity(tools, namespace, name).or_else(|| {
        let map = identities(tools);
        original_identity(&map, namespace, name)
            .or_else(|| {
                // Raw model calls can omit the default `functions` namespace,
                // including desktop custom calls such as exec. Only restore
                // that declared default after exact identities have failed;
                // other namespaces and native callbacks remain strict.
                if namespace.is_none() {
                    original_identity(&map, Some("functions"), name)
                } else {
                    None
                }
            })
            .map(|entry| (entry.namespace.clone(), entry.name.clone()))
    })
}

fn original_identity<'a>(
    map: &'a [Identity],
    namespace: Option<&str>,
    name: &str,
) -> Option<&'a Identity> {
    map.iter()
        .find(|entry| entry.name == name && entry.namespace.as_deref() == namespace)
        .or_else(|| {
            // The native Responses protocol also spells bare tools as functions.name.
            (namespace == Some("functions"))
                .then(|| {
                    map.iter()
                        .find(|entry| entry.name == name && entry.namespace.is_none())
                })
                .flatten()
        })
}

fn merge(tools: &mut Vec<Value>, incoming: Vec<Value>) {
    fn key(tool: &Value) -> std::borrow::Cow<'_, str> {
        match tool["name"].as_str() {
            Some(name) => name.into(),
            None => format!("@{}", tool["type"].as_str().unwrap_or("")).into(),
        }
    }
    for tool in incoming {
        let incoming_key = key(&tool);
        if let Some(old) = tools.iter_mut().find(|old| key(old) == incoming_key) {
            if old["type"] == "namespace" && tool["type"] == "namespace" {
                merge(
                    old["tools"].as_array_mut().unwrap(),
                    tool["tools"].as_array().unwrap().clone(),
                );
                old["description"] = tool["description"].clone();
            } else {
                *old = tool;
            }
        } else {
            tools.push(tool);
        }
    }
}
