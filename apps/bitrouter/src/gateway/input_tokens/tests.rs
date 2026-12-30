use super::*;
use anyhow::{Context, Result, ensure};
use axum::{body::Body, extract::Request, http::StatusCode, routing::any};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;
use tower::ServiceExt;

pub(crate) struct Upstream {
    pub(crate) url: String,
    pub(crate) requests: mpsc::Receiver<(String, HeaderMap, Value)>,
    _task: AbortOnDropHandle<std::io::Result<()>>,
}

pub(crate) async fn upstream(reply: Value) -> Result<Upstream> {
    upstream_with_headers(reply, HeaderMap::new()).await
}

async fn upstream_with_headers(reply: Value, headers: HeaderMap) -> Result<Upstream> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://localhost:{}/v1", listener.local_addr()?.port());
    let (record, requests) = mpsc::channel(16);
    let router = Router::new().fallback(any(move |request: Request| {
        let record = record.clone();
        let reply = reply.clone();
        let headers = headers.clone();
        async move {
            let (parts, body) = request.into_parts();
            let input = axum::body::to_bytes(body, MAX_BODY)
                .await
                .ok()
                .and_then(|body| serde_json::from_slice(&body).ok())
                .unwrap_or(Value::Null);
            let _ = record
                .send((parts.uri.path().into(), parts.headers, input))
                .await;
            (headers, Json(reply))
        }
    }));
    let task = AbortOnDropHandle::new(tokio::spawn(
        async move { axum::serve(listener, router).await },
    ));
    Ok(Upstream {
        url,
        requests,
        _task: task,
    })
}

#[tokio::test]
async fn counts_forward_and_verify_the_input_profile_without_changing_native_json() -> Result<()> {
    let profile = format!("sha256:{}", "a".repeat(64));
    for protocol in [Protocol::Responses, Protocol::Messages] {
        let reply = match protocol {
            Protocol::Responses => json!({"object":"response.input_tokens","input_tokens":3}),
            Protocol::Messages => json!({"input_tokens":3}),
        };
        let mut headers = HeaderMap::new();
        headers.insert(PROFILE_HEADER, profile.parse()?);
        let mut provider = upstream_with_headers(reply.clone(), headers).await?;
        let counter = counter_for(
            &provider.url,
            false,
            true,
            match protocol {
                Protocol::Responses => "responses",
                Protocol::Messages => "messages",
            },
        )?;
        let body = match protocol {
            Protocol::Responses => json!({"model":"fixed","input":"hello"}),
            Protocol::Messages => {
                json!({"model":"fixed","messages":[{"role":"user","content":"hello"}]})
            }
        };
        let request = Request::post(protocol.path())
            .header("content-type", "application/json")
            .header(PROFILE_HEADER, &profile)
            .body(Body::from(serde_json::to_vec(&body)?))?;
        let response = counter.mount(Router::new()).oneshot(request).await?;
        ensure!(
            response.status() == StatusCode::OK
                && response.headers()[PROFILE_HEADER] == profile.as_str()
        );
        ensure!(
            serde_json::from_slice::<Value>(
                &axum::body::to_bytes(response.into_body(), 4096).await?
            )? == reply
        );
        ensure!(
            provider.requests.recv().await.context("count request")?.1[PROFILE_HEADER]
                == profile.as_str()
        );
        let mut wrong = HeaderMap::new();
        wrong.insert(
            PROFILE_HEADER,
            format!("sha256:{}", "b".repeat(64)).parse()?,
        );
        ensure!(post_to(&counter, &body, protocol, wrong).await?.0 == StatusCode::BAD_GATEWAY);
        let mut repeated = HeaderMap::new();
        repeated.append(PROFILE_HEADER, profile.parse()?);
        repeated.append(PROFILE_HEADER, profile.parse()?);
        ensure!(post_to(&counter, &body, protocol, repeated).await?.0 == StatusCode::BAD_REQUEST);
        for values in [
            vec![],
            vec!["invalid"],
            vec![profile.as_str(), profile.as_str()],
        ] {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(PROFILE_HEADER, value.parse()?);
            }
            let provider = upstream_with_headers(reply.clone(), headers).await?;
            let counter = counter_for(
                &provider.url,
                false,
                true,
                match protocol {
                    Protocol::Responses => "responses",
                    Protocol::Messages => "messages",
                },
            )?;
            let mut pinned = HeaderMap::new();
            pinned.insert(PROFILE_HEADER, profile.parse()?);
            ensure!(post_to(&counter, &body, protocol, pinned).await?.0 == StatusCode::BAD_GATEWAY);
        }
    }
    Ok(())
}

