//! Bootstrap native inference using only file configuration and public HTTP operations.

use super::*;
use bitrouter_ai::control::resources::ResourcePageQuery;
use bitrouter_sdk::control::{ControlClient, ResourceCollection, ResourceOwner};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::task::AbortOnDropHandle;

#[tokio::test]
async fn file_catalog_grants_enable_native_models_and_inference() -> Result<()> {
    let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", provider.local_addr()?);
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                observed.fetch_add(1, Ordering::SeqCst);
                async move { ensure_mock_request(headers, body) }
            },
        ),
    );
    let _upstream =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(provider, router).await },
        ));
    let config = catalog(&base, "chat_completions", "", "", false)?;
    let home = tempfile::tempdir()?;
    let fixture = owned_fixture(home.path(), &config.tenancy).await?;
    fixture.service.configure_catalog(&config).await?;
    fixture
        .service
        .dispatch_test_ready
        .store(true, Ordering::Release);
    let admin = "a".repeat(32);
    let control = control_server(home.path(), &fixture.service, &admin, &"r".repeat(32)).await?;
    let client = ControlClient::new(&format!("http://{}", control.listen()), &admin)?;
    let _control = AbortOnDropHandle::new(tokio::spawn(
        control.serve_with_shutdown(std::future::pending()),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let inference = format!("http://{}", listener.local_addr()?);
    let gateway =
        crate::tenancy::http::inference_router(axum::Router::new(), fixture.service.clone());
    let _gateway =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(listener, gateway).await },
        ));
    let http = reqwest::Client::new();
    let ordinary = fixture
        .issue("no-pool")
        .await?
        .secret
        .context("tenant token")?;
    let models = |token: &str| {
        http.get(format!("{inference}/v1/models"))
            .bearer_auth(token)
    };
    let input = json!({"model":"chat","messages":[{"role":"user","content":"hello"}]});
    let chat = |token: &str| {
        http.post(format!("{inference}/v1/chat/completions"))
            .bearer_auth(token)
            .json(&input)
    };
    let invisible: Value = models(&ordinary)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(invisible["data"] == json!([]));
    ensure!(chat(&ordinary).send().await?.status() == reqwest::StatusCode::FORBIDDEN);
    ensure!(calls.load(Ordering::SeqCst) == 0);

    let token = grant_catalog(&fixture, &client).await?;
    let listed: Value = models(&token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let listed = listed["data"].as_array().context("native model list")?;
    ensure!(
        listed.len() == 1 && listed[0]["id"] == "chat",
        "visible native routes: {listed:?}"
    );
    let response = chat(&token).send().await?;
    let status = response.status();
    let result: Value = response.json().await?;
    ensure!(
        status.is_success() && result["choices"][0]["message"]["content"] == "from file",
        "catalog chat: {status} {result}"
    );
    let messages = http
        .post(format!("{inference}/v1/messages"))
        .header("x-api-key", &token)
        .header("anthropic-version", "2023-06-01")
        .json(
            &json!({"model":"chat","max_tokens":7,"messages":[{"role":"user","content":"hello"}]}),
        )
        .send()
        .await?;
    let status = messages.status();
    let messages: Value = messages.json().await?;
    ensure!(
        status.is_success() && messages["content"][0]["text"] == "from file",
        "catalog messages: {status} {messages}"
    );
    let responses = http
        .post(format!("{inference}/v1/responses"))
        .bearer_auth(&token)
        .json(&json!({"model":"chat","input":"hello","max_output_tokens":7}))
        .send()
        .await?;
    let status = responses.status();
    let responses: Value = responses.json().await?;
    ensure!(
        status.is_success() && responses["output"][0]["content"][0]["text"] == "from file",
        "catalog responses: {status} {responses}"
    );
    // Catalog routes accept no `previous_response_id`, so the session sends the
    // conversation instead.
    let gateway = super::super::websocket::Gateway::start(&fixture.service).await?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse()?);
    let mut client = gateway.connect(&headers).await?;
    let mut turn = super::super::websocket::create("chat", None, "hello");
    turn["store"] = true.into();
    let first = client.ask(&turn).await?;
    turn["previous_response_id"] = first.into();
    client.ask(&turn).await?;
    turn["previous_response_id"] = "resp_unknown".into();
    let refused = client.refused(&turn).await?;
    ensure!(
        refused["error"]["code"] == "previous_response_not_found",
        "{refused}"
    );
    gateway.finish().await?;
    ensure!(calls.load(Ordering::SeqCst) == 5);
    fixture.service.shutdown().await?;
    Ok(())
}

