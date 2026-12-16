//! Offline codec witness verifier for bounded, application-owned live tests.
//! Reads JSON on stdin and writes JSON on stdout. It makes no network calls,
//! reads no credentials, and grants no completion, replay or billing authority.

use anyhow::{Context, Result, ensure};
use bitrouter_ai::conversion::{
    protocol::{InboundAdapter, OutboundAdapter, SseEvent, responses::ResponsesAdapter},
    stream::SseFrame,
};
use serde_json::{Value, json};

fn extensions(body: &Value) -> Vec<&Value> {
    body["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            matches!(
                item["type"].as_str(),
                Some(
                    "reasoning_deadline"
                        | "current_time_reminder"
                        | "clock_call"
                        | "clock_call_output"
                )
            )
        })
        .collect()
}

fn verify_output(source: &Value, rendered: &Value) -> Result<()> {
    ensure!(
        extensions(source) == extensions(rendered),
        "native extension data or order changed"
    );
    ensure!(
        source["status"] == rendered["status"],
        "terminal status changed"
    );
    ensure!(
        source.get("incomplete_details") == rendered.get("incomplete_details"),
        "native incomplete-details presence or value changed"
    );
    let messages = |body: &Value| -> Vec<Value> {
        body["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "message")
            .map(|item| {
                let mut content = item["content"].clone();
                for part in content.as_array_mut().into_iter().flatten() {
                    if let Some(fields) = part.as_object_mut() {
                        for key in ["annotations", "logprobs"] {
                            if fields.get(key).is_some_and(|value| {
                                value.is_null() || value.as_array().is_some_and(Vec::is_empty)
                            }) {
                                fields.remove(key);
                            }
                        }
                    }
                }
                json!({"phase":item.get("phase"),"role":item["role"],"content":content})
            })
            .collect()
    };
    ensure!(
        messages(source) == messages(rendered),
        "assistant content or phase changed"
    );
    let reasoning = |body: &Value| -> Vec<Value> {
        body["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "reasoning")
            .cloned()
            .collect()
    };
    ensure!(
        reasoning(source) == reasoning(rendered),
        "native reasoning changed"
    );
    let calls = |body: &Value| -> Vec<Value> {
        body["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| {
                matches!(
                    item["type"].as_str(),
                    Some("function_call" | "custom_tool_call")
                )
            })
            .map(|item| {
                json!({"type":item["type"],"call_id":item["call_id"],
                "name":item["name"],"namespace":item.get("namespace"),
                "arguments":item.get("arguments"),"input":item.get("input")})
            })
            .collect()
    };
    ensure!(
        calls(source) == calls(rendered),
        "client tool identity or arguments changed"
    );
    for field in ["input_tokens", "output_tokens", "total_tokens"] {
        ensure!(
            source["usage"].get(field) == rendered["usage"].get(field),
            "reported primary usage changed"
        );
    }
    Ok(())
}

fn run(input: Value) -> Result<Value> {
    let prompt = ResponsesAdapter.parse_request(input["request"].clone())?;
    match input["operation"].as_str().context("missing operation")? {
        "request" => {
            let rendered = ResponsesAdapter.render_request(&prompt)?;
            for field in [
                "reasoning",
                "tools",
                "include",
                "store",
                "background",
                "max_output_tokens",
                "service_tier",
            ] {
                ensure!(
                    input["request"].get(field) == rendered.get(field),
                    "native request setting changed: {field}"
                );
            }
            if let Some(items) = input["request"]["input"].as_array() {
                let output = rendered["input"]
                    .as_array()
                    .context("missing rendered history")?;
                ensure!(items.len() == output.len(), "history item count changed");
                for (index, item) in items.iter().enumerate() {
                    if matches!(
                        item["type"].as_str(),
                        Some(
                            "reasoning_deadline"
                                | "current_time_reminder"
                                | "clock_call"
                                | "clock_call_output"
                                | "configuration_update"
                                | "reasoning"
                        )
                    ) {
                        ensure!(
                            item == &output[index],
                            "native history position or data changed"
                        );
                    }
                }
            }
            Ok(json!({"ok":true,"body":rendered}))
        }
        "json" => {
            let source = &input["response"];
            let result = ResponsesAdapter.parse_successful_response(&source.to_string())?;
            let rendered = ResponsesAdapter.render_response(&result, &prompt, "live-probe")?;
            verify_output(source, &rendered)?;
            Ok(json!({"ok":true,"body":rendered}))
        }
        "sse" => {
            let mut decoder = ResponsesAdapter.stream_decoder();
            let mut parts = Vec::new();
            let mut source = None;
            for (index, event) in input["events"]
                .as_array()
                .context("missing events")?
                .iter()
                .enumerate()
            {
                let data = event["data"].as_str().context("missing event data")?;
                let native: Value = serde_json::from_str(data)?;
                if matches!(
                    native["type"].as_str(),
                    Some("response.completed" | "response.incomplete")
                ) {
                    source = Some(native["response"].clone());
                }
                let event = SseEvent {
                    event: event["event"].as_str().map(str::to_owned),
                    data: data.to_owned(),
                };
                match decoder.decode(&event) {
                    Ok(decoded) => parts.extend(decoded),
                    Err(error) => {
                        return Ok(json!({"ok":false,"stage":"decode","event_index":index,
                        "error":error.to_string()}));
                    }
                }
            }
            parts.extend(decoder.finish()?);
            let mut encoder = ResponsesAdapter.stream_encoder("live-probe", &prompt.model);
            let mut frames = Vec::new();
            for part in &parts {
                frames.extend(encoder.encode(part)?);
            }
            frames.extend(encoder.finish()?);
            let mut rendered = None;
            let mut check = ResponsesAdapter.stream_decoder();
            for frame in &frames {
                if let SseFrame::Event { event, data } = frame {
                    let body: Value = serde_json::from_str(data)?;
                    if matches!(
                        body["type"].as_str(),
                        Some("response.completed" | "response.incomplete")
                    ) {
                        rendered = Some(body["response"].clone());
                    }
                    check.decode(&SseEvent {
                        event: event.clone(),
                        data: data.clone(),
                    })?;
                }
            }
            check.finish()?;
            let rendered = rendered.context("missing encoded terminal")?;
            verify_output(&source.context("missing source terminal")?, &rendered)?;
            Ok(json!({"ok":true,"body":rendered}))
        }
        _ => anyhow::bail!("unsupported operation"),
    }
}

fn main() -> Result<()> {
    let input: Value = serde_json::from_reader(std::io::stdin().lock())?;
    let output = match run(input) {
        Ok(value) => value,
        Err(error) => json!({"ok":false,"stage":"projection","error":error.to_string()}),
    };
    serde_json::to_writer(std::io::stdout().lock(), &output)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_empty_annotation_and_logprob_defaults_are_normalized() -> Result<()> {
        let source = json!({"status":"completed","output":[{
            "type":"message","role":"assistant","phase":"final_answer",
            "content":[{"type":"output_text","text":"OK","annotations":[],"logprobs":[]}]
        }]});
        let mut rendered = source.clone();
        if let Some(fields) = rendered["output"][0]["content"][0].as_object_mut() {
            fields.remove("annotations");
            fields.remove("logprobs");
        }
        verify_output(&source, &rendered)?;
        for field in ["annotations", "logprobs"] {
            let mut meaningful = source.clone();
            meaningful["output"][0]["content"][0][field] = json!([{"value":"must retain"}]);
            ensure!(verify_output(&meaningful, &rendered).is_err());
        }
        rendered["output"][0]["phase"] = json!("commentary");
        ensure!(verify_output(&source, &rendered).is_err());
        rendered["output"][0]["phase"] = json!("final_answer");
        rendered["output"][0]["content"][0]["text"] = json!("changed");
        ensure!(verify_output(&source, &rendered).is_err());
        Ok(())
    }
}
