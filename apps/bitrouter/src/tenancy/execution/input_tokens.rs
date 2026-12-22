//! Authenticated native counts without execution IDs, receipts or model attempts.

use axum::{
    extract::Request,
    http::{Method, header},
    response::{IntoResponse, Response},
};
use bitrouter_ai::{executions::deployment::Deployment, tenancy::ordered::GenerationProtocol};
use std::{future::Future, task::Poll};

use super::*;
use crate::gateway::{
    error::BitrouterError,
    input_tokens::{CountInput, CountReply, MAX_BODY, Protocol},
};

pub(in crate::tenancy) async fn dispatch(
    service: &Service,
    request: Request,
    protocol: Protocol,
) -> Response {
    if request.method() != Method::POST {
        return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(service.execution_settings.submission_timeout_secs);
    let result = tokio::time::timeout_at(deadline, serve(service, request, protocol)).await;
    match result {
        Ok(Ok(count)) => count.into_response(),
        Ok(Err(response)) => response,
        Err(_) => BitrouterError::UpstreamTimeout.into_response(),
    }
}

async fn serve(
    service: &Service,
    request: Request,
    protocol: Protocol,
) -> Result<CountReply, Response> {
    let (parts, body) = request.into_parts();
    if super::super::http::retired_execution_headers(&parts.headers)
        || one_header(&parts.headers, "origin").is_err()
        || one_header(&parts.headers, "host").is_err()
        || !crate::remote_control::origin_matches_host(&parts.headers)
        || parts.headers.contains_key(header::CONTENT_ENCODING)
        || parts.headers.contains_key("bitrouter-beta")
        || !parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
            })
    {
        return Err(BitrouterError::bad_request("invalid count request headers").into_response());
    }
    let token = count_token(&parts.headers, protocol).map_err(IntoResponse::into_response)?;
    // Authenticate before polling a potentially large body. The route and
    // credential grants are checked again once its explicit target is known.
    service
        .authenticate_token(token, true, true)
        .await
        .map_err(IntoResponse::into_response)?;
    let bound =
        match one_header(&parts.headers, "content-length").map_err(IntoResponse::into_response)? {
            Some(value) => value.parse::<usize>().map_err(|_| {
                BitrouterError::bad_request("invalid content length").into_response()
            })?,
            None => MAX_BODY,
        };
    if bound > MAX_BODY {
        return Err(axum::http::StatusCode::PAYLOAD_TOO_LARGE.into_response());
    }
    let _ingress = service
        .admission
        .ingress(bound)
        .map_err(|code| Failure::from(code).into_response())?;
    let bytes = axum::body::to_bytes(body, bound)
        .await
        .map_err(|_| axum::http::StatusCode::PAYLOAD_TOO_LARGE.into_response())?;
    let value = serde_json::from_slice(&bytes)
        .map_err(|_| BitrouterError::bad_request("invalid count JSON").into_response())?;
    let (count, _) =
        CountInput::parse(protocol, value, &parts.headers).map_err(IntoResponse::into_response)?;
    service.count_native_input(&parts.headers, &count).await
}

fn count_token(headers: &HeaderMap, protocol: Protocol) -> Result<&str, Failure> {
    if protocol == Protocol::Messages
        && let Some(key) = one_header(headers, "x-api-key")?
    {
        if headers.contains_key(header::AUTHORIZATION) || key.is_empty() || key.trim() != key {
            return Err(ErrorCode::InvalidRequest.into());
        }
        Ok(key)
    } else {
        super::super::http::bearer(headers)
    }
}