/// A platform catalog that serves one provider as `chat` and `hidden`,
/// optionally followed by a `spare` provider with its own credential.
fn catalog(
    base: &str,
    protocol: &str,
    model: &str,
    tenancy: &str,
    spare: bool,
) -> Result<crate::config::Config> {
    let (provider, endpoint, profile) = if spare {
        (
            format!(
                r#"
  spare:
    api_base: {base}
    api_key: spare-secret
    api_protocol: [{{"*": {protocol}}}]
    models: [{{id: acme/shared, provider_model_id: native-shared}}]"#
            ),
            ", {provider: spare, service_id: native-shared}",
            r#"
      spare/default/acme/shared:
        schema_version: 1
        rate: {rate_group_id: spare, member_rpm: 1000}
        health: null
        health_group_id: null
        fallback: ordered_terminal_rejections_v1"#,
        )
    } else {
        Default::default()
    };
    Ok(crate::config::parse(&format!(
        r#"
inherit_defaults: false
server:
  skip_auth: false
control:
  enabled: true
  credentials:
    - id: test-operator
      token_env: CATALOG_TEST_OPERATOR_TOKEN
      scopes: [control:tenancy]
providers:
  mock:
    api_base: {base}
    api_key: file-secret
    api_protocol: [{{"*": {protocol}}}]
    models: [{{id: acme/shared, provider_model_id: native-shared{model}}}]{provider}
models:
  acme/shared:
    endpoints: [{{provider: mock, service_id: native-shared}}{endpoint}]
tenancy:
  enabled: true
  {tenancy}
  wrapping_key_env: CATALOG_TEST_WRAPPING_KEY
  catalog:
    pool_id: platform
    routes: {{chat: acme/shared, hidden: acme/shared}}
    profiles:
      mock/default/acme/shared:
        schema_version: 1
        rate: {{rate_group_id: upstream, member_rpm: 1000}}
        health: null
        health_group_id: null
        fallback: ordered_terminal_rejections_v1{profile}
"#
    ))?)
}

/// Issue a credential for every platform resource except the hidden route.
async fn grant_catalog(fixture: &Fixture, client: &ControlClient) -> Result<String> {
    let pool_id = "platform".try_into()?;
    let owner = ResourceOwner::Pool(&pool_id);
    let mut keys = Vec::new();
    for collection in [
        ResourceCollection::Routes,
        ResourceCollection::UpstreamCredentials,
        ResourceCollection::AdmissionProfiles,
    ] {
        let mut query = ResourcePageQuery {
            limit: 1,
            authority_revision: None,
            after: None,
        };
        loop {
            let page = client
                .managed_resource_page(&fixture.installation, owner, collection, &query)
                .await?;
            for entry in page.entries {
                let r = entry.reference;
                let head = client
                    .managed_resource_head(&fixture.installation, owner, collection, &r.resource_id)
                    .await?;
                let exact = client
                    .managed_resource_revision(
                        &fixture.installation,
                        owner,
                        collection,
                        &r.resource_id,
                        &r.revision_id,
                    )
                    .await?;
                ensure!(head.reference == r && exact.reference == r && !exact.revoked);
                if r.resource_id.as_str() != "hidden" {
                    keys.push(r.key());
                }
            }
            let Some(after) = page.next_after else { break };
            query.after = Some(after);
            query.authority_revision = Some(page.authority_revision.get());
        }
    }
    let scope = GrantScope::Resources { resources: keys };
    let Caller::Installation(operator) = &fixture.operator else {
        anyhow::bail!("installation operator")
    };
    client
        .put_binding(
            &fixture.tenant,
            &fixture.binding,
            &BindingPut {
                operation_id: "allow-file-route".try_into()?,
                expected_revision: fixture.binding_result.resource_revision.clone(),
                principal_id: fixture.principal.clone(),
                role: TenantRole::TenantAdmin,
                scope: scope.clone(),
                expires_at: expiry()?,
                expected_management_owner: Some(operator.clone()),
                installation_id: fixture.installation.clone(),
            },
        )
        .await?;
    let mut issue = fixture.issuance("file-credential").await?;
    issue.scope = scope;
    issue.permissions = vec![Permission::ExecutionSubmit, Permission::CredentialUse];
    client
        .issue_credential(&fixture.tenant, &issue)
        .await?
        .secret
        .context("scoped credential")
}

