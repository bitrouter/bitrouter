//! Caller-addressed executions with native output and a durable receipt.

use std::{collections::HashSet, pin::Pin};

use bitrouter_ai::executions::{
    CancelRequest, FenceRequest, Output, OutputData, PATH, Page, Protocol, Receipt, Routing,
    Submission, View,
    conversion::{Eligibility, ExecutionError, PreflightResponse, SourceChunk, Stage},
    valid_id,
};
use futures_core::Stream;
use futures_util::StreamExt;
use reqwest::{Response, StatusCode, header};
use serde::de::DeserializeOwned;
use url::Url;

use crate::{
    error::{Error as ClientError, ServiceFailure},
    stream::SseDecoder,
    transport,
};

use super::GatewayClient;

mod transcript;
use transcript::Transcript;

/// Failure to submit or read a named execution.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Request, stream validation or transport error.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// A structured error returned by the Executions service.
    #[error("executions service returned HTTP status {}", .0.status)]
    Service(Box<ServiceFailure<bitrouter_ai::executions::ApiError>>),
}

type Result<T> = std::result::Result<T, Error>;

/// The application events of one HTTP response. The stream is never reconnected.
pub type ExecutionStream = Pin<Box<dyn Stream<Item = Result<Event>> + Send>>;

/// Application events from a successful first submission.
#[derive(Debug)]
pub enum Event {
    /// One native output frame, possibly the terminal native event.
    Output(Output),
    /// Terminal model failure. The stream remains readable for receipt recovery.
    ExecutionError(ExecutionError),
    /// Opted-in original provider bytes. Reconcile them against the final receipt.
    SourceEvidence(SourceChunk),
    /// The durably committed receipt for the submitted execution.
    Receipt(Box<Receipt>),
}

/// Response to a named submission.
pub enum Submitted {
    /// First admission. Continue reading after native output ends to get its receipt.
    Opened(Opened),
    /// The same execution already exists. Query its original ID for status and facts.
    Existing,
}

impl Submitted {
    /// Validate the reply to a single PUT sent by a caller-owned HTTP transport.
    /// The transport must disable automatic redirects and retries.
    ///
    /// # Errors
    ///
    /// Reports service errors, invalid Location, unexpected media types or malformed metadata.
    pub async fn from_response(
        response: Response,
        id: &str,
        protocol: Protocol,
        stream: bool,
        options: &super::TransportOptions,
    ) -> Result<Self> {
        Self::reply(response, id, protocol, stream, None, options).await
    }

    /// Validate a PUT response using the original submission's evidence opt-in.
    ///
    /// # Errors
    ///
    /// An unsolicited evidence event, invalid terminal or missing receipt fails the stream.
    pub async fn from_submission_response(
        response: Response,
        id: &str,
        submission: &Submission,
        options: &super::TransportOptions,
    ) -> Result<Self> {
        let stream = stream_mode(submission)?;
        Self::reply(
            response,
            id,
            submission.input.protocol,
            stream,
            Some(submission),
            options,
        )
        .await
    }

    async fn reply(
        response: Response,
        id: &str,
        protocol: Protocol,
        stream: bool,
        submission: Option<&Submission>,
        options: &super::TransportOptions,
    ) -> Result<Self> {
        match response.status() {
            StatusCode::CREATED | StatusCode::SEE_OTHER => {
                validate_location(&response, response.url(), id)?;
            }
            status if status.is_success() => {
                return Err(ClientError::Response("unexpected execution submission status").into());
            }
            _ => return Err(execution_error(response, options.max_response_bytes).await),
        }
        if response.status() == StatusCode::SEE_OTHER {
            return Ok(Submitted::Existing);
        }
        if !transport::has_content_type(&response, "text/event-stream") {
            return Err(
                ClientError::Response("execution submission requires text/event-stream").into(),
            );
        }
        let mut values = response
            .headers()
            .get_all(bitrouter_ai::executions::ACCEPTED_AT_HEADER)
            .iter();
        let accepted_at = values
            .next()
            .map(|value| {
                value
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|_| ClientError::Response("invalid execution admission timestamp"))
            })
            .transpose()?;
        if values.next().is_some() {
            return Err(ClientError::Response("ambiguous execution admission timestamp").into());
        }
        Ok(Submitted::Opened(Opened {
            accepted_at,
            events: decode(
                response,
                protocol,
                stream,
                Transcript::new(id, protocol, submission),
                options.max_event_bytes,
                options.max_response_bytes,
            ),
        }))
    }
}
/// First submission stream with optional lifecycle admission metadata.
pub struct Opened {
    events: ExecutionStream,
    accepted_at: Option<String>,
}

