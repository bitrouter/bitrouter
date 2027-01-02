//! What a client sees of MCP, and what an upstream model sees of it.
//!
//! The gateway builds each visible item in its native JSON and derives the
//! upstream form from that, so a conversation reads the same to the model
//! while it runs and when the client sends it back.

use bitrouter_ai::conversion::protocol::messages::mcp_blocks;
use bitrouter_ai::conversion::protocol::responses::mcp as responses;
use bitrouter_ai::types::{Content, DataContent, ToolResultContentPart, ToolResultOutput};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use super::declare::ToolDefinition;
use crate::gateway::mcp::request::Failure;

/// Prefixes that turn an upstream call id into a Responses item id.
const CALL_ID: &str = "mcp_";
const APPROVAL_ID: &str = "mcpr_";
/// <https://platform.claude.com/docs/en/build-with-claude/vision>
const IMAGE_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// The API a request arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    Responses,
    Messages {
        /// Report the tools that a server listed.
        listings: bool,
        /// Return images as images.
        images: bool,
    },
}

/// One call of an MCP tool.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Call {
    /// The id the upstream model sees.
    pub(super) id: String,
    pub(super) server: String,
    pub(super) tool: String,
    pub(super) arguments: String,
    /// The approval that the client gave to this call.
    pub(super) approval: Option<String>,
}

/// How a call ended.
pub(super) enum Outcome {
    Done(CallToolResult),
    Failed(Failure),
}

impl Outcome {
    pub(super) fn is_error(&self) -> bool {
        match self {
            Self::Done(result) => result.is_error == Some(true),
            Self::Failed(_) => true,
        }
    }
}

impl Wire {
    /// The native form of MCP content in `turn`.
    pub(super) fn read(self, content: &Content, turn: &[Content]) -> Option<Value> {
        match self {
            Self::Responses => responses::item(content, turn),
            Self::Messages { .. } => mcp_blocks::block(content),
        }
    }

    /// Canonical content of a native item.
    pub(super) fn content(self, item: &Value) -> Vec<Content> {
        match self {
            Self::Responses => responses::parse(item).unwrap_or_default(),
            Self::Messages { .. } => mcp_blocks::parse(item).into_iter().collect(),
        }
    }

    /// The call in an item that carries or announces one.
    pub(super) fn call(self, item: &Value) -> Option<Call> {
        let field = |name: &str| Some(item[name].as_str()?.to_owned());
        let id = item["id"].as_str()?;
        Some(match self {
            Self::Responses => Call {
                id: id
                    .strip_prefix(CALL_ID)
                    .or_else(|| id.strip_prefix(APPROVAL_ID))
                    .unwrap_or(id)
                    .to_owned(),
                server: field("server_label")?,
                tool: field("name")?,
                arguments: field("arguments")?,
                approval: field("approval_request_id"),
            },
            Self::Messages { .. } => Call {
                id: id.to_owned(),
                server: field("server_name")?,
                tool: field("name")?,
                arguments: item["input"].to_string(),
                approval: None,
            },
        })
    }

    /// The tools that a server listed, unless the client does not expect them.
    pub(super) fn listing(self, server: &str, tools: &[&ToolDefinition]) -> Option<Value> {
        let tools: Vec<Value> = tools.iter().map(|tool| tool.record(self)).collect();
        match self {
            Self::Responses => Some(json!({
                "id": format!("mcpl_{}", uuid::Uuid::new_v4().simple()),
                "type": "mcp_list_tools",
                "server_label": server,
                "tools": tools,
            })),
            Self::Messages { listings: true, .. } => Some(json!({
                "type": "mcp_tool_listing",
                "mcp_server_name": server,
                "tools": tools,
            })),
            Self::Messages { .. } => None,
        }
    }

    /// Ask the client to approve a call.
    pub(super) fn approval_request(self, call: &Call) -> Value {
        match self {
            Self::Responses => json!({
                "id": format!("{APPROVAL_ID}{}", call.id),
                "type": "mcp_approval_request",
                "arguments": call.arguments,
                "name": call.tool,
                "server_label": call.server,
            }),
            Self::Messages { .. } => {
                let mut block = tool_use(call);
                block["evaluated_permission"] = "ask".into();
                block
            }
        }
    }

    /// A call without its result. Responses has only complete calls.
    pub(super) fn started(self, call: &Call) -> Option<Value> {
        match self {
            Self::Responses => None,
            Self::Messages { .. } => Some(tool_use(call)),
        }
    }

    /// The result of a call, with the call itself in Responses.
    pub(super) fn finished(self, call: &Call, outcome: &Outcome) -> Value {
        match self {
            Self::Responses => {
                let (output, error) = match outcome {
                    Outcome::Failed(failure) => (Value::Null, call_error(failure)),
                    Outcome::Done(result) if outcome.is_error() => (
                        Value::Null,
                        json!({
                            "type": "mcp_tool_execution_error",
                            "content": [{"type": "text", "text": texts(result).join("\n")}],
                        }),
                    ),
                    Outcome::Done(result) => (texts(result).join("\n").into(), Value::Null),
                };
                let status = if outcome.is_error() {
                    "failed"
                } else {
                    "completed"
                };
                json!({
                    "id": format!("{CALL_ID}{}", call.id),
                    "type": "mcp_call",
                    "status": status,
                    "approval_request_id": call.approval,
                    "arguments": call.arguments,
                    "error": error,
                    "name": call.tool,
                    "output": output,
                    "server_label": call.server,
                })
            }
            Self::Messages { images, .. } => {
                let text = |text: String| json!({"type": "text", "text": text});
                let content: Vec<Value> = match outcome {
                    Outcome::Failed(failure) => vec![text(failure.to_string())],
                    Outcome::Done(result) => {
                        let blocks = blocks(result);
                        let show = images && !outcome.is_error();
                        blocks
                            .iter()
                            .map(|block| match image(block).filter(|_| show) {
                                Some(image) => image,
                                None => text(block_text(block)),
                            })
                            .collect()
                    }
                };
                json!({
                    "type": "mcp_tool_result",
                    "tool_use_id": call.id,
                    "is_error": outcome.is_error(),
                    "content": content,
                })
            }
        }
    }

