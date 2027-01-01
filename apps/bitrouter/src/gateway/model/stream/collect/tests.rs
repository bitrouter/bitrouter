use futures::stream;
use serde_json::json;

use super::collect_generate;
use crate::gateway::model::error::{ModelError, Result};
use bitrouter_ai::types::{
    ApiProtocol, Content, FinishReason, ProviderMetadata, StreamPart, ToolResultOutput, Usage,
};

fn parts(parts: Vec<StreamPart>) -> impl futures::Stream<Item = Result<StreamPart>> + Unpin {
    stream::iter(parts.into_iter().map(Ok))
}

#[tokio::test]
async fn hosted_video_collection_orders_terminal_only_work_and_rejects_dropped_completion()
-> anyhow::Result<()> {
    use bitrouter_ai::protocol::responses::video::VideoStreamStage;
    let video = serde_json::from_value(serde_json::json!({
        "type":"video_metadata_call","id":"meta","call_id":"call","execution":"server","file_id":"file-video"
    }))?;
    let video = StreamPart::ResponsesVideo {
        output_index: 0,
        video: Box::new(video),
        stage: VideoStreamStage::Terminal,
    };
    let terminal = StreamPart::ResponseCompleted {
        id: "response".into(),
        source_protocol: ApiProtocol::Responses,
        status: "completed".into(),
        usage: None,
        finish_reason: None,
        incomplete_details: None,
        response_output_commitment: None,
    };
    let text = vec![
        StreamPart::ResponsesOutputItemStart {
            output_index: 1,
            id: "text".into(),
        },
        StreamPart::TextStart { id: "text".into() },
        StreamPart::TextDelta {
            text: "answer".into(),
        },
        StreamPart::TextEnd { id: "text".into() },
    ];
    let mut source = text.clone();
    source.extend([video.clone(), terminal.clone()]);
    let result = collect_generate(parts(source)).await?;
    assert!(matches!(&result.content[0], Content::ResponsesVideo { .. }));
    assert!(matches!(&result.content[1],Content::Text {text,..} if text=="answer"));
    let StreamPart::ResponsesVideo {
        output_index,
        video,
        ..
    } = video
    else {
        return Err(anyhow::anyhow!("video fixture missing"));
    };
    let mut source = vec![StreamPart::ResponsesVideo {
        output_index,
        video,
        stage: VideoStreamStage::Added,
    }];
    source.extend(text);
    source.push(terminal);
    assert!(collect_generate(parts(source)).await.is_err());
    Ok(())
}

