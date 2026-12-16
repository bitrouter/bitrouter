//! OpenAI Responses native tool items, carried as opaque, type-tagged data.
//!
//! The pattern of [`super::shell`], generalized over a table of item kinds. A
//! call item becomes a [`Content::ToolCall`] and an output item a
//! [`Content::ToolResult`], keyed by the kind's identity field. The kind's
//! payload fields form the call arguments or the JSON result; the item kind and
//! every other native field ride in `provider_metadata["openai"]` (`type` and
//! `item`), so the Responses codec re-renders the native item instead of a
//! `function_call` / `function_call_output`. Actions, patches, programs and
//! hosted results are not modeled: they are upstream semantics.
//!
//! Client items await the client (`computer_call`, `apply_patch_call` and their
//! outputs). Hosted items report work OpenAI already did: their outputs arrive
//! inline in the same response, or, for a `program`, after the client answers
//! the function calls the program made.
//! <https://developers.openai.com/api/reference/resources/responses/methods/create>

use crate::conversion::error::{ModelError, Result};
use crate::conversion::protocol::PROVIDER_ID_OPENAI;
use crate::types::{
    Content, ProviderMetadata, StreamPart, ToolCallBoundary, ToolResultOutput, provider_namespace,
    set_provider_metadata,
};
use serde_json::{Map, Value};

/// `provider_metadata["openai"]` key holding the residual native fields.
pub(super) const NATIVE_ITEM: &str = "item";

#[derive(Clone, Copy, PartialEq)]
enum Role {
    ClientCall,
    ClientOutput,
    HostedCall,
    HostedOutput,
}

struct Spec {
    kind: &'static str,
    tool: &'static str,
    role: Role,
    /// The wire field the canonical call id is read from.
    identity: &'static str,
    /// Fields lifted into the canonical arguments or JSON result.
    payload: &'static [&'static str],
}

const SPECS: [Spec; 10] = [
    // <https://developers.openai.com/api/docs/guides/tools-computer-use>
    Spec {
        kind: "computer_call",
        tool: "computer",
        role: Role::ClientCall,
        identity: "call_id",
        payload: &["actions", "action", "pending_safety_checks"],
    },
    Spec {
        kind: "computer_call_output",
        tool: "computer",
        role: Role::ClientOutput,
        identity: "call_id",
        payload: &["output", "acknowledged_safety_checks"],
    },
    // <https://developers.openai.com/api/docs/guides/tools-apply-patch>
    Spec {
        kind: "apply_patch_call",
        tool: "apply_patch",
        role: Role::ClientCall,
        identity: "call_id",
        payload: &["operation"],
    },
    Spec {
        kind: "apply_patch_call_output",
        tool: "apply_patch",
        role: Role::ClientOutput,
        identity: "call_id",
        payload: &["status", "output"],
    },
    // OpenAI runs the program in its own runtime; the client only answers the
    // `function_call` items whose `caller` names the program.
    // <https://developers.openai.com/api/docs/guides/tools-programmatic-tool-calling>
    Spec {
        kind: "program",
        tool: "programmatic_tool_calling",
        role: Role::HostedCall,
        identity: "call_id",
        payload: &["code"],
    },
    Spec {
        kind: "program_output",
        tool: "programmatic_tool_calling",
        role: Role::HostedOutput,
        identity: "call_id",
        payload: &["result", "status"],
    },
    Spec {
        kind: "web_search_call",
        tool: "web_search",
        role: Role::HostedCall,
        identity: "id",
        payload: &["action"],
    },
    Spec {
        kind: "file_search_call",
        tool: "file_search",
        role: Role::HostedCall,
        identity: "id",
        payload: &["queries"],
    },
    Spec {
        kind: "image_generation_call",
        tool: "image_generation",
        role: Role::HostedCall,
        identity: "id",
        payload: &[],
    },
    // <https://developers.openai.com/api/docs/guides/tools-code-interpreter>
    Spec {
        kind: "code_interpreter_call",
        tool: "code_interpreter",
        role: Role::HostedCall,
        identity: "id",
        payload: &["code", "container_id"],
    },
];

fn spec(kind: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|spec| spec.kind == kind)
}

impl Role {
    fn hosted(self) -> bool {
        matches!(self, Self::HostedCall | Self::HostedOutput)
    }

    fn call(self) -> bool {
        matches!(self, Self::ClientCall | Self::HostedCall)
    }
}

/// Whether `kind` is a native tool item this module owns.
pub(super) fn is_item(kind: &str) -> bool {
    spec(kind).is_some()
}

/// Whether a request input item replays assistant output (a call, or a hosted
/// output) rather than a client tool result.
pub(super) fn is_assistant_item(kind: &str) -> bool {
    spec(kind).is_some_and(|spec| spec.role != Role::ClientOutput)
}

/// Whether a provider output contains a native call awaiting the client.
pub(super) fn has_client_call(output: &[Value]) -> bool {
    output.iter().any(|item| {
        item["type"]
            .as_str()
            .and_then(spec)
            .is_some_and(|spec| spec.role == Role::ClientCall)
    })
}

