//! OpenAI Responses `shell` tool items, carried as opaque, type-tagged data.
//!
//! A `shell_call` becomes a [`Content::ToolCall`] named `shell` whose arguments
//! are the native `action`; `shell_call_output` and the legacy
//! `local_shell_call_output` become a [`Content::ToolResult`]. The item kind and
//! every other native field ride in `provider_metadata["openai"]` (`type` and
//! `item`), so the Responses codec re-renders the native item rather than a
//! `function_call` / `function_call_output`. Commands, timeouts and outcomes are
//! not modeled: they are upstream semantics, not gateway semantics.
//! <https://developers.openai.com/api/docs/guides/tools-shell>

use super::{RESPONSES_LOCAL_SHELL_TOOL, render_responses_tool_output};
use crate::conversion::error::{ModelError, Result};
use crate::conversion::protocol::PROVIDER_ID_OPENAI;
use crate::types::{
    Content, ProviderMetadata, StreamPart, ToolCallBoundary, ToolResultOutput, provider_namespace,
    set_provider_metadata,
};
use serde_json::{Map, Value};

/// Canonical tool name of a `shell_call`; matches the declaration's type.
pub(super) const SHELL_TOOL: &str = "shell";
/// `provider_metadata["openai"]` key holding the residual native fields.
const NATIVE_ITEM: &str = "item";

/// Whether `kind` is a native shell item this module owns.
pub(super) fn is_item(kind: &str) -> bool {
    matches!(
        kind,
        "shell_call" | "shell_call_output" | "local_shell_call_output"
    )
}

/// The native wire field carrying each kind's semantic payload.
fn payload_field(kind: &str) -> &'static str {
    if kind == "shell_call" {
        "action"
    } else {
        "output"
    }
}

/// Structural validation only; command and outcome semantics stay upstream.
fn valid(item: &Value) -> bool {
    let Some(kind) = item["type"].as_str().filter(|kind| is_item(kind)) else {
        return false;
    };
    let identity = item["call_id"]
        .as_str()
        .is_some_and(|call_id| !call_id.is_empty())
        && item
            .get("id")
            .is_none_or(|id| id.is_null() || id.as_str().is_some_and(|id| !id.is_empty()))
        && item.get("status").is_none_or(|status| {
            status.is_null()
                || matches!(
                    status.as_str(),
                    Some("in_progress" | "completed" | "incomplete")
                )
        });
    let payload = &item[payload_field(kind)];
    identity
        && match kind {
            "shell_call" => payload.is_object(),
            "shell_call_output" => payload.is_array(),
            _ => payload.is_string(),
        }
}

/// Lift a valid native shell item into canonical content. `hosted` marks a
/// `shell_call` the provider ran (its output is in the same response).
pub(super) fn parse(item: &Value, hosted: bool) -> Option<Content> {
    if !valid(item) {
        return None;
    }
    let kind = item["type"].as_str()?;
    let call_id = item["call_id"].as_str()?.to_owned();
    let field = payload_field(kind);
    let mut residual = item.as_object()?.clone();
    for key in ["type", "call_id", field] {
        residual.remove(key);
    }
    let mut metadata = ProviderMetadata::new();
    set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, "type", kind.into());
    set_provider_metadata(
        &mut metadata,
        PROVIDER_ID_OPENAI,
        NATIVE_ITEM,
        Value::Object(residual),
    );
    let payload = item[field].clone();
    Some(match kind {
        "shell_call" => Content::ToolCall {
            id: call_id,
            name: SHELL_TOOL.into(),
            arguments: payload.to_string(),
            provider_executed: hosted,
            dynamic: false,
            provider_metadata: metadata,
        },
        "shell_call_output" => Content::ToolResult {
            call_id,
            tool_name: Some(SHELL_TOOL.into()),
            output: ToolResultOutput::Json { value: payload },
            dynamic: false,
            provider_metadata: metadata,
        },
        _ => Content::ToolResult {
            call_id,
            tool_name: Some(RESPONSES_LOCAL_SHELL_TOOL.into()),
            output: ToolResultOutput::Text {
                value: payload.as_str()?.to_owned(),
            },
            dynamic: false,
            provider_metadata: metadata,
        },
    })
}

/// Where the provider says a `shell_call` runs: a hosted call names its
/// container `environment` (`container_reference`), a local call carries
/// `environment: null`. `None` when the item omits the field.
pub(super) fn declared_hosted(item: &Value) -> Option<bool> {
    match item.get("environment")? {
        Value::Null => Some(false),
        Value::Object(_) => Some(true),
        _ => None,
    }
}

