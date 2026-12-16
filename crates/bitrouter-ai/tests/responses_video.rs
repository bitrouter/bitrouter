//! Hosted video fixtures only. No decoder, upstream calls, or client handoffs.

#![cfg(feature = "conversion")]

use anyhow::{Result, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, responses::ResponsesAdapter,
};
use serde_json::{Value, json};

#[path = "responses_video/cases.rs"]
mod cases;
#[path = "responses_video/client.rs"]
mod client;

fn request() -> Value {
    json!({"model":"fixture","tools":[{"type":"video_read","execution":"server"}],
    "input":[{"role":"user","content":[
        {"type":"input_video_reference","execution":"server","file_id":"file-video"},
        {"type":"input_text","text":"Describe the rally."}
    ]}]})
}

fn items() -> Vec<Value> {
    vec![
        json!({"type":"video_metadata_call","id":"vmc","call_id":"meta",
            "execution":"server","file_id":"file-video"}),
        json!({"type":"video_metadata_call_output","id":"vmo","call_id":"meta",
            "execution":"server","output":{"duration_seconds":10.0,"width":16,"height":16,"has_audio":true}}),
        json!({"type":"video_read_call","id":"vrc","call_id":"read","status":"completed",
            "file_id":"file-video","start_seconds":1.0,"end_seconds":3.0,"modalities":["frames","audio"],
            "frames":{"fps":2.0,"crop":{"x":0,"y":0,"width":16,"height":16},"size":{"width":8,"height":8}},
            "compression":0.05}),
        json!({"type":"video_read_call_output","id":"vro","call_id":"read","execution":"server",
            "status":"completed","output":{"frames":[{"timestamp_seconds":1.0,"image_url":"data:image/jpeg;base64,AAAA"}],
                "audio":{"start_seconds":1.01,"audio_url":"data:audio/pcm;base64,AAAA"}}}),
    ]
}

#[test]
fn hosted_reference_and_tool_roundtrip_without_file_approximation() -> Result<()> {
    let body = request();
    let prompt = ResponsesAdapter.parse_request(body.clone())?;
    let wire = ResponsesAdapter.render_request(&prompt)?;
    ensure!(wire["input"][0]["content"] == body["input"][0]["content"]);
    ensure!(wire["tools"] == body["tools"]);
    Ok(())
}

#[test]
fn all_four_hosted_output_items_survive_json_without_fabricated_fields() -> Result<()> {
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"hello"}))?;
    let expected = items();
    let result = ResponsesAdapter
        .parse_response(json!({"id":"response-video","model":"fixture",
        "object":"response","status":"completed","output":expected}))?;
    let rendered = ResponsesAdapter.render_response(&result, &prompt, "request")?;
    ensure!(rendered["output"] == json!(expected));
    Ok(())
}