fn nonempty(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Lift a native item into canonical content. Structural validation only:
/// the identity must be a nonempty string, and a provider item `id`, when
/// present, a nonempty string or null.
pub(super) fn parse(item: &Value) -> Option<Content> {
    let kind = item["type"].as_str()?;
    let spec = spec(kind)?;
    let fields = item.as_object()?;
    let call_id = nonempty(fields.get(spec.identity))?.to_owned();
    if fields
        .get("id")
        .is_some_and(|id| !id.is_null() && nonempty(Some(id)).is_none())
    {
        return None;
    }
    let mut residual = fields.clone();
    residual.remove("type");
    residual.remove(spec.identity);
    let mut payload = Map::new();
    for key in spec.payload {
        if let Some(value) = residual.remove(*key) {
            payload.insert((*key).to_owned(), value);
        }
    }
    let mut metadata = ProviderMetadata::new();
    set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, "type", kind.into());
    set_provider_metadata(
        &mut metadata,
        PROVIDER_ID_OPENAI,
        NATIVE_ITEM,
        Value::Object(residual),
    );
    Some(if spec.role.call() {
        Content::ToolCall {
            id: call_id,
            name: spec.tool.into(),
            arguments: Value::Object(payload).to_string(),
            provider_executed: spec.role.hosted(),
            dynamic: false,
            provider_metadata: metadata,
        }
    } else {
        Content::ToolResult {
            call_id,
            tool_name: Some(spec.tool.into()),
            output: ToolResultOutput::Json {
                value: Value::Object(payload),
            },
            dynamic: false,
            provider_metadata: metadata,
        }
    })
}

/// The native kind recorded on canonical content, if this module owns it.
pub(super) fn kind(metadata: &ProviderMetadata) -> Option<&str> {
    provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("type"))
        .and_then(Value::as_str)
        .filter(|kind| is_item(kind))
}

/// Whether canonical content or a stream part carries a native client call.
pub(super) fn is_client_call(metadata: &ProviderMetadata) -> bool {
    kind(metadata)
        .and_then(spec)
        .is_some_and(|spec| spec.role == Role::ClientCall)
}

/// Re-render canonical content that came from a native item. Returns `None`
/// for other content and refuses content whose canonical semantics no longer
/// fit the recorded item kind.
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
    let Some(spec) = kind(metadata).and_then(spec) else {
        return Ok(None);
    };
    let changed =
        || ModelError::invalid_request("native Responses tool item canonical semantics changed");
    let mut item = match provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get(NATIVE_ITEM))
    {
        None => Map::new(),
        Some(Value::Object(residual)) => residual.clone(),
        Some(_) => return Err(changed()),
    };
    let (call_id, payload) = match content {
        Content::ToolCall {
            id,
            name,
            arguments,
            provider_executed,
            dynamic: false,
            ..
        } if spec.role.call() && name == spec.tool && *provider_executed == spec.role.hosted() => (
            id,
            serde_json::from_str::<Value>(arguments).map_err(|_| changed())?,
        ),
        Content::ToolResult {
            call_id,
            output: ToolResultOutput::Json { value },
            dynamic: false,
            ..
        } if !spec.role.call() => (call_id, value.clone()),
        _ => return Err(changed()),
    };
    let Value::Object(payload) = payload else {
        return Err(changed());
    };
    if call_id.is_empty()
        || payload
            .keys()
            .any(|key| !spec.payload.contains(&key.as_str()))
    {
        return Err(changed());
    }
    item.extend(payload);
    item.insert("type".into(), spec.kind.into());
    item.insert(spec.identity.into(), call_id.clone().into());
    Ok(Some(Value::Object(item)))
}

/// Render a native item for request input. A client item's provider `id` is
/// omitted, as for `function_call` and `shell_call`: OpenAI refuses an
/// id-bearing item replayed without its reasoning item, and reasoning is never
/// replayed with its id. A hosted item keyed by `id` keeps it as its identity.
pub(super) fn render_input(content: &Content) -> Result<Option<Value>> {
    let mut item = render(content)?;
    if let Some(fields) = item.as_mut().and_then(Value::as_object_mut)
        && let Some(spec) = fields.get("type").and_then(Value::as_str).and_then(spec)
        && !spec.role.hosted()
    {
        fields.remove("id");
    }
    Ok(item)
}

/// Stream parts for a completed native output item.
pub(super) fn stream_parts(item: &Value) -> Option<Vec<StreamPart>> {
    let spec = spec(item["type"].as_str()?)?;
    let content = parse(item)?;
    match spec.role {
        Role::ClientCall => Some(stream_call(content, false)),
        Role::HostedCall => Some(stream_call(content, true)),
        Role::HostedOutput | Role::ClientOutput => stream_output(content).map(|part| vec![part]),
    }
}

/// Stream parts for a completed native call: a whole server tool call when
/// the provider ran it, otherwise a whole client call closed by its item
/// boundary.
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

/// Stream part for a completed output item the provider produced.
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
