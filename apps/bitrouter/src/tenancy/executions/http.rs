//! The caller-addressed HTTP surface. Ordinary inference keeps its own wire.
use std::{collections::HashSet, convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use bitrouter_ai::{
    executions::{ApiError, ErrorDetail, Receipt, State, Version, View, valid_id},
    tenancy::{
        execution::Outcome,
        identity::{InstallationId, TenantId},
        operation::ErrorCode,
    },
};
use chrono::Utc;

use crate::tenancy::{
    MANAGEMENT_TIMEOUT, Service, error::Failure, execution::TenantExecution,
    receipts::store::lookup_terminal,
};

use super::{
    authority::{Operation, Owner},
    claim::{self, Action, Disposition},
    identity::Fingerprint,
    output::OutputChannel,
    projection, provenance,
    routing::{Selection, protocols},
    store::{self, Claim},
    wire,
};

const PATH: &str = "/v1beta/executions";
const MAX_BODY: usize = 16 * 1024 * 1024;

struct Rejection(StatusCode, &'static str, &'static str);

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(ApiError {
                spec_version: Version::Beta5,
                error: self.diagnostic(),
            }),
        )
            .into_response()
    }
}

impl Rejection {
    fn diagnostic(&self) -> ErrorDetail {
        use bitrouter_ai::executions::conversion::Stage;
        ErrorDetail {
            stage: match self.1 {
                "request_unrepresentable" | "conversion_internal_error" => Stage::RequestConversion,
                _ => Stage::Admission,
            },
            code: self.1.into(),
            message: self.2.into(),
            attempt_id: None,
            upstream_status: None,
        }
    }
}

impl From<crate::tenancy::execution::named::Refusal> for Rejection {
    fn from(value: crate::tenancy::execution::named::Refusal) -> Self {
        use crate::tenancy::execution::named::Refusal;
        match value {
            Refusal::Service(error) => error.into(),
            Refusal::Policy => Self(
                StatusCode::UNPROCESSABLE_ENTITY,
                "protocol_not_allowed",
                "The submitted and target protocols are not permitted by the route policy.",
            ),
            Refusal::Unrepresentable => Self(
                StatusCode::UNPROCESSABLE_ENTITY,
                "request_unrepresentable",
                "The target cannot represent this request.",
            ),
            Refusal::Encoder => Self(
                StatusCode::INTERNAL_SERVER_ERROR,
                "conversion_internal_error",
                "The request encoder failed.",
            ),
        }
    }
}

impl From<Failure> for Rejection {
    fn from(error: Failure) -> Self {
        match error.0.code {
            ErrorCode::InvalidRequest => invalid(),
            ErrorCode::Unauthorized => Self(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Authentication required.",
            ),
            ErrorCode::Forbidden | ErrorCode::TenantInactive => Self(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Execution authority refused.",
            ),
            ErrorCode::NotFound => missing(),
            ErrorCode::CapabilityMismatch => Self(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_input",
                "The execution is incompatible with this deployment.",
            ),
            ErrorCode::PayloadTooLarge => Self(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Execution payload exceeds its bound.",
            ),
            ErrorCode::CapacityExceeded => Self(
                StatusCode::TOO_MANY_REQUESTS,
                "capacity_exceeded",
                "Execution ingress is at capacity.",
            ),
            _ => unavailable(),
        }
    }
}

impl From<ErrorCode> for Rejection {
    fn from(code: ErrorCode) -> Self {
        Failure::from(code).into()
    }
}

fn invalid() -> Rejection {
    Rejection(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Invalid execution request.",
    )
}

/// A native body that its protocol, or its Messages version, does not admit.
fn invalid_native() -> Rejection {
    Rejection(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_native_input",
        "Invalid native inference request.",
    )
}

fn unavailable() -> Rejection {
    Rejection(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "Execution authority or storage is unavailable.",
    )
}

fn missing() -> Rejection {
    Rejection(
        StatusCode::NOT_FOUND,
        "execution_not_found",
        "No execution in this scope has that ID.",
    )
}

fn retired() -> Rejection {
    Rejection(
        StatusCode::GONE,
        "execution_retired",
        "The execution ID remains reserved.",
    )
}

/// Provider-executed tools, provider file references and provider extensions run
/// and bill inside the upstream account. Core refuses them on the shared
/// credential it dispatches executions with.
fn provider_side() -> Rejection {
    Rejection(
        StatusCode::UNPROCESSABLE_ENTITY,
        "unsupported_input",
        "Provider-executed tools, provider file references and provider extensions need a tenant-owned (BYOK) provider credential.",
    )
}

fn expired() -> Rejection {
    Rejection(
        StatusCode::CONFLICT,
        "admission_expired",
        "First admission deadline passed.",
    )
}

