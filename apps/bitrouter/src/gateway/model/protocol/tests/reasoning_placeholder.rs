//! Blank reasoning for targets that refuse tool history without it.
use super::adapter_for;
use crate::gateway::model::target::ModelTarget;
use anyhow::Result;
use bitrouter_ai::types::{ApiProtocol, ModelCompatibility};
use serde_json::{Value, json};

fn target(api_protocol: ApiProtocol, registered: bool) -> Result<ModelTarget> {
    let compatibility: ModelCompatibility = serde_json::from_value(json!({
        "chat_completions": {"reasoning_placeholder": registered},
        "messages": {"reasoning_placeholder": registered, "unsigned_thinking": true},
        "responses": {"reasoning_placeholder": registered},
    }))?;
    Ok(ModelTarget {
        provider_name: "provider".into(),
        service_id: "m".into(),
        api_protocol,
        api_base: "https://example.invalid/v1".into(),
        api_key: "secret".into(),
        credential_priority: Default::default(),
        account_label: None,
        auth_scheme: Default::default(),
        compatibility,
    })
}

fn render(source: ApiProtocol, body: Value, target: &ModelTarget) -> Result<Value> {
    let prompt = adapter_for(source)?.parse_request(body)?;
    let adapter = adapter_for(target.api_protocol.clone())?;
    Ok(adapter.render_request_for_target(&prompt, target)?)
}

/// One finished tool turn, one plain turn and a new question.
fn history() -> Value {
    json!({"model":"m","max_completion_tokens":16,"messages":[
        {"role":"user","content":"weather?"},
        {"role":"assistant","content":"Looking.","tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"f","arguments":"{}"}},
            {"id":"call_2","type":"function","function":{"name":"f","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"call_1","content":"18C"},
        {"role":"tool","tool_call_id":"call_2","content":"19C"},
        {"role":"assistant","content":"18C and 19C."},
        {"role":"user","content":"and tomorrow?"}
    ],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}]})
}

#[test]
fn tool_turns_without_reasoning_get_a_blank_one_on_registered_targets() -> Result<()> {
    let chat = |registered| {
        render(
            ApiProtocol::ChatCompletions,
            history(),
            &target(ApiProtocol::ChatCompletions, registered)?,
        )
    };
    let held = chat(true)?;
    assert_eq!(held["messages"][1]["reasoning_content"], "");
    assert!(held["messages"][4].get("reasoning_content").is_none());

    let messages = |registered| {
        render(
            ApiProtocol::ChatCompletions,
            history(),
            &target(ApiProtocol::Messages, registered)?,
        )
    };
    let held = messages(true)?;
    let blocks = &held["messages"][1]["content"];
    assert_eq!(
        blocks[0],
        json!({"type":"thinking","thinking":"","signature":""})
    );
    assert_eq!(blocks[1]["type"], "text");
    assert_eq!(held.to_string().matches("\"thinking\":\"\"").count(), 1);

    let responses = |registered| {
        render(
            ApiProtocol::ChatCompletions,
            history(),
            &target(ApiProtocol::Responses, registered)?,
        )
    };
    let held = responses(true)?;
    let kinds: Vec<_> = held["input"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| item["type"].as_str().or(item["role"].as_str()))
        .collect();
    let calls = kinds.iter().position(|kind| *kind == Some("function_call"));
    let blank = held["input"]
        .as_array()
        .into_iter()
        .flatten()
        .position(|item| item["type"] == "reasoning");
    assert!(blank < calls, "{kinds:?}");
    let Some(blank) = blank else {
        anyhow::bail!("no blank reasoning: {kinds:?}");
    };
    // It opens the turn, ahead of the text beside the calls.
    assert_eq!(held["input"][blank - 1]["role"], "user");
    assert_eq!(
        held["input"][blank]["content"],
        json!([{"type":"reasoning_text","text":" "}])
    );
    assert_eq!(held.to_string().matches("reasoning_text").count(), 1);

    // Any other target gets the history unchanged.
    for body in [chat(false)?, messages(false)?, responses(false)?] {
        let text = body.to_string();
        assert!(!text.contains("reasoning_content") && !text.contains("thinking"));
        assert!(!text.contains("reasoning_text"));
    }
    Ok(())
}

#[test]
fn reasoning_the_caller_sent_is_kept_and_not_doubled() -> Result<()> {
    let messages = json!({"model":"m","max_tokens":16,"messages":[
        {"role":"user","content":"weather?"},
        {"role":"assistant","content":[
            {"type":"thinking","thinking":"call it","signature":"sig"},
            {"type":"tool_use","id":"call_1","name":"f","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"18C"}]}
    ],"tools":[{"name":"f","input_schema":{"type":"object"}}]});
    let sent = render(
        ApiProtocol::Messages,
        messages,
        &target(ApiProtocol::Messages, true)?,
    )?;
    let blocks = &sent["messages"][1]["content"];
    assert_eq!(blocks[0]["thinking"], "call it");
    assert_eq!(blocks[1]["type"], "tool_use");

    let responses = json!({"model":"m","input":[
        {"role":"user","content":"weather?"},
        {"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"call it"}]},
        {"type":"function_call","call_id":"call_1","name":"f","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_1","output":"18C"}
    ],"tools":[{"type":"function","name":"f","parameters":{"type":"object"}}]});
    let sent = render(
        ApiProtocol::Responses,
        responses,
        &target(ApiProtocol::Responses, true)?,
    )?;
    assert_eq!(sent.to_string().matches("reasoning_text").count(), 1);
    assert!(sent.to_string().contains("call it"));
    Ok(())
}

#[test]
fn only_a_registered_target_writes_the_setting() -> Result<()> {
    let off = serde_json::to_string(&ModelCompatibility::default())?;
    assert!(!off.contains("reasoning_placeholder"));
    let on = target(ApiProtocol::Responses, true)?.compatibility;
    let read: ModelCompatibility = serde_json::from_str(&serde_json::to_string(&on)?)?;
    assert_eq!(read, on);
    Ok(())
}
