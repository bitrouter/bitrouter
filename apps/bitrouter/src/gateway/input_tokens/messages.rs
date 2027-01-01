//! Count-specific Messages admission; generation-only defaults never enter it.
use super::*;
use crate::gateway::model::protocol::messages::version::MessagesVersion;
use bitrouter_ai::protocol::messages::count_tokens::CountRequest;

pub(super) fn parameter(name: &str) -> bool {
    matches!(
        name,
        "messages"
            | "system"
            | "tools"
            | "tool_choice"
            | "thinking"
            | "output_config"
            | "cache_control"
            | "speed"
            | "resumption"
    )
}

pub(super) fn parse(
    body: Value,
    headers: &HeaderMap,
) -> Result<(CountRequest, bitrouter_ai::types::Prompt)> {
    let request: CountRequest = serde_json::from_value(body.clone()).map_err(|_| {
        BitrouterError::bad_request("count requires an explicit model and messages")
    })?;
    if request.model.is_empty() || request.model.trim() != request.model {
        return Err(BitrouterError::bad_request(
            "count requires an explicit model",
        ));
    }
    if request.parameters.keys().any(|name| !parameter(name)) {
        return Err(BitrouterError::bad_request(
            "unsupported Messages count parameter",
        ));
    }
    let version = MessagesVersion::of(headers)
        .ok_or_else(|| BitrouterError::bad_request("unsupported Messages API version"))?;
    if !version.admits(&body) {
        return Err(BitrouterError::bad_request(
            "invalid Messages input for this API version",
        ));
    }
    if body.get("tools").is_some_and(|tools| !tools.is_array()) {
        return Err(BitrouterError::bad_request("invalid count tools"));
    }
    if body.get("system").is_some_and(|system| {
        !system.is_string()
            && !system.as_array().is_some_and(|blocks| {
                blocks.iter().all(|block| {
                    block["type"].as_str().is_none_or(|kind| kind == "text")
                        && block["text"].is_string()
                })
            })
    }) {
        return Err(BitrouterError::bad_request("invalid count system blocks"));
    }
    if body
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|tool| {
            tool.get("type")
                .and_then(Value::as_str)
                .is_some_and(server_tool)
                || tool
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.starts_with("bitrouter:"))
        })
        || request
            .messages
            .iter()
            .any(|message| !supported_content(&message["content"]))
    {
        return Err(BitrouterError::bad_request(
            "Messages counting does not support these server tools or media sources",
        ));
    }
    let input = super::super::http::parse_input(&ApiProtocol::Messages, body)?;
    let prompt = input
        .generation_prompt()
        .ok_or_else(|| BitrouterError::bad_request("invalid Messages count input"))?
        .clone();
    if prompt.tools.len() != body_tool_count(&request) {
        return Err(BitrouterError::bad_request(
            "invalid count tool declaration",
        ));
    }
    Ok((request, prompt))
}

fn body_tool_count(request: &CountRequest) -> usize {
    request
        .parameters
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

fn server_tool(kind: &str) -> bool {
    ["web_search", "web_fetch", "code_execution", "tool_search"]
        .iter()
        .any(|prefix| {
            kind == *prefix
                || kind
                    .strip_prefix(prefix)
                    .is_some_and(|suffix| suffix.starts_with('_'))
        })
}

fn supported_content(content: &Value) -> bool {
    content.as_array().is_none_or(|blocks| {
        blocks
            .iter()
            .all(|block| match block.get("type").and_then(Value::as_str) {
                Some("image" | "document") => {
                    !matches!(block["source"]["type"].as_str(), Some("url" | "file"))
                        && supported_content(&block["source"]["content"])
                }
                Some("tool_result") => supported_content(&block["content"]),
                Some(kind)
                    if kind == "server_tool_use"
                        || kind.starts_with("mcp_")
                        || kind.ends_with("_tool_result") =>
                {
                    false
                }
                _ => true,
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_unsupported_count_inputs_without_removing_tool_arguments() -> anyhow::Result<()> {
        for body in [
            json!({"model":"m","messages":[],"max_tokens":1}),
            json!({"model":"m","messages":[],"stream":false}),
            json!({"model":"m","messages":[],"mcp_servers":[]}),
            json!({"model":"m","messages":[],"tools":[{"name":"valid","input_schema":{"type":"object"}},{"input_schema":{"type":"object"}}]}),
            json!({"model":"m","messages":[],"tools":[{"type":"web_search_20250305","name":"web_search"}]}),
            json!({"model":"m","messages":[{"role":"user","content":[{"type":"image","source":{"type":"url","url":"http://127.0.0.1/private"}}]}]}),
            json!({"model":"m","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool-1","content":[{"type":"document","source":{"type":"file","file_id":"file-1"}}]}]}]}),
            json!({"model":"m","messages":[{"role":"assistant","content":[{"type":"web_fetch_tool_result","tool_use_id":"fetch-1","content":{"type":"web_fetch_result","url":"https://example.invalid/document","content":{"type":"document","source":{"type":"url","url":"https://example.invalid/a.pdf"}}}}]}]}),
        ] {
            assert!(parse(body, &HeaderMap::new()).is_err());
        }
        // Tool input is ordinary user JSON, not a media block to rewrite or scan.
        let body = json!({"model":"m","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"tool-1","name":"lookup","input":{"type":"image","source":{"type":"url","url":"user-data"}}}]}]});
        parse(body, &HeaderMap::new())?;
        // The paused turn a token names counts toward the input.
        let body = json!({"model":"m","messages":[],"resumption":{"type":"enabled","token":"t"}});
        parse(body, &HeaderMap::new())?;
        Ok(())
    }
}
