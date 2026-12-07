//! Authenticated control HTTP client with explicit service options.
//!
//! This client never discovers local profiles, credentials, configuration or a
//! daemon. Capability discovery does not replace the server's authorization.

mod credentials;
mod managed_resources;
mod management;

use crate::error::{Error, Result, ServiceFailure};
use bitrouter_ai::control::action::Action;
use bitrouter_ai::control::administration::PolicyInput;
use bitrouter_ai::control::models::ModelsReport;
use bitrouter_ai::control::reload::{OperationReport, ReloadInput};
use bitrouter_ai::control::requests::RequestsReport;
use bitrouter_ai::control::route::{RouteInput, RouteReport};
use bitrouter_ai::control::status::StatusReport;
use bitrouter_ai::control::{
    CONTROL_SPEC_VERSION, CapabilitiesReport, MIN_TOKEN_BYTES, StateReport,
};
use bitrouter_ai::tenancy::identity::{OwnerId, TenantId};
use serde::de::DeserializeOwned;
use std::time::Duration;
use url::{Host, Url};

/// Owner namespace of a managed resource.
#[derive(Debug, Clone, Copy)]
pub enum ResourceOwner<'a> {
    /// A tenant owns this resource.
    Tenant(&'a TenantId),
    /// This resource belongs to an installation-managed pool.
    Pool(&'a OwnerId),
}

/// Named resource collection on the Control API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceCollection {
    /// Write-only upstream credentials and their nonsecret status.
    UpstreamCredentials,
    /// Routes and profiled routes.
    Routes,
    /// Named policy documents.
    Policies,
    /// Installation-managed operational admission profiles.
    AdmissionProfiles,
}

/// Explicit transport policy for the administration listener.
#[derive(Debug, Clone)]
pub struct ControlOptions {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_response_bytes: usize,
    /// Permit system proxy discovery only when the caller explicitly selects it.
    pub system_proxy: bool,
}

impl Default for ControlOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            request_timeout: Duration::from_secs(15),
            max_response_bytes: 8 * 1024 * 1024,
            system_proxy: false,
        }
    }
}

/// Typed inspection and guarded administration of one service endpoint.
///
/// Successful capabilities are cached for thirty seconds. Boot changes and
/// authorization/availability errors invalidate the cache. No request is retried
/// or redirected, including a reload whose response is lost after dispatch.
pub struct ControlClient {
    endpoint: Url,
    token: String,
    http: reqwest::Client,
    max_response_bytes: usize,
    capabilities: tokio::sync::Mutex<Option<(std::time::Instant, CapabilitiesReport)>>,
}

#[derive(serde::Deserialize)]
struct CapabilityProtocol {
    spec_version: String,
}

impl ControlClient {
    pub fn new(endpoint: &str, token: &str) -> Result<Self> {
        Self::with_options(endpoint, token, ControlOptions::default())
    }

    pub fn with_options(endpoint: &str, token: &str, options: ControlOptions) -> Result<Self> {
        let endpoint = parsed_endpoint(endpoint)?;
        if token.len() < MIN_TOKEN_BYTES {
            return Err(Error::Options(
                "control bearer token must contain at least 32 bytes",
            ));
        }
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Error::Options("control bearer token is not a valid HTTP header value"))?;
        if options.connect_timeout.is_zero()
            || options.request_timeout.is_zero()
            || options.max_response_bytes == 0
        {
            return Err(Error::Options(
                "control timeouts and response limit must be positive",
            ));
        }
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(options.connect_timeout)
            .timeout(options.request_timeout);
        if !options.system_proxy {
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(Error::transport)?;
        Ok(Self {
            endpoint,
            token: token.into(),
            http,
            max_response_bytes: options.max_response_bytes,
            capabilities: tokio::sync::Mutex::new(None),
        })
    }

    pub async fn capabilities(&self) -> Result<CapabilitiesReport> {
        {
            let cache = self.capabilities.lock().await;
            if let Some((fetched, report)) = cache.as_ref()
                && fetched.elapsed() < std::time::Duration::from_secs(30)
            {
                return Ok(report.clone());
            }
        }
        let raw = self
            .get::<Box<serde_json::value::RawValue>>("capabilities", None)
            .await?;
        let header: CapabilityProtocol = serde_json::from_str(raw.get())
            .map_err(|_| Error::Response("invalid remote control protocol envelope"))?;
        if !bitrouter_ai::revision::accepts(CONTROL_SPEC_VERSION, &header.spec_version) {
            return Err(Error::ControlProtocolVersion {
                server: header.spec_version,
                client: CONTROL_SPEC_VERSION,
            });
        }
        let report: CapabilitiesReport = serde_json::from_str(raw.get())
            .map_err(|_| Error::Response("invalid remote control capabilities"))?;
        *self.capabilities.lock().await = Some((std::time::Instant::now(), report.clone()));
        Ok(report)
    }

