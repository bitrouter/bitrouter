//! Small native media protocol fixtures; never decode or execute client work.
use serde_json::{Value, json};

pub(super) fn request(stream: bool, stored: bool) -> Value {
    json!({"model":super::MODEL,"stream":stream,"store":stored,
        "include":["reasoning.encrypted_content"],
        "tools":[{"type":"video_read","execution":"client"}],
        "input":[{"type":"message","role":"user","content":[
            {"type":"input_video_reference","execution":"client","video_id":"checkout-private"},
            {"type":"input_text","text":"Explain the rally."}]}]})
}

pub(super) fn output(step: usize) -> Vec<Value> {
    match step {
        1 => vec![
            json!({"type":"reasoning","id":"rs_client1","summary":[],"encrypted_content":"video-opaque-1"}),
            json!({"type":"video_metadata_call","id":"vmc1","call_id":"meta","execution":"client","video_id":"checkout-private"}),
        ],
        2 => vec![
            json!({"type":"reasoning","id":"rs_client2","summary":[],"encrypted_content":"video-opaque-2"}),
            json!({"type":"video_read_call","id":"vrc2","call_id":"read","execution":"client","video_id":"checkout-private",
                "status":"completed","start_seconds":1.0,"end_seconds":3.0,"modalities":["frames","audio"],
                "frames":{"fps":2.0},"compression":0.05}),
        ],
        _ => vec![
            json!({"id":"msg-private","type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"owned reply","annotations":[]}]}),
        ],
    }
}

pub(super) fn result(step: usize) -> Value {
    if step == 1 {
        json!({"type":"video_metadata_call_output","call_id":"meta",
            "output":{"duration_seconds":10.0,"width":16,"height":16,"source_fps":30.0,"has_audio":true}})
    } else {
        json!({"type":"video_read_call_output","execution":"client","call_id":"read","status":"completed",
            "output":{"frames":[{"timestamp_seconds":1.0,"image_url":"data:image/png;base64,AAAA"}],
                "audio":{"start_seconds":1.0,"audio_url":"data:audio/wav;base64,AAAA"}}})
    }
}

pub(super) fn response(step: usize) -> Value {
    json!({"id":format!("resp-http-private-{step}"),"object":"response","status":"completed","store":false,
        "model":"model-a","output":output(step),"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}})
}

pub(super) fn encode(body: &Value, stream: bool) -> String {
    if !stream {
        return body.to_string();
    }
    let mut encoded = format!(
        "data: {}\n\n",
        json!({"type":"response.created",
        "response":{"id":body["id"],"status":"in_progress"}})
    );
    for (index, item) in body["output"].as_array().into_iter().flatten().enumerate() {
        encoded.push_str(&format!(
            "data: {}\n\n",
            json!({"type":"response.output_item.added","output_index":index,"item":item})
        ));
        if item["type"] == "message" {
            for part in item["content"].as_array().into_iter().flatten() {
                encoded.push_str(&format!(
                    "data: {}\n\n",
                    json!({"type":"response.output_text.delta","item_id":item["id"],
                    "output_index":index,"delta":part["text"]})
                ));
            }
        }
        encoded.push_str(&format!(
            "data: {}\n\n",
            json!({"type":"response.output_item.done","output_index":index,"item":item})
        ));
    }
    encoded.push_str(&format!(
        "data: {}\n\n",
        json!({"type":"response.completed","response":body})
    ));
    encoded
}
