use super::{TenancyClient, TenancyOptions};
use crate::{
    error::{Error, Result},
    gateway::TransportOptions,
};
use bitrouter_ai::tenancy::{
    authority::CredentialIssued,
    identity::{OperationId, PrincipalId, RevisionId, TenantId},
    operation::{OperationResult, OperationStatus},
};
use reqwest::header;

pub(super) fn build(
    endpoint: &str,
    credential: &str,
    options: TenancyOptions,
) -> Result<TenancyClient> {
    let mut endpoint = crate::control::control_origin(endpoint)?;
    match endpoint.path().trim_end_matches('/') {
        "" | "/control/v1" => endpoint.set_path("/control/v1/"),
        _ => {
            return Err(Error::Options(
                "tenancy endpoint path must be empty or /control/v1",
            ));
        }
    }
    // Bearer credentials use RFC 6750's b64token alphabet, without whitespace.
    // https://www.rfc-editor.org/rfc/rfc6750#section-2.1
    let bare = credential.trim_end_matches('=');
    if !(1..=4096).contains(&credential.len())
        || bare.is_empty()
        || !bare
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
    {
        return Err(Error::Options(
            "tenancy credential must be 1..4096 Bearer-compatible bytes",
        ));
    }
    let max_timeout = std::time::Duration::from_secs(300);
    if options.connect_timeout.is_zero()
        || options.request_timeout.is_zero()
        || options.connect_timeout > max_timeout
        || options.request_timeout > max_timeout
        || !(1..=16 * 1024 * 1024).contains(&options.max_response_bytes)
    {
        return Err(Error::Options(
            "tenancy deadlines and response limit must be positive and bounded",
        ));
    }
    let mut headers = header::HeaderMap::new();
    let mut token = header::HeaderValue::from_str(&format!("Bearer {credential}"))
        .map_err(|_| Error::Options("invalid tenancy credential"))?;
    token.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, token);
    headers.insert(
        header::ACCEPT,
        header::HeaderValue::from_static("application/json"),
    );
    let policy = TransportOptions {
        http_version: options.http_version,
        system_proxy: options.system_proxy,
        connect_timeout: options.connect_timeout,
        read_timeout: Some(options.request_timeout),
        request_timeout: Some(options.request_timeout),
        max_response_bytes: options.max_response_bytes,
        ..TransportOptions::default()
    };
    let http = crate::transport::build_operator_http(headers, &policy)?;
    Ok(TenancyClient {
        endpoint,
        http,
        options,
    })
}

impl TenancyClient {
    pub(super) fn url(&self, path: &str) -> Result<url::Url> {
        self.endpoint
            .join(path)
            .map_err(|_| Error::Request("invalid tenancy path"))
    }
}

pub(crate) fn unknown(operation: &OperationId, source: Error) -> Error {
    Error::TenancyUnknown {
        operation_id: operation.clone(),
        source: Box::new(source),
    }
}

pub(crate) fn response_matches(matches: bool) -> Result<()> {
    if matches {
        Ok(())
    } else {
        Err(Error::Response(
            "tenancy response identity differs from request",
        ))
    }
}

pub(crate) fn operation_result(
    result: OperationResult,
    operation: &OperationId,
    resource: Option<&str>,
    revision: Option<&RevisionId>,
) -> Result<OperationResult> {
    response_matches(result.operation_id == *operation)
        .map_err(|error| unknown(operation, error))?;
    if result.status == OperationStatus::Applied {
        response_matches(
            resource.is_none_or(|expected| {
                result
                    .resource_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == expected)
            }) && revision
                .is_none_or(|expected| result.resource_revision.as_ref() == Some(expected)),
        )
        .map_err(|error| unknown(operation, error))?;
    }
    Ok(result)
}

pub(crate) fn issued(
    result: CredentialIssued,
    tenant: &TenantId,
    principal: &PrincipalId,
    operation: &OperationId,
) -> Result<CredentialIssued> {
    response_matches(
        result.tenant_id == *tenant
            && result.principal_id == *principal
            && result.operation_id == *operation,
    )
    .map_err(|error| unknown(operation, error))?;
    Ok(result)
}