#[tokio::test]
async fn keeps_block_boundaries_and_interleaved_tool_identity() -> Result<()> {
    let metadata =
        ProviderMetadata::from([("openai".into(), json!({"itemId":"item_a","type":"custom"}))]);
    let result = collect_generate(parts(vec![
        StreamPart::TextStart { id: "first".into() },
        StreamPart::TextDelta {
            text: "before ".into(),
        },
        StreamPart::ToolCallDelta {
            id: "call_a".into(),
            name: None,
            arguments: "raw ".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::ToolCallDelta {
            id: "call_b".into(),
            name: Some("other".into()),
            arguments: "{}".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::TextDelta {
            text: "after".into(),
        },
        StreamPart::ToolCallDelta {
            id: "call_a".into(),
            name: Some("custom".into()),
            arguments: "input".into(),
            provider_metadata: metadata.clone(),
        },
        StreamPart::TextEnd { id: "first".into() },
        StreamPart::TextStart { id: "empty".into() },
        StreamPart::TextEnd { id: "empty".into() },
        StreamPart::TextStart { id: "last".into() },
        StreamPart::TextDelta {
            text: "last".into(),
        },
        StreamPart::TextEnd { id: "last".into() },
        StreamPart::Finish {
            reason: FinishReason::ToolCalls,
        },
    ]))
    .await?;
    assert_eq!(result.content.len(), 5);
    assert!(matches!(&result.content[0], Content::Text { text, .. } if text == "before after"));
    assert!(
        matches!(&result.content[1], Content::ToolCall { id, name, arguments, provider_metadata, .. } if id == "call_a" && name == "custom" && arguments == "raw input" && *provider_metadata == metadata)
    );
    assert!(matches!(&result.content[2], Content::ToolCall { id, .. } if id == "call_b"));
    assert!(matches!(&result.content[3], Content::Text { text, .. } if text.is_empty()));
    assert!(matches!(&result.content[4], Content::Text { text, .. } if text == "last"));
    Ok(())
}

#[tokio::test]
async fn retains_signed_reasoning_and_server_tool_pair_without_executing_it() -> Result<()> {
    let result = collect_generate(parts(vec![
        StreamPart::ReasoningStart {
            id: "thinking".into(),
            source_protocol: None,
        },
        StreamPart::ReasoningDelta {
            text: "reasoning".into(),
            source_kind: None,
        },
        StreamPart::ReasoningEnd {
            id: "thinking".into(),
            signature: Some("continuity-signature".into()),
            native: None,
        },
        StreamPart::ServerToolCall {
            id: "mcp_call".into(),
            name: "read".into(),
            arguments: "{}".into(),
            server_name: Some("fixture-server".into()),
            dynamic: true,
            provider_metadata: Default::default(),
        },
        StreamPart::ServerToolResult {
            call_id: "mcp_call".into(),
            tool_name: Some("read".into()),
            output: ToolResultOutput::Text {
                value: "read result".into(),
            },
            dynamic: true,
            provider_metadata: Default::default(),
        },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ]))
    .await?;
    assert!(
        matches!(&result.content[0], Content::Reasoning { text, provider_metadata, .. } if text == "reasoning" && provider_metadata["anthropic"]["signature"] == "continuity-signature")
    );
    assert!(
        matches!(&result.content[1], Content::ToolCall { provider_executed: true, dynamic: true, provider_metadata, .. } if provider_metadata["anthropic"]["serverName"] == "fixture-server")
    );
    assert!(
        matches!(&result.content[2], Content::ToolResult { call_id, dynamic: true, .. } if call_id == "mcp_call")
    );
    Ok(())
}

#[tokio::test]
async fn retains_mcp_tool_listings_and_approval_requests() -> Result<()> {
    let result = collect_generate(parts(vec![
        StreamPart::McpToolListing {
            server_name: "docs".into(),
            tools: vec![serde_json::json!({"name":"search","input_schema":{}})],
            provider_metadata: Default::default(),
        },
        StreamPart::ToolApprovalRequest {
            approval_id: "approval".into(),
            tool_call_id: "call".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ]))
    .await?;
    assert!(
        matches!(&result.content[0], Content::McpToolListing { server_name, tools, .. } if server_name == "docs" && tools.len() == 1)
    );
    assert!(
        matches!(&result.content[1], Content::ToolApprovalRequest { approval_id, tool_call_id, .. } if approval_id == "approval" && tool_call_id == "call")
    );
    Ok(())
}

#[tokio::test]
async fn final_usage_is_a_snapshot_and_incomplete_is_not_stop() -> Result<()> {
    let final_usage = Usage {
        prompt_tokens: 12,
        completion_tokens: 4,
        cache_read_tokens: 5,
        reasoning_tokens: 1,
        ..Default::default()
    };
    let result = collect_generate(parts(vec![
        StreamPart::ResponseStarted {
            id: "response".into(),
            source_protocol: ApiProtocol::Responses,
        },
        StreamPart::Usage {
            usage: Usage {
                prompt_tokens: 12,
                ..Default::default()
            },
        },
        StreamPart::ResponseCompleted {
            id: "response".into(),
            source_protocol: ApiProtocol::Responses,
            status: "incomplete".into(),
            incomplete_details: None,
            usage: Some(final_usage.clone()),
            finish_reason: None,
            response_output_commitment: None,
        },
    ]))
    .await?;
    assert_eq!(result.usage, Some(final_usage.clone()));
    assert_eq!(result.finish_reason, Some(FinishReason::Length));
    assert_eq!(result.response_id.as_deref(), Some("response"));
    let trailing = collect_generate(parts(vec![
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
        StreamPart::Usage {
            usage: final_usage.clone(),
        },
    ]))
    .await?;
    assert_eq!(trailing.usage, Some(final_usage));
    Ok(())
}

#[tokio::test]
async fn retains_native_responses_items_and_incomplete_details() -> Result<()> {
    let item = json!({"type":"clock_call_output","id":"cco_1","call_id":"call_1",
        "output":"2026-12-07T14:20:00Z"});
    let details = json!({"reason":"reasoning_deadline_exceeded"});
    let result = collect_generate(parts(vec![
        StreamPart::ResponsesItem { item: item.clone() },
        StreamPart::ResponseCompleted {
            id: "r".into(),
            source_protocol: ApiProtocol::Responses,
            status: "incomplete".into(),
            incomplete_details: Some(details.clone()),
            usage: None,
            finish_reason: Some(FinishReason::Length),
            response_output_commitment: None,
        },
    ]))
    .await?;
    assert_eq!(result.content, vec![Content::ResponsesItem { item }]);
    assert_eq!(
        result.provider_metadata["openai"]["incompleteDetails"],
        details
    );
    assert_eq!(result.finish_reason, Some(FinishReason::Length));
    Ok(())
}

#[tokio::test]
async fn never_returns_success_after_a_late_stream_error() {
    let result = collect_generate(stream::iter(vec![
        Ok(StreamPart::TextDelta {
            text: "partial".into(),
        }),
        Ok(StreamPart::Finish {
            reason: FinishReason::Stop,
        }),
        Err(ModelError::Provider {
            status: 429,
            message: "late failure".into(),
        }),
    ]))
    .await;
    assert!(matches!(
        result,
        Err(ModelError::Provider { status: 429, .. })
    ));
}

#[tokio::test]
async fn rejects_missing_terminal_and_contradictory_lifecycle() {
    let invalid_streams = vec![
        vec![StreamPart::TextDelta {
            text: "partial".into(),
        }],
        vec![
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
            StreamPart::TextDelta {
                text: "late".into(),
            },
        ],
        vec![
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
            StreamPart::Finish {
                reason: FinishReason::Length,
            },
        ],
        vec![StreamPart::ResponseCompleted {
            id: "response".into(),
            source_protocol: ApiProtocol::Responses,
            status: "failed".into(),
            incomplete_details: None,
            usage: None,
            finish_reason: None,
            response_output_commitment: None,
        }],
        vec![
            StreamPart::ResponseStarted {
                id: "first".into(),
                source_protocol: ApiProtocol::Responses,
            },
            StreamPart::ResponseCompleted {
                id: "second".into(),
                source_protocol: ApiProtocol::Responses,
                status: "completed".into(),
                incomplete_details: None,
                usage: None,
                finish_reason: None,
                response_output_commitment: None,
            },
        ],
        vec![
            StreamPart::TextStart { id: "first".into() },
            StreamPart::TextEnd {
                id: "second".into(),
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ],
    ];
    for input in invalid_streams {
        assert!(matches!(
            collect_generate(parts(input)).await,
            Err(ModelError::InvalidResponse { .. })
        ));
    }
}

#[tokio::test]
async fn rejects_changed_tool_identity_instead_of_discarding_it() {
    for metadata_conflict in [false, true] {
        let first = ProviderMetadata::from([("openai".into(), json!({"itemId":"first"}))]);
        let second = if metadata_conflict {
            ProviderMetadata::from([("openai".into(), json!({"itemId":"second"}))])
        } else {
            first.clone()
        };
        let input = vec![
            StreamPart::ToolCallDelta {
                id: "call".into(),
                name: Some("first".into()),
                arguments: "".into(),
                provider_metadata: first,
            },
            StreamPart::ToolCallDelta {
                id: "call".into(),
                name: Some(if metadata_conflict { "first" } else { "second" }.into()),
                arguments: "".into(),
                provider_metadata: second,
            },
            StreamPart::Finish {
                reason: FinishReason::ToolCalls,
            },
        ];
        assert!(matches!(
            collect_generate(parts(input)).await,
            Err(ModelError::InvalidResponse { .. })
        ));
    }
}

#[tokio::test]
async fn native_citation_stream_collection_keeps_text_locations_and_refuses_orphans()
-> anyhow::Result<()> {
    use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
    use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter, SseEvent};
    let citation = json!({"type":"char_location","cited_text":"source","document_index":2,"document_title":null,"start_char_index":4,"end_char_index":10});
    let events = [
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":"test","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":3,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"answer"}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"citations_delta","citation":citation}}),
        json!({"type":"content_block_stop","index":3}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    let mut decoder = MessagesAdapter.stream_decoder();
    let mut decoded = Vec::new();
    for event in &events {
        decoded.extend(decoder.decode(&SseEvent {
            event: event["type"].as_str().map(str::to_owned),
            data: event.to_string(),
        })?);
    }
    decoded.extend(decoder.finish()?);
    let result = collect_generate(parts(decoded.clone())).await?;
    let prompt = MessagesAdapter.parse_request(
        json!({"model":"test","max_tokens":32,"messages":[{"role":"user","content":"cite"}]}),
    )?;
    let rendered = MessagesAdapter.render_response(&result, &prompt, "test")?;
    assert_eq!(
        rendered["content"],
        json!([{"type":"text","text":"answer","citations":[citation]}])
    );
    decoded.retain(|part| {
        !matches!(
            part,
            StreamPart::TextStart { .. } | StreamPart::TextEnd { .. }
        )
    });
    assert!(collect_generate(parts(decoded)).await.is_err());
    Ok(())
}

#[tokio::test]
async fn collected_messages_streams_keep_native_stop_fields() -> anyhow::Result<()> {
    use bitrouter_ai::conversion::protocol::{
        InboundAdapter, OutboundAdapter, SseEvent, messages::MessagesAdapter,
    };
    let details = json!({"type":"refusal","category":"cyber","explanation":null});
    let prompt = MessagesAdapter.parse_request(json!({
        "model":"fixture","max_tokens":16,"messages":[{"role":"user","content":"go"}]
    }))?;
    for (reason, sequence, details) in [
        ("stop_sequence", json!("END"), serde_json::Value::Null),
        ("refusal", serde_json::Value::Null, details),
    ] {
        let mut decoder = MessagesAdapter.stream_decoder();
        let mut source = Vec::new();
        for value in [
            json!({"type":"message_start","message":{"id":"msg_1",
                "usage":{"input_tokens":3,"output_tokens":1}}}),
            json!({"type":"message_delta","delta":{"stop_reason":reason,
                "stop_sequence":sequence,"stop_details":details},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ] {
            source.extend(decoder.decode(&SseEvent {
                event: value["type"].as_str().map(str::to_string),
                data: value.to_string(),
            })?);
        }
        source.extend(decoder.finish()?);
        let result = collect_generate(parts(source)).await?;
        let rendered = MessagesAdapter.render_response(&result, &prompt, "gateway")?;
        assert_eq!(rendered["stop_reason"], reason);
        assert_eq!(rendered["stop_sequence"], sequence);
        assert_eq!(rendered["stop_details"], details);
    }
    Ok(())
}