    /// What the upstream model gets for a finished call.
    pub(super) fn output(self, item: &Value) -> ToolResultOutput {
        match self {
            Self::Responses => match &item["error"] {
                Value::Null => ToolResultOutput::Text {
                    value: item["output"].as_str().unwrap_or_default().to_owned(),
                },
                Value::String(error) => ToolResultOutput::ErrorText {
                    value: error.clone(),
                },
                error => ToolResultOutput::ErrorText {
                    value: match &error["content"] {
                        Value::Array(content) => content
                            .iter()
                            .map(block_text)
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => error["message"]
                            .as_str()
                            .unwrap_or("The call failed")
                            .into(),
                    },
                },
            },
            Self::Messages { .. } => {
                let blocks = match &item["content"] {
                    Value::String(value) => vec![json!({"type": "text", "text": value})],
                    Value::Array(blocks) => blocks.clone(),
                    _ => Vec::new(),
                };
                let text = || blocks.iter().map(block_text).collect::<Vec<_>>().join("\n");
                if item["is_error"] == true {
                    return ToolResultOutput::ErrorText { value: text() };
                }
                if blocks.iter().all(|block| block["type"] == "text") {
                    return ToolResultOutput::Text { value: text() };
                }
                ToolResultOutput::Content {
                    value: blocks.iter().map(result_part).collect(),
                }
            }
        }
    }
}

/// What the upstream model gets for a call that the client did not allow.
pub(super) fn denied(reason: Option<&str>) -> ToolResultOutput {
    let mut value = "The user did not allow this tool call.".to_owned();
    if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
        value.push_str(" Reason: ");
        value.push_str(reason);
    }
    ToolResultOutput::ErrorText { value }
}

fn tool_use(call: &Call) -> Value {
    let input = serde_json::from_str(&call.arguments)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    json!({
        "type": "mcp_tool_use",
        "id": call.id,
        "name": call.tool,
        "input": input,
        "server_name": call.server,
    })
}

fn call_error(failure: &Failure) -> Value {
    match failure {
        Failure::Http(status) => json!({
            "type": "http_error",
            "code": status.as_u16(),
            "message": failure.to_string(),
        }),
        Failure::Protocol { code, message } => json!({
            "type": "mcp_protocol_error",
            "code": code,
            "message": message,
        }),
        // The type needs a code, and none came from the server.
        Failure::Refused(_) | Failure::Unreachable(_) => json!({
            "type": "mcp_protocol_error",
            "code": rmcp::model::ErrorCode::INTERNAL_ERROR.0,
            "message": failure.to_string(),
        }),
    }
}

/// The content blocks of a result. A tool that returns only structured content
/// gives it as text.
fn blocks(result: &CallToolResult) -> Vec<Value> {
    if result.content.is_empty()
        && let Some(value) = &result.structured_content
    {
        return vec![json!({"type": "text", "text": value.to_string()})];
    }
    result
        .content
        .iter()
        .filter_map(|block| serde_json::to_value(block).ok())
        .collect()
}

fn texts(result: &CallToolResult) -> Vec<String> {
    blocks(result).iter().map(block_text).collect()
}

fn block_text(block: &Value) -> String {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let kind = block["type"].as_str().unwrap_or("unknown");
    match kind {
        "text" => text(&block["text"]),
        "resource" => text(&block["resource"]["text"]).or_else(|| {
            text(&block["resource"]["uri"]).map(|uri| format!("[resource not shown: {uri}]"))
        }),
        "resource_link" => text(&block["uri"]),
        _ => None,
    }
    .unwrap_or_else(|| match block["mimeType"].as_str() {
        Some(media_type) => format!("[{kind} not shown: {media_type}]"),
        None => format!("[{kind} not shown]"),
    })
}

fn image(block: &Value) -> Option<Value> {
    let media_type = block["mimeType"].as_str()?;
    (block["type"] == "image" && IMAGE_TYPES.contains(&media_type)).then(|| {
        json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": block["data"]},
        })
    })
}

fn result_part(block: &Value) -> ToolResultContentPart {
    let source = &block["source"];
    match (source["media_type"].as_str(), source["data"].as_str()) {
        (Some(media_type), Some(data)) => ToolResultContentPart::Media {
            media_type: media_type.to_owned(),
            data: DataContent::Base64 {
                data: data.to_owned(),
            },
            filename: None,
            provider_metadata: Default::default(),
        },
        _ => ToolResultContentPart::Text {
            text: block_text(block),
        },
    }
}
