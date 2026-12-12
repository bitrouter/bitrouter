//! One request in, one native response out. No daemon, fallback or tool loops.

use std::io::{Read, Write};

use bitrouter_ai::stream::{ProtocolEnd, StreamItem};
use bitrouter_sdk::gateway::{GatewayClient, reply::Body};
use futures::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};

use crate::command::{
    ApiCommand, ChatCommand, CreateArgs, GenerationCommand, ModelsCommand, Output,
};
use crate::error::Error;

const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Protocol {
    Responses,
    Messages,
    Chat,
}

impl ApiCommand {
    /// Execute against exactly the supplied client. Input is read only for
    /// `--body -`; files are bounded. Output failures stop consumption, never
    /// replay execution. The host owns diagnostics and process exit.
    pub async fn execute(
        &self,
        client: &GatewayClient,
        stdin: &mut impl Read,
        stdout: &mut impl Write,
    ) -> Result<(), Error> {
        let (protocol, args) = match self {
            Self::Models {
                command: ModelsCommand::List,
            } => {
                return write_json(stdout, &client.models().await?);
            }
            Self::Responses {
                command: GenerationCommand::Create(args),
            } => (Protocol::Responses, args),
            Self::Messages {
                command: GenerationCommand::Create(args),
            } => (Protocol::Messages, args),
            Self::Chat {
                command:
                    ChatCommand::Completions {
                        command: GenerationCommand::Create(args),
                    },
            } => (Protocol::Chat, args),
        };
        let body = request_body(protocol, args, stdin)?;
        let streaming = body
            .get("stream")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or(Error::Input("body stream must be boolean"))
            })
            .transpose()?
            .unwrap_or(false);
        let output = args.output.unwrap_or(if streaming {
            Output::Jsonl
        } else {
            Output::Json
        });
        if streaming == (output == Output::Json) {
            return Err(Error::Input(
                "use json for non-streaming responses; jsonl or raw for streaming",
            ));
        }
        if output == Output::Raw
            && matches!(protocol, Protocol::Chat)
            && body.get("n").and_then(Value::as_u64).is_some_and(|n| n > 1)
        {
            return Err(Error::Input(
                "raw output requires one Chat choice; use jsonl for n > 1",
            ));
        }
        match protocol {
            Protocol::Responses => {
                render(
                    client
                        .responses_reply(&serde_json::from_value(body)?)
                        .await?
                        .body,
                    output,
                    protocol,
                    stdout,
                )
                .await
            }
            Protocol::Messages => {
                render(
                    client
                        .messages_reply(&serde_json::from_value(body)?)
                        .await?
                        .body,
                    output,
                    protocol,
                    stdout,
                )
                .await
            }
            Protocol::Chat => {
                render(
                    client
                        .chat_reply(&serde_json::from_value(body)?)
                        .await?
                        .body,
                    output,
                    protocol,
                    stdout,
                )
                .await
            }
        }
    }
}

fn request_body(
    protocol: Protocol,
    args: &CreateArgs,
    stdin: &mut impl Read,
) -> Result<Value, Error> {
    if let Some(path) = &args.body {
        if args.model.is_some()
            || args.input.is_some()
            || args.system.is_some()
            || args.max_tokens.is_some()
            || args.temperature.is_some()
            || args.stream
        {
            return Err(Error::Input("--body conflicts with request-building flags"));
        }
        let mut reader: Box<dyn Read + '_> = if path == std::path::Path::new("-") {
            Box::new(stdin)
        } else {
            Box::new(std::fs::File::open(path)?)
        };
        let mut bytes = Vec::new();
        reader
            .by_ref()
            .take(MAX_BODY_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BODY_BYTES {
            return Err(Error::Input("body exceeds 16 MiB"));
        }
        let body: Value = serde_json::from_slice(&bytes)?;
        if !body.is_object() {
            return Err(Error::Input("body must be a JSON object"));
        }
        return Ok(body);
    }
    let model = args
        .model
        .as_deref()
        .filter(|model| !model.trim().is_empty())
        .ok_or(Error::Input("--model is required and must not be empty"))?;
    let input = args
        .input
        .as_deref()
        .ok_or(Error::Input("--input is required"))?;
    if args.temperature.is_some_and(|value| !value.is_finite()) {
        return Err(Error::Input("--temperature must be finite"));
    }
    if args.max_tokens == Some(0) {
        return Err(Error::Input("--max-tokens must be positive"));
    }
    if matches!(protocol, Protocol::Messages) && args.max_tokens.is_none() {
        return Err(Error::Input("--max-tokens is required for Messages"));
    }
    let mut body = json!({"model": model, "stream": args.stream});
    match protocol {
        Protocol::Responses => {
            body["input"] = json!(input);
            if let Some(system) = &args.system {
                body["instructions"] = json!(system);
            }
        }
        Protocol::Messages | Protocol::Chat => {
            let mut messages = Vec::new();
            if let Some(system) = &args.system {
                if matches!(protocol, Protocol::Chat) {
                    messages.push(json!({"role":"system","content":system}));
                } else {
                    body["system"] = json!(system);
                }
            }
            messages.push(json!({"role":"user","content":input}));
            body["messages"] = json!(messages);
        }
    }
    if let Some(limit) = args.max_tokens {
        let key = match protocol {
            Protocol::Responses => "max_output_tokens",
            Protocol::Messages => "max_tokens",
            Protocol::Chat => "max_completion_tokens",
        };
        body[key] = json!(limit);
    }
    if let Some(temperature) = args.temperature {
        body["temperature"] = json!(temperature);
    }
    Ok(body)
}