    async fn require_resource(&self, resource: &'static str) -> Result<()> {
        let capabilities = self.capabilities().await?;
        let scope = match resource {
            "state" => bitrouter_ai::control::ControlScope::Read,
            "operation" => bitrouter_ai::control::ControlScope::Reload,
            _ => return Err(Error::ControlResourceUnavailable { resource }),
        };
        if !capabilities.resources.get(resource).is_some_and(|row| {
            row.version == 1
                && row.required_scope == scope
                && capabilities.scopes.contains(&scope)
                && (scope != bitrouter_ai::control::ControlScope::Reload
                    || capabilities
                        .scopes
                        .contains(&bitrouter_ai::control::ControlScope::Read))
        }) {
            return Err(Error::ControlResourceUnavailable { resource });
        }
        Ok(())
    }

    pub async fn state_report(&self) -> Result<StateReport> {
        self.require_resource("state").await?;
        self.get("diagnostics/configuration", None).await
    }

    pub async fn state(&self) -> Result<bitrouter_ai::control::reload::ReloadState> {
        Ok(self.state_report().await?.reload)
    }

    pub async fn submit_reload(&self, input: &ReloadInput) -> Result<OperationReport> {
        self.require_action(Action::Reload).await?;
        self.require_resource("state").await?;
        let url = self.action_url(Action::Reload.path())?;
        self.send(self.http.post(url).bearer_auth(&self.token).json(input))
            .await
    }

    pub async fn operation(&self, request_id: &str, instance: &str) -> Result<OperationReport> {
        self.require_resource("operation").await?;
        let request_id = uuid::Uuid::parse_str(request_id)
            .map_err(|_| Error::Request("invalid request UUID"))?;
        uuid::Uuid::parse_str(instance).map_err(|_| Error::Request("invalid instance UUID"))?;
        self.get(
            &format!("operations/{request_id}"),
            Some(&[("instance", instance)]),
        )
        .await
    }

