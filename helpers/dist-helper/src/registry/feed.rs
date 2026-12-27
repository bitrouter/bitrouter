//! Credential-isolated, bounded GET feeds. No endpoint or credential discovery.

use registry_json as serde_json;
use std::collections::BTreeSet;
use std::time::Duration;

use http::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Url};
use serde_json::Value;

use super::mapping::{Observation, normalize, read};
use bitrouter_registry::document::{MAX_DOCUMENT_BYTES, RegistryError, integer, parse_json};

/// A client with mandatory redirect, connection, and request bounds.
pub struct Transport(Client);

/// Exact response bytes and their admitted JSON, for reproducible identity audits.
pub struct Fetched {
    /// Parsed response, with exact numbers and unknown metadata retained.
    pub value: Value,
    /// Original decoded UTF-8 body used for the response digest/audit artifact.
    pub bytes: Vec<u8>,
}

/// Validate a declaration without accessing credentials or the network.
///
/// # Errors
/// Unknown semantics and malformed request/pagination settings are rejected.
pub fn validate(feed: &Value) -> Result<(), RegistryError> {
    if feed["kind"] == "manual" {
        return crate::registry::reconcile::validate_state(feed);
    }
    crate::registry::mapping::validate(feed)?;
    crate::registry::reconcile::validate_state(feed)?;
    Request::parse(feed)?;
    headers(&feed["request"], |_| Some("validation-placeholder".into())).map(|_| ())
}

