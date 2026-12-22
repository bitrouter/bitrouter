use super::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use bitrouter_ai::{
    executions::deployment::Deployment,
    tenancy::{admission::AdmissionMode, ordered::GenerationProtocol},
};
use sea_orm::{ConnectionTrait, Statement};
use tower::ServiceExt;

fn router(service: Service) -> Router {
    Router::new()
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(axum::middleware::from_fn_with_state(
            service,
            crate::tenancy::http::dispatch,
        ))
}

async fn count(
    service: &Service,
    headers: &::http::HeaderMap,
    body: Value,
) -> Result<(StatusCode, Value)> {
    count_at(service, headers, body, crate::gateway::input_tokens::PATH).await
}

async fn count_at(
    service: &Service,
    headers: &::http::HeaderMap,
    body: Value,
    path: &str,
) -> Result<(StatusCode, Value)> {
    let mut request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body)?))?;
    request.headers_mut().extend(headers.clone());
    let response = router(service.clone()).oneshot(request).await?;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
    Ok((status, serde_json::from_slice(&body)?))
}

#[tokio::test]
async fn messages_counts_accept_sdk_api_keys_and_fence_owned_deployments_without_receipts()
-> Result<()> {
    let mut upstream =
        crate::gateway::input_tokens::tests::upstream(json!({"input_tokens":41})).await?;
    let (fixture, route, _) = provision_protocol(&upstream.url, "messages").await?;
    let revision = draft(&fixture, &route, "messages-count-draft", 25).await?;
    fixture
        .service
        .dispatch_test_ready
        .store(true, Ordering::Release);
    let issued = fixture.issue("messages-count-client").await?;
    let mut headers = headers(
        &fixture,
        issued.secret.as_deref().context("secret")?,
        &revision.revision_id,
    )?;
    headers.remove(::http::header::AUTHORIZATION);
    headers.insert(
        "x-api-key",
        issued.secret.as_deref().context("secret")?.parse()?,
    );
    headers.insert("anthropic-version", "2026-10-21".parse()?);
    headers.append("anthropic-beta", "interleaved-thinking-2025-05-14".parse()?);
    let deployment = Deployment {
        installation: fixture.installation.clone(),
        tenant: fixture.tenant.clone(),
        configuration: revision.revision_id.clone(),
        route,
        protocol: GenerationProtocol::Messages,
        ordinal: 0,
        admission: AdmissionMode::Unprofiled,
    }
    .encode()?;
    for model in [MODEL.to_owned(), deployment] {
        let (status, reply) = count_at(
            &fixture.service,
            &headers,
            json!({"model":model,"system":"brief","messages":[{"role":"user","content":"hello"}]}),
            crate::gateway::input_tokens::MESSAGES_PATH,
        )
        .await?;
        ensure!(
            status == StatusCode::OK,
            "tenant Messages count: {status} {reply}"
        );
        ensure!(reply == json!({"input_tokens":41}));
        let (path, headers, body) = upstream
            .requests
            .recv()
            .await
            .context("Messages count request")?;
        ensure!(path == crate::gateway::input_tokens::MESSAGES_PATH && body["model"] == "model-a");
        ensure!(
            headers["x-api-key"] == "owned-upstream-secret"
                && !headers.contains_key("authorization")
        );
        ensure!(
            headers["anthropic-version"] == "2023-06-01"
                && headers["anthropic-beta"] == "interleaved-thinking-2025-05-14"
        );
        ensure!(body.get("max_tokens").is_none() && body.get("stream").is_none());
    }
    let mut ambiguous = headers.clone();
    ambiguous.insert("authorization", "Bearer other-key".parse()?);
    ensure!(
        count_at(
            &fixture.service,
            &ambiguous,
            json!({"model":MODEL,"messages":[]}),
            crate::gateway::input_tokens::MESSAGES_PATH
        )
        .await?
        .0 == StatusCode::BAD_REQUEST
    );
    let other_protocol = Deployment {
        installation: fixture.installation.clone(),
        tenant: fixture.tenant.clone(),
        configuration: revision.revision_id.clone(),
        route: revision.document.routes[0].clone(),
        protocol: GenerationProtocol::Responses,
        ordinal: 0,
        admission: AdmissionMode::Unprofiled,
    }
    .encode()?;
    ensure!(
        count_at(
            &fixture.service,
            &headers,
            json!({"model":other_protocol,"messages":[]}),
            crate::gateway::input_tokens::MESSAGES_PATH
        )
        .await?
        .0 == StatusCode::BAD_REQUEST
    );
    for table in ["tenancy_execution_receipts", "tenancy_dispatch_intents"] {
        let row = fixture
            .db
            .query_one(Statement::from_string(
                fixture.db.get_database_backend(),
                format!("SELECT COUNT(*) AS n FROM {table}"),
            ))
            .await?
            .context("receipt count")?;
        ensure!(row.try_get::<i64>("", "n")? == 0, "count created {table}");
    }
    ensure!(upstream.requests.try_recv().is_err());
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn native_and_deployment_counts_use_owned_credentials_without_receipts() -> Result<()> {
    let mut upstream = crate::gateway::input_tokens::tests::upstream(
        json!({"object":"response.input_tokens","input_tokens":23}),
    )
    .await?;
    let (fixture, route, _) = provision_protocol(&upstream.url, "responses").await?;
    let revision = draft(&fixture, &route, "count-draft", 25).await?;
    fixture
        .service
        .dispatch_test_ready
        .store(true, Ordering::Release);
    let issued = fixture.issue("count-client").await?;
    let headers = headers(
        &fixture,
        issued.secret.as_deref().context("secret")?,
        &revision.revision_id,
    )?;
    let deployment = Deployment {
        installation: fixture.installation.clone(),
        tenant: fixture.tenant.clone(),
        configuration: revision.revision_id.clone(),
        route,
        protocol: GenerationProtocol::Responses,
        ordinal: 0,
        admission: AdmissionMode::Unprofiled,
    }
    .encode()?;
    for model in [MODEL.to_owned(), deployment] {
        let (status, body) = count(
            &fixture.service,
            &headers,
            json!({"model":model,"input":"hello","instructions":"Be brief"}),
        )
        .await?;
        ensure!(status == StatusCode::OK, "tenant count: {status} {body}");
        ensure!(body["input_tokens"] == 23);
        let (path, headers, sent) = upstream.requests.recv().await.context("count request")?;
        ensure!(path == "/v1/responses/input_tokens" && sent["model"] == "model-a");
        ensure!(headers["authorization"] == "Bearer owned-upstream-secret");
        ensure!(sent.get("max_output_tokens").is_none() && sent.get("temperature").is_none());
    }
    for table in ["tenancy_execution_receipts", "tenancy_dispatch_intents"] {
        let row = fixture
            .db
            .query_one(Statement::from_string(
                fixture.db.get_database_backend(),
                format!("SELECT COUNT(*) AS n FROM {table}"),
            ))
            .await?
            .context("receipt count")?;
        ensure!(row.try_get::<i64>("", "n")? == 0, "count created {table}");
    }
    let foreign = Deployment {
        installation: fixture.installation.clone(),
        tenant: "other-tenant".try_into()?,
        configuration: revision.revision_id.clone(),
        route: revision.document.routes[0].clone(),
        protocol: GenerationProtocol::Responses,
        ordinal: 0,
        admission: AdmissionMode::Unprofiled,
    }
    .encode()?;
    ensure!(
        count(
            &fixture.service,
            &headers,
            json!({"model":foreign,"input":"hello"})
        )
        .await?
        .0 == StatusCode::FORBIDDEN
    );
    result(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::Revoke(
                    fixture.tenant.clone(),
                    issued.credential_id,
                    Mutation {
                        operation_id: "revoke-count-client".try_into()?,
                        expected_revision: issued.credential_revision,
                        installation_id: fixture.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    ensure!(
        count(
            &fixture.service,
            &headers,
            json!({"model":MODEL,"input":"hello"})
        )
        .await?
        .0 == StatusCode::UNAUTHORIZED
    );
    ensure!(upstream.requests.try_recv().is_err());
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn unauthenticated_count_does_not_poll_the_body() -> Result<()> {
    let fixture = Fixture::new().await?;
    let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = polled.clone();
    let body = Body::from_stream(async_stream::stream! {
        observed.store(true, Ordering::Release);
        yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{}"));
    });
    let response = router(fixture.service.clone())
        .oneshot(
            Request::post(crate::gateway::input_tokens::PATH)
                .header("content-type", "application/json")
                .body(body)?,
        )
        .await?;
    ensure!(response.status() == StatusCode::UNAUTHORIZED && !polled.load(Ordering::Acquire));
    fixture.service.shutdown().await?;
    Ok(())
}