impl Opened {
    /// Original admission decision time, when the service exposes lifecycle evidence.
    pub fn accepted_at(&self) -> Option<&str> {
        self.accepted_at.as_deref()
    }
}

impl Stream for Opened {
    type Item = Result<Event>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.events.as_mut().poll_next(cx)
    }
}

/// Build a caller-addressed PUT URL from a configured gateway origin or service prefix.
///
/// # Errors
///
/// Rejects invalid service endpoints and execution IDs.
pub fn submission_url(endpoint: &str, id: &str) -> Result<String> {
    if !valid_id(id) {
        return Err(ClientError::Request("invalid execution ID").into());
    }
    super::endpoint_url(endpoint)?
        .join(&format!("{PATH}/{id}"))
        .map(String::from)
        .map_err(|_| ClientError::Options("invalid service path").into())
}

/// Material HTTP fields in a Messages submission.
#[derive(Clone, Debug, Default)]
pub struct MessagesHeaders {
    /// Anthropic API version, when sent.
    pub version: Option<String>,
    /// Anthropic beta values in wire order.
    pub beta: Vec<String>,
}

impl GatewayClient {
    /// Check an ordered list of exact deployments without dispatching or claiming an ID.
    /// Use the same submission and Messages headers for preflight and PUT. Private
    /// evidence is a submit-only option and is omitted from the preview.
    ///
    /// # Errors
    ///
    /// Reports invalid target lists, service refusals and replies that do not
    /// correspond one-to-one with the submitted list.
    pub async fn preflight_execution(
        &self,
        submission: &Submission,
        messages: Option<&MessagesHeaders>,
    ) -> Result<PreflightResponse> {
        let Some(routing @ Routing::Targets { targets }) = submission.routing.as_ref() else {
            return Err(ClientError::Request("preflight requires explicit deployments").into());
        };
        let mut seen = HashSet::new();
        if !(1..=bitrouter_ai::tenancy::ordered::MAX_ATTEMPTS).contains(&targets.len())
            || !targets.iter().all(|t| !t.is_empty() && seen.insert(t))
        {
            return Err(ClientError::Request("invalid preflight target list").into());
        }
        // Borrow the original RawValue. A preview can be repeated for several
        // target batches without copying or re-parsing a large native request.
        #[derive(serde::Serialize)]
        struct Preview<'a> {
            spec_version: bitrouter_ai::executions::Version,
            input: &'a bitrouter_ai::executions::Input,
            routing: &'a Routing,
            #[serde(skip_serializing_if = "Option::is_none")]
            limits: Option<&'a bitrouter_ai::executions::Limits>,
            #[serde(
                skip_serializing_if = "bitrouter_ai::executions::conversion::ProtocolPolicy::is_default"
            )]
            protocol_policy: bitrouter_ai::executions::conversion::ProtocolPolicy,
        }
        let preview = Preview {
            spec_version: submission.spec_version,
            input: &submission.input,
            routing,
            limits: submission.limits.as_ref(),
            protocol_policy: submission.protocol_policy,
        };
        let response = self
            .http
            .post(self.url(&format!("{PATH}/preflight"))?)
            .header(header::ACCEPT, "application/json")
            .headers(messages_headers(submission.input.protocol, messages)?)
            .json(&preview)
            .send()
            .await
            .map_err(ClientError::transport)?;
        let preview: PreflightResponse =
            read_json(response, self.options.max_response_bytes).await?;
        if preview.results.len() != targets.len()
            || !preview
                .results
                .iter()
                .zip(targets)
                .all(|(row, target)| row.deployment == *target && valid_decision(row, submission))
        {
            return Err(ClientError::Response("invalid execution preflight decisions").into());
        }
        Ok(preview)
    }
    /// Submit the supplied input once to the given execution URI.
    ///
    /// # Errors
    ///
    /// Returns a client error on invalid input, a non-conforming response, or
    /// service/transport failure. Query the same ID after an ambiguous result.
    pub async fn put_execution(
        &self,
        id: &str,
        submission: &Submission,
        messages: Option<&MessagesHeaders>,
    ) -> Result<Submitted> {
        let url = self.execution_url(id)?;
        let headers = messages_headers(submission.input.protocol, messages)?;
        let stream = stream_mode(submission)?;
        let response = self
            .http
            .put(url.clone())
            .header(header::ACCEPT, "text/event-stream")
            .headers(headers)
            .json(submission)
            .send()
            .await
            .map_err(ClientError::transport)?;
        Submitted::reply(
            response,
            id,
            submission.input.protocol,
            stream,
            Some(submission),
            &self.options,
        )
        .await
    }

    /// Get the latest state of a named execution using current read authority.
    ///
    /// # Errors
    ///
    /// Returns a client error on invalid ID, invalid response, or service/transport failure.
    pub async fn get_execution(&self, id: &str) -> Result<View> {
        let response = self
            .http
            .get(self.execution_url(id)?)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(ClientError::transport)?;
        self.execution_view(id, response).await
    }

    /// Prevent first admission of this execution ID, or return the original admission's state.
    ///
    /// # Errors
    ///
    /// Returns a client error on invalid ID, invalid response, or service/transport failure.
    pub async fn fence_execution(&self, id: &str) -> Result<View> {
        if !valid_id(id) {
            return Err(ClientError::Request("invalid execution ID").into());
        }
        let response = self
            .http
            .put(self.url(&format!("{PATH}/{id}/fence"))?)
            .header(header::ACCEPT, "application/json")
            .json(&FenceRequest::default())
            .send()
            .await
            .map_err(ClientError::transport)?;
        self.execution_view(id, response).await
    }

    /// Cancel this caller's running execution, or return the state it already
    /// reached. A cancelled receipt carries the provider usage reported before
    /// the cancel, and `caller_cancelled` failure evidence.
    ///
    /// # Errors
    ///
    /// Returns a client error on invalid ID, invalid response, or service/transport failure.
    pub async fn cancel_execution(&self, id: &str) -> Result<View> {
        if !valid_id(id) {
            return Err(ClientError::Request("invalid execution ID").into());
        }
        let response = self
            .http
            .put(self.url(&format!("{PATH}/{id}/cancel"))?)
            .header(header::ACCEPT, "application/json")
            .json(&CancelRequest::default())
            .send()
            .await
            .map_err(ClientError::transport)?;
        self.execution_view(id, response).await
    }

    /// Read a page of the optional execution receipt feed.
    ///
    /// # Errors
    ///
    /// Returns a client error on invalid limits, invalid response, or
    /// service/transport failure. A deployment may disable this feed.
    pub async fn execution_feed(&self, after: Option<&str>, limit: u8) -> Result<Page> {
        if !(1..=100).contains(&limit) {
            return Err(ClientError::Request("execution feed limit must be 1 through 100").into());
        }
        let mut url = self.url(PATH)?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", &limit.to_string());
            if let Some(cursor) = after {
                query.append_pair("after", cursor);
            }
        }
        let response = self
            .http
            .get(url)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(ClientError::transport)?;
        let page: Page = read_json(response, self.options.max_response_bytes).await?;
        if page.next_cursor.is_empty()
            || page.items.len() > usize::from(limit)
            || !page
                .items
                .iter()
                .all(|item| valid_id(&item.execution_id) && item.matches(&item.execution_id))
        {
            return Err(ClientError::Response("invalid execution feed page").into());
        }
        Ok(page)
    }

    fn execution_url(&self, id: &str) -> Result<Url> {
        if !valid_id(id) {
            return Err(ClientError::Request("invalid execution ID").into());
        }
        Ok(self.url(&format!("{PATH}/{id}"))?)
    }

    async fn execution_view(&self, id: &str, response: Response) -> Result<View> {
        let view: View = read_json(response, self.options.max_response_bytes).await?;
        if !view.matches(id) {
            return Err(ClientError::Response("invalid execution view").into());
        }
        Ok(view)
    }
}

