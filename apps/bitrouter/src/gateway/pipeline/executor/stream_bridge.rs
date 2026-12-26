//! Complete Responses output and actual request provenance for the native SSE bridge.
//! <https://developers.openai.com/api/docs/guides/streaming-responses>

use super::responses_ws::Delivery;
use super::*;
use bitrouter_ai::conversion::protocol::SseEvent;

mod native_events;

#[derive(Default)]
struct Source {
    terminal: Option<serde_json::Value>,
    reasoning_streamed: bool,
    opened: std::collections::BTreeSet<u64>,
    done: std::collections::BTreeMap<u64, serde_json::Value>,
    scrubber: Option<UpstreamErrorScrubber>,
}

#[derive(Default)]
pub(super) struct BridgeCapture(Mutex<Source>);

impl BridgeCapture {
    fn source(&self) -> std::sync::MutexGuard<'_, Source> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn terminal(&self, event: &SseEvent) -> Result<()> {
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            return Ok(());
        };
        let event_type = json
            .get("type")
            .and_then(serde_json::Value::as_str)
            .or(event.event.as_deref());
        let mut source = self.source();
        if matches!(
            event_type,
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta")
        ) || (matches!(
            event_type,
            Some("response.output_item.added" | "response.output_item.done")
        ) && json
            .get("item")
            .and_then(|item| item.get("type"))
            .and_then(serde_json::Value::as_str)
            == Some("reasoning"))
        {
            source.reasoning_streamed = true;
        }
        match event_type {
            Some("response.output_item.added") => {
                if let Some(index) = json.get("output_index").and_then(serde_json::Value::as_u64) {
                    source.opened.insert(index);
                }
            }
            Some("response.output_item.done") => {
                if let (Some(index), Some(item)) = (
                    json.get("output_index").and_then(serde_json::Value::as_u64),
                    json.get("item"),
                ) {
                    source.done.insert(index, item.clone());
                }
            }
            Some("response.completed" | "response.incomplete") => {
                if let Some(mut response) = json.get_mut("response").map(serde_json::Value::take) {
                    // Codex's Responses-Lite stream sends complete items in .done
                    // frames and an empty terminal output. Preserve those final
                    // items, including calls and private reasoning, never deltas.
                    // https://github.com/openai/codex/blob/main/codex-rs/codex-api/src/sse/responses.rs
                    if response
                        .get("output")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(Vec::is_empty)
                        && (!source.opened.is_empty() || !source.done.is_empty())
                    {
                        let contiguous =
                            source.done.keys().copied().eq(0..source.done.len() as u64);
                        if !contiguous
                            || source
                                .opened
                                .iter()
                                .any(|index| !source.done.contains_key(index))
                        {
                            return Err(BitrouterError::UpstreamInvalidResponse {
                                message: "Codex Lite terminal has unfinished output items".into(),
                                usage: crate::gateway::model::protocol::OutboundAdapter::parse_response(
                                    &crate::gateway::model::protocol::responses::ResponsesAdapter,
                                    response.clone(),
                                )
                                .ok()
                                .and_then(|result| result.usage)
                                .map(Box::new),
                            });
                        }
                        response["output"] = serde_json::Value::Array(
                            std::mem::take(&mut source.done).into_values().collect(),
                        );
                    }
                    source.terminal = Some(response);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn complete(
        &self,
        executor: &HttpExecutor,
        target: &RoutingTarget,
        mut folded: GenerateResult,
    ) -> Result<GenerateResult> {
        if target.api_protocol != ApiProtocol::Responses {
            return Ok(folded);
        }
        let mut source = self.source();
        let Some(terminal) = source.terminal.take() else {
            return Ok(folded);
        };
        validate_nonstream_responses_terminal(&terminal)?;
        // The terminal response carries the full output, including private reasoning
        // items and provider tools omitted from the delta IR. Do not concatenate it
        // with deltas or certify the lossy delta projection as complete history.
        // https://developers.openai.com/api/reference/resources/responses/streaming-events
        if !terminal
            .get("output")
            .is_some_and(serde_json::Value::is_array)
        {
            // An incomplete terminal cannot bind the delta projection to its
            // provider state. Keep received usage, but certify neither its
            // private origin nor a continuation prefix.

            return Ok(folded);
        }
        let (adapter, _) = executor
            .dispatch
            .lookup(&target.api_protocol)
            .ok_or_else(|| HttpExecutor::no_dispatch_error(target))?;
        folded =
            parse_upstream_success(adapter.as_ref(), terminal).map_err(|error| {
                match &source.scrubber {
                    Some(scrubber) => scrubber.scrub_error(error),
                    None => error,
                }
            })?;

        Ok(folded)
    }
}

/// Outcome of one dispatch, before its HTTP status is examined.
enum Sent {
    Response(reqwest::Response),
    /// A WebSocket turn that needed no provider output.
    Prepared(StreamPartStream),
    Socket(Delivery),
}

impl HttpExecutor {
    pub(super) async fn execute_http_stream(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
        capture: Option<Arc<BridgeCapture>>,
    ) -> Result<StreamPartStream> {
        let named =
            super::tenancy::execution(ctx).filter(|execution| execution.named_output().is_some());
        if let Some(output) = named
            .as_ref()
            .and_then(|execution| execution.named_output())
        {
            output.select_target(target)?;
        }
        super::tenancy::prepare_google_chat(target, ctx).await?;
        let (adapter, transport) = self
            .dispatch
            .lookup(&target.api_protocol)
            .ok_or_else(|| Self::no_dispatch_error(target))?;

        Self::check_response_format(prompt, adapter, target)?;

        let mut error_scrubber = UpstreamErrorScrubber::new(None);
        error_scrubber.capture_target(target, ctx);
        error_scrubber.redactor.capture_prompt_continuity(prompt);
        error_scrubber.redactor.capture_prompt_tool_secrets(prompt);
        let url = transport.endpoint_url(&target.model_target(), true);
        let trace_headers = ctx.take_outbound_trace_headers();

        let managed = super::tenancy::has_execution(ctx);
        let (client, timeouts) = self.client_for(target, managed);
        if managed {
            // The guarded client is in use; IP-literal hosts never reach its resolver.
            self.egress
                .check_url(&url)
                .map_err(|error| BitrouterError::bad_request(error.to_string()))?;
        }
        let turn = ctx.extension::<super::responses_ws::Turn>();
        let websocket = turn
            .as_ref()
            .filter(|turn| reqwest::Url::parse(&url).is_ok_and(|url| turn.enabled(target, &url)))
            .map(|turn| (turn.clone(), self.upgrade_client(managed)));
        if websocket.is_none()
            && let Some(turn) = &turn
            && let Some(prepared) = turn.over_http()?
        {
            return Ok(prepared);
        }

        let mut http_source = if target.api_protocol == ApiProtocol::Responses {
            HttpSource::new(prompt, ctx)
        } else {
            None
        };
        let mut attempted_auth_refresh = false;
        let mut unaccepted = None;
        let (response, mut tenant_attempt) = loop {
            let mut body =
                self.render_execution_request(adapter.as_ref(), target, prompt, ctx, true)?;

            if self.needs_body_shaping(target, ctx)? {
                self.shape_request_body(&mut body, target, ctx)
                    .await
                    .map_err(|error| error_scrubber.scrub_error(error))?;
            }
            let continuation_substitution = apply_provider_continuation(&mut body, target, ctx)?;
            if let Some(continuation) = continuation_substitution {
                error_scrubber
                    .redactor
                    .add_replacement(continuation.native, continuation.public_or_redacted);
            }
            let request_input = RequestBuildInput {
                client: &client,

                url: &url,
                body: &body,
                exact_body: None,
                target,
                transport,
                ctx,
                trace_headers: trace_headers.as_ref(),
            };

            let applied = self
                .build_authenticated_request(&request_input)
                .await
                .map_err(|error| error_scrubber.scrub_error(error))?;
            let tenant_binding = applied.tenant_binding();
            let (mut request, authority, mut tenant_attempt) = applied.into_parts();
            if let Some(source) = &mut http_source {
                source.authenticated(&request, target, authority, prompt);
            }

            error_scrubber.capture_request_credentials(&request, target);
            let rejected_authorization = request
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .cloned();
            let mut native_attempt = None;
            let response = async {
                // An unaccepted turn was not billed, so it stays one dispatch.
                let started = unaccepted.take();
                if started.is_none() {
                    record_native_dispatch(prompt, target, ctx)?;
                }
                // Nothing is sent before admission, also on a new connection.
                let ready = match &websocket {
                    Some((turn, upgrade)) => {
                        use super::responses_ws::Opened;
                        super::tenancy::limit_time(&mut request, ctx);
                        let authority = match &tenant_binding {
                            Some(binding) => binding.connection_authority()?,
                            None => Vec::new(),
                        };
                        let opening =
                            turn.open(upgrade, &timeouts, &request, &body, &authority, started);
                        let opened = super::tenancy::socket(ctx, opening)
                            .await
                            .map_err(|error| error_scrubber.scrub_error(error))?;
                        match opened {
                            Opened::Ready(ready) => Some((turn, ready)),
                            Opened::Rejected(response) => return Ok(Sent::Response(response)),
                            Opened::Http => match turn.over_http()? {
                                Some(prepared) => return Ok(Sent::Prepared(prepared)),
                                None => None,
                            },
                        }
                    }
                    None => None,
                };
                // Reserve the send only now, so a handshake holds no capacity.
                let routing_guard = if super::tenancy::legacy_routing(ctx) {
                    Some(crate::tenancy::routing::admit(ctx, target)?)
                } else {
                    None
                };
                let admission = super::tenancy::admit_send(
                    tenant_binding.as_ref(),
                    &mut tenant_attempt,
                    &mut request,
                    target,
                    ctx,
                )
                .await?;
                native_attempt.clone_from(&admission.attempt_id);
                if let Some(guard) = routing_guard {
                    guard.sent()?;
                }
                if let Some((turn, ready)) = ready {
                    return super::tenancy::socket(ctx, turn.send(*ready))
                        .await
                        .map(Sent::Socket)
                        .map_err(|error| error_scrubber.scrub_error(error));
                }
                let named_output = named
                    .as_ref()
                    .and_then(|execution| execution.named_output());
                let send = admission.send(&client, request, target, true, ctx, &mut error_scrubber);
                // The progress floor covers the wait for response headers.
                let response = match named_output {
                    Some(output) => {
                        output.dispatched();
                        tokio::select! {
                            response = send => response,
                            () = output.stalled() => {
                                output.record_stall();
                                receipt::interrupted(&mut tenant_attempt);
                                Err(BitrouterError::UpstreamTimeout)
                            }
                        }
                    }
                    None => send.await,
                };
                response.map(Sent::Response)
            }
            .await?;
            // The status the provider reported. A WebSocket response has none.
            let (response, reported) = match response {
                Sent::Response(response) => {
                    let status = response.status().as_u16();
                    (response, Some(status))
                }
                Sent::Prepared(prepared) => return Ok(prepared),
                Sent::Socket(Delivery::Response(response)) => {
                    receipt::accepted(&mut tenant_attempt)?;
                    (response, None)
                }
                Sent::Socket(Delivery::Rejected(rejection)) => {
                    (rejection.response, rejection.status)
                }
                Sent::Socket(Delivery::Unaccepted { wait, rejection }) => {
                    if super::tenancy::resends(ctx) {
                        // Sending again is another attempt with its own permit.
                        let status = rejection.and_then(|rejection| rejection.status);
                        receipt::unaccepted(&mut tenant_attempt, status)?;
                        crate::tenancy::routing::unaccepted(ctx, target);
                        unaccepted = Some(wait);
                        continue;
                    }
                    match rejection {
                        Some(rejection) => (rejection.response, rejection.status),
                        None => {
                            receipt::unaccepted(&mut tenant_attempt, None)?;
                            crate::tenancy::routing::unaccepted(ctx, target);
                            return Err(super::responses_ws::disconnected());
                        }
                    }
                }
            };

            let status = response.status();
            if let Some(out) = named.as_ref().and_then(|e| e.named_output()) {
                out.status(status.as_u16());
            }
            if let Some(reported) = reported {
                receipt::status(
                    &mut tenant_attempt,
                    reported,
                    parse_retry_after(response.headers().get(reqwest::header::RETRY_AFTER)),
                )?;
            } else if !status.is_success() {
                receipt::unaccepted(&mut tenant_attempt, None)?;
                crate::tenancy::routing::unaccepted(ctx, target);
            }
            if !status.is_success() {
                crate::tenancy::routing::response_failed(
                    ctx,
                    target,
                    &classify_upstream_error(
                        status.as_u16(),
                        "",
                        parse_retry_after(response.headers().get(reqwest::header::RETRY_AFTER)),
                    ),
                );
            }
            let retry_after =
                parse_retry_after(response.headers().get(reqwest::header::RETRY_AFTER));
            if status.is_success() {
                if let Some(source) = &mut http_source {
                    source.binding = tenant_binding.clone();
                    source.attempt = native_attempt.clone();
                }
                if let Some(capture) = &capture {
                    let mut source = capture.source();
                    source.scrubber = Some(error_scrubber.clone());
                }
                break (response, tenant_attempt);
            }
            let text = response_body::read(response, ctx)
                .await
                .map_err(|error| error_scrubber.scrub_error(error))?;
            receipt::error_json_text(&mut tenant_attempt, &target.api_protocol, &text)?;
            if status == reqwest::StatusCode::UNAUTHORIZED
                && !attempted_auth_refresh
                && self
                    .refresh_auth_after_unauthorized(target, rejected_authorization.as_ref(), ctx)
                    .await
                    .map_err(|error| error_scrubber.scrub_error(error))?
            {
                attempted_auth_refresh = true;
                continue;
            }
            let scrubbed = error_scrubber.scrub_body(&text);
            return Err(classify_upstream_error(
                status.as_u16(),
                &scrubbed,
                retry_after,
            ));
        };

        // Parse the upstream SSE byte stream into canonical stream parts via
        // the protocol's stateful decoder.
        let mut decoder = adapter.stream_decoder();
        let protocol = adapter.protocol();
        let limit = response_body::limit(ctx);
        let cancellation = super::tenancy::cancellation(ctx)?;
        response_body::check_length(&response, limit).inspect_err(|error| {
            receipt::body_error(named.as_deref(), &mut tenant_attempt, error);
        })?;
        let output = named.as_ref().and_then(|e| e.named_output()).cloned();
        let byte_stream = response_body::bounded(response.bytes_stream(), limit);
        let operational = tenant_attempt
            .as_ref()
            .and_then(|permit| permit.operational())
            .cloned();
        #[cfg(feature = "server-tools")]
        let mut tool_turn = crate::tenancy::routing::tool_stream_turn(ctx, target);

        let stream = async_stream::stream! {
            use eventsource_stream::Eventsource;
            let mut terminal = false;
            // Shared delivery cannot expose a successful terminal before its
            // accounting fact commits. Retain only this one bounded part while
            // accepting a provider's trailing usage report and validating EOF.
            let mut held_terminal = None;
            let events = if named.is_some() {
                futures::future::Either::Left(native_events::stream(byte_stream,output))
            } else {
                futures::future::Either::Right(byte_stream.eventsource().map(|event| {
                    event.map(|frame| native_events::Frame {
                        event: (!frame.event.is_empty()).then_some(frame.event),
                        id: None,
                        data: frame.data,
                    }).map_err(|error| match error {
                        eventsource_stream::EventStreamError::Transport(error) => error,
                        other => stream_transport_error(false, &other),
                    })
                }))
            };
            futures::pin_mut!(events);
            // The progress floor applies to caller-addressed streams only.
            let stall = async {
                match named.as_ref().and_then(|execution| execution.named_output()) {
                    Some(output) => output.stalled().await,
                    None => std::future::pending().await,
                }
            };
            futures::pin_mut!(stall);
            loop {
                let event = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => {
                        drop(tenant_attempt.take());
                        yield Err(BitrouterError::UpstreamUnavailable);
                        return;
                    }
                    event = events.next() => event,
                    () = &mut stall => {
                        if let Some(output) = named.as_ref().and_then(|execution| execution.named_output()) {
                            output.record_stall();
                        }
                        receipt::interrupted(&mut tenant_attempt);
                        drop(tenant_attempt.take());
                        yield Err(BitrouterError::UpstreamTimeout);
                        return;
                    }
                };
                let Some(event) = event else { break };
                match event {
                    Ok(ev) => {
                        let native_event = ev.event.clone();
                        let native_id = ev.id;
                        let sse = SseEvent {
                            event: if named.is_some() {
                                ev.event.filter(|name| !name.is_empty()).or_else(|| Some("message".into()))
                            } else {
                                ev.event
                            },
                            data: ev.data,
                        };
                        match decoder.decode(&sse) {
                            Ok(parts) => {
                                if let Err(error) = receipt::batch(&tenant_attempt, &parts, held_terminal.is_some()).and_then(|()| receipt::event(&mut tenant_attempt, &protocol, &sse)) { drop(tenant_attempt.take()); yield Err(error); return; }
                                // The decoder accepted these counters even
                                // while completion awaits transport EOF.
                                if let Some(StreamPart::ResponseCompleted { usage: Some(usage), .. }) = decoder.pending_terminal() {
                                    yield Ok(StreamPart::Usage { usage });
                                }
                                if let Some(capture) = &capture
                                    && let Err(error) = capture.terminal(&sse) {
                                    drop(tenant_attempt.take()); yield Err(error_scrubber.scrub_error(error));
                                    return;
                                }
                                if let Some(source) = &mut http_source
                                    && let Err(error) = source.terminal(&sse)
                                {
                                    drop(tenant_attempt.take());
                                    yield Err(error_scrubber.scrub_error(error));
                                    return;
                                }
                                if let Some(execution) = &named {
                                    let output = match execution.check_named_delivery() {
                                        Ok(output) => output,
                                        Err(error) => { drop(tenant_attempt.take()); yield Err(error); return; },
                                    };
                                    let tail = decoder.presentation_tail();
                                    let failed = parts.iter().chain(&tail).any(|p| p.is_terminal() && !receipt::successful(p));
                                    if let Err(error) = output.native_frame(&sse.data, native_event, native_id, &parts, &tail, failed).await {
                                        receipt::interrupted(&mut tenant_attempt);
                                        drop(tenant_attempt.take()); yield Err(error); return;
                                    }
                                }
                                for p in parts {
                                    if matches!(p,StreamPart::UsageUnavailable)
                                        && let Err(error)=receipt::usage_unavailable(&mut tenant_attempt,&protocol,Some(&sse))
                                    {
                                        drop(tenant_attempt.take()); yield Err(error); return;
                                    }
                                    #[cfg(feature = "server-tools")]
                                    if let Some(turn) = &mut tool_turn { turn.observe(&p); }
                                    if let Some(source) = &mut http_source { source.delivered.observe(&p); }
                                    terminal |= p.is_terminal();
                                    if (tenant_attempt.is_some() || http_source.is_some()) && p.is_terminal() {
                                        // Received usage has independent custody from
                                        // the EOF/ACK-gated successful terminal.
                                        if let StreamPart::ResponseCompleted { usage: Some(usage), .. } = &p {
                                            yield Ok(StreamPart::Usage { usage: usage.clone() });
                                        }
                                        held_terminal = Some(p); continue;
                                    }
                                    yield Ok(p);
                                }
                            }
                            Err(e) => {
                                // Retain valid counts from this same event before
                                // persisting its failure or yielding to a caller.
                                let invalid_usage = matches!(&e, crate::gateway::model::error::ModelError::InvalidUsage { .. });
                                let reported = if invalid_usage { None } else { error_event_usage(&protocol, &sse, &e) };
                                if reported.is_some() || invalid_usage {
                                    // The same qualified source observation must
                                    // reach tenant evidence before its canonical
                                    // projection. Invalid content still leaves
                                    // the attempt unresolved; usage is no terminal.
                                    if let Err(error) = receipt::event(&mut tenant_attempt, &protocol, &sse) {
                                        drop(tenant_attempt.take()); yield Err(error);
                                        return;
                                    }
                                }
                                if invalid_usage
                                    && let Some(permit) = &mut tenant_attempt
                                    && permit.invalidate_usage().is_err()
                                {
                                    drop(tenant_attempt.take());
                                    yield Err(BitrouterError::Forbidden("tenant receipt evidence is unavailable".into()));
                                    return;
                                }
                                if matches!(&e, crate::gateway::model::error::ModelError::Provider { .. } | crate::gateway::model::error::ModelError::ProviderBadRequest { .. } | crate::gateway::model::error::ModelError::PolicyViolation { .. })
                                    && let Err(error) = (if reported.is_none() { receipt::event(&mut tenant_attempt, &protocol, &sse) } else { Ok(()) }).and_then(|()| receipt::complete(&mut tenant_attempt, false))
                                {
                                    drop(tenant_attempt.take());
                                    yield Err(error);
                                    return;
                                }
                                if let Some(execution) = &named
                                    && matches!(&e, crate::gateway::model::error::ModelError::Provider { .. } | crate::gateway::model::error::ModelError::ProviderBadRequest { .. } | crate::gateway::model::error::ModelError::PolicyViolation { .. })
                                {
                                    let output = match execution.check_named_delivery() {
                                        Ok(output) => output,
                                        Err(error) => { drop(tenant_attempt.take()); yield Err(error); return; },
                                    };
                                    output.record_native_error(&e);
                                    output.native_failed(sse.data.len()).await;
                                }
                                if let Some(output) = named.as_ref().and_then(|execution| execution.named_output()) {
                                    output.record_native_error(&e);
                                }
                                let mut error = classify_stream_decoder_error(e);
                                if let Some(reported) = reported {
                                    yield Ok(StreamPart::Usage { usage: reported.clone() });
                                    if let BitrouterError::UpstreamInvalidResponse { usage, .. } = &mut error { *usage = Some(Box::new(reported)); }
                                }
                                if named.is_some() { receipt::interrupted(&mut tenant_attempt); }
                                drop(tenant_attempt.take()); yield Err(error_scrubber.scrub_error(error));
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        if let Some(hop) = &operational {
                            if cancellation.is_cancelled() { hop.dropped(); }
                            else if matches!(error, BitrouterError::UpstreamTimeout | BitrouterError::Upstream { .. }) {
                                hop.transport_failed(matches!(error, BitrouterError::UpstreamTimeout));
                            }
                        }
                        if cancellation.is_cancelled() {
                            if named.is_some() { receipt::interrupted(&mut tenant_attempt); }
                        } else {
                            receipt::body_error(named.as_deref(), &mut tenant_attempt, &error);
                        }
                        drop(tenant_attempt.take()); yield Err(error_scrubber.scrub_error(error));
                        return;
                    }
                }
            }
            // Some adapters synthesize a canonical Finish at EOF. A named
            // execution requires a terminal in the original provider protocol.
            if let Some(output) = named.as_ref().and_then(|execution| execution.named_output())
                && !output.observed_native_terminal()
            {
                // Give usage validation priority over a missing native terminal:
                // a partial final snapshot must not retain an older paid total
                // merely because this native path refuses EOF first.
                match decoder.finish() {
                    Err(error @ crate::gateway::model::error::ModelError::InvalidUsage { .. }) => {
                        if let Err(error)=receipt::invalid_usage(&mut tenant_attempt) {
                            drop(tenant_attempt.take()); yield Err(error); return;
                        }
                        output.record_native_error(&error);
                        receipt::interrupted(&mut tenant_attempt);
                        drop(tenant_attempt.take());
                        yield Err(error_scrubber.scrub_error(classify_stream_decoder_error(error)));
                        return;
                    }
                    Ok(parts) => {
                        for part in parts {
                            if matches!(part,StreamPart::UsageUnavailable) {
                                if let Err(error)=receipt::usage_unavailable(&mut tenant_attempt,&protocol,None) {
                                    drop(tenant_attempt.take()); yield Err(error); return;
                                }
                                #[cfg(feature="server-tools")]
                                if let Some(turn)=&mut tool_turn {turn.observe(&part);}
                                if let Some(source)=&mut http_source {source.delivered.observe(&part);}
                                yield Ok(part);
                            }
                        }
                    }
                    // Missing native terminal is EOF attribution, not a new
                    // provider verdict. Earlier independently valid usage stays.
                    Err(_) => {}
                }
                output.record_upstream(bitrouter_ai::executions::FailureClass::UpstreamDisconnect);
                receipt::interrupted(&mut tenant_attempt);
                drop(tenant_attempt.take());
                yield Err(BitrouterError::UpstreamInvalidResponse { message: "upstream stream ended without a native terminal".into(), usage: None });
                return;
            }
            match decoder.finish() {
                Ok(parts) => {
                    if let Err(error) = receipt::batch(&tenant_attempt, &parts, held_terminal.is_some()) { drop(tenant_attempt.take()); yield Err(error); return; }
                    for p in parts {
                        if matches!(p,StreamPart::UsageUnavailable)
                            && let Err(error)=receipt::usage_unavailable(&mut tenant_attempt,&protocol,None)
                        {
                            drop(tenant_attempt.take()); yield Err(error); return;
                        }
                        #[cfg(feature = "server-tools")]
                        if let Some(turn) = &mut tool_turn { turn.observe(&p); }
                        if let Some(source) = &mut http_source { source.delivered.observe(&p); }
                        terminal |= p.is_terminal();
                        if (tenant_attempt.is_some() || http_source.is_some()) && p.is_terminal() {
                                        // Received usage has independent custody from
                                        // the EOF/ACK-gated successful terminal.
                                        if let StreamPart::ResponseCompleted { usage: Some(usage), .. } = &p {
                                            yield Ok(StreamPart::Usage { usage: usage.clone() });
                                        }
                                        held_terminal = Some(p); continue;
                                    }
                        yield Ok(p);
                    }
                }
                Err(e) => {
                    if matches!(&e, crate::gateway::model::error::ModelError::InvalidUsage { .. })
                        && let Some(permit) = &mut tenant_attempt
                        && permit.invalidate_usage().is_err()
                    {
                        drop(tenant_attempt.take());
                        yield Err(BitrouterError::Forbidden("tenant receipt evidence is unavailable".into()));
                        return;
                    }
                    if let Some(output) = named.as_ref().and_then(|execution| execution.named_output()) {
                        output.record_native_error(&e);
                        receipt::interrupted(&mut tenant_attempt);
                    }
                    drop(tenant_attempt.take()); yield Err(error_scrubber.scrub_error(classify_stream_decoder_error(e)));
                    return;
                }
            }
            if !terminal {
                if let Some(output) = named.as_ref().and_then(|execution| execution.named_output()) {
                    output.record_upstream(bitrouter_ai::executions::FailureClass::UpstreamError);
                    receipt::interrupted(&mut tenant_attempt);
                }
                drop(tenant_attempt.take()); yield Err(BitrouterError::UpstreamInvalidResponse { message: "upstream stream ended without a model terminal part".into(), usage: None });
                return;
            }
            if let Some(part) = &held_terminal
                && let Err(error) = receipt::complete(&mut tenant_attempt, receipt::successful(part))
            {
                drop(tenant_attempt.take());
                yield Err(error);
                return;
            }
            // Receipt completion is evidence, not publication authority. Preserve
            // 034's original terminal/EOF proof and raw replayability before the
            // exact actual-send permit leaves its producer.
            if let Some(source)=http_source {source.publish();}
            drop(tenant_attempt.take());
            #[cfg(feature = "server-tools")]
            if let (Some(turn), Some(part)) = (tool_turn, held_terminal.as_ref()) {
                turn.complete(receipt::successful(part));
            }
            if let Some(part) = held_terminal { yield Ok(part); }
        };

        Ok(Box::pin(
            crate::gateway::providers::google_chat::bind_stream(
                stream,
                super::tenancy::model_target(target, ctx)?,
            ),
        ))
    }
}

// Only a fixed-size terminal commitment and bounded provider ID survive an
// event. The normal 16MiB incremental ingress bound governs JSON decoding.
struct HttpSource {
    input: super::tenancy::http_continuation::Input,
    binding: Option<super::tenancy::BoundAuthentication>,
    attempt: Option<bitrouter_ai::tenancy::identity::AttemptId>,
    authority: Option<ContinuationAuthority>,
    allowed: bool,
    effort_bound: bool,
    delivered: bitrouter_ai::conversion::protocol::responses::StreamingAssistantTurnCommitment,
    terminal: Option<(
        String,
        Option<bitrouter_ai::conversion::protocol::responses::AssistantTurnCommitment>,
        bool,
    )>,
}
impl HttpSource {
    fn new(prompt: &Prompt, ctx: &PipelineContext) -> Option<Self> {
        Some(Self {
            input: super::tenancy::http_continuation::Input::new(prompt, ctx)?,
            binding: None,
            attempt: None,
            authority: None,
            allowed: false,
            effort_bound: false,
            delivered: Default::default(),
            terminal: None,
        })
    }
    fn authenticated(
        &mut self,
        request: &reqwest::Request,
        target: &RoutingTarget,
        authority: Option<ContinuationAuthority>,
        prompt: &Prompt,
    ) {
        let wire = super::executions::native_body(request, target);
        self.allowed = wire.as_ref().is_some_and(|body| {
            body.get("store") != Some(&serde_json::Value::Bool(false))
                && body.get("stream") == Some(&serde_json::Value::Bool(true))
        });
        self.effort_bound = wire.as_ref().is_some_and(|body| {
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .cloned()
                .unwrap_or(serde_json::Value::Null)
                == serde_json::to_value(prompt.params.reasoning_effort)
                    .unwrap_or(serde_json::Value::Null)
        });
        self.authority = authority;
    }
    fn terminal(&mut self, event: &SseEvent) -> Result<()> {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            return Ok(());
        };
        if !matches!(
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .or(event.event.as_deref()),
            Some("response.completed" | "response.incomplete")
        ) {
            return Ok(());
        }
        let response = value
            .get("response")
            .ok_or_else(|| BitrouterError::bad_request("HTTP continuation terminal missing"))?;
        let id = response
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 512)
            .ok_or_else(|| {
                BitrouterError::bad_request("HTTP continuation terminal identifier invalid")
            })?;
        if self.terminal.is_some() {
            return Err(BitrouterError::bad_request(
                "HTTP continuation terminal repeated",
            ));
        }
        self.terminal = Some((
            id.into(),
            bitrouter_ai::conversion::protocol::responses::output_replayable(response)
                .then(|| {
                    bitrouter_ai::conversion::protocol::responses::terminal_assistant_turn_commitment(
                        response,
                    )
                })
                .flatten(),
            response.get("store") == Some(&serde_json::Value::Bool(true)),
        ));
        Ok(())
    }
    fn publish(self) {
        if let (Some(binding), Some(attempt), Some(authority), Some((id, turn, stored))) =
            (self.binding, self.attempt, self.authority, self.terminal)
        {
            binding.record_http_source(
                self.input,
                attempt,
                &authority,
                Some(&id),
                super::tenancy::http_continuation::Output {
                    delivered: self.delivered.finish(),
                    reconstructible: turn,
                    stored: stored && self.allowed && self.effort_bound,
                },
            );
        }
    }
}

fn error_event_usage(
    protocol: &ApiProtocol,
    event: &SseEvent,
    error: &crate::gateway::model::error::ModelError,
) -> Option<bitrouter_ai::types::Usage> {
    use crate::gateway::model::error::ModelError;
    use bitrouter_ai::conversion::protocol::{chat_completions, responses};
    if let ModelError::InvalidResponse {
        usage: Some(usage), ..
    } = error
    {
        // The decoder qualified this terminal's identity and independently
        // checked its usage before projecting content. No arbitrary event parse.
        return Some(usage.as_ref().clone());
    }
    let body: serde_json::Value = serde_json::from_str(&event.data).ok()?;
    match protocol {
        ApiProtocol::ChatCompletions
            if matches!(
                error,
                ModelError::Provider { .. } | ModelError::PolicyViolation { .. }
            ) =>
        {
            let raw = body.get("usage")?;
            // A valid partial error observation must not become default output0.
            bitrouter_ai::conversion::protocol::usage::number(raw.get("completion_tokens")?)?;
            chat_completions::parse_usage(raw)
        }
        ApiProtocol::Responses
            if matches!(
                error,
                ModelError::Provider { .. }
                    | ModelError::ProviderBadRequest { .. }
                    | ModelError::PolicyViolation { .. }
            ) && body
                .get("type")
                .and_then(serde_json::Value::as_str)
                .or(event.event.as_deref())
                == Some("response.failed") =>
        {
            // Only this decoder path has validated failure identity and status.
            // InvalidResponse (including rejected post-terminal data) must not
            // overwrite usage from the response already observed.
            body.get("response")?
                .get("usage")
                .and_then(responses::parse_usage)
        }
        _ => None,
    }
}

#[cfg(test)]
mod lite_tests {
    use super::*;
    use crate::gateway::model::protocol::OutboundAdapter;
    use crate::gateway::model::protocol::responses::ResponsesAdapter;
    use bitrouter_ai::types::Content;

    fn event(value: serde_json::Value) -> SseEvent {
        SseEvent {
            event: None,
            data: value.to_string(),
        }
    }

    #[test]
    fn codex_lite_terminal_retains_complete_calls_and_reasoning() -> Result<()> {
        let capture = BridgeCapture::default();
        let items = [
            serde_json::json!({"type":"reasoning","id":"r1","summary":[],"encrypted_content":"fixture-only"}),
            serde_json::json!({"type":"function_call","id":"f1","call_id":"c1","name":"read","arguments":"{\"path\":\"seed.txt\"}"}),
        ];
        for (index, item) in items.iter().enumerate() {
            capture.terminal(&event(serde_json::json!({"type":"response.output_item.added","output_index":index,"item":item})))?;
            capture.terminal(&event(serde_json::json!({"type":"response.output_item.done","output_index":index,"item":item})))?;
        }
        capture.terminal(&event(serde_json::json!({"type":"response.completed","response":{"id":"resp_lite","status":"completed","output":[]}})))?;
        let terminal = capture
            .source()
            .terminal
            .clone()
            .ok_or_else(|| BitrouterError::internal("missing terminal"))?;
        let result = ResponsesAdapter.parse_response(terminal)?;
        assert!(
            result
                .content
                .iter()
                .any(|part| matches!(part, Content::Reasoning { .. }))
        );
        assert!(result.content.iter().any(|part| matches!(part, Content::ToolCall { name, arguments, .. } if name == "read" && arguments == "{\"path\":\"seed.txt\"}")));
        Ok(())
    }

    #[test]
    fn codex_lite_terminal_rejects_unfinished_items() -> Result<()> {
        let capture = BridgeCapture::default();
        capture.terminal(&event(serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"f1"}})))?;
        assert!(capture.terminal(&event(serde_json::json!({"type":"response.completed","response":{"id":"resp_lite","status":"completed","output":[]}}))).is_err());
        Ok(())
    }
}