impl Service {
    async fn count_native_input(
        &self,
        headers: &HeaderMap,
        count: &CountInput,
    ) -> Result<CountReply, Response> {
        let deployment = if count.model.starts_with("deploy1_") {
            Some(Deployment::decode(&count.model).map_err(|_| {
                BitrouterError::bad_request("invalid count deployment").into_response()
            })?)
        } else {
            None
        };
        let (mut submission, model) = if let Some(deployment) = &deployment {
            if deployment.protocol
                != match count.protocol {
                    Protocol::Responses => GenerationProtocol::Responses,
                    Protocol::Messages => GenerationProtocol::Messages,
                }
            {
                return Err(BitrouterError::bad_request(
                    "count requires a deployment with the same native protocol",
                )
                .into_response());
            }
            let state = self.current().map_err(IntoResponse::into_response)?;
            let binding = DispatchIdentity {
                installation_id: deployment.installation.clone(),
                instance_id: self.instance.clone(),
                capability_revision: self
                    .capability_revision(&state)
                    .map_err(|code| Failure::from(code).into_response())?,
                execution_revision: deployment.configuration.clone(),
                correlation_id: uuid::Uuid::new_v4()
                    .to_string()
                    .try_into()
                    .map_err(|_| Failure::from(ErrorCode::InvalidRequest).into_response())?,
                selection: None,
            };
            let mut submission = self
                .submission_for_binding(
                    count_token(headers, count.protocol).map_err(IntoResponse::into_response)?,
                    Some(binding),
                    super::super::authority::live::DependencyIntent::Fresh,
                )
                .await
                .map_err(IntoResponse::into_response)?;
            if submission.tenant != deployment.tenant {
                return Err(Failure::from(ErrorCode::Forbidden).into_response());
            }
            submission.purpose = SubmissionPurpose::InputCount;
            submission.binding.selection = Some(OrderedCandidateSelection {
                schema_version: 1,
                admission_mode: deployment.admission,
                route: deployment.route.clone(),
                candidate_indices: vec![deployment.ordinal],
                generation_defaults_digest: None,
            });
            (submission, deployment.route.resource_id.as_str())
        } else {
            (
                self.native_submission(headers, count.protocol == Protocol::Messages)
                    .await
                    .map_err(IntoResponse::into_response)?,
                count.model.as_str(),
            )
        };
        submission.purpose = SubmissionPurpose::InputCount;
        if deployment.is_none()
            && let Some(catalog) = self.file_catalog(&submission)
        {
            // Read two memberships so a larger root cannot be silently
            // truncated into one supposedly explicit target.
            let selection = self
                .with_dispatch_authority(&submission, |state| {
                    let effective =
                        state.effective(&submission.caller, &submission.tenant, Utc::now())?;
                    catalog.native_selection(model, &count.protocol.api(), 2, |reference| {
                        permits_resource(&effective, reference)
                    })
                })
                .map_err(|code| Failure::from(code).into_response())?;
            if selection.candidate_indices.len() != 1 {
                return Err(BitrouterError::bad_request(
                    "count requires exactly one explicit target",
                )
                .into_response());
            }
            submission.binding.selection = Some(selection);
        }
        let revision = self
            .retained_execution(&submission)
            .await
            .map_err(IntoResponse::into_response)?;
        let route = match &submission.binding.selection {
            Some(selection) => revision.select_ordered(
                &selection.route,
                &count.protocol.api(),
                &selection.candidate_indices,
                selection.admission_mode,
            ),
            None => revision.select(model, &count.protocol.api()),
        }
        .map_err(|code| Failure::from(code).into_response())?;
        let mut target = route.input_count_target().map_err(|_| {
            BitrouterError::bad_request(
                "count requires exactly one fixed target without input overrides",
            )
            .into_response()
        })?;
        self.prepare_submission(&submission, route.dependencies(), submission.preparation)
            .await
            .map_err(IntoResponse::into_response)?;
        self.with_dispatch_view(&submission, |view| {
            authorize_route(view.facts(), &submission, route.dependencies())?;
            if view.oauth(&route.match_candidate(&target)?)?.is_some() {
                return Err(ErrorCode::CapabilityMismatch);
            }
            Ok(())
        })
        .map_err(|code| Failure::from(code).into_response())?;
        let credential = self
            .retained_credential(
                &submission,
                &route
                    .match_candidate(&target)
                    .map_err(|code| Failure::from(code).into_response())?,
                &target.api_base,
            )
            .await
            .map_err(IntoResponse::into_response)?;
        let Credential::ApiKey { value } = credential else {
            return Err(Failure::from(ErrorCode::CapabilityMismatch).into_response());
        };
        target.api_key = value;
        let prepared = self
            .executor
            .prepare_input_count(&target, count, headers)
            .await
            .map_err(IntoResponse::into_response)?;
        let mut send =
            Box::pin(async { prepared.send().await.map_err(IntoResponse::into_response) });
        futures::future::poll_fn(|cx| {
            self.with_dispatch_authority(&submission, |state| {
                authorize_route(state, &submission, route.dependencies())?;
                Ok(send.as_mut().poll(cx))
            })
            .unwrap_or_else(|code| Poll::Ready(Err(Failure::from(code).into_response())))
        })
        .await
    }
}