fn messages_headers(
    protocol: Protocol,
    messages: Option<&MessagesHeaders>,
) -> Result<header::HeaderMap> {
    let mut headers = header::HeaderMap::new();
    if let Some(messages) = messages {
        if protocol != Protocol::Messages {
            return Err(ClientError::Request("Messages headers require Messages input").into());
        }
        let value = |text: &str| {
            header::HeaderValue::from_str(text)
                .map_err(|_| ClientError::Request("invalid Messages header"))
        };
        if let Some(version) = &messages.version {
            headers.insert("anthropic-version", value(version)?);
        }
        for beta in &messages.beta {
            headers.append("anthropic-beta", value(beta)?);
        }
    }
    Ok(headers)
}

fn stream_mode(submission: &Submission) -> Result<bool> {
    #[derive(serde::Deserialize)]
    struct NativeMode {
        #[serde(default)]
        stream: bool,
    }
    let mode: NativeMode = serde_json::from_str(submission.input.body.as_json())
        .map_err(|_| ClientError::Request("invalid native execution mode"))?;
    Ok(mode.stream)
}

fn valid_decision(row: &Eligibility, submission: &Submission) -> bool {
    match &row.error {
        None => {
            row.eligible
                && submission
                    .protocol_policy
                    .permits(submission.input.protocol, row.target_protocol)
        }
        Some(error) => {
            !row.eligible
                && error.valid()
                && error.attempt_id.is_none()
                && matches!(error.stage, Stage::Admission | Stage::RequestConversion)
        }
    }
}

