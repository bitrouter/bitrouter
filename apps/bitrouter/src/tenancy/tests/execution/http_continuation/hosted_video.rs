//! Mixed native work must retain pinned stored continuation without detach.
use super::*;

async fn ready_video(server: &Server) -> Result<Ready> {
    let model = json!({"id":"model-a","capabilities":["tools","video_input"],
        "compatibility":{"responses":{"hosted_video":true}}});
    let (fixture, route, _) = super::super::provision_protocol_model_observed(
        Fixture::new().await?,
        &server.url,
        "responses",
        &mut |_| {},
        None,
        (crate::telemetry::receipt_latency::Sink::default(), None),
        model,
    )
    .await?;
    let revision = draft(&fixture, &route, "hosted-video-draft", 32).await?;
    let issued = fixture.issue("hosted-video-user").await?;
    fixture
        .service
        .dispatch_test_ready
        .store(true, Ordering::Release);
    let headers = headers(
        &fixture,
        issued.secret.as_deref().context("credential")?,
        &revision.revision_id,
    )?;
    Ok(Ready {
        fixture,
        headers,
        route,
        revision,
    })
}

fn output() -> Vec<Value> {
    vec![
        json!({"type":"video_metadata_call","id":"metadata","call_id":"video","execution":"server","file_id":"file-video"}),
        json!({"type":"video_metadata_call_output","id":"metadata-result","call_id":"video","execution":"server",
            "output":{"duration_seconds":10.0,"width":16,"height":16,"has_audio":true}}),
        json!({"type":"tool_search_call","id":"search","execution":"server","call_id":null,
            "status":"completed","arguments":{"paths":["weather"]}}),
        json!({"type":"tool_search_output","id":"search-result","execution":"server","call_id":null,
            "status":"completed","tools":[{"type":"function","name":"zero"}]}),
        json!({"type":"message","id":"answer","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"owned reply","annotations":[]}]}),
    ]
}

#[tokio::test]
async fn mixed_hosted_video_discovery_json_and_sse_keep_owned_stored_mapping() -> Result<()> {
    for streamed in [false, true] {
        let mut server = Server::start().await?;
        server
            .state
            .options
            .lock()
            .map_err(|_| anyhow::anyhow!("options lock"))?
            .native_output = Some(output());
        let ready = ready_video(&server).await?;
        let result:Result<()>=async {
            let request=json!({"model":MODEL,"stream":streamed,"store":true,
                "tools":[{"type":"video_read","execution":"server"},{"type":"tool_search","execution":"server"}],
                "input":[{"role":"user","content":[{"type":"input_video_reference","execution":"server","file_id":"file-video"}]}]});
            let (status,bytes)=send(&ready,ready.headers.clone(),request).await?;
            ensure!(status==StatusCode::OK,"HTTP {status}: {}",String::from_utf8_lossy(&bytes));
            let id=public_id(&bytes,streamed)?;
            ensure!(row_count(&ready).await?==1,"mixed output failed to publish stored mapping");
            let sent=server.wire().await?;
            ensure!(sent["input"][0]["content"][0]["type"]=="input_video_reference");
            ensure!(sent.get("previous_response_id").is_none());
            for followup_stream in [false,true] {
                let (status,bytes)=send(&ready,ready.headers.clone(),body(followup_stream,Some(&id))).await?;
                ensure!(status==StatusCode::OK,"resume HTTP {status}: {}",String::from_utf8_lossy(&bytes));
                public_id(&bytes,followup_stream)?;
                ensure!(server.wire().await?["previous_response_id"]=="resp-http-private-1");
            }
            Ok(())
        }.await;
        ready.fixture.service.shutdown().await?;
        server.close().await?;
        result?;
    }
    Ok(())
}
