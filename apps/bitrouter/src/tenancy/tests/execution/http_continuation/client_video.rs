use super::super::video_client as flow;
use super::*;

async fn ready_client(server: &Server) -> Result<Ready> {
    let model = json!({"id":"model-a","capabilities":["tools","video_input"],
        "compatibility":{"responses":{"client_video":true}}});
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
    let revision = draft(&fixture, &route, "client-video-draft", 32).await?;
    let issued = fixture.issue("client-video-user").await?;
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

#[tokio::test]
async fn stored_client_video_json_and_sse_use_new_results_and_one_generation_per_request()
-> Result<()> {
    for stream in [false, true] {
        let mut server = Server::start().await?;
        server
            .state
            .options
            .lock()
            .map_err(|_| anyhow::anyhow!("options lock"))?
            .client_video = true;
        let ready = ready_client(&server).await?;
        let outcome: Result<()> = async {
            let mut request = flow::request(stream, true);
            for step in 1..=3 {
                let (status, bytes) = send(&ready, ready.headers.clone(), request.clone()).await?;
                ensure!(
                    status == StatusCode::OK,
                    "stream={stream} step{step} HTTP{status}: {}",
                    String::from_utf8_lossy(&bytes)
                );
                let id = public_id(&bytes, stream)?;
                let sent = server.wire().await?;
                ensure!(sent["model"] == "model-a");
                ensure!(
                    server.state.calls.load(Ordering::SeqCst) == step,
                    "gateway advanced client video automatically"
                );
                if step == 1 {
                    ensure!(sent.get("previous_response_id").is_none());
                    ensure!(String::from_utf8_lossy(&bytes).contains("video_metadata_call"));
                } else {
                    ensure!(
                        sent["previous_response_id"] == format!("resp-http-private-{}", step - 1)
                    );
                    ensure!(
                        sent["input"].as_array().context("input")?.len() == 1,
                        "stored turn replayed old input"
                    );
                }
                ensure!(row_count(&ready).await? == i64::try_from(step)?);
                if step < 3 {
                    request = flow::request(stream, true);
                    request["previous_response_id"] = id.into();
                    request["input"] = json!([flow::result(step)]);
                }
            }
            // Public stateless encrypted history still has no replay authority.
            let mut unproven = flow::request(stream, false);
            let input = unproven["input"].as_array_mut().context("input")?;
            input.extend(flow::output(1));
            input.push(flow::result(1));
            let (status, _) = send(&ready, ready.headers.clone(), unproven).await?;
            ensure!(status.is_client_error());
            ensure!(server.state.calls.load(Ordering::SeqCst) == 3);
            Ok(())
        }
        .await;
        ready.fixture.service.shutdown().await?;
        server.close().await?;
        outcome?;
    }
    Ok(())
}