    /// Submit once. A disconnected POST is never retried; identifiers survive in
    /// the error so an operator can recover the daemon-owned operation.
    pub async fn reload(&self) -> Result<OperationReport> {
        self.require_action(Action::Reload).await?;
        let state = self.state().await?;
        let input = ReloadInput {
            request_id: uuid::Uuid::new_v4().to_string(),
            expected_server_instance_id: state.server_instance_id,
            expected_generation: state.generation,
        };
        let recovery = |source| Error::ReloadUnknown {
            input: input.clone(),
            source: Box::new(source),
        };
        let mut report = self.submit_reload(&input).await.map_err(recovery)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while report.is_running() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            match tokio::time::timeout_at(
                deadline,
                self.operation(&input.request_id, &input.expected_server_instance_id),
            )
            .await
            {
                Ok(result) => report = result.map_err(recovery)?,
                Err(_) => break,
            }
        }
        Ok(report)
    }

    pub async fn providers(
        &self,
    ) -> Result<bitrouter_ai::control::administration::ProvidersReport> {
        self.require_action(Action::Providers).await?;
        self.get(Action::Providers.path(), None).await
    }

    pub async fn agents(&self) -> Result<bitrouter_ai::control::administration::AgentsReport> {
        self.require_action(Action::Agents).await?;
        self.get(Action::Agents.path(), None).await
    }

    pub async fn observe(&self) -> Result<bitrouter_ai::control::administration::ObserveReport> {
        self.require_action(Action::Observe).await?;
        self.get(Action::Observe.path(), None).await
    }

    pub async fn policy(
        &self,
        input: &PolicyInput,
    ) -> Result<bitrouter_ai::control::administration::PolicyReport> {
        input.validate().map_err(|_| {
            Error::Request("identifier must contain 1–256 bytes and no control characters")
        })?;
        let action = if input.name.is_some() {
            Action::PolicyShow
        } else {
            Action::PolicyStatus
        };
        self.require_action(action).await?;
        let mut query = vec![(
            "view",
            match input.view {
                bitrouter_ai::control::administration::PolicyView::Active => "active",
                bitrouter_ai::control::administration::PolicyView::Disk => "disk",
            },
        )];
        if let Some(name) = &input.name {
            query.push(("name", name.as_str()));
        }
        self.get(action.path(), Some(&query)).await
    }

    pub async fn status(&self) -> Result<StatusReport> {
        self.require_action(Action::Status).await?;
        self.get(Action::Status.path(), None).await
    }

    pub async fn models(&self, provider: Option<&str>) -> Result<ModelsReport> {
        self.require_action(Action::Models).await?;
        let query = provider.map(|provider| vec![("provider", provider)]);
        self.get(Action::Models.path(), query.as_deref()).await
    }

    pub async fn route(&self, input: &RouteInput) -> Result<RouteReport> {
        self.require_action(Action::Route).await?;
        let url = self.action_url(Action::Route.path())?;
        let request = self.http.post(url).bearer_auth(&self.token).json(input);
        self.send(request).await
    }

    pub async fn requests(&self, limit: Option<u64>) -> Result<RequestsReport> {
        self.requests_filtered(
            &bitrouter_ai::control::requests::RequestFilters::with_limit(
                limit.unwrap_or(bitrouter_ai::control::requests::MAX_REQUEST_ROWS),
            ),
        )
        .await
    }

    pub async fn requests_filtered(
        &self,
        filters: &bitrouter_ai::control::requests::RequestFilters,
    ) -> Result<RequestsReport> {
        self.require_action(Action::Requests).await?;
        let url = self.action_url(Action::Requests.path())?;
        self.send(self.http.get(url).bearer_auth(&self.token).query(filters))
            .await
    }

    pub async fn can_action(&self, action: Action) -> Result<bool> {
        let capabilities = self.capabilities().await?;
        Ok(capabilities
            .action_descriptors
            .get(action.id())
            .is_some_and(|descriptor| {
                descriptor.version == action.version()
                    && descriptor.path == action.path()
                    && descriptor.method == action.method()
                    && descriptor.required_scope == action.required_scope()
                    && capabilities.scopes.contains(&action.required_scope())
                    && (action != Action::Reload
                        || capabilities
                            .scopes
                            .contains(&bitrouter_ai::control::ControlScope::Read))
            }))
    }

    async fn require_action(&self, action: Action) -> Result<()> {
        if !self.can_action(action).await? {
            *self.capabilities.lock().await = None;
            return Err(Error::ControlActionUnavailable { action });
        }
        Ok(())
    }

    async fn get<T>(&self, path: &str, query: Option<&[(&str, &str)]>) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let url = self.action_url(path)?;
        let mut request = self.http.get(url).bearer_auth(&self.token);
        if let Some(query) = query {
            request = request.query(query);
        }
        self.send(request).await
    }

    async fn send<T: DeserializeOwned>(&self, request: reqwest::RequestBuilder) -> Result<T> {
        let response = request.send().await.map_err(Error::transport)?;
        let status = response.status();
        {
            let mut cache = self.capabilities.lock().await;
            let changed = response
                .headers()
                .get("x-bitrouter-control-instance")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|instance| {
                    cache
                        .as_ref()
                        .and_then(|(_, report)| report.server_instance_id.as_deref())
                        .is_some_and(|cached| cached != instance)
                });
            if changed || matches!(status.as_u16(), 401 | 403 | 404) {
                *cache = None;
            }
        }
        if !status.is_success() {
            let headers = response.headers().clone();
            let (body, body_error) =
                match crate::transport::body(response, self.max_response_bytes).await {
                    Ok(bytes) => match serde_json::from_slice(&bytes) {
                        Ok(body) => (Some(body), None),
                        Err(_) => (
                            None,
                            Some(Error::Response("invalid control error envelope")),
                        ),
                    },
                    Err(error) => (None, Some(error)),
                };
            return Err(Error::Control(Box::new(ServiceFailure {
                status: status.as_u16(),
                headers,
                body,
                body_error,
            })));
        }
        let bytes = crate::transport::body(response, self.max_response_bytes).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| Error::Response("invalid remote control response"))
    }

    fn action_url(&self, path: &str) -> Result<Url> {
        self.endpoint
            .join(path)
            .map_err(|_| Error::Request("invalid control action path"))
    }
}

/// Normalize an origin or `/v1beta/control` endpoint using the client's transport rules.
/// Previously saved `/control/v1` host endpoints are normalized to the beta
/// prefix. Local profile selection remains the application's responsibility.
pub fn normalize_endpoint(endpoint: &str) -> Result<String> {
    parsed_endpoint(endpoint).map(|url| url.to_string())
}

fn parsed_endpoint(endpoint: &str) -> Result<Url> {
    let mut url = control_origin(endpoint)?;
    match url.path().trim_end_matches('/') {
        "" | "/v1beta/control" | "/control/v1" => url.set_path("/v1beta/control/"),
        _ => {
            return Err(Error::Options(
                "remote control endpoint path must be empty or /v1beta/control",
            ));
        }
    }
    Ok(url)
}

pub(crate) fn control_origin(endpoint: &str) -> Result<Url> {
    let url = Url::parse(endpoint).map_err(|_| Error::Options("invalid control endpoint URL"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Options(
            "remote control endpoint must not contain user information",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Error::Options(
            "remote control endpoint must not contain a query or fragment",
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" if url_host_is_loopback(&url) => {}
        "http" => {
            return Err(Error::Options(
                "plain HTTP remote control is allowed only on loopback; use HTTPS or an SSH tunnel",
            ));
        }
        _ => return Err(Error::Options("unsupported remote control URL scheme")),
    }
    Ok(url)
}

fn url_host_is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}
