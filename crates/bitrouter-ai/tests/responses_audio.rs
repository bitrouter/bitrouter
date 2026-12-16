//! Offline native audio understanding: no audio decoder or live-provider claim.

#![cfg(feature = "conversion")]

use anyhow::{Context, Result, ensure};
use bitrouter_ai::conversion::admission::request_admission;
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, chat_completions::ChatCompletionsAdapter,
    messages::MessagesAdapter, responses::ResponsesAdapter,
};
use bitrouter_ai::protocol::responses::ResponsesRequest;
use bitrouter_ai::protocol::responses::audio::{ResponsesInputAudio, is_input_audio};
use bitrouter_ai::types::{
    ApiProtocol, ChatCompletionsCompatibility, ChatFileFormat, Content, DataContent, Role,
    StreamPart, provider_namespace,
};
use serde_json::{Value, json};

fn request(part: Value) -> Value {
    json!({"model":"fixture","input":[{"role":"user","content":[part]}]})
}

#[test]
fn native_audio_sources_and_formats_roundtrip_with_typed_sdk_parts() -> Result<()> {
    for media_type in [
        "audio/wav",
        "audio/mpeg",
        "audio/mp4",
        "audio/webm",
        "audio/ogg",
        "audio/pcm",
    ] {
        for file in [false, true] {
            for explicit_format in [false, true] {
                if media_type == "audio/pcm" && !explicit_format {
                    continue;
                }
                let mut part = if file {
                    json!({"type":"input_audio","file_id":"file-recording"})
                } else {
                    json!({"type":"input_audio","audio_url":format!("data:{media_type};base64,AAAA")})
                };
                if explicit_format {
                    part["format"] = json!({"type":media_type});
                    if media_type == "audio/pcm" {
                        part["format"]["sample_rate"] = 16000.into();
                    }
                }
                part["prompt_cache_breakpoint"] = json!({"mode":"explicit","ttl":"12h"});
                let typed: ResponsesInputAudio = serde_json::from_value(part.clone())?;
                ensure!(serde_json::to_value(typed)? == part);
                let prompt = ResponsesAdapter.parse_request(request(part.clone()))?;
                let content = &prompt.messages[0].content[0];
                ensure!(is_input_audio(content));
                ensure!(matches!(content, Content::File {media_type, data, ..}
                    if media_type.starts_with("audio/") && matches!(data,
                        DataContent::Base64 {..} | DataContent::ProviderFile {..})));
                let wire = ResponsesAdapter.render_request(&prompt)?;
                ensure!(wire["input"][0]["content"][0] == part);
                let second = ResponsesAdapter.parse_request(wire)?;
                ensure!(
                    serde_json::to_value(&second.messages)?
                        == serde_json::to_value(&prompt.messages)?
                );
            }
        }
    }
    Ok(())
}