fn counter(url: &str, two_targets: bool, skip_auth: bool) -> Result<Arc<LocalCounter>> {
    counter_for(url, two_targets, skip_auth, "responses")
}

fn counter_for(
    url: &str,
    two_targets: bool,
    skip_auth: bool,
    protocol: &str,
) -> Result<Arc<LocalCounter>> {
    let endpoints = if two_targets {
        "[{provider: mock, service_id: native}, {provider: mock, service_id: native}]"
    } else {
        "[{provider: mock, service_id: native}]"
    };
    let config = crate::config::parse(&format!(
        "inherit_defaults: false\nproviders:\n  mock:\n    api_base: {url}\n    api_key: upstream-secret\n    api_protocol: [{{'*': {protocol}}}]\n    models: [{{id: native, capabilities: [tools, reasoning, image_input, file_input]}}]\nmodels:\n  fixed:\n    endpoints: {endpoints}\n"
    ))?;
    Ok(Arc::new(LocalCounter::new(
        Arc::new(ConfigRoutingTable::from_config(config)),
        Arc::new(HttpExecutor::new(Default::default())?),
        AuthHook::new(sea_orm::DatabaseConnection::Disconnected),
        PolicyHook::new(Arc::new(crate::policy::store::PolicyStore::new()), None),
        skip_auth,
    )))
}

async fn post(counter: &Arc<LocalCounter>, body: &Value) -> Result<(StatusCode, Value)> {
    post_to(counter, body, Protocol::Responses, HeaderMap::new()).await
}