pub(in crate::tenancy) fn handles(path: &str) -> bool {
    path == PATH
        || path
            .strip_prefix(PATH)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(in crate::tenancy) async fn dispatch(service: &Service, request: Request) -> Response {
    match handle(service, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn handle(service: &Service, request: Request) -> Result<Response, Rejection> {
    if !crate::remote_control::origin_matches_host(request.headers())
        || request.headers().contains_key(header::CONTENT_ENCODING)
    {
        return Err(invalid());
    }
    let method = request.method();
    let path = request.uri().path();
    if path == PATH && method == Method::GET {
        let _owner = Owner::resolve(service, request.headers(), Operation::Read).await?;
        return Err(Rejection(
            StatusCode::NOT_IMPLEMENTED,
            "feed_unavailable",
            "Receipt feed is disabled.",
        ));
    }
    if request.uri().query().is_some() {
        return Err(invalid());
    }
    let suffix = path
        .strip_prefix(PATH)
        .and_then(|suffix| suffix.strip_prefix('/'))
        .ok_or_else(invalid)?;
    let (id, operation_path) = suffix.split_once('/').unwrap_or((suffix, ""));
    if !valid_id(id) {
        return Err(invalid());
    }
    let read_output = operation_path == "output";
    let with_body = method == Method::GET;
    let operation = match (method, operation_path) {
        (&Method::GET | &Method::HEAD, "output") => Operation::Read,
        (&Method::GET, "") => Operation::Read,
        (&Method::PUT, "fence") => Operation::Fence,
        (&Method::PUT, "cancel") => Operation::Cancel,
        (&Method::PUT, "") => Operation::Submit,
        (_, path) if !matches!(path, "" | "fence" | "cancel" | "output") => return Err(missing()),
        _ => {
            return Err(Rejection(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "Execution operation does not support this method.",
            ));
        }
    };
    let owner = Arc::new(Owner::resolve(service, request.headers(), operation).await?);
    if matches!(operation, Operation::Submit)
        && crate::tenancy::http::retired_execution_headers(request.headers())
    {
        return Err(invalid());
    }
    let id = id.to_owned();
    let (parts, body) = request.into_parts();
    if matches!(operation, Operation::Read) {
        let claim = lookup(service, &owner, &id).await?.ok_or_else(missing)?;
        if read_output {
            owner.check(&service.authority, Operation::Submit)?;
            let Claim::Admitted { ref execution, .. } = claim else {
                return Err(missing());
            };
            let execution = execution.clone();
            let facts = view(service, &owner, &id, claim).await?;
            if !facts
                .receipt
                .is_some_and(|r| r.state == bitrouter_ai::executions::Outcome::Succeeded)
            {
                return Err(missing());
            }
            let _permit = service
                .execution_read_permit(tokio::time::Instant::now() + MANAGEMENT_TIMEOUT)
                .await?;
            let saved = tokio::time::timeout(
                MANAGEMENT_TIMEOUT,
                super::retained::read(&service.db, &owner, &execution, with_body),
            )
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?
            .ok_or_else(missing)?;
            owner.check(&service.authority, Operation::Submit)?;
            let status = if with_body && saved.events.is_none() {
                StatusCode::GONE
            } else {
                StatusCode::OK
            };
            return Response::builder()
                .status(status)
                .header(header::CACHE_CONTROL, "private, no-store")
                .header(header::CONTENT_TYPE, "application/x-ndjson")
                .header("bitrouter-output-sha256", saved.sha256)
                .header("bitrouter-execution-id", id)
                .body(Body::from(saved.events.unwrap_or_default()))
                .map_err(|_| unavailable());
        }
        let facts = view(service, &owner, &id, claim).await?;
        return Ok(Json(facts).into_response());
    }
    if !is_json(&parts.headers) {
        return Err(Rejection(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Execution mutations require application/json.",
        ));
    }
    let bound = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .ok_or_else(invalid)
        })
        .transpose()?
        .unwrap_or(MAX_BODY)
        .min(MAX_BODY);
    let ingress = service.admission.ingress(bound).map_err(Failure::from)?;
    let body = tokio::time::timeout(
        Duration::from_secs(service.execution_settings.submission_timeout_secs),
        axum::body::to_bytes(body, bound),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| {
        Rejection(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Execution payload exceeds its bound.",
        )
    })?;
    match operation {
        Operation::Read | Operation::FilesRead | Operation::FilesWrite => Err(invalid()),
        Operation::Fence => {
            wire::fence(&body).map_err(|_| invalid())?;
            let result = claim::execute(service, owner.clone(), id.clone(), Action::Fence).await?;
            let claim = match result {
                Disposition::Inserted(claim) | Disposition::Existing(claim) => claim,
                Disposition::Expired => return Err(expired()),
                Disposition::Observed => return Err(unavailable()),
            };
            Ok(Json(view(service, &owner, &id, claim).await?).into_response())
        }
        Operation::Cancel => {
            wire::cancel(&body).map_err(|_| invalid())?;
            cancel(service, &owner, &id).await
        }
        Operation::Submit => {
            let parsed = wire::submission(&body, &parts.headers).map_err(|_| invalid())?;
            drop(body);
            submit(service, owner, id, parsed, parts.headers, ingress).await
        }
    }
}

fn material_beta(headers: &HeaderMap, protocol: bitrouter_ai::executions::Protocol) -> bool {
    wire::native_headers(headers, protocol).contains_key("anthropic-beta")
}

fn parse_native(
    submission: &bitrouter_ai::executions::Submission,
    headers: &HeaderMap,
) -> Result<crate::gateway::pipeline::types::PipelineInput, Rejection> {
    let protocol = submission.input.protocol;
    let version = if protocol == bitrouter_ai::executions::Protocol::Messages {
        Some(
            crate::gateway::model::protocol::messages::version::MessagesVersion::of(headers)
                .ok_or(ErrorCode::CapabilityMismatch)?,
        )
    } else {
        None
    };
    let (inbound, _) = protocols(protocol);
    let mut value: serde_json::Value =
        serde_json::from_str(submission.input.body.as_json()).map_err(|_| invalid())?;
    let raw = submission.input.body.as_json().as_bytes();
    let represented = serde_json::to_vec(&value).map_err(|_| invalid())?;
    let empty = HeaderMap::new();
    if super::identity::fingerprint(raw, &empty, false).map_err(|_| invalid())?
        != super::identity::fingerprint(&represented, &empty, false).map_err(|_| invalid())?
    {
        return Err(invalid());
    }

    if crate::tenancy::http::retired_execution_body(&value) {
        return Err(invalid());
    }
    if version.is_some_and(|version| !version.admits(&value)) {
        return Err(invalid_native());
    }
    // Client tools are forwarded to the provider; Core runs no tool loop, so a
    // tool call ends the execution. Background Responses are refused: the
    // provider would keep generating after the terminal Core can observe. Any
    // value other than false or null is refused, not only true.
    if value
        .get("background")
        .is_some_and(|background| !background.is_null() && background.as_bool() != Some(false))
    {
        return Err(ErrorCode::CapabilityMismatch.into());
    }
    // `background: false` or `null` asks for the synchronous behaviour every
    // execution has. Only Responses defines the member, so it is removed
    // before a Chat Completions or Messages provider can reject it.
    if protocol != bitrouter_ai::executions::Protocol::Responses
        && let Some(members) = value.as_object_mut()
    {
        members.remove("background");
    }
    if !members_forwarded(protocol, &value) || stored_reasoning(protocol, &value) {
        return Err(provider_side());
    }
    if protocol == bitrouter_ai::executions::Protocol::Responses
        && value
            .get("previous_response_id")
            .filter(|parent| !parent.is_null())
            .is_some_and(|parent| {
                parent.as_str().is_none_or(|parent| {
                    crate::tenancy::continuation::http::codec::validate_public(parent).is_err()
                })
            })
    {
        return Err(invalid_native());
    }
    let input = crate::gateway::http::parse_input(&inbound, value).map_err(|_| invalid_native())?;
    if let crate::gateway::pipeline::types::PipelineInput::Generation(prompt) = &input
        && (bitrouter_ai::conversion::protocol::responses::has_persistent_reasoning(prompt)
            || !prompt.tools.iter().all(client_tool)
            || prompt
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|content| {
                    matches!(content, bitrouter_ai::types::Content::ResponsesItem { .. })
                }))
    {
        return Err(provider_side());
    }
    Ok(input)
}

