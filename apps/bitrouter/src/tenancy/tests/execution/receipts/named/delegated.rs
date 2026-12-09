//! An installation-issued audit reader on the submitting principal reads that
//! principal's executions after its credential is revoked or its tenant is
//! suspended or deleting. Only a reader issued with recovery fences; no
//! reader submits.
use super::*;
use crate::tenancy::{
    command::Command,
    tests::{expiry, failure, issued},
};
use bitrouter_ai::tenancy::{
    authority::{AuditReaderCreate, CredentialIssued, PrincipalPut, TenantPut, TenantState},
    identity::PrincipalId,
    operation::Mutation,
};

async fn audit_reader(
    h: &Harness,
    principal: &PrincipalId,
    operation: &str,
    recovery: bool,
) -> Result<(GatewayClient, CredentialIssued)> {
    let service = &h.fixture.service;
    let reader = issued(
        service
            .execute(
                h.fixture.operator.clone(),
                Command::AuditReader(
                    h.fixture.tenant.clone(),
                    AuditReaderCreate {
                        operation_id: operation.try_into()?,
                        principal_id: principal.clone(),
                        expected_authority_revision: service.current().map_err(failure)?.revision,
                        expires_at: expiry()?,
                        installation_id: h.fixture.installation.clone(),
                        recovery,
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    Ok((
        GatewayClient::new(&h.base, reader.secret.as_deref())?,
        reader,
    ))
}

fn refused<T>(result: std::result::Result<T, ExecutionError>, status: u16) -> bool {
    matches!(result, Err(ExecutionError::Service(error)) if error.status == status)
}

#[tokio::test]
async fn audit_reader_on_the_submitter_recovers_after_revocation_and_suspension() -> Result<()> {
    let h = Harness::with_reply(
        PROTOCOL,
        StatusCode::OK,
        serde_json::to_string(&json_response(PROTOCOL, full_usage(PROTOCOL))?)?,
        false,
        None,
    )
    .await?;
    let submitter = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let request: Submission = serde_json::from_value(json!({
        "spec_version": bitrouter_ai::executions::SPEC_VERSION,
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": PROTOCOL, "body": h.request}
    }))?;
    let Submitted::Opened(mut stream) = submitter.put_execution(TEST_ID, &request, None).await?
    else {
        anyhow::bail!("expected first submission");
    };
    while tokio::time::timeout(TIMEOUT, stream.next())
        .await?
        .is_some()
    {}
    let settled = submitter.get_execution(TEST_ID).await?;
    ensure!(settled.state == State::Succeeded);

    let service = &h.fixture.service;
    let (reader, issued_reader) =
        audit_reader(&h, &h.fixture.principal, "delegated-reader", true).await?;
    // Recovery is opt-in: a plain reader on the same principal only reads.
    let (plain, _) = audit_reader(&h, &h.fixture.principal, "plain-reader", false).await?;
    ensure!(plain.get_execution(TEST_ID).await? == settled);
    ensure!(refused(plain.fence_execution("ex_plain_unsent").await, 403));
    // A reader on another principal resolves to that principal's namespace.
    let stranger: PrincipalId = "stranger-principal".try_into()?;
    service
        .execute(
            h.fixture.operator.clone(),
            Command::Principal(
                stranger.clone(),
                PrincipalPut {
                    operation_id: "stranger-principal-put".try_into()?,
                    expected_revision: None,
                    issuer: "delegated-fixture".into(),
                    subject: "stranger".into(),
                    installation_id: h.fixture.installation.clone(),
                },
            ),
        )
        .await
        .map_err(failure)?;
    let (other, _) = audit_reader(&h, &stranger, "stranger-reader", true).await?;
    ensure!(refused(other.get_execution(TEST_ID).await, 404));
    // Its fence claims the ID in the stranger's own namespace only.
    ensure!(other.fence_execution(TEST_ID).await?.state == State::Fenced);
    ensure!(submitter.get_execution(TEST_ID).await? == settled);

    // The submitting credential is revoked; its principal stays readable.
    service
        .execute(
            h.fixture.operator.clone(),
            Command::Revoke(
                h.fixture.tenant.clone(),
                h.credential.credential_id.clone(),
                Mutation {
                    operation_id: "delegated-revoke".try_into()?,
                    expected_revision: h.credential.credential_revision.clone(),
                    installation_id: h.fixture.installation.clone(),
                },
            ),
        )
        .await
        .map_err(failure)?;
    ensure!(refused(submitter.get_execution(TEST_ID).await, 401));
    ensure!(reader.get_execution(TEST_ID).await? == settled);
    // Fencing an admitted execution returns its original state.
    ensure!(reader.fence_execution(TEST_ID).await? == settled);
    ensure!(reader.fence_execution("ex_revoked_unsent").await?.state == State::Fenced);
    // A reader never submits, even on an active tenant.
    ensure!(refused(
        reader
            .put_execution("ex_reader_submit", &request, None)
            .await,
        403
    ));

    // The tenant is suspended; recovery reads and fences still succeed.
    let tenant = crate::tenancy::store::directory::tenant_in(
        &h.fixture.db,
        &h.fixture.tenant,
        service.authority.load_budget(),
    )
    .await?
    .context("tenant")?;
    service
        .execute(
            h.fixture.operator.clone(),
            Command::Tenant(
                h.fixture.tenant.clone(),
                TenantPut {
                    operation_id: "delegated-suspend".try_into()?,
                    expected_revision: Some(tenant.revision),
                    state: TenantState::Suspended,
                    installation_id: h.fixture.installation.clone(),
                },
            ),
        )
        .await
        .map_err(failure)?;
    // A reader can still be issued for the suspended tenant.
    let (late, _) = audit_reader(&h, &h.fixture.principal, "late-reader", false).await?;
    ensure!(late.get_execution(TEST_ID).await? == settled);
    ensure!(reader.get_execution(TEST_ID).await? == settled);
    ensure!(reader.fence_execution(TEST_ID).await? == settled);
    let fenced = reader.fence_execution("ex_suspended_unsent").await?;
    ensure!(fenced.state == State::Fenced && fenced.receipt.is_none());
    ensure!(reader.get_execution("ex_suspended_unsent").await? == fenced);
    ensure!(refused(
        reader
            .put_execution("ex_reader_submit", &request, None)
            .await,
        403
    ));
    ensure!(h.calls.load(Ordering::SeqCst) == 1);

    // While the tenant is deleting, recovery still reads and fences.
    let tenant = crate::tenancy::store::directory::tenant_in(
        &h.fixture.db,
        &h.fixture.tenant,
        service.authority.load_budget(),
    )
    .await?
    .context("tenant")?;
    service
        .execute(
            h.fixture.operator.clone(),
            Command::Tenant(
                h.fixture.tenant.clone(),
                TenantPut {
                    operation_id: "delegated-delete".try_into()?,
                    expected_revision: Some(tenant.revision),
                    state: TenantState::Deleting,
                    installation_id: h.fixture.installation.clone(),
                },
            ),
        )
        .await
        .map_err(failure)?;
    ensure!(reader.get_execution(TEST_ID).await? == settled);
    ensure!(reader.fence_execution("ex_deleting_unsent").await?.state == State::Fenced);

    // Revoking the reader ends the delegation.
    service
        .execute(
            h.fixture.operator.clone(),
            Command::Revoke(
                h.fixture.tenant.clone(),
                issued_reader.credential_id.clone(),
                Mutation {
                    operation_id: "delegated-reader-revoke".try_into()?,
                    expected_revision: issued_reader.credential_revision.clone(),
                    installation_id: h.fixture.installation.clone(),
                },
            ),
        )
        .await
        .map_err(failure)?;
    ensure!(refused(reader.get_execution(TEST_ID).await, 401));
    ensure!(refused(
        reader.fence_execution("ex_after_revoke").await,
        401
    ));
    service.shutdown().await?;
    Ok(())
}