#[test]
fn malformed_audio_and_wrong_positions_fail_without_payload_diagnostics() -> Result<()> {
    let cases = [
        json!({"type":"input_audio"}),
        json!({"type":"input_audio","file_id":""}),
        json!({"type":"input_audio","file_id":null}),
        json!({"type":"input_audio","file_id":3}),
        json!({"type":"input_audio","file_id":"file-recording","audio_url":null}),
        json!({"type":"input_audio","file_id":"file-recording","audio_url":"data:audio/wav;base64,AAAA"}),
        json!({"type":"input_audio","file_id":"file-recording","file_data":"AAAA"}),
        json!({"type":"input_audio","audio_url":"https://example.invalid/recording.wav"}),
        json!({"type":"input_audio","audio_url":"data:audio/flac;base64,AAAA"}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,"}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,private-invalid-base64"}),
        json!({"type":"input_audio","audio_url":"data:audio/wav,AAAA"}),
        json!({"type":"input_audio","audio_url":"data:audio/pcm;base64,AAAA"}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AAAA","format":{"type":"audio/mp4"}}),
        json!({"type":"input_audio","file_id":"file-recording","format":null}),
        json!({"type":"input_audio","file_id":"file-recording","format":{"type":"audio/pcm"}}),
        json!({"type":"input_audio","file_id":"file-recording","format":{"type":"audio/pcm","sample_rate":7999}}),
        json!({"type":"input_audio","file_id":"file-recording","format":{"type":"audio/pcm","sample_rate":48001}}),
        json!({"type":"input_audio","file_id":"file-recording","format":{"type":"audio/pcm","sample_rate":16000.5}}),
        json!({"type":"input_audio","file_id":"file-recording","format":{"type":"audio/pcm","sample_rate":"16000"}}),
        json!({"type":"input_audio","file_id":"file-recording","format":{"type":"audio/wav","sample_rate":16000}}),
        json!({"type":"input_audio","file_id":"file-recording","prompt_cache_breakpoint":{"mode":"implicit"}}),
        json!({"type":"input_audio","file_id":"file-recording","prompt_cache_breakpoint":{"mode":"explicit","ttl":"24h"}}),
    ];
    for (index, part) in cases.into_iter().enumerate() {
        ensure!(
            serde_json::from_value::<ResponsesInputAudio>(part.clone()).is_err(),
            "typed malformed audio case {index} admitted"
        );
        let error = ResponsesAdapter
            .parse_request(request(part))
            .err()
            .with_context(|| format!("malformed audio case {index} admitted"))?;
        ensure!(!format!("{error:?}").contains("private-invalid-base64"));
    }
    for role in ["system", "developer", "assistant", "tool"] {
        let mut body = request(json!({"type":"input_audio","file_id":"file-recording"}));
        body["input"][0]["role"] = role.into();
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    for kind in ["function_call_output", "custom_tool_call_output"] {
        ensure!(ResponsesAdapter.parse_request(json!({"model":"fixture","input":[{
            "type":kind,"call_id":"call","output":[{"type":"input_audio","file_id":"file-recording"}]
        }]})).is_err());
    }
    for rate in [8000, 48000] {
        ResponsesAdapter.parse_request(request(json!({"type":"input_audio",
            "audio_url":"data:audio/pcm;base64,AAAA","format":{"type":"audio/pcm","sample_rate":rate}
        })))?;
    }
    Ok(())
}

#[test]
fn ordinary_file_audio_mime_never_selects_native_audio() -> Result<()> {
    let part = json!({"type":"input_file","file_data":"data:audio/wav;base64,AAAA","filename":"recording.wav"});
    let prompt = ResponsesAdapter.parse_request(request(part.clone()))?;
    ensure!(!is_input_audio(&prompt.messages[0].content[0]));
    ensure!(ResponsesAdapter.render_request(&prompt)?["input"][0]["content"][0] == part);
    Ok(())
}

#[test]
fn cache_controls_store_and_continuation_remain_native() -> Result<()> {
    let body = json!({
        "model":"fixture","store":false,"previous_response_id":"resp-prior",
        "prompt_cache_key":"recording-key","prompt_cache_retention":"24h",
        "prompt_cache_options":{"mode":"explicit","ttl":"30m","prewarm":false,
            "comparison_response_id":null},
        "input":[{"role":"user","content":[
            {"type":"input_text","text":"Listen carefully.","prompt_cache_breakpoint":{"mode":"explicit"}},
            {"type":"input_audio","file_id":"file-recording","prompt_cache_breakpoint":null},
            {"type":"input_text","text":"What interrupted the speaker?"}
        ]}]
    });
    let prompt = ResponsesAdapter.parse_request(body.clone())?;
    let wire = ResponsesAdapter.render_request(&prompt)?;
    ensure!(wire["input"][0]["content"] == body["input"][0]["content"]);
    for key in [
        "store",
        "previous_response_id",
        "prompt_cache_key",
        "prompt_cache_retention",
        "prompt_cache_options",
    ] {
        ensure!(wire[key] == body[key], "{key} changed");
    }
    let fields = match &prompt.messages[0].content[1] {
        Content::File {
            provider_metadata, ..
        } => provider_namespace(provider_metadata, "openai").context("audio metadata")?,
        _ => anyhow::bail!("audio did not retain file representation"),
    };
    ensure!(fields["inputKind"] == "input_audio" && fields["promptCacheBreakpoint"].is_null());
    // Existing causal replay does not grant detach authority for multimodal history.
    ensure!(
        bitrouter_ai::conversion::protocol::responses::ContinuationSeed::new(
            &prompt.messages,
            None
        )
        .is_none()
    );
    let mut null_options = body;
    null_options["prompt_cache_options"] = Value::Null;
    let prompt = ResponsesAdapter.parse_request(null_options)?;
    let wire = ResponsesAdapter.render_request(&prompt)?;
    ensure!(wire.get("prompt_cache_options").is_some_and(Value::is_null));
    Ok(())
}

#[test]
fn native_audio_has_no_cross_protocol_approximation() -> Result<()> {
    for part in [
        json!({"type":"input_audio","file_id":"file-recording"}),
        json!({"type":"input_audio","audio_url":"data:audio/mpeg;base64,AAAA"}),
    ] {
        let prompt = ResponsesAdapter.parse_request(request(part))?;
        ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
        ensure!(
            ChatCompletionsAdapter
                .render_request_with_compatibility(
                    &prompt,
                    &ChatCompletionsCompatibility {
                        file_format: ChatFileFormat::DeepseekFlat,
                        ..Default::default()
                    }
                )
                .is_err()
        );
        ensure!(MessagesAdapter.render_request(&prompt).is_err());
        ensure!(
            !request_admission(&prompt, &ApiProtocol::Custom("generate_content".into()))
                .issues
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn native_audio_still_obeys_shared_continuity_authority_checks() -> Result<()> {
    for (provider, key, value) in [
        ("google", "thoughtSignature", json!("opaque")),
        ("google", "unboundResult", json!(true)),
        ("anthropic", "signature", json!("opaque")),
        ("anthropic", "redactedThinking", json!(true)),
    ] {
        let mut prompt = ResponsesAdapter.parse_request(request(json!({
            "type":"input_audio","file_id":"file-recording"
        })))?;
        if let Content::File {
            provider_metadata, ..
        } = &mut prompt.messages[0].content[0]
        {
            bitrouter_ai::types::set_provider_metadata(provider_metadata, provider, key, value);
        }
        ensure!(
            ResponsesAdapter.render_request(&prompt).is_err(),
            "native audio bypassed {provider} continuity checks"
        );
    }
    Ok(())
}

#[test]
fn native_request_cache_options_never_disappear_on_foreign_projection() -> Result<()> {
    for options in [
        json!({"prewarm":true}),
        json!({"mode":"explicit"}),
        json!({"ttl":"12h"}),
        json!({"prewarm":false}),
    ] {
        let prompt = ResponsesAdapter.parse_request(json!({
            "model":"fixture","input":"hello","prompt_cache_options":options
        }))?;
        ensure!(ResponsesAdapter.render_request(&prompt)?["prompt_cache_options"] == options);
        ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
        ensure!(MessagesAdapter.render_request(&prompt).is_err());
        ensure!(
            !request_admission(&prompt, &ApiProtocol::Custom("generate_content".into()))
                .issues
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn supplied_null_cache_members_are_not_silently_normalized_to_absence() -> Result<()> {
    for field in ["mode", "ttl", "prewarm"] {
        let mut options = json!({});
        options[field] = Value::Null;
        let body = json!({"model":"fixture","input":"hello","prompt_cache_options":options});
        ensure!(serde_json::from_value::<ResponsesRequest>(body.clone()).is_err());
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    let audio = json!({"type":"input_audio","file_id":"file-recording",
        "prompt_cache_breakpoint":{"mode":"explicit","ttl":null}});
    ensure!(serde_json::from_value::<ResponsesInputAudio>(audio.clone()).is_err());
    ensure!(ResponsesAdapter.parse_request(request(audio)).is_err());
    Ok(())
}

#[test]
fn canonical_audio_mutations_fail_closed_and_debug_redacts_base64() -> Result<()> {
    let mut prompt = ResponsesAdapter.parse_request(request(json!({"type":"input_audio",
        "audio_url":"data:audio/pcm;base64,cHJpdmF0ZS1hdWRpbw==",
        "format":{"type":"audio/pcm","sample_rate":24000}
    })))?;
    ensure!(!format!("{prompt:?}").contains("cHJpdmF0ZS1hdWRpbw=="));
    let request: ResponsesRequest = serde_json::from_value(request(json!({"type":"input_audio",
        "audio_url":"data:audio/wav;base64,cHJpdmF0ZS1hdWRpbw=="
    })))?;
    ensure!(!format!("{request:?}").contains("cHJpdmF0ZS1hdWRpbw=="));
    prompt.messages[0].role = Role::Assistant;
    ensure!(ResponsesAdapter.render_request(&prompt).is_err());
    prompt.messages[0].role = Role::User;
    if let Content::File { media_type, .. } = &mut prompt.messages[0].content[0] {
        *media_type = "audio/wav".into();
    }
    ensure!(ResponsesAdapter.render_request(&prompt).is_err());
    if let Content::File { data, .. } = &mut prompt.messages[0].content[0] {
        *data = DataContent::Url {
            url: "https://example.invalid/recording.wav".into(),
        };
    }
    ensure!(ResponsesAdapter.render_request(&prompt).is_err());
    let malformed = json!({"model":false,"input":[{"role":"user","content":[{
        "type":"input_audio","audio_url":"data:audio/wav;base64,cHJpdmF0ZS1hdWRpbw=="
    }]}]});
    let error = ResponsesAdapter
        .parse_request(malformed)
        .err()
        .context("invalid envelope admitted")?;
    ensure!(!format!("{error:?}").contains("cHJpdmF0ZS1hdWRpbw=="));
    Ok(())
}

#[test]
fn audio_requests_keep_text_json_and_sse_usage_and_failure_semantics() -> Result<()> {
    let prompt = ResponsesAdapter.parse_request(request(
        json!({"type":"input_audio","file_id":"file-recording"}),
    ))?;
    let response = json!({"id":"resp-audio","object":"response","status":"completed","model":"fixture",
        "output":[{"type":"message","id":"msg","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"A doorbell rang.","annotations":[]}]}],
        "usage":{"input_tokens":2000,"output_tokens":10,"total_tokens":2010,
            "input_tokens_details":{"cached_tokens":1024,"cache_write_tokens":256}}
    });
    let result = ResponsesAdapter.parse_response(response.clone())?;
    let usage = result.usage.as_ref().context("usage missing")?;
    ensure!(
        usage.prompt_tokens == 2000
            && usage.cache_read_tokens == 1024
            && usage.cache_write_tokens == 256
    );
    let rendered = ResponsesAdapter.render_response(&result, &prompt, "request")?;
    ensure!(rendered["output"][0]["content"][0]["text"] == "A doorbell rang.");
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut completed = decoder.decode(&SseEvent {
        event: Some("response.completed".into()),
        data: json!({"type":"response.completed","response":response}).to_string(),
    })?;
    completed.extend(decoder.finish()?);
    ensure!(completed.iter().any(
        |part| matches!(part, StreamPart::ResponseCompleted {usage:Some(usage), ..}
        if usage.cache_read_tokens == 1024 && usage.cache_write_tokens == 256)
    ));
    ensure!(
        completed
            .iter()
            .any(|part| matches!(part, StreamPart::ResponseCompleted { .. }))
    );
    let failed = json!({"id":"resp-error","status":"failed",
        "error":{"type":"invalid_request_error","code":"audio_too_large","message":"Audio too large."}});
    ensure!(ResponsesAdapter.parse_response(failed.clone()).is_err());
    let mut decoder = ResponsesAdapter.stream_decoder();
    ensure!(
        decoder
            .decode(&SseEvent {
                event: Some("response.failed".into()),
                data: json!({"type":"response.failed","response":failed}).to_string()
            })
            .is_err()
    );
    Ok(())
}
