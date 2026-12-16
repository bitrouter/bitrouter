#![cfg(feature = "conversion")]

use anyhow::{Result, ensure};
use bitrouter_ai::conversion::protocol::InboundAdapter;
use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
use bitrouter_ai::conversion::stream::{SseFrame, StreamError};
use bitrouter_ai::types::{FinishReason, StreamPart};
use serde_json::Value;

fn response_envelopes(frames: Vec<SseFrame>) -> Result<Vec<Value>> {
    let mut responses = Vec::new();
    for frame in frames {
        if let SseFrame::Event { data, .. } = frame {
            let event: Value = serde_json::from_str(&data)?;
            if let Some(response) = event.get("response") {
                responses.push(response.clone());
            }
        }
    }
    Ok(responses)
}

#[test]
fn stateless_stream_marks_opening_and_terminal_envelopes() -> Result<()> {
    for (reason, status) in [
        (FinishReason::Stop, "completed"),
        (FinishReason::Length, "incomplete"),
    ] {
        let mut encoder = ResponsesAdapter.stateless_stream_encoder("request", "fixture");
        let mut frames = encoder.encode(&StreamPart::TextDelta {
            text: "answer".into(),
        })?;
        frames.extend(encoder.encode(&StreamPart::Finish { reason })?);
        frames.extend(encoder.finish()?);
        let responses = response_envelopes(frames)?;
        ensure!(responses.len() == 3);
        ensure!(responses[2]["status"] == status);
        for response in responses {
            ensure!(response["store"] == false);
            ensure!(response.get("previous_response_id") == Some(&Value::Null));
        }
    }
    Ok(())
}

#[test]
fn stateless_stream_error_does_not_claim_stored_context() -> Result<()> {
    let mut encoder = ResponsesAdapter.stateless_stream_encoder("request", "fixture");
    let frames = encoder.encode_stream_error(&StreamError {
        message: "upstream interrupted".into(),
        error_type: "upstream_error".into(),
        code: "upstream_interrupted".into(),
        status: 502,
    });
    let responses = response_envelopes(frames)?;
    ensure!(responses.len() == 1);
    ensure!(responses[0]["status"] == "failed");
    ensure!(responses[0]["store"] == false);
    ensure!(responses[0].get("previous_response_id") == Some(&Value::Null));
    Ok(())
}

#[test]
fn ordinary_responses_encoder_keeps_existing_storage_presentation() -> Result<()> {
    let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
    let frames = encoder.encode(&StreamPart::Finish {
        reason: FinishReason::Stop,
    })?;
    let responses = response_envelopes(frames)?;
    ensure!(!responses.is_empty());
    for response in responses {
        ensure!(response.get("store").is_none());
        ensure!(response.get("previous_response_id").is_none());
    }
    Ok(())
}