async fn post_to(
    counter: &Arc<LocalCounter>,
    body: &Value,
    protocol: Protocol,
    headers: HeaderMap,
) -> Result<(StatusCode, Value)> {
    let mut request = Request::post(protocol.path())
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body)?))?;
    request.headers_mut().extend(headers);
    let response = counter.mount(Router::new()).oneshot(request).await?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn each_count_protocol_can_hold_more_than_sixteen_upstream_requests() -> Result<()> {
    const REQUESTS: usize = 33;
    for protocol in [Protocol::Responses, Protocol::Messages] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://localhost:{}/v1", listener.local_addr()?.port());
        let barrier = Arc::new(tokio::sync::Barrier::new(REQUESTS));
        let router = Router::new().fallback(any(move || {
            let barrier = barrier.clone();
            async move {
                // No request can finish until every caller has reached the provider.
                barrier.wait().await;
                Json(match protocol {
                    Protocol::Responses => {
                        json!({"object":"response.input_tokens","input_tokens":3})
                    }
                    Protocol::Messages => json!({"input_tokens":3}),
                })
            }
        }));
        let _server =
            AbortOnDropHandle::new(tokio::spawn(
                async move { axum::serve(listener, router).await },
            ));
        let (api, body) = match protocol {
            Protocol::Responses => ("responses", json!({"model":"fixed","input":"hello"})),
            Protocol::Messages => (
                "messages",
                json!({"model":"fixed","messages":[{"role":"user","content":"hello"}]}),
            ),
        };
        let counter = counter_for(&url, false, true, api)?;
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..REQUESTS {
            let counter = counter.clone();
            let body = body.clone();
            requests
                .spawn(async move { post_to(&counter, &body, protocol, HeaderMap::new()).await });
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while let Some(result) = tokio::time::timeout_at(deadline, requests.join_next()).await? {
            let (status, reply) = result??;
            ensure!(
                status == StatusCode::OK && reply["input_tokens"] == 3,
                "{protocol:?}: {status} {reply}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn messages_counts_preserve_native_history_headers_and_static_credentials() -> Result<()> {
    let mut upstream = upstream(json!({"input_tokens":61})).await?;
    let counter = counter_for(&upstream.url, false, true, "messages")?;
    let body = json!({"model":"fixed","system":[{"type":"text","text":"Stable prefix","cache_control":{"type":"ephemeral","ttl":"1h"}},{"type":"text","text":"Be brief","cache_control":{"type":"ephemeral"}},{"type":"text","text":"Uncached suffix"}],
        "messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"reasoning","signature":"opaque-signature"},{"type":"tool_use","id":"tool-1","name":"lookup","input":{}}]},
                    {"role":"user","content":[{"type":"tool_result","tool_use_id":"tool-1","is_error":true,"content":"failed"}]}],
        "tools":[{"name":"lookup","input_schema":{"type":"object","properties":{}}}],
        "thinking":{"type":"adaptive"},"output_config":{"effort":"low","format":{"type":"json_schema","schema":{"type":"object"}}},
        "cache_control":{"type":"ephemeral"}});
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", "caller-placeholder".parse()?);
    headers.insert("anthropic-version", "2026-10-21".parse()?);
    headers.append("anthropic-beta", "interleaved-thinking-2025-05-14".parse()?);
    headers.append("anthropic-beta", "effort-2025-11-24".parse()?);
    let (status, reply) = post_to(&counter, &body, Protocol::Messages, headers).await?;
    ensure!(status == StatusCode::OK, "Messages count: {status} {reply}");
    ensure!(reply == json!({"input_tokens":61}));
    let (path, headers, sent) = upstream
        .requests
        .recv()
        .await
        .context("Messages count request")?;
    ensure!(
        path == MESSAGES_PATH
            && headers["x-api-key"] == "upstream-secret"
            && !headers.contains_key("authorization")
    );
    ensure!(
        headers["anthropic-version"] == "2023-06-01"
            && headers.get_all("anthropic-beta").iter().count() == 2
    );
    ensure!(
        sent["model"] == "native"
            && sent["messages"] == body["messages"]
            && sent["system"] == body["system"]
    );
    ensure!(
        sent["thinking"] == body["thinking"]
            && sent["output_config"] == body["output_config"]
            && sent["cache_control"] == body["cache_control"]
    );
    ensure!(sent["tools"][0]["input_schema"] == body["tools"][0]["input_schema"]);
    for field in [
        "max_tokens",
        "temperature",
        "top_p",
        "top_k",
        "stop_sequences",
        "stream",
    ] {
        ensure!(sent.get(field).is_none(), "generation field {field}");
    }
    ensure!(upstream.requests.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn messages_counts_accept_inline_media_but_reject_versions_controls_and_remote_sources()
-> Result<()> {
    let mut upstream = upstream(json!({"input_tokens":0})).await?;
    let counter = counter_for(&upstream.url, false, true, "messages")?;
    let media = json!({"model":"fixed","messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aGVsbG8="}},{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBERi0xLjcK"}}]}]});
    let (status, reply) = post_to(&counter, &media, Protocol::Messages, HeaderMap::new()).await?;
    ensure!(
        status == StatusCode::OK && reply["input_tokens"] == 0,
        "media count {status}: {reply}"
    );
    let (_, _, sent) = upstream.requests.recv().await.context("media request")?;
    ensure!(sent["messages"] == media["messages"]);
    for body in [
        json!({"model":"fixed","messages":[],"max_tokens":1}),
        json!({"model":"fixed","messages":[],"tools":[{"type":"web_search_20250305","name":"web_search"}]}),
        json!({"model":"fixed","messages":[{"role":"user","content":[{"type":"image","source":{"type":"url","url":"https://example.invalid/image"}}]}]}),
    ] {
        ensure!(
            post_to(&counter, &body, Protocol::Messages, HeaderMap::new())
                .await?
                .0
                == StatusCode::BAD_REQUEST
        );
    }
    for versions in [vec!["2099-01-01"], vec!["2023-06-01", "2026-10-21"]] {
        let mut headers = HeaderMap::new();
        for version in versions {
            headers.append("anthropic-version", version.parse()?);
        }
        ensure!(
            post_to(&counter, &media, Protocol::Messages, headers)
                .await?
                .0
                == StatusCode::BAD_REQUEST
        );
    }
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", "2026-10-21".parse()?);
    let invalid = json!({"model":"fixed","messages":[{"role":"assistant","content":[{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBERi0="}}]}]});
    ensure!(
        post_to(&counter, &invalid, Protocol::Messages, headers)
            .await?
            .0
            == StatusCode::BAD_REQUEST
    );
    ensure!(upstream.requests.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn messages_count_responses_require_nonnegative_integers() -> Result<()> {
    for reply in [
        json!({"input_tokens":0}),
        json!({"input_tokens":-1}),
        json!({"input_tokens":1.5}),
        json!({"usage":{"input_tokens":1}}),
    ] {
        let upstream = upstream(reply.clone()).await?;
        let counter = counter_for(&upstream.url, false, true, "messages")?;
        let (status, _) = post_to(
            &counter,
            &json!({"model":"fixed","messages":[{"role":"user","content":"Hi"}]}),
            Protocol::Messages,
            HeaderMap::new(),
        )
        .await?;
        ensure!(status.is_success() == (reply["input_tokens"] == 0));
    }
    Ok(())
}

#[tokio::test]
async fn counts_the_selected_native_model_without_generation() -> Result<()> {
    let mut provider =
        upstream(json!({"object":"response.input_tokens","input_tokens":37})).await?;
    let counter = counter(&provider.url.replace("localhost", "LOCALHOST"), false, true)?;
    let input = json!({"model":"fixed","instructions":"Be brief", "input":[{"role":"user","content":"hello"}],
        "tools":[{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}}],
        "parallel_tool_calls":false, "reasoning":{"effort":"none"}});
    let (status, reply) = post(&counter, &input).await?;
    ensure!(status == StatusCode::OK, "count response: {status} {reply}");
    ensure!(reply == json!({"object":"response.input_tokens","input_tokens":37}));
    let (path, headers, sent) = provider.requests.recv().await.context("count request")?;
    ensure!(path == "/v1/responses/input_tokens");
    ensure!(headers["authorization"] == "Bearer upstream-secret");
    ensure!(sent["model"] == "native" && sent["instructions"] == "Be brief");
    ensure!(sent["input"][0]["role"] == "user");
    ensure!(sent["tools"][0]["name"] == "lookup" && sent["parallel_tool_calls"] == false);
    ensure!(
        sent.get("stream").is_none()
            && sent.get("store").is_none()
            && sent.get("max_output_tokens").is_none()
    );
    ensure!(provider.requests.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn counts_media_and_instruction_only_input_without_fetching_locally() -> Result<()> {
    let mut provider =
        upstream(json!({"object":"response.input_tokens","input_tokens":12})).await?;
    let counter = counter(&provider.url, false, true)?;
    for input in [
        json!({"model":"fixed","instructions":"Count instructions only"}),
        json!({"model":"fixed","input":[{"role":"user","content":[{"type":"input_image","image_url":"https://example.invalid/image.png","detail":"high"},{"type":"input_file","file_id":"file-owned"}]}]}),
    ] {
        let (status, reply) = post(&counter, &input).await?;
        ensure!(status == StatusCode::OK, "media count: {status} {reply}");
        let (_, _, sent) = provider.requests.recv().await.context("media request")?;
        if input.get("input").is_none() {
            ensure!(sent.get("input").is_none());
        } else {
            ensure!(sent["input"][0]["content"] == input["input"][0]["content"]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn refuses_generation_controls_state_and_ambiguous_targets_before_egress() -> Result<()> {
    let mut provider = upstream(json!({"object":"response.input_tokens","input_tokens":1})).await?;
    let single = counter(&provider.url, false, true)?;
    for body in [
        json!({"input":"hello"}),
        json!({"model":"","input":"hello"}),
        json!({"model":"fixed","input":"hello","max_output_tokens":1}),
        json!({"model":"fixed","input":"hello","stream":false}),
        json!({"model":"fixed","input":"hello","previous_response_id":"resp_other"}),
        json!({"model":"fixed","input":"hello","conversation":"conv_other"}),
        json!({"model":"fixed","input":123}),
        json!({"model":"fixed","input":"hello","tools":[{"type":"function","name":"valid","parameters":{"type":"object"}},{}]}),
        json!({"model":"fixed","input":[{"type":"additional_tools","tools":[{}]}]}),
    ] {
        ensure!(post(&single, &body).await?.0 == StatusCode::BAD_REQUEST);
    }
    let ambiguous = counter(&provider.url, true, true)?;
    ensure!(
        post(&ambiguous, &json!({"model":"fixed","input":"hello"}))
            .await?
            .0
            == StatusCode::BAD_REQUEST
    );
    let authenticated = counter(&provider.url, false, false)?;
    ensure!(
        post(&authenticated, &json!({"model":"fixed","input":"hello"}))
            .await?
            .0
            == StatusCode::UNAUTHORIZED
    );
    ensure!(provider.requests.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn upstream_counts_require_a_valid_discriminator_and_nonnegative_integer() -> Result<()> {
    for reply in [
        json!({"object":"response.input_tokens","input_tokens":0}),
        json!({"object":"response.input_tokens","input_tokens":-1}),
        json!({"object":"response.input_tokens","input_tokens":1.5}),
        json!({"object":"response.input_tokens"}),
        json!({"object":"response","input_tokens":9}),
    ] {
        let provider = upstream(reply.clone()).await?;
        let status = post(
            &counter(&provider.url, false, true)?,
            &json!({"model":"fixed","input":"hello"}),
        )
        .await?
        .0;
        ensure!(
            status
                == if reply["input_tokens"] == 0 {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_GATEWAY
                }
        );
    }
    Ok(())
}