async fn execution_error(response: Response, limit: usize) -> Error {
    Error::Service(transport::service_failure(response, limit).await)
}

async fn read_json<T: DeserializeOwned>(response: Response, limit: usize) -> Result<T> {
    if !response.status().is_success() {
        return Err(execution_error(response, limit).await);
    }
    if response.status() != StatusCode::OK
        || !transport::has_content_type(&response, "application/json")
    {
        return Err(
            ClientError::Response("execution read requires HTTP 200 and application/json").into(),
        );
    }
    serde_json::from_slice(&transport::body(response, limit).await?)
        .map_err(|_| ClientError::Response("invalid execution response envelope").into())
}

fn validate_location(response: &Response, url: &Url, id: &str) -> Result<()> {
    // Location is identity metadata. Never forward a credential by redirecting.
    // https://www.rfc-editor.org/rfc/rfc9110.html#section-10.2.2
    let mut values = response.headers().get_all(header::LOCATION).iter();
    let location = values.next().and_then(|value| value.to_str().ok());
    if !valid_id(id)
        || !url.path().ends_with(&format!("/{PATH}/{id}"))
        || values.next().is_some()
        || !location.is_some_and(|value| value == format!("/{PATH}/{id}") || value == url.path())
    {
        return Err(
            ClientError::Response("execution Location does not name the original ID").into(),
        );
    }
    Ok(())
}

fn decode(
    response: Response,
    protocol: Protocol,
    stream: bool,
    mut transcript: Transcript,
    event_limit: usize,
    response_limit: usize,
) -> ExecutionStream {
    Box::pin(async_stream::try_stream! {
        let mut chunks = response.bytes_stream();
        // A complete JSON body can be larger than an individual streaming
        // event. The outer decoder still caps every allocation; enforce the
        // independent native body and event limits after identifying the frame.
        let limit = if stream { event_limit } else {
            event_limit.max(response_limit.saturating_add(1024))
        };
        let mut decoder = SseDecoder::new(limit);
        let mut terminal = false;
        let mut receipt = false;
        while let Some(chunk) = chunks.next().await {
            for byte in chunk.map_err(ClientError::transport)? {
                let Some(frame) = decoder.accept(byte)? else { continue };
                match frame.event.as_str() {
                    "output" if !terminal && !receipt => {
                        let output: Output = serde_json::from_str(&frame.data)
                            .map_err(|_| ClientError::Response("invalid execution output envelope"))?;
                        if !output.valid_for(protocol, stream) {
                            Err(ClientError::Response("invalid execution output or terminal"))?;
                        }
                        if !stream && matches!(&output.data, OutputData::Json(body)
                            if body.as_json().len() > response_limit) {
                            Err(ClientError::Limit)?;
                        }
                        terminal = output.terminal.is_some();
                        yield Event::Output(output);
                    }
                    "receipt" if terminal && !receipt => {
                        if frame.size > event_limit {
                            Err(ClientError::Limit)?;
                        }
                        let facts: Receipt = serde_json::from_str(&frame.data)
                            .map_err(|_| ClientError::Response("invalid execution receipt envelope"))?;
                        if !transcript.matches(&facts) {
                            Err(ClientError::Response("invalid execution receipt identity or facts"))?;
                        }
                        receipt = true;
                        yield Event::Receipt(Box::new(facts));
                    }
                    "execution_error" if !terminal && !receipt => {
                        if frame.size > event_limit { Err(ClientError::Limit)?; }
                        let error: ExecutionError = serde_json::from_str(&frame.data)
                            .map_err(|_| ClientError::Response("invalid execution error envelope"))?;
                        transcript.terminal_error(&error)?;
                        terminal = true;
                        yield Event::ExecutionError(error);
                    }
                    "source_evidence" if transcript.opted_in() && !receipt => {
                        if frame.size > event_limit { Err(ClientError::Limit)?; }
                        let chunk: SourceChunk = serde_json::from_str(&frame.data)
                            .map_err(|_| ClientError::Response("invalid execution evidence envelope"))?;
                        transcript.chunk(&chunk)?;
                        yield Event::SourceEvidence(chunk);
                    }
                    _ => Err(ClientError::Response("unexpected execution stream event"))?,
                }
            }
        }
        decoder.finish_attachment()?;
        if !terminal {
            Err(ClientError::Response("execution output ended before native terminal"))?;
        }
        if !receipt {
            Err(ClientError::Response("execution stream ended before durable receipt"))?;
        }
    })
}
