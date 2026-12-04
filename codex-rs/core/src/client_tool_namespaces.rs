//! Recover legacy bridge calls only when the request contains one possible tool identity.
//! This changes the outbound copy, never saved history or tool execution records.
use codex_protocol::models::ResponseItem;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;

type Identities = HashMap<(String, String), HashSet<Option<String>>>;

fn identity(namespace: Option<&str>) -> Option<String> {
    Some(
        namespace
            .filter(|name| !name.is_empty())
            .unwrap_or(codex_protocol::DEFAULT_FUNCTION_NAMESPACE)
            .to_string(),
    )
}

fn declarations(identities: &mut Identities, tools: &[Value], namespace: Option<&str>) {
    for tool in tools {
        let (Some(kind), Some(name)) = (tool["type"].as_str(), tool["name"].as_str()) else {
            continue;
        };
        match kind {
            "namespace" => {
                if let Some(tools) = tool["tools"].as_array() {
                    declarations(identities, tools, Some(name));
                }
            }
            "function" | "custom" => {
                identities
                    .entry((kind.to_string(), name.to_string()))
                    .or_default()
                    .insert(identity(namespace));
            }
            _ => {}
        }
    }
}

fn is_unresolved_bridge_call(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::FunctionCall { namespace: None, call_id, .. }
            | ResponseItem::CustomToolCall { namespace: None, call_id, .. }
            if call_id.starts_with("toolu_")
    )
}

/// Allocation-free check so ordinary requests skip recovery entirely.
pub(super) fn needs_recovery(input: &[ResponseItem]) -> bool {
    input.iter().any(is_unresolved_bridge_call)
}

pub(super) fn recover(input: &mut [ResponseItem], tools: &[Value]) {
    if !needs_recovery(input) {
        return;
    }
    let mut identities = Identities::new();
    declarations(&mut identities, tools, /*namespace*/ None);
    for item in input.iter() {
        match item {
            ResponseItem::AdditionalTools { tools, .. } => {
                declarations(&mut identities, tools, /*namespace*/ None);
            }
            ResponseItem::ToolSearchOutput { tools, .. } => {
                declarations(&mut identities, tools, /*namespace*/ None);
            }
            ResponseItem::FunctionCall {
                name,
                namespace: None,
                call_id,
                ..
            } if !call_id.starts_with("toolu_") => {
                identities
                    .entry(("function".into(), name.clone()))
                    .or_default()
                    .insert(identity(None));
            }
            ResponseItem::CustomToolCall {
                name,
                namespace: None,
                call_id,
                ..
            } if !call_id.starts_with("toolu_") => {
                identities
                    .entry(("custom".into(), name.clone()))
                    .or_default()
                    .insert(identity(None));
            }
            ResponseItem::FunctionCall {
                name,
                namespace: Some(namespace),
                ..
            }
            | ResponseItem::FunctionCallOutput {
                name: Some(name),
                namespace: Some(namespace),
                ..
            } => {
                identities
                    .entry(("function".into(), name.clone()))
                    .or_default()
                    .insert(identity(Some(namespace)));
            }
            ResponseItem::CustomToolCall {
                name,
                namespace: Some(namespace),
                ..
            } => {
                identities
                    .entry(("custom".into(), name.clone()))
                    .or_default()
                    .insert(identity(Some(namespace)));
            }
            _ => {}
        }
    }
    let mut preceding = Identities::new();
    for item in input {
        let (kind, name, namespace, call_id) = match item {
            ResponseItem::AdditionalTools { tools, .. } => {
                declarations(&mut preceding, tools, /*namespace*/ None);
                continue;
            }
            ResponseItem::ToolSearchOutput { tools, .. } => {
                declarations(&mut preceding, tools, /*namespace*/ None);
                continue;
            }
            ResponseItem::FunctionCall {
                name,
                namespace,
                call_id,
                ..
            } => ("function", name, namespace, call_id),
            ResponseItem::CustomToolCall {
                name,
                namespace,
                call_id,
                ..
            } => ("custom", name, namespace, call_id),
            _ => continue,
        };
        let key = (kind.to_string(), name.clone());
        if let Some(namespace) = namespace {
            preceding
                .entry(key)
                .or_default()
                .insert(identity(Some(namespace)));
            continue;
        }
        // Only the old Claude bridge dropped this field. A normal bare call may
        // legitimately predate a tool's move into a namespace.
        if !call_id.starts_with("toolu_") {
            continue;
        }
        // Current declarations may veto a conflicting identity, but cannot
        // establish what an older call meant. Require evidence before the call.
        if let Some(candidates) = preceding.get(&key)
            && candidates.len() == 1
            && let Some(Some(resolved)) = candidates.iter().next()
            && identities.get(&key).is_some_and(|all| all == candidates)
        {
            *namespace = Some(resolved.clone());
        }
    }
}

/// Decode the legacy MCP `namespace::name` spelling in replayed Responses history.
pub(super) fn normalize_legacy_mcp_names(input: &mut [ResponseItem]) {
    fn valid(part: &str) -> bool {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    }

    for item in input {
        let (name, namespace) = match item {
            ResponseItem::FunctionCall {
                name, namespace, ..
            }
            | ResponseItem::FunctionCallOutput {
                name: Some(name),
                namespace,
                ..
            } => (name, namespace),
            _ => continue,
        };
        if namespace.is_none()
            && let Some((prefix, tool)) = name.split_once("::")
            && prefix.starts_with("mcp__")
            && valid(prefix)
            && valid(tool)
        {
            *namespace = Some(prefix.to_string());
            *name = tool.to_string();
        }
    }
}

#[cfg(test)]
#[path = "client_tool_namespaces_tests.rs"]
mod tests;