/// An ordered execution sends to each candidate once, so a continuation that
/// the provider no longer knows is an error the client resolves by itself.
#[tokio::test]
async fn an_ordered_execution_never_sends_an_unaccepted_turn_again() -> Result<()> {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", provider.local_addr()?);
    let [calls, handshakes] = [(); 2].map(|()| Arc::new(AtomicUsize::new(0)));
    let (observed, opened) = (calls.clone(), handshakes.clone());
    let router = axum::Router::new().route(
        "/v1/responses",
        axum::routing::get(async move |upgrade: WebSocketUpgrade| {
            opened.fetch_add(1, Ordering::SeqCst);
            upgrade.on_upgrade(async move |mut socket| {
                while let Some(Ok(Message::Text(text))) = socket.recv().await {
                    observed.fetch_add(1, Ordering::SeqCst);
                    let request: Value = serde_json::from_str(&text).unwrap_or_default();
                    let item = json!({"id":"msg","type":"message","role":"assistant",
                        "status":"completed",
                        "content":[{"type":"output_text","text":"yes","annotations":[]}]});
                    let sealed = json!({"id":"rs","type":"reasoning","summary":[],
                        "encrypted_content":"sealed"});
                    let events = if request["previous_response_id"] == "resp" {
                        vec![json!({"type":"error","status":400,"error":{
                            "type":"invalid_request_error",
                            "code":"previous_response_not_found","message":"gone"}})]
                    } else {
                        vec![
                            json!({"type":"response.created",
                                "response":{"id":"resp","status":"in_progress"}}),
                            json!({"type":"response.output_item.added","output_index":0,
                                "item":sealed}),
                            json!({"type":"response.output_item.done","output_index":0,
                                "item":sealed}),
                            json!({"type":"response.output_text.delta","output_index":1,
                                "item_id":"msg","delta":"yes"}),
                            json!({"type":"response.completed","response":{"id":"resp",
                                "status":"completed","model":"native-shared","output":[sealed,item],
                                "usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5}}}),
                        ]
                    };
                    for event in events {
                        if socket
                            .send(Message::Text(event.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            })
        }),
    );
    let _upstream =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(provider, router).await },
        ));
    let config = catalog(
        &base,
        "responses",
        ", compatibility: {responses: {websocket: true}}",
        "upstream_websocket: true",
        false,
    )?;
    let session = CatalogSession::start(&config).await?;
    let mut client = session.connect().await?;
    let create = |parent: Option<&str>| super::super::websocket::create("chat", parent, "hello");
    let first = client.ask(&create(None)).await?;
    let refused = client.refused(&create(Some(&first))).await?;
    ensure!(refused["error"]["message"] == "gone", "{refused}");
    // The turn ends with the rejection, without preparing another send.
    ensure!(calls.load(Ordering::SeqCst) == 2 && handshakes.load(Ordering::SeqCst) == 1);
    client.ask(&create(None)).await?;
    ensure!(calls.load(Ordering::SeqCst) == 3);
    session.finish().await
}

/// Admission checks replayed reasoning before the turn reaches a candidate.
#[tokio::test]
async fn an_ordered_execution_returns_reasoning_only_to_its_producer() -> Result<()> {
    let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", provider.local_addr()?);
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel::<(bool, Value)>();
    let rejecting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reject = rejecting.clone();
    let router = axum::Router::new().route(
        "/v1/responses",
        axum::routing::post(
            async move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                use axum::response::IntoResponse as _;
                let spare = headers
                    .get("authorization")
                    .is_some_and(|value| value == "Bearer spare-secret");
                let _ = sent.send((spare, body));
                if !spare && reject.load(Ordering::SeqCst) {
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let sealed = json!({"id":"rs","type":"reasoning","summary":[],
                    "encrypted_content":"sealed"});
                let answer = json!({"id":"msg","type":"message","role":"assistant",
                    "status":"completed",
                    "content":[{"type":"output_text","text":"yes","annotations":[]}]});
                let events: String = [
                    json!({"type":"response.created",
                        "response":{"id":"resp","status":"in_progress"}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":sealed}),
                    json!({"type":"response.output_item.done","output_index":0,"item":sealed}),
                    json!({"type":"response.output_text.delta","output_index":1,
                        "item_id":"msg","delta":"yes"}),
                    json!({"type":"response.completed","response":{"id":"resp",
                        "status":"completed","model":"native-shared","output":[sealed,answer],
                        "usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5}}}),
                ]
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect();
                ([("content-type", "text/event-stream")], events).into_response()
            },
        ),
    );
    let _upstream =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(provider, router).await },
        ));
    let session = CatalogSession::start(&catalog(&base, "responses", "", "", true)?).await?;
    let mut client = session.connect().await?;
    let create = |parent: Option<&str>| super::super::websocket::create("chat", parent, "hello");
    let first = client.ask(&create(None)).await?;
    let replays = |body: &Value| {
        body["input"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["encrypted_content"] == "sealed")
        })
    };
    let (spare, body) = requests.recv().await.context("first request")?;
    ensure!(!spare && !replays(&body), "{body}");

    let second = client.ask(&create(Some(&first))).await?;
    let (spare, body) = requests.recv().await.context("continuation")?;
    ensure!(!spare && replays(&body), "{body}");

    // A later candidate is assessed while the rejected one is still current.
    rejecting.store(true, Ordering::SeqCst);
    client.ask(&create(Some(&second))).await?;
    let (spare, body) = requests.recv().await.context("rejected request")?;
    ensure!(!spare && replays(&body), "{body}");
    let (spare, body) = requests.recv().await.context("fallback request")?;
    ensure!(spare && !replays(&body), "{body}");
    ensure!(requests.try_recv().is_err());
    session.finish().await
}

/// A served gateway whose tenant holds a credential for the platform catalog.
struct CatalogSession {
    fixture: Fixture,
    gateway: super::super::websocket::Gateway,
    headers: axum::http::HeaderMap,
    _home: tempfile::TempDir,
}

impl CatalogSession {
    async fn start(config: &crate::config::Config) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let fixture = owned_fixture(home.path(), &config.tenancy).await?;
        fixture.service.configure_catalog(config).await?;
        fixture
            .service
            .dispatch_test_ready
            .store(true, Ordering::Release);
        let admin = "a".repeat(32);
        let control =
            control_server(home.path(), &fixture.service, &admin, &"r".repeat(32)).await?;
        let client = ControlClient::new(&format!("http://{}", control.listen()), &admin)?;
        let _control = AbortOnDropHandle::new(tokio::spawn(
            control.serve_with_shutdown(std::future::pending()),
        ));
        let token = grant_catalog(&fixture, &client).await?;
        let gateway = super::super::websocket::Gateway::start(&fixture.service).await?;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse()?);
        Ok(Self {
            fixture,
            gateway,
            headers,
            _home: home,
        })
    }

    async fn connect(&self) -> Result<super::super::websocket::Client> {
        self.gateway.connect(&self.headers).await
    }

    async fn finish(self) -> Result<()> {
        self.gateway.finish().await?;
        self.fixture.service.shutdown().await?;
        Ok(())
    }
}

fn ensure_mock_request(headers: axum::http::HeaderMap, body: Value) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if headers
        .get("authorization")
        .is_none_or(|value| value != "Bearer file-secret")
        || body["model"] != "native-shared"
    {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }
    if body["stream"] == true {
        let chunks = [
            json!({"id":"file","object":"chat.completion.chunk","created":0,"model":"native-shared",
                "choices":[{"index":0,"delta":{"role":"assistant","content":"from file"}}]}),
            json!({"id":"file","object":"chat.completion.chunk","created":0,"model":"native-shared",
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}),
        ];
        let events: String = chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect();
        return (
            [("content-type", "text/event-stream")],
            events + "data: [DONE]\n\n",
        )
            .into_response();
    }
    axum::Json(json!({
        "id":"file", "object":"chat.completion", "created":0, "model":"native-shared",
        "choices":[{"index":0,"message":{"role":"assistant","content":"from file"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}
    })).into_response()
}
