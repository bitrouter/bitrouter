use super::*;

#[tokio::test]
async fn operator_only_http_and_direct_service_reject_tenant_authority_and_installation_transplants()
-> Result<()> {
    let fixture = keyed_fixture().await?;
    let pin = provision(
        &fixture,
        "member",
        "create",
        None,
        rules("circuit", None, false),
    )
    .await?;
    let issued = fixture.issue("tenant-admin").await?;
    let input = request(&fixture, vec![pin])?;
    ensure!(
        matches!(fixture.service.profile_observation_read(&Caller::Credential(issued.credential_id.clone()),Some(&fixture.installation),Instant::now()+Duration::from_secs(5)),Err(error) if error.0.code==ErrorCode::Forbidden)
    );
    let app = router(&fixture)?;
    let before = durable(&fixture).await?;
    let mut tenant = http_request(&fixture, &input)?;
    tenant.headers_mut().insert(
        "authorization",
        format!("Bearer {}", issued.secret.context("secret")?).parse()?,
    );
    ensure!(app.clone().oneshot(tenant).await?.status() == StatusCode::UNAUTHORIZED);
    let mut wrong = http_request(&fixture, &input)?;
    wrong
        .headers_mut()
        .insert("bitrouter-installation-id", "other".parse()?);
    ensure!(app.clone().oneshot(wrong).await?.status() == StatusCode::CONFLICT);
    let mut missing = http_request(&fixture, &input)?;
    missing.headers_mut().remove("bitrouter-installation-id");
    ensure!(app.clone().oneshot(missing).await?.status() == StatusCode::BAD_REQUEST);
    let mut duplicate = http_request(&fixture, &input)?;
    duplicate
        .headers_mut()
        .append("authorization", format!("Bearer {TOKEN}").parse()?);
    ensure!(app.clone().oneshot(duplicate).await?.status() == StatusCode::BAD_REQUEST);
    let mut stale = input.clone();
    stale.expected_authority_revision = 0_u64.try_into()?;
    let response = app.clone().oneshot(http_request(&fixture, &stale)?).await?;
    ensure!(response.status() == StatusCode::CONFLICT);
    ensure!(response.headers()["cache-control"] == "no-store");
    let error: bitrouter_ai::control::error::ErrorEnvelope =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
    ensure!(error.error.code == "revision_conflict");
    ensure!(before == durable(&fixture).await?);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn actual_handler_refuses_held_authority_lock_before_legacy_middleware_can_block()
-> Result<()> {
    let fixture = keyed_fixture().await?;
    let pin = provision(
        &fixture,
        "member",
        "create",
        None,
        rules("circuit", None, false),
    )
    .await?;
    let input = request(&fixture, vec![pin])?;
    let app = router(&fixture)?;
    let authority = fixture.service.authority.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || -> Result<()> {
        authority
            .with_write(|| {
                ready_tx
                    .send(())
                    .map_err(|_| ErrorCode::AuthorityUnavailable)?;
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| ErrorCode::AuthorityUnavailable)?;
                Ok(())
            })
            .map_err(|code| anyhow::anyhow!("authority lock: {code:?}"))?;
        Ok(())
    });
    ready_rx.await?;
    let started = std::time::Instant::now();
    let response = app.clone().oneshot(http_request(&fixture, &input)?).await;
    let elapsed = started.elapsed();
    let release = release_tx.send(());
    let joined = worker
        .join()
        .map_err(|_| anyhow::anyhow!("lock holder failed"))?;
    release?;
    joined?;
    ensure!(
        elapsed < Duration::from_millis(500),
        "handler waited on a synchronous lock: {elapsed:?}"
    );
    ensure!(response?.status() == StatusCode::TOO_MANY_REQUESTS);
    ensure!(app.oneshot(http_request(&fixture, &input)?).await?.status() == StatusCode::OK);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn original_body_deadline_returns_no_observations_and_releases_capacity() -> Result<()> {
    let fixture = keyed_fixture().await?;
    let pin = provision(
        &fixture,
        "member",
        "create",
        None,
        rules("circuit", None, false),
    )
    .await?;
    let input = request(&fixture, vec![pin])?;
    let before = durable(&fixture).await?;
    let runtime = operational(&fixture)?;
    let app = router(&fixture)?;
    let mut request = http_request(&fixture, &input)?;
    *request.body_mut() = Body::from_stream(futures::stream::pending::<
        std::result::Result<Vec<u8>, std::io::Error>,
    >());
    let started = std::time::Instant::now();
    let response = app.clone().oneshot(request).await?;
    ensure!(
        started.elapsed() >= Duration::from_secs(5) && started.elapsed() < Duration::from_secs(7)
    );
    ensure!(response.status() == StatusCode::TOO_MANY_REQUESTS);
    ensure!(fixture.service.reads.available_permits() == 8);
    ensure!(app.oneshot(http_request(&fixture, &input)?).await?.status() == StatusCode::OK);
    ensure!(before == durable(&fixture).await? && runtime == operational(&fixture)?);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn complete_256_entry_batches_and_raw_body_bounds_never_truncate() -> Result<()> {
    let fixture = keyed_fixture().await?;
    let pin = provision(
        &fixture,
        "member",
        "create",
        None,
        rules("circuit", None, false),
    )
    .await?;
    let mut input = request(
        &fixture,
        (0..256)
            .map(|n| {
                let mut r = pin.clone();
                r.revision_id = format!("missing-{n}")
                    .try_into()
                    .map_err(anyhow::Error::from)?;
                Ok(r)
            })
            .collect::<Result<Vec<_>>>()?,
    )?;
    input.profiles[0] = pin.clone();
    let app = router(&fixture)?;
    let response = app.clone().oneshot(http_request(&fixture, &input)?).await?;
    ensure!(response.status() == StatusCode::OK);
    let observed = serde_json::from_slice::<Report<Snapshot>>(
        &axum::body::to_bytes(response.into_body(), 1048576).await?,
    )?
    .result;
    ensure!(observed.profiles.len() == 256);
    for (entry, pin) in observed.profiles.iter().zip(&input.profiles) {
        ensure!(&entry.profile == pin);
    }
    ensure!(
        observed.profiles[1..]
            .iter()
            .all(|entry| entry.availability == AvailabilityObservation::AuthorityDenied)
    );
    input.profiles.push(pin);
    ensure!(
        app.clone()
            .oneshot(http_request(&fixture, &input)?)
            .await?
            .status()
            == StatusCode::BAD_REQUEST
    );
    input.profiles.truncate(1);
    let mut bytes = serde_json::to_vec(&input)?;
    bytes.resize(1048577, b' ');
    let mut oversized = http_request(&fixture, &input)?;
    *oversized.body_mut() = Body::from(bytes);
    ensure!(app.clone().oneshot(oversized).await?.status() == StatusCode::PAYLOAD_TOO_LARGE);
    let raw = serde_json::to_string(&Write {
        spec_version: Version::Beta2,
        input: &input,
    })?
    .replace(
        "\"schema_version\":1",
        "\"schema_version\":1,\"schema_version\":1",
    );
    let mut duplicate = http_request(&fixture, &input)?;
    *duplicate.body_mut() = Body::from(raw);
    ensure!(app.oneshot(duplicate).await?.status() == StatusCode::BAD_REQUEST);
    fixture.service.shutdown().await?;
    Ok(())
}
