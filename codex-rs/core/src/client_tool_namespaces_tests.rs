use super::needs_recovery;
use super::recover;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test_case::test_case("function", "function_call", "arguments"; "function")]
#[test_case::test_case("custom", "custom_tool_call", "input"; "custom")]
fn recovers_unique_identity_without_changing_call_or_result(
    kind: &str,
    call_kind: &str,
    payload: &str,
) {
    let call =
        json!({"type": call_kind, "name": "run", "call_id": "toolu_saved", payload: "unchanged"});
    let result = json!({"type": format!("{call_kind}_output"), "call_id": "toolu_saved", "output": "completed once"});
    let declarations = json!({"type":"additional_tools", "role":"developer", "tools":[{"type":"namespace", "name":"tools", "tools":[{"type":kind,"name":"run"}]}]});
    let original: Vec<ResponseItem> =
        serde_json::from_value(json!([declarations, call, result])).unwrap();
    let mut request = original.clone();
    recover(
        &mut request,
        &[json!({"type":"namespace", "name":"tools", "tools":[{"type":kind,"name":"run"}]})],
    );
    let mut expected = original.clone();
    match &mut expected[1] {
        ResponseItem::FunctionCall { namespace, .. }
        | ResponseItem::CustomToolCall { namespace, .. } => *namespace = Some("tools".into()),
        _ => unreachable!(),
    }
    assert_eq!(request, expected);
    recover(&mut request, &[]);
    assert_eq!(request, expected);
    assert_eq!(
        serde_json::to_value(&original).unwrap()[1].get("namespace"),
        None
    );
}

#[test_case::test_case(json!([]); "unknown")]
#[test_case::test_case(json!([{"type":"function","name":"run"}]); "bare collision")]
#[test_case::test_case(json!([{"type":"namespace","name":"other","tools":[{"type":"function","name":"run"}]}]); "namespace collision")]
fn refuses_unknown_or_ambiguous_names(extra: serde_json::Value) {
    let mut input:Vec<ResponseItem>=serde_json::from_value(json!([
        {"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"saved","tools":[{"type":"function","name":"run"}]}]},
        {"type":"function_call","name":"run","call_id":"toolu_missing","arguments":"{}"}
    ])).unwrap();
    let original = input.clone();
    let mut tools = extra.as_array().unwrap().clone();
    if tools.is_empty() {
        input.remove(0);
    } else {
        tools.push(
            json!({"type":"namespace","name":"tools","tools":[{"type":"function","name":"run"}]}),
        );
    }
    let original = if tools.is_empty() {
        vec![original[1].clone()]
    } else {
        original
    };
    recover(&mut input, &tools);
    assert_eq!(input, original);
}

#[test]
fn uses_historical_declarations_and_preserves_explicit_identity() {
    let mut input:Vec<ResponseItem>=serde_json::from_value(json!([
        {"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"saved","tools":[{"type":"custom","name":"patch"}]}]},
        {"type":"custom_tool_call","name":"patch","call_id":"toolu_missing","input":"patch"},
        {"type":"function_call","name":"run","namespace":"explicit","call_id":"kept","arguments":"{}"},
        {"type":"function_call","name":"run","call_id":"toolu_recovered","arguments":"{}"}
    ])).unwrap();
    let mut expected = input.clone();
    if let ResponseItem::CustomToolCall { namespace, .. } = &mut expected[1] {
        *namespace = Some("saved".into());
    }
    if let ResponseItem::FunctionCall { namespace, .. } = &mut expected[3] {
        *namespace = Some("explicit".into());
    }
    recover(&mut input, &[]);
    assert_eq!(input, expected);
}

#[test]
fn current_or_future_declarations_cannot_relabel_old_bare_calls() {
    let declarations = json!({"type":"additional_tools", "role":"developer", "tools":[{"type":"namespace","name":"new","tools":[{"type":"function","name":"run"}]}]});
    let mut input: Vec<ResponseItem> = serde_json::from_value(json!([
        {"type":"function_call","name":"run","call_id":"toolu_old","arguments":"{}"},
        declarations,
        {"type":"function_call","name":"run","call_id":"call_bare","arguments":"{}"}
    ]))
    .unwrap();
    let original = input.clone();
    recover(
        &mut input,
        &[json!({"type":"namespace","name":"new","tools":[{"type":"function","name":"run"}]})],
    );
    assert_eq!(input, original);
}

#[test]
fn resumes_observed_collaboration_history_with_default_namespace_aliases() {
    let mut input:Vec<ResponseItem>=serde_json::from_value(json!([
        {"type":"additional_tools","role":"developer","tools":[
            {"type":"namespace","name":"agentroute_collaboration","tools":[{"type":"function","name":"list_agents"}]},
            {"type":"namespace","name":"functions","tools":[{"type":"function","name":"exec_command"}]}
        ]},
        {"type":"function_call","namespace":"agentroute_collaboration","name":"list_agents","call_id":"call_prior","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_prior","output":"saved agents"},
        {"type":"function_call","name":"list_agents","call_id":"toolu_legacy","arguments":"{}"},
        {"type":"function_call_output","call_id":"toolu_legacy","output":"completed list"},
        {"type":"function_call","name":"exec_command","call_id":"toolu_default","arguments":"{}"}
    ])).unwrap();
    let mut expected = input.clone();
    if let ResponseItem::FunctionCall { namespace, .. } = &mut expected[3] {
        *namespace = Some("agentroute_collaboration".into());
    }
    if let ResponseItem::FunctionCall { namespace, .. } = &mut expected[5] {
        *namespace = Some("functions".into());
    }
    recover(
        &mut input,
        &[json!({"type":"function","name":"exec_command"})],
    );
    assert_eq!(input, expected);
}

#[test]
fn only_unresolved_claude_bridge_calls_need_recovery() {
    let items = |value| serde_json::from_value::<Vec<ResponseItem>>(value).unwrap();
    assert!(!needs_recovery(&items(json!([
        {"type":"function_call","name":"run","call_id":"call_bare","arguments":"{}"},
        {"type":"function_call","name":"run","namespace":"tools","call_id":"toolu_named","arguments":"{}"},
        {"type":"function_call_output","call_id":"toolu_missing","output":"done"}
    ]))));
    assert!(needs_recovery(&items(json!([
        {"type":"custom_tool_call","name":"patch","call_id":"toolu_missing","input":"x"}
    ]))));
}