/// Whether a `shell_call` in a complete output ran at the provider. Without a
/// declared environment, a call answered by an output in the same response is
/// hosted and any other awaits the client.
pub(super) fn hosted_in(item: &Value, output: &[Value]) -> bool {
    declared_hosted(item).unwrap_or_else(|| {
        item["call_id"].as_str().is_some_and(|call_id| {
            output.iter().any(|other| {
                other["type"] == "shell_call_output" && other["call_id"].as_str() == Some(call_id)
            })
        })
    })
}

/// Whether a native `shell_call` awaits client execution in this output.
pub(super) fn has_client_call(output: &[Value]) -> bool {
    output
        .iter()
        .any(|item| item["type"] == "shell_call" && !hosted_in(item, output))
}

/// Stream parts for a completed `shell_call`: a whole server tool call when the
/// provider ran it, otherwise a whole client call closed by its item boundary.
pub(super) fn stream_call(call: Content, hosted: bool) -> Vec<StreamPart> {
    let Content::ToolCall {
        id,
        name,
        arguments,
        provider_metadata,
        ..
    } = call
    else {
        return Vec::new();
    };
    if hosted {
        return vec![StreamPart::ServerToolCall {
            id,
            name,
            arguments,
            server_name: None,
            dynamic: false,
            provider_metadata,
        }];
    }
    let status = provider_namespace(&provider_metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get(NATIVE_ITEM))
        .and_then(|item| item.get("status"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    vec![
        StreamPart::ToolCallDelta {
            id: id.clone(),
            name: Some(name),
            arguments,
            provider_metadata,
        },
        StreamPart::ToolCallEnd {
            id,
            boundary: ToolCallBoundary::ResponsesItem {
                status,
                terminal_only: false,
            },
        },
    ]
}

/// Stream part for a completed `shell_call_output`, which the provider produced.
pub(super) fn stream_output(output: Content) -> Option<StreamPart> {
    let Content::ToolResult {
        call_id,
        tool_name,
        output,
        provider_metadata,
        ..
    } = output
    else {
        return None;
    };
    Some(StreamPart::ServerToolResult {
        call_id,
        tool_name,
        output,
        dynamic: false,
        provider_metadata,
    })
}

/// Whether canonical content or a stream part carries a native `shell_call`.
pub(super) fn is_call(metadata: &ProviderMetadata) -> bool {
    kind(metadata) == Some("shell_call")
}

/// The native shell kind recorded on canonical content, if any.
pub(super) fn kind(metadata: &ProviderMetadata) -> Option<&str> {
    provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("type"))
        .and_then(Value::as_str)
        .filter(|kind| is_item(kind))
}

/// Re-render canonical content that came from a native shell item. Returns
/// `None` for other content and refuses content whose canonical semantics no
/// longer fit the recorded item kind.
pub(super) fn render(content: &Content) -> Result<Option<Value>> {
    let metadata = match content {
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } => provider_metadata,
        _ => return Ok(None),
    };
    let Some(kind) = kind(metadata) else {
        return Ok(None);
    };
    let changed = || ModelError::invalid_request("shell item canonical semantics changed");
    let mut item = match provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get(NATIVE_ITEM))
    {
        None => Map::new(),
        Some(Value::Object(residual)) => residual.clone(),
        Some(_) => return Err(changed()),
    };
    let (call_id, payload) = match (kind, content) {
        (
            "shell_call",
            Content::ToolCall {
                id,
                name,
                arguments,
                dynamic: false,
                ..
            },
        ) if name == SHELL_TOOL => (
            id,
            serde_json::from_str::<Value>(arguments).map_err(|_| changed())?,
        ),
        (
            "shell_call_output",
            Content::ToolResult {
                call_id,
                output: ToolResultOutput::Json { value },
                dynamic: false,
                ..
            },
        ) => (call_id, value.clone()),
        (
            "local_shell_call_output",
            Content::ToolResult {
                call_id,
                output,
                dynamic: false,
                ..
            },
        ) => (call_id, render_responses_tool_output(output)),
        _ => return Err(changed()),
    };
    item.insert("type".into(), kind.into());
    item.insert("call_id".into(), call_id.clone().into());
    item.insert(payload_field(kind).into(), payload);
    let item = Value::Object(item);
    if !valid(&item) {
        return Err(changed());
    }
    Ok(Some(item))
}

/// Render a native shell item for request input. The provider item `id` is
/// omitted, as for `function_call`: OpenAI refuses an id-bearing item replayed
/// without its reasoning item, and reasoning is never replayed with its id.
pub(super) fn render_input(content: &Content) -> Result<Option<Value>> {
    let mut item = render(content)?;
    if let Some(fields) = item.as_mut().and_then(Value::as_object_mut) {
        fields.remove("id");
    }
    Ok(item)
}
