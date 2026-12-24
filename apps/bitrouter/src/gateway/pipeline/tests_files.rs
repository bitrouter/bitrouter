//! File wire budgets exclude only the selected target and cover the final body.
use super::*;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct ExpandBody;
#[async_trait]
impl AuthApplier for ExpandBody {
    async fn prepare_body(
        &self,
        body: &mut serde_json::Value,
        _: &crate::gateway::model::target::ModelTarget,
    ) -> crate::gateway::model::error::Result<()> {
        body["system"] = json!("x".repeat(32 * 1024 * 1024));
        Ok(())
    }
    async fn apply(
        &self,
        request: reqwest::Request,
        _: &crate::gateway::model::target::ModelTarget,
    ) -> crate::gateway::model::error::Result<reqwest::Request> {
        Ok(request)
    }
}

fn file_prompt(stream: bool, large: bool) -> Prompt {
    let mut value = prompt();
    value.stream = stream;
    value.messages[0].content.push(Content::File {
        media_type: "application/pdf".into(),
        data: DataContent::Base64 {
            data: if large {
                "A".repeat(34 * 1024 * 1024)
            } else {
                "JVBERi0=".into()
            },
        },
        filename: None,
        provider_metadata: Default::default(),
    });
    value
}

#[tokio::test]
async fn oversized_file_targets_are_excluded_before_send_and_final_shaping_is_bounded() -> Result<()>
{
    for stream in [false, true] {
        for case in [0, 1, 2] {
            let shaping = case == 1;
            let server = MockServer::start().await;
            let template = if stream {
                ResponseTemplate::new(200).insert_header("content-type","text/event-stream").set_body_string("data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n")
            } else {
                ResponseTemplate::new(200).set_body_json(json!({"id":"resp","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}))
            };
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(template)
                .expect(1)
                .mount(&server)
                .await;
            let mut small = target("small");
            small.api_protocol = if case == 2 {
                ApiProtocol::Responses
            } else {
                ApiProtocol::Messages
            };
            if case == 2 {
                small.executions = Some(crate::config::ExecutionsUpstream {
                    deployment: Some("pinned".into()),
                });
            }
            small.api_base = server.uri();
            let mut large = target("large");
            large.api_protocol = ApiProtocol::Responses;
            large.api_base = server.uri();
            let auth = if shaping {
                AuthAppliers::new().with("small", Arc::new(ExpandBody))
            } else {
                AuthAppliers::new()
            };
            let executor = Arc::new(HttpExecutor::with_dispatch_and_auth(
                Default::default(),
                Default::default(),
                auth,
            )?);
            let mut original = file_prompt(stream, case == 0);
            if case == 2 {
                use crate::gateway::model::protocol::OutboundAdapter;
                use crate::gateway::model::protocol::responses::ResponsesAdapter;
                let body = ResponsesAdapter.render_request(&original)?;
                let overhead = serde_json::to_vec(&body)
                    .map_err(BitrouterError::internal)?
                    .len()
                    - 8;
                let bytes = (16 * 1024 * 1024 - overhead - 8) / 4 * 4;
                if let Content::File {
                    data: DataContent::Base64 { data },
                    ..
                } = &mut original.messages[0].content[1]
                {
                    *data = "A".repeat(bytes);
                }
                executor.preflight(&small, &original, stream)?;
            }
            let table = Arc::new(StaticRoutingTable::new());
            table.insert("test-model", vec![small.clone(), large]);
            let mut builder = PipelineBuilder::new();
            builder.routing_table(table).executor(executor.clone());
            let pipeline = Arc::new(builder.build()?);
            let mut req = request();
            req.input = crate::gateway::pipeline::types::PipelineInput::Generation(Box::new(
                original.clone(),
            ));
            if stream {
                for part in collect_stream(pipeline.execute_stream(req).await?).await {
                    part?;
                }
            } else {
                pipeline.execute(req).await?;
            }
            let sent = server
                .received_requests()
                .await
                .ok_or_else(|| BitrouterError::internal("missing requests"))?;
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].url.path(), "/responses");
            // A sole incompatible target still returns the documented 413.
            let table = Arc::new(StaticRoutingTable::new());
            table.insert("test-model", vec![small]);
            let mut builder = PipelineBuilder::new();
            builder.routing_table(table).executor(executor);
            let pipeline = Arc::new(builder.build()?);
            let mut req = request();
            req.input = crate::gateway::pipeline::types::PipelineInput::Generation(Box::new(
                original.clone(),
            ));
            let error = if stream {
                match pipeline.execute_stream(req).await {
                    Err(error) => error,
                    Ok(events) => {
                        let mut error = None;
                        for part in collect_stream(events).await {
                            if let Err(value) = part {
                                error = Some(value);
                            }
                        }
                        error
                            .ok_or_else(|| BitrouterError::internal("oversized stream succeeded"))?
                    }
                }
            } else {
                pipeline
                    .execute(req)
                    .await
                    .err()
                    .ok_or_else(|| BitrouterError::internal("oversized request succeeded"))?
            };
            assert!(
                matches!(error, BitrouterError::FileInput { status: 413, .. }),
                "{error:?}"
            );
            assert_eq!(
                server
                    .received_requests()
                    .await
                    .ok_or_else(|| BitrouterError::internal("missing requests"))?
                    .len(),
                1
            );
        }
    }
    Ok(())
}