async fn submit(
    service: &Service,
    owner: Arc<Owner>,
    id: String,
    parsed: wire::Parsed,
    headers: HeaderMap,
    ingress: impl Send,
) -> Result<Response, Rejection> {
    let retain = super::retained::requested(&headers).ok_or_else(invalid)?;
    let caller_output = headers
        .get(super::retained::HEADER)
        .is_some_and(|value| value == super::retained::OUTPUT_FORMAT);
    if retain
        && !caller_output
        && (parsed.submission.input.protocol != bitrouter_ai::executions::Protocol::Responses
            || serde_json::from_str::<serde_json::Value>(parsed.submission.input.body.as_json())
                .map_err(|_| invalid())?["stream"]
                != true)
    {
        return Err(invalid());
    }
    if let Some(original) = lookup(service, &owner, &id).await? {
        return duplicate(&id, original, parsed.fingerprint);
    }
    if !wire::accepts_events(&headers) {
        return Err(Rejection(
            StatusCode::NOT_ACCEPTABLE,
            "sse_required",
            "First submission requires text/event-stream.",
        ));
    }
    if parsed
        .accept_before
        .is_some_and(|limit| Utc::now() >= limit)
    {
        return Err(expired());
    }
    let wire::Parsed {
        submission,
        fingerprint,
        accept_before,
    } = parsed;
    let protocol = submission.input.protocol;
    if submission.source_evidence {
        owner.check_evidence(&service.authority)?;
    }
    let mut input = parse_native(&submission, &headers)?;
    let files = match service
        .prepare_files(
            &owner,
            match &mut input {
                crate::gateway::pipeline::types::PipelineInput::Generation(prompt) => prompt,
                _ => return Err(invalid_native()),
            },
            protocol == bitrouter_ai::executions::Protocol::ChatCompletions,
        )
        .await
    {
        Ok(files) => files,
        Err(error) => {
            if let Some(winner) = lookup(service, &owner, &id).await? {
                return duplicate(&id, winner, fingerprint);
            }
            return Err(Rejection(
                error.status,
                error.code,
                "Managed file input could not be prepared.",
            ));
        }
    };
    if input
        .generation_prompt()
        .is_some_and(crate::gateway::pipeline::file_reference::carries_provider_file)
    {
        return Err(provider_side());
    }
    execution_correlation(&mut input, &id)?;
    let caller = (
        protocol,
        input.generation_prompt().ok_or_else(invalid)?.model.clone(),
        input.generation_prompt().and_then(|prompt| {
            prompt
                .params
                .extra
                .get("previous_response_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        }),
    );
    let (inbound, generation) = protocols(protocol);
    let selected = Selection::resolve(&owner, generation, submission.routing.as_ref())?;
    let binding = service.named_submission(&owner, selected.revision, selected.ordered, &id)?;
    let replayed = replayed_reasoning(&input);
    let preparation = async {
        let mut plan = service
            .plan_named(binding, &input, protocol, selected.origins)
            .await?;
        plan.qualify(
            &input,
            submission.protocol_policy,
            protocol,
            material_beta(&headers, protocol),
        )?;
        plan.admit(service)
            .await
            .map_err(crate::tenancy::execution::named::Refusal::from)
    };
    let execution = match preparation.await {
        Ok(execution) => execution,
        Err(error) => {
            if let Some(winner) = lookup(service, &owner, &id).await? {
                return duplicate(&id, winner, fingerprint);
            }
            return Err(error.into());
        }
    };
    drop(ingress);
    let pipeline = execution.pipeline().map_err(|_| unavailable())?;
    let tasks = pipeline.owned_tasks().ok_or_else(unavailable)?.clone();
    let result = claim::execute(
        service,
        owner.clone(),
        id.clone(),
        Action::Admit {
            execution: execution.id().clone(),
            fingerprint,
            accept_before,
            input_protocol: protocol,
            source_evidence: submission.source_evidence,
            instance: service.instance.clone(),
            configuration: execution.configuration_revision().clone(),
            files: files.as_ref().map(|resolved| resolved.manifest.clone()),
        },
    )
    .await;
    let accepted_at = match result {
        Ok(Disposition::Inserted(Claim::Admitted { accepted_at, .. })) => accepted_at,
        result => {
            if let Err(error) = execution.terminal_receipt(Outcome::Cancelled).await {
                tracing::debug!(%error, "unused named execution finalization pending");
            }
            return match result? {
                Disposition::Existing(original) => duplicate(&id, original, fingerprint),
                Disposition::Expired => Err(expired()),
                Disposition::Inserted(_) | Disposition::Observed => Err(unavailable()),
            };
        }
    };
    if files.is_some() {
        execution.uses_managed_files();
    }
    let receipt_owner = execution
        .receipt_owner()
        .map_err(|_| unavailable())?
        .clone();
    if retain {
        let capture = &receipt_owner
            .named_lifecycle
            .as_ref()
            .ok_or_else(unavailable)?
            .retained;
        if caller_output {
            capture.enable_output();
        } else {
            capture.enable();
        }
    }
    let (output, mut receiver) = OutputChannel::new(
        caller,
        submission.source_evidence,
        (
            Duration::from_secs(service.execution_settings.stream_idle_timeout_secs),
            service
                .execution_settings
                .progress_floor_secs
                .map(Duration::from_secs),
        ),
        owner.clone(),
        id.clone(),
        &execution,
        &receipt_owner,
    );
    let output = Arc::new(output);
    execution.set_named_output(output.clone())?;
    let original = id.clone();
    let run_service = service.clone();
    let headers = wire::native_headers(&headers, protocol);
    let finished = tokio_util::sync::CancellationToken::new();
    let finish = finished.clone().drop_guard();
    tasks.spawn_execution(async move {
        let _files = files;
        let _finish = finish;
        // Origins are read when dispatch starts, after the producing turns
        // this input replays have committed their receipts.
        if let Some(digests) = replayed {
            let index =
                reasoning_origins(&run_service, &owner.installation, &owner.tenant, &digests)
                    .await;
            if execution.set_reasoning_provenance(index).is_err() {
                tracing::debug!(execution_id = %execution.id(), "reasoning provenance already loaded");
            }
        }
        if let Err(error) = crate::gateway::http::drive_named_execution(
            &execution, pipeline, headers, inbound, input,
        ).await {
            tracing::debug!(execution_id = %execution.id(), %error, "named execution finished without a delivery permit");
            if let Err(error) = execution.terminal_receipt(Outcome::Failed).await {
                tracing::debug!(%error, "named execution terminal facts await recovery");
            }
        }
        if owner.check(&run_service.authority, Operation::Read).is_ok()
            && let Ok(receipt_owner) = execution.receipt_owner()
            && let Some(terminal) = receipt_owner.committed_terminal()
        {
            let milestones = receipt_owner.named_lifecycle.as_ref();
            let source = projection::source(&terminal);
            let receipt = if source.outcome == Outcome::Unknown {
                match lookup(&run_service, &owner, &original).await {
                    Ok(Some(claim)) => view(&run_service, &owner, &original, claim).await.ok().and_then(|v| v.receipt)
                        .ok_or_else(|| anyhow::anyhow!("committed uncertain receipt unavailable")),
                    _ => Err(anyhow::anyhow!("committed claim unavailable")),
                }
            } else {
                projection::receipt(&original, &terminal, &owner, accepted_at,
                    milestones.and_then(|m| m.first_output_at.get().copied()),
                    milestones.and_then(|m| m.terminal_at.get().copied()))
            };
            match receipt {
                Ok(receipt) => output.receipt(&receipt).await,
                Err(error) => tracing::debug!(%error, "named execution receipt awaits recovery"),
            }
        }

    });
    let stream = async_stream::stream! {
        let failed = receipt_owner.wait_failure();
        tokio::pin!(failed);
        loop {
            tokio::select! {
                biased;
                frame = receiver.recv() => match frame {
                    Some(frame) => {
                        if let Some(bytes) = frame.release() {
                            yield Ok::<_, Infallible>(bytes);
                        }
                    }
                    None => break,
                },
                () = finished.cancelled() => break,
                _ = &mut failed => break,
                () = tokio::time::sleep(Duration::from_secs(15)) => {
                    yield Ok(Bytes::from_static(b": keepalive\n\n"));
                }
            }
        }
        // The last send can race the polling of a completion signal. Close
        // the channel to new frames, then keep frames already accepted by it.
        receiver.close();
        while let Some(frame) = receiver.recv().await {
            if let Some(bytes) = frame.release() {
                yield Ok(bytes);
            }
        }
    };
    let observed = HeaderValue::from_str(&accepted_at.to_rfc3339()).map_err(|_| unavailable())?;
    Ok((
        StatusCode::CREATED,
        [
            (header::LOCATION, location(&id)?),
            (
                header::HeaderName::from_static(bitrouter_ai::executions::ACCEPTED_AT_HEADER),
                observed,
            ),
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

/// These correlation values identify a market attempt, never its authority.
/// Only the closed internal metadata shape is shared between native wires;
/// arbitrary caller metadata keeps the ordinary conversion restrictions.
fn execution_correlation(
    input: &mut crate::gateway::pipeline::types::PipelineInput,
    id: &str,
) -> Result<(), Rejection> {
    let Some(prompt) = input.generation_prompt_mut() else {
        return Ok(());
    };
    let Some(metadata) = prompt
        .params
        .extra
        .get("metadata")
        .and_then(serde_json::Value::as_object)
    else {
        return Ok(());
    };
    if metadata.len() != 2
        || !metadata.contains_key("bitrouter_reservation_id")
        || !metadata.keys().all(|key| {
            ["bitrouter_reservation_id", "bitrouter_execution_id"].contains(&key.as_str())
        })
    {
        return Ok(());
    }
    if metadata
        .get("bitrouter_execution_id")
        .and_then(serde_json::Value::as_str)
        != Some(id)
        || !metadata
            .get("bitrouter_reservation_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.is_empty() && id.len() <= 128)
    {
        return Err(invalid());
    }
    if let Some(metadata) = prompt.params.extra.remove("metadata") {
        prompt
            .params
            .supplemental_extra
            .insert("metadata".into(), metadata);
    }
    Ok(())
}

/// Stop the caller's running execution, then report the state it reached. Work
/// that is not running on this instance, already observed its provider terminal
/// or already settled is left as it is.
async fn cancel(service: &Service, owner: &Arc<Owner>, id: &str) -> Result<Response, Rejection> {
    let claim = lookup(service, owner, id).await?.ok_or_else(missing)?;
    if let Claim::Admitted { execution, .. } = &claim
        && let Some(receipt) = service.pipelines.receipt(execution)
        && receipt.request_caller_cancel()
    {
        // A bounded wait for the committed receipt; on timeout the caller reads
        // the current state and recovers the receipt later by GET.
        if let Err(error) = tokio::time::timeout(MANAGEMENT_TIMEOUT, receipt.settled()).await {
            tracing::debug!(%error, "cancelled execution receipt pending");
        }
    }
    let claim = lookup(service, owner, id).await?.ok_or_else(missing)?;
    Ok(Json(view(service, owner, id, claim).await?).into_response())
}

async fn lookup(service: &Service, owner: &Owner, id: &str) -> Result<Option<Claim>, Rejection> {
    let _permit = service
        .execution_read_permit(tokio::time::Instant::now() + MANAGEMENT_TIMEOUT)
        .await?;
    tokio::time::timeout(MANAGEMENT_TIMEOUT, store::get(&service.db, &owner.key(id)))
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
}

async fn view(
    service: &Service,
    owner: &Arc<Owner>,
    id: &str,
    claim: Claim,
) -> Result<View, Rejection> {
    let (state, receipt, accepted_at, first_output_at, ended_at, fenced_at) = match claim {
        Claim::Fenced { fenced_at } => (
            State::Fenced,
            None,
            None,
            None,
            None,
            Some(fenced_at.to_rfc3339()),
        ),
        Claim::Retired => return Err(retired()),
        Claim::Admitted {
            execution,
            accepted_at,
            mut first_output_at,
            mut terminal_at,
            admitted_instance,
            configuration_revision,
            uncertainty_observed_at,
            possible_attempts,
            input_protocol,
            ..
        } => {
            let old_instance = admitted_instance != service.instance;
            let mut uncertain = uncertainty_observed_at.is_some();
            let mut terminal = read_terminal(service, owner, &execution).await?;
            if terminal.is_none() && old_instance && !uncertain {
                let decision = claim::execute(
                    service,
                    owner.clone(),
                    id.to_owned(),
                    Action::ObserveUncertainty {
                        execution: execution.clone(),
                        current_instance: service.instance.clone(),
                    },
                )
                .await?;
                match decision {
                    Disposition::Observed => uncertain = true,
                    Disposition::Existing(Claim::Admitted {
                        uncertainty_observed_at,
                        ..
                    }) => {
                        uncertain = uncertainty_observed_at.is_some();
                        terminal = read_terminal(service, owner, &execution).await?;
                        if !uncertain && terminal.is_none() {
                            return Err(unavailable());
                        }
                    }
                    _ => return Err(unavailable()),
                }
            }
            if terminal.is_some() && terminal_at.is_none() {
                // The canonical receipt can commit after the initial claim
                // read. Its named lifecycle was written in the same transaction.
                if let Some(Claim::Admitted {
                    first_output_at: observed,
                    terminal_at: ended,
                    uncertainty_observed_at,
                    ..
                }) = lookup(service, owner, id).await?
                {
                    first_output_at = observed;
                    terminal_at = ended;
                    uncertain |= uncertainty_observed_at.is_some();
                }
            }
            let accepted = Some(accepted_at.to_rfc3339());
            let first = first_output_at.map(|time| time.to_rfc3339());
            match terminal {
                None if uncertain => (
                    State::Unknown,
                    Some(Receipt {
                        spec_version: Version::Beta5,
                        execution_id: id.to_owned(),
                        revision: 1,
                        state: bitrouter_ai::executions::Outcome::Unknown,
                        input_protocol,
                        presentation: input_protocol.map(|protocol| bitrouter_ai::executions::conversion::Presentation { protocol, state: bitrouter_ai::executions::conversion::PresentationState::Unknown, error: None }),
                        attempts: possible_attempts,
                        owner: projection::owner(owner),
                        accepted_at: accepted_at.to_rfc3339(),
                        first_output_at: first.clone(),
                        ended_at: None,
                        output: None,
                        failure: None,
                    }),
                    accepted,
                    first,
                    None,
                    None,
                ),
                None => (State::Accepted, None, accepted, first, None, None),
                Some(terminal) => {
                    if terminal.facts().principal != &owner.principal {
                        return Err(unavailable());
                    }
                    let source = projection::source(&terminal);
                    if source.execution_revision != configuration_revision {
                        return Err(unavailable());
                    }
                    // Read the uncertainty marker after the receipt: a prior GET
                    // may have reserved revision one while evidence was pending.
                    if old_instance && !uncertain {
                        uncertain = matches!(
                            lookup(service, owner, id).await?,
                            Some(Claim::Admitted {
                                uncertainty_observed_at: Some(_),
                                ..
                            })
                        );
                    }
                    let mut facts = projection::receipt(
                        id,
                        &terminal,
                        owner,
                        accepted_at,
                        first_output_at,
                        terminal_at,
                    )
                    .map_err(|_| unavailable())?;
                    if facts.state == bitrouter_ai::executions::Outcome::Unknown
                        && facts.attempts.is_empty()
                    {
                        facts.attempts = possible_attempts;
                    }
                    if uncertain {
                        facts.revision = 2;
                    }
                    let state = State::from(facts.state);
                    let ended_at = if state == State::Unknown {
                        None
                    } else {
                        Some(terminal_at.ok_or_else(unavailable)?.to_rfc3339())
                    };
                    (state, Some(facts), accepted, first, ended_at, None)
                }
            }
        }
    };
    owner.check(&service.authority, Operation::Read)?;
    Ok(View {
        spec_version: Version::Beta5,
        owner: projection::owner(owner),
        execution_id: id.into(),
        state,
        receipt,
        accepted_at,
        first_output_at,
        ended_at,
        fenced_at,
    })
}

async fn read_terminal(
    service: &Service,
    owner: &Owner,
    execution: &bitrouter_ai::tenancy::identity::ExecutionId,
) -> Result<Option<crate::tenancy::receipts::store::format::Terminal>, Rejection> {
    let _permit = service
        .execution_read_permit(tokio::time::Instant::now() + MANAGEMENT_TIMEOUT)
        .await?;
    tokio::time::timeout(
        MANAGEMENT_TIMEOUT,
        lookup_terminal(&service.db, &owner.installation, &owner.tenant, execution),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())
}

fn location(id: &str) -> Result<HeaderValue, Rejection> {
    HeaderValue::from_str(&format!("{PATH}/{id}")).map_err(|_| invalid())
}

fn duplicate(id: &str, claim: Claim, hash: Fingerprint) -> Result<Response, Rejection> {
    match claim {
        Claim::Admitted { fingerprint, .. } if fingerprint == hash => {
            Ok((StatusCode::SEE_OTHER, [(header::LOCATION, location(id)?)]).into_response())
        }
        Claim::Admitted { .. } => Err(Rejection(
            StatusCode::CONFLICT,
            "id_conflict",
            "The execution ID identifies different input.",
        )),
        Claim::Fenced { .. } => Err(Rejection(
            StatusCode::CONFLICT,
            "execution_fenced",
            "First admission was fenced.",
        )),
        Claim::Retired => Err(retired()),
    }
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

/// Only tools the caller executes are forwarded: function tools, Responses
/// `custom`, `local_shell`, `apply_patch`, `computer` and
/// `computer_use_preview`, a Responses `shell` whose `environment` is
/// `local`, a Responses `namespace` whose nested tools all qualify, and
/// dated Messages `bash_*`, `text_editor_*`, `computer_*`,
/// `computer_toolset_*`, `memory_*` and `browser_toolset_*` tools. Any other
/// provider-defined tool (web search, code execution, a hosted shell
/// container, file search, image generation, MCP, tool search and the like)
/// runs and bills inside the upstream account, outside what the receipt
/// records, and can resolve another tenant's provider objects.
fn client_tool(tool: &bitrouter_ai::types::Tool) -> bool {
    match tool {
        bitrouter_ai::types::Tool::Function { .. } => true,
        bitrouter_ai::types::Tool::ProviderDefined { id, args, .. } => {
            if let Some(kind) = id.strip_prefix("openai.") {
                openai_client_tool(kind, args)
            } else if let Some(kind) = id.strip_prefix("anthropic.") {
                // A version is an eight-digit date, so a future server tool
                // that merely shares a prefix is not admitted.
                [
                    "bash_",
                    "text_editor_",
                    "computer_",
                    "computer_toolset_",
                    "memory_",
                    "browser_toolset_",
                ]
                .iter()
                .filter_map(|prefix| kind.strip_prefix(prefix))
                .any(|date| date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit()))
            } else {
                false
            }
        }
    }
}

/// A Responses tool of `kind` whose configuration members are `args`. A
/// `namespace` groups nested tool declarations, which must each qualify, so a
/// hosted tool cannot hide inside one.
fn openai_client_tool(kind: &str, args: &serde_json::Value) -> bool {
    match kind {
        "video_read" => args.get("execution").and_then(serde_json::Value::as_str) == Some("client"),
        "function"
        | "custom"
        | "local_shell"
        | "apply_patch"
        | "computer"
        | "computer_use_preview" => true,
        // OpenAI does not document where an `environment`-less shell runs,
        // so only an explicit local environment is forwarded.
        "shell" => {
            args.pointer("/environment/type")
                .and_then(serde_json::Value::as_str)
                == Some("local")
        }
        "namespace" => match args.get("tools") {
            None => true,
            Some(tools) => tools.as_array().is_some_and(|tools| {
                tools.iter().all(|tool| {
                    // As at the top level, a typeless named entry is a function.
                    match tool.get("type") {
                        None => tool.get("name").is_some(),
                        Some(kind) => kind.as_str().is_some_and(|kind| {
                            kind != "video_read" && openai_client_tool(kind, tool)
                        }),
                    }
                })
            }),
        },
        _ => false,
    }
}

/// Digests of the encrypted content of every replayed Responses reasoning
/// item, or `None` when the input replays none.
fn replayed_reasoning(
    input: &crate::gateway::pipeline::types::PipelineInput,
) -> Option<HashSet<provenance::Digest>> {
    use bitrouter_ai::types::{Content, NativeReasoning};
    let crate::gateway::pipeline::types::PipelineInput::Generation(prompt) = input else {
        return None;
    };
    let mut replayed = false;
    let digests = prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            Content::Reasoning {
                native: Some(NativeReasoning::Responses(item)),
                ..
            } => {
                replayed = true;
                bitrouter_ai::conversion::admission::encrypted_content(item)
            }
            _ => None,
        })
        .map(provenance::digest)
        .collect();
    replayed.then_some(digests)
}

impl TenantExecution {
    /// Limit replayed Responses reasoning to the credential and model that
    /// produced it for this tenant, and record who produces this execution's.
    /// Call it before dispatch.
    pub(crate) async fn track_reasoning(
        &self,
        service: &Service,
        input: &crate::gateway::pipeline::types::PipelineInput,
    ) {
        if let Ok(receipt) = self.receipt_owner() {
            receipt.record_reasoning();
        }
        let Some(digests) = replayed_reasoning(input) else {
            return;
        };
        let index =
            reasoning_origins(service, self.installation_id(), self.tenant(), &digests).await;
        if self.set_reasoning_provenance(index).is_err() {
            tracing::debug!(execution_id = %self.id(), "reasoning provenance already loaded");
        }
    }
}

/// Wait for this tenant's running producers of the replayed items, then read
/// their recorded origins. A storage miss only drops reasoning items; it never
/// refuses the submission.
async fn reasoning_origins(
    service: &Service,
    installation: &InstallationId,
    tenant: &TenantId,
    digests: &HashSet<provenance::Digest>,
) -> provenance::Index {
    provenance::settle(
        &service.reasoning_in_flight,
        installation,
        tenant,
        digests,
        provenance::SETTLE_WAIT,
    )
    .await;
    let read = async {
        let _permit = service
            .execution_read_permit(tokio::time::Instant::now() + MANAGEMENT_TIMEOUT)
            .await
            .map_err(|_| anyhow::anyhow!("no read permit"))?;
        tokio::time::timeout(
            MANAGEMENT_TIMEOUT,
            provenance::lookup(&service.db, installation, tenant, digests, Utc::now()),
        )
        .await?
        .map_err(anyhow::Error::from)
    };
    read.await.unwrap_or_else(|error| {
        tracing::warn!(%error, "reasoning provenance unavailable; replayed reasoning is dropped");
        provenance::Index::default()
    })
}

/// An ID without inline text or encrypted content would load stored reasoning
/// from the shared upstream account.
fn stored_reasoning(
    protocol: bitrouter_ai::executions::Protocol,
    body: &serde_json::Value,
) -> bool {
    protocol == bitrouter_ai::executions::Protocol::Responses
        && body
            .get("input")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("type").and_then(serde_json::Value::as_str) == Some("reasoning")
                        && item.get("id").is_some_and(|id| !id.is_null())
                        && !bitrouter_ai::conversion::protocol::responses::has_inline_reasoning(
                            item,
                        )
                        && bitrouter_ai::conversion::admission::encrypted_content(item).is_none()
                })
            })
}

/// Every top-level member must be a documented member of the native API that
/// starts no provider-side work. Unknown members would be forwarded verbatim
/// to a same-protocol provider, where extensions such as `plugins` or
/// `enable_search` run and bill outside the receipt. `service_tier`, stored
/// prompts (`prompt`), containers and MCP connectors are left out on purpose.
fn members_forwarded(
    protocol: bitrouter_ai::executions::Protocol,
    body: &serde_json::Value,
) -> bool {
    use bitrouter_ai::executions::Protocol;
    let allowed: &[&str] = match protocol {
        Protocol::ChatCompletions => &[
            "model",
            "messages",
            "tools",
            "tool_choice",
            "functions",
            "function_call",
            "temperature",
            "top_p",
            "max_tokens",
            "max_completion_tokens",
            "reasoning_effort",
            "response_format",
            "seed",
            "stop",
            "presence_penalty",
            "frequency_penalty",
            "n",
            "logprobs",
            "top_logprobs",
            "logit_bias",
            "stream",
            "stream_options",
            "store",
            "parallel_tool_calls",
            "user",
            "metadata",
            "modalities",
            "audio",
            "prediction",
            "verbosity",
            "safety_identifier",
            "prompt_cache_key",
            "prompt_cache_retention",
        ],
        Protocol::Responses => &[
            "model",
            "input",
            "previous_response_id",
            "instructions",
            "tools",
            "tool_choice",
            "temperature",
            "top_p",
            "max_output_tokens",
            "max_tool_calls",
            "reasoning",
            "text",
            "top_logprobs",
            "include",
            "truncation",
            "stream",
            "stream_options",
            "store",
            "background",
            "parallel_tool_calls",
            "user",
            "metadata",
            "client_metadata",
            "safety_identifier",
            "prompt_cache_key",
            "prompt_cache_retention",
        ],
        Protocol::Messages => &[
            "model",
            "system",
            "messages",
            "tools",
            "tool_choice",
            "max_tokens",
            "temperature",
            "top_p",
            "top_k",
            "stop_sequences",
            "thinking",
            "context_management",
            "output_config",
            "output_format",
            "cache_control",
            "stream",
            "metadata",
        ],
    };
    body.as_object().is_some_and(|members| {
        members
            .keys()
            .all(|member| allowed.contains(&member.as_str()))
    })
}