impl Transport {
    /// Construct an isolated transport, optionally trusting private TLS roots.
    /// Callers cannot inject origin credentials, cookies, or redirect behavior.
    ///
    /// # Errors
    /// A TLS/client initialization failure is a normal error.
    pub fn new(
        roots: impl IntoIterator<Item = reqwest::Certificate>,
    ) -> Result<Self, RegistryError> {
        let mut builder = Client::builder();
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
        let client = builder
            .https_only(true)
            // Every feed consumes JSON; negotiate that representation explicitly.
            // https://www.rfc-editor.org/rfc/rfc9110.html#name-accept
            .default_headers(HeaderMap::from_iter([(
                http::header::ACCEPT,
                HeaderValue::from_static("application/json"),
            )]))
            // Identify this client consistently in provider diagnostics.
            // https://docs.rs/reqwest/0.13/reqwest/struct.ClientBuilder.html#method.user_agent
            .user_agent(concat!("bitrouter-registry/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| error("registry.network", "Cannot initialize feed HTTP client"))?;
        Ok(Self(client))
    }

    /// Fetch all configured pages before normalizing any inventory observation.
    /// Only the explicitly named environment secret is requested from `secret`.
    ///
    /// # Errors
    /// Configuration, credentials, HTTP, limits, or incomplete interpretation
    /// reject the complete observation. Error text never includes URLs or bodies.
    pub async fn observe(
        &self,
        feed: &Value,
        secret: impl Fn(&str) -> Option<String>,
    ) -> Result<Observation, RegistryError> {
        crate::registry::mapping::validate(feed)?;
        crate::registry::reconcile::validate_state(feed)?;
        let request = Request::parse(feed)?;
        let headers = headers(&feed["request"], secret)?;
        let mut cursor: Option<String> = None;
        let mut seen = BTreeSet::new();
        let mut pages = Vec::new();
        let mut remaining = MAX_DOCUMENT_BYTES;
        let mut remaining_nodes = bitrouter_registry::document::MAX_DOCUMENT_NODES;
        loop {
            let mut url = request.url.clone();
            if let Some(value) = &cursor {
                url.query_pairs_mut().append_pair(&request.parameter, value);
            }
            let fetched = self.get(url, &headers, &mut remaining).await?;
            let page = fetched.value;
            remaining_nodes = remaining_nodes
                .checked_sub(crate::registry::mapping::nodes(&page))
                .ok_or_else(|| invalid("Aggregate feed pages exceed value budget"))?;
            let next = request.next(&page)?;
            pages.push(page);
            let Some(next) = next else { break };
            if pages.len() >= request.max_pages || !seen.insert(next.clone()) {
                return Err(error(
                    "registry.incomplete",
                    "Pagination repeats a cursor or exceeds max_pages",
                ));
            }
            cursor = Some(next);
        }
        if feed["kind"] == crate::registry::openrouter::KIND {
            crate::registry::openrouter::observation(
                feed,
                pages
                    .first()
                    .ok_or_else(|| invalid("Missing OpenRouter page"))?,
            )
        } else if feed["kind"] == crate::registry::models_dev::KIND {
            crate::registry::models_dev::observation(
                feed,
                pages
                    .first()
                    .ok_or_else(|| invalid("Missing models.dev page"))?,
            )
        } else {
            normalize(feed, &pages)
        }
    }

    /// Fetch one public JSON identity source, with the same strict request rules.
    ///
    /// # Errors
    /// Rejects invalid request declarations and failed or oversized responses.
    pub async fn identity(
        &self,
        request: &Value,
        secret: impl Fn(&str) -> Option<String>,
    ) -> Result<Fetched, RegistryError> {
        let parsed = Request::parse(&serde_json::json!({
            "request": request, "pagination": {"kind":"none"}
        }))?;
        let headers = headers(request, secret)?;
        let mut remaining = MAX_DOCUMENT_BYTES;
        self.get(parsed.url, &headers, &mut remaining).await
    }

    async fn get(
        &self,
        url: Url,
        headers: &HeaderMap,
        remaining: &mut usize,
    ) -> Result<Fetched, RegistryError> {
        // The two full public directories are multi-megabyte snapshots.
        let large = matches!(
            url.as_str(),
            crate::registry::models_dev::URL | crate::registry::openrouter::URL
        );
        'retry: for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(250 << (attempt - 1))).await;
            }
            let mut request = self.0.get(url.clone()).headers(headers.clone());
            if large {
                request = request.timeout(Duration::from_secs(60));
            }
            let response = request.send().await;
            let mut response = match response {
                Ok(response) => response,
                Err(err) => {
                    if attempt < 2 && (err.is_timeout() || err.is_connect()) {
                        continue;
                    }
                    return Err(error(
                        "registry.network",
                        "Feed connection or request failed",
                    ));
                }
            };
            let status = response.status();
            if attempt < 2 && (status.as_u16() == 429 || status.is_server_error()) {
                continue;
            }
            if status.as_u16() != 200 {
                let message = match status.as_u16() {
                    401 | 403 => "Feed access or authentication rejected; no anonymous retry",
                    300..=399 => "Feed redirect rejected; update its configured URL",
                    _ => "Feed returned an unsuccessful HTTP status",
                };
                return Err(error(
                    "registry.http",
                    &format!("{message} (HTTP {})", status.as_u16()),
                ));
            }
            if response
                .content_length()
                .is_some_and(|size| size > *remaining as u64)
            {
                return Err(error(
                    "registry.resource_limit",
                    "Aggregate feed responses exceed 32 MiB",
                ));
            }
            let mut bytes = Vec::new();
            loop {
                let chunk = match response.chunk().await {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => break,
                    // Discard partial bytes and retry the entire page with the
                    // original request. Never append to a truncated response.
                    Err(_) if attempt < 2 => continue 'retry,
                    Err(_) => return Err(error("registry.network", "Feed response body failed")),
                };
                if chunk.len() > *remaining - bytes.len() {
                    return Err(error(
                        "registry.resource_limit",
                        "Aggregate feed responses exceed 32 MiB",
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            *remaining -= bytes.len();
            return Ok(Fetched {
                value: parse_json(&bytes)?,
                bytes,
            });
        }
        Err(error("registry.network", "Feed retries exhausted"))
    }
}

struct Request {
    url: Url,
    cursor_path: Option<String>,
    has_more: Option<String>,
    parameter: String,
    max_pages: usize,
    missing_cursor_end: bool,
}

impl Request {
    // Address/pagination parsing never receives credentials. Keep the secret
    // resolver in the separate header path, including for identity requests.
    fn parse(feed: &Value) -> Result<Self, RegistryError> {
        let config = &feed["request"];
        let mut url =
            Url::parse(text(&config["url"])?).map_err(|_| invalid("Invalid absolute feed URL"))?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid(
                "Feed URLs must use HTTPS without userinfo or fragments",
            ));
        }
        let mut names = BTreeSet::new();
        for (name, _) in url.query_pairs() {
            if !names.insert(name.into_owned()) {
                return Err(invalid("Duplicate URL query parameter"));
            }
        }
        if let Some(query) = config.get("query") {
            for (name, value) in query
                .as_object()
                .ok_or_else(|| invalid("Feed query must be an object"))?
            {
                if !names.insert(name.clone()) {
                    return Err(invalid("Query parameters collide"));
                }
                url.query_pairs_mut().append_pair(name, text(value)?);
            }
        }
        let pagination = &feed["pagination"];
        if pagination.get("missing_cursor").is_some()
            && (pagination["kind"] != "cursor" || pagination.get("has_more_path").is_some())
        {
            return Err(invalid(
                "missing_cursor applies only to cursor pagination without has_more_path",
            ));
        }
        // Some native lists omit their terminal page token rather than send null.
        // https://ai.google.dev/api/models#method:-models.list
        let missing_cursor_end = match pagination.get("missing_cursor").map(text).transpose()? {
            None | Some("error") => false,
            Some("end") => true,
            _ => {
                return Err(error(
                    "registry.unsupported",
                    "Unsupported missing-cursor policy; update software",
                ));
            }
        };
        let (cursor_path, has_more, parameter, max_pages) = match text(&pagination["kind"])? {
            "none" => (None, None, String::new(), 1),
            "cursor" => {
                let path = text(&pagination["cursor_path"])?;
                crate::registry::mapping::tokens(path)?;
                let more = pagination.get("has_more_path").map(text).transpose()?;
                if let Some(path) = more {
                    crate::registry::mapping::tokens(path)?;
                }
                let parameter = text(&pagination["parameter"])?;
                if parameter.is_empty() || !names.insert(parameter.into()) {
                    return Err(invalid("Pagination query parameter collides or is empty"));
                }
                let max = pagination
                    .get("max_pages")
                    .map(integer)
                    .unwrap_or(Some(100))
                    .filter(|n| *n > 0 && *n <= 1000)
                    .ok_or_else(|| invalid("max_pages must be between 1 and 1000"))?;
                (
                    Some(path.into()),
                    more.map(Into::into),
                    parameter.into(),
                    max as usize,
                )
            }
            _ => {
                return Err(error(
                    "registry.unsupported",
                    "Unsupported pagination; update software",
                ));
            }
        };
        Ok(Self {
            url,
            cursor_path,
            has_more,
            parameter,
            max_pages,
            missing_cursor_end,
        })
    }

    fn next(&self, page: &Value) -> Result<Option<String>, RegistryError> {
        let Some(path) = &self.cursor_path else {
            return Ok(None);
        };
        if let Some(more) = &self.has_more {
            match read(page, more)?.and_then(Value::as_bool) {
                Some(false) => return Ok(None),
                Some(true) => {}
                None => return Err(invalid("Pagination has_more is missing or not boolean")),
            }
        }
        match read(page, path)? {
            None if self.missing_cursor_end && self.has_more.is_none() => Ok(None),
            Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
            Some(Value::Null) | Some(Value::String(_)) if self.has_more.is_none() => Ok(None),
            _ => Err(invalid("Pagination cursor is missing or invalid")),
        }
    }
}

fn headers(
    config: &Value,
    secret: impl Fn(&str) -> Option<String>,
) -> Result<HeaderMap, RegistryError> {
    let mut headers = HeaderMap::new();
    if let Some(constants) = config.get("headers") {
        for (name, value) in constants
            .as_object()
            .ok_or_else(|| invalid("Feed headers must be an object"))?
        {
            insert_header(&mut headers, name, text(value)?)?;
        }
    }
    let auth = &config["auth"];
    match text(&auth["kind"])? {
        "none" => {}
        "bearer" | "header" => {
            let env = text(&auth["env"])?;
            if !env
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_uppercase() || (i > 0 && b.is_ascii_digit()))
                || env.is_empty()
            {
                return Err(invalid("Invalid secret environment variable name"));
            }
            let key = secret(env).filter(|s| !s.is_empty()).ok_or_else(|| {
                error("missing_secret", "Required feed secret is missing or empty")
            })?;
            if auth["kind"] == "bearer" {
                insert_header(&mut headers, "authorization", &format!("Bearer {key}"))?;
            } else {
                insert_header(&mut headers, text(&auth["header"])?, &key)?;
            }
        }
        _ => {
            return Err(error(
                "registry.unsupported",
                "Unsupported feed authentication; update software",
            ));
        }
    }
    Ok(headers)
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), RegistryError> {
    let name =
        HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid("Invalid HTTP header name"))?;
    let mut value =
        HeaderValue::from_str(value).map_err(|_| invalid("Invalid HTTP header value"))?;
    // Feed headers can carry credentials even under a custom name. Redact their
    // Debug output and disable compression for sensitive values on HTTP/2.
    // https://docs.rs/http/1/http/header/struct.HeaderValue.html#method.set_sensitive
    value.set_sensitive(true);
    if headers.insert(name, value).is_some() {
        return Err(invalid("Case-insensitive header collision"));
    }
    Ok(())
}
fn text(value: &Value) -> Result<&str, RegistryError> {
    value
        .as_str()
        .ok_or_else(|| invalid("Expected a string in feed configuration"))
}
fn invalid(message: &str) -> RegistryError {
    error("registry.invalid_data", message)
}
fn error(code: &'static str, message: &str) -> RegistryError {
    RegistryError {
        code,
        path: String::new(),
        message: message.into(),
        recovery: "Repair feed configuration or update software; retain the previous inventory"
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use registry_json::json;

    #[test]
    fn pagination_has_explicit_terminal_states_and_no_host_changes() -> Result<(), RegistryError> {
        let config = json!({"request":{"url":"https://example.com/models","auth":{"kind":"none"}},"pagination":{"kind":"cursor","cursor_path":"/next","parameter":"after"}});
        let request = Request::parse(&config)?;
        assert_eq!(request.next(&json!({"next":"A /?"}))?, Some("A /?".into()));
        assert!(request.next(&json!({"next":null}))?.is_none());
        assert!(request.next(&json!({})).is_err());
        let mut config = config;
        config["pagination"]["has_more_path"] = json!("/more");
        let request = Request::parse(&config)?;
        assert!(request.next(&json!({"more":false}))?.is_none());
        assert!(request.next(&json!({"more":true})).is_err());
        Ok(())
    }

    #[test]
    fn credentials_and_query_collisions_are_fail_closed_and_sanitized() -> Result<(), RegistryError>
    {
        let mut config = json!({"request":{"url":"https://example.com/models?a=1","query":{"a":"2"},"auth":{"kind":"none"}},"pagination":{"kind":"none"}});
        assert!(Request::parse(&config).is_err());
        config["request"]
            .as_object_mut()
            .ok_or_else(|| invalid("test shape"))?
            .remove("query");
        config["request"]["auth"] = json!({"kind":"bearer","env":"TEST_KEY"});
        assert_eq!(
            headers(&config["request"], |_| None).err().map(|e| e.code),
            Some("missing_secret")
        );
        config["request"]["headers"] = json!({"Authorization":"public"});
        let err = headers(&config["request"], |_| Some("secret-token".into()))
            .err()
            .ok_or_else(|| invalid("Expected collision"))?;
        assert!(!err.to_string().contains("secret-token"));
        Ok(())
    }

    #[test]
    fn custom_and_bearer_credentials_are_redacted_from_debug_output() -> Result<(), RegistryError> {
        for auth in [
            json!({"kind":"bearer","env":"TEST_KEY"}),
            json!({"kind":"header","env":"TEST_KEY","header":"x-api-key"}),
        ] {
            let config = json!({"auth":auth,"headers":{"x-vendor-key":"constant-token"}});
            let headers = headers(&config, |_| Some("fixture-token".into()))?;
            assert!(headers.values().all(HeaderValue::is_sensitive));
            let debug = format!("{headers:?}");
            assert!(!debug.contains("fixture-token"));
            assert!(!debug.contains("constant-token"));
        }
        Ok(())
    }
}