async fn render<T: Serialize, E: Serialize>(
    body: Body<T, E>,
    output: Output,
    protocol: Protocol,
    stdout: &mut impl Write,
) -> Result<(), Error> {
    match body {
        Body::Json(response) => {
            let value = serde_json::to_value(response)?;
            write_json(stdout, &value)?;
            if matches!(protocol, Protocol::Responses) {
                match value["status"].as_str() {
                    Some("completed") => (),
                    Some("failed") => return Err(Error::Generation("failed")),
                    Some("incomplete") => return Err(Error::Generation("incomplete")),
                    _ => return Err(Error::Generation("not_completed")),
                }
            }
        }
        Body::Stream(mut stream) => {
            while let Some(item) = stream.next().await {
                match item? {
                    StreamItem::Event(event) => {
                        let data = serde_json::to_value(event.data)?;
                        if output == Output::Raw {
                            write_text(protocol, &data, stdout)?;
                            stdout.flush()?;
                        } else {
                            write_json(
                                stdout,
                                &json!({"type":"event", "event":event.event, "id":event.id, "data":data}),
                            )?;
                        }
                    }
                    StreamItem::End(end) => {
                        let name = match end {
                            ProtocolEnd::ChatDone => "chat_done",
                            ProtocolEnd::MessagesStop => "messages_stop",
                            ProtocolEnd::ResponsesCompleted => "responses_completed",
                            ProtocolEnd::ResponsesIncomplete => "responses_incomplete",
                            ProtocolEnd::ResponsesFailed => "responses_failed",
                            ProtocolEnd::GenerateContentFinished => "generate_content_finished",
                        };
                        if output == Output::Jsonl {
                            write_json(stdout, &json!({"type":"end","end":name}))?;
                        }
                        return match end {
                            ProtocolEnd::ResponsesIncomplete => {
                                Err(Error::Generation("incomplete"))
                            }
                            ProtocolEnd::ResponsesFailed => Err(Error::Generation("failed")),
                            _ => Ok(()),
                        };
                    }
                }
            }
            return Err(bitrouter_sdk::error::Error::IncompleteStream.into());
        }
    }
    Ok(())
}

fn write_text(protocol: Protocol, data: &Value, stdout: &mut impl Write) -> Result<(), Error> {
    match protocol {
        Protocol::Chat => {
            if let Some(choices) = data["choices"].as_array() {
                if choices.len() > 1 || choices.iter().any(|choice| choice["index"] != 0) {
                    return Err(bitrouter_sdk::error::Error::Response(
                        "raw output cannot represent multiple Chat choices; use jsonl",
                    )
                    .into());
                }
                for choice in choices {
                    if let Some(text) = choice["delta"]["content"].as_str() {
                        stdout.write_all(text.as_bytes())?;
                    }
                }
            }
        }
        Protocol::Messages
            if data["type"] == "content_block_delta" && data["delta"]["type"] == "text_delta" =>
        {
            if let Some(text) = data["delta"]["text"].as_str() {
                stdout.write_all(text.as_bytes())?;
            }
        }
        Protocol::Responses if data["type"] == "response.output_text.delta" => {
            if let Some(text) = data["delta"].as_str() {
                stdout.write_all(text.as_bytes())?;
            }
        }
        _ => (),
    }
    Ok(())
}

fn write_json(stdout: &mut impl Write, value: &impl Serialize) -> Result<(), Error> {
    // Serialize before writing so a broken sink remains an I/O error, not a
    // serde_json error misclassified as invalid caller input.
    let bytes = serde_json::to_vec(value)?;
    stdout.write_all(&bytes)?;
    writeln!(stdout)?;
    stdout.flush()?;
    Ok(())
}
