//! Native generation command and executor tests with injected I/O.
use std::io::{self, Cursor, Read, Write};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::IntoResponse;
use clap::Parser;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{command::ApiCommand, error::Error, target::TargetArgs};

#[derive(Parser)]
struct NativeArgs {
    #[command(flatten)]
    target: TargetArgs,
    #[command(subcommand)]
    command: ApiCommand,
}

impl NativeArgs {
    async fn execute(
        &self,
        endpoint: Option<&str>,
        credential: Option<&str>,
        stdin: &mut impl Read,
        stdout: &mut impl Write,
    ) -> Result<(), Error> {
        let client = self.target.client(endpoint, credential)?;
        self.command.execute(&client, stdin, stdout).await
    }
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Recorded {
    path: String,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
}

#[derive(Clone)]
struct PeerState {
    response: String,
    content_type: &'static str,
    status: StatusCode,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

struct Peer {
    endpoint: String,
    state: PeerState,
    task: tokio::task::JoinHandle<io::Result<()>>,
}

impl Peer {
    async fn new(
        response: String,
        content_type: &'static str,
        status: StatusCode,
    ) -> io::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let state = PeerState {
            response,
            content_type,
            status,
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            endpoint,
            state,
            task,
        })
    }

    async fn json(value: Value) -> io::Result<Self> {
        Self::new(value.to_string(), "application/json", StatusCode::OK).await
    }

    async fn sse(body: String) -> io::Result<Self> {
        Self::new(body, "text/event-stream", StatusCode::OK).await
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle(
    State(state): State<PeerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    state.requests.lock().await.push(Recorded {
        path: uri.path().to_owned(),
        method,
        headers,
        body,
    });
    (
        state.status,
        [(header::CONTENT_TYPE, state.content_type)],
        state.response,
    )
}

fn parse(args: &[&str]) -> Result<NativeArgs, clap::Error> {
    NativeArgs::try_parse_from(std::iter::once("bitrouter").chain(args.iter().copied()))
}

fn response(protocol: &str, status: &str) -> Value {
    match protocol {
        "responses" => {
            json!({"id":"r1","object":"response","model":"route","status":status,"output":[],"usage":null,"extension":{"retained":true}})
        }
        "messages" => {
            json!({"id":"m1","type":"message","role":"assistant","model":"route","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":1}})
        }
        _ => {
            json!({"id":"c1","object":"chat.completion","model":"route","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":null})
        }
    }
}

fn generation(protocol: &str) -> Vec<&str> {
    match protocol {
        "chat" => vec!["chat", "completions", "create"],
        "messages" => vec!["messages", "create"],
        _ => vec!["responses", "create"],
    }
}

fn event(name: &str, data: Value) -> String {
    format!("event: {name}\nid: evt-1\ndata: {data}\n\n")
}

fn delta(protocol: &str) -> String {
    match protocol {
        "responses" => event(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","delta":"héllo","extension":true}),
        ),
        "messages" => event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"héllo"},"extension":true}),
        ),
        _ => event(
            "message",
            json!({"id":"c1","object":"chat.completion.chunk","model":"route","choices":[{"index":0,"delta":{"content":"héllo","tool_calls":null},"finish_reason":"stop"}],"extension":true}),
        ),
    }
}

fn terminal(protocol: &str, status: &str) -> String {
    match protocol {
        "responses" => event(
            &format!("response.{status}"),
            json!({"type":format!("response.{status}"),"response":response(protocol, status)}),
        ),
        "messages" => event("message_stop", json!({"type":"message_stop"})),
        _ => "data: [DONE]\n\n".to_owned(),
    }
}

#[tokio::test]
async fn native_requests_and_json_output_match_each_protocol() -> TestResult {
    for protocol in ["responses", "messages", "chat"] {
        let native_response = response(protocol, "completed");
        let peer = Peer::json(native_response.clone()).await?;
        let mut args = generation(protocol);
        args.extend([
            "--model",
            "route",
            "--input",
            "hello",
            "--system",
            "be concise",
            "--max-tokens",
            "42",
            "--temperature",
            "0.2",
        ]);
        let cli = parse(&args)?;
        let mut output = Vec::new();
        cli.execute(
            Some(&peer.endpoint),
            Some("fixture-bearer"),
            &mut io::empty(),
            &mut output,
        )
        .await?;
        assert_eq!(serde_json::from_slice::<Value>(&output)?, native_response);
        let requests = peer.state.requests.lock().await;
        assert_eq!(requests.len(), 1);
        let sent = &requests[0];
        assert_eq!(sent.method, Method::POST);
        assert_eq!(sent.headers[header::AUTHORIZATION], "Bearer fixture-bearer");
        let body: Value = serde_json::from_slice(&sent.body)?;
        assert_eq!(body["model"], "route");
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["stream"], false);
        match protocol {
            "responses" => {
                assert_eq!(sent.path, "/v1/responses");
                assert_eq!(body["input"], "hello");
                assert_eq!(body["instructions"], "be concise");
                assert_eq!(body["max_output_tokens"], 42);
            }
            "messages" => {
                assert_eq!(sent.path, "/v1/messages");
                assert_eq!(body["system"], "be concise");
                assert_eq!(body["max_tokens"], 42);
            }
            _ => {
                assert_eq!(sent.path, "/v1/chat/completions");
                assert_eq!(body["messages"][0]["role"], "system");
                assert_eq!(body["max_completion_tokens"], 42);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn complete_bodies_from_stdin_and_files_keep_native_extensions() -> TestResult {
    for protocol in ["responses", "messages", "chat"] {
        let body = if protocol == "responses" {
            json!({"model":"route","input":[{"role":"user","content":"hello"}],"tools":[{"type":"function","name":"search","description":"test","parameters":{"type":"object"}}],"metadata":{"keep":true},"stream":false})
        } else if protocol == "chat" {
            json!({"model":"route","messages":[{"role":"user","content":"hello","tool_calls":[]}],"max_tokens":12,"metadata":{"keep":true},"stream":false})
        } else {
            json!({"model":"route","messages":[{"role":"user","content":"hello"}],"max_tokens":12,"metadata":{"keep":true},"stream":false})
        };
        let mut file = tempfile::NamedTempFile::new()?;
        write!(file, "{body}")?;
        for path in ["-", file.path().to_str().ok_or("non Unicode fixture path")?] {
            let peer = Peer::json(response(protocol, "completed")).await?;
            let mut args = generation(protocol);
            args.extend(["--body", path]);
            parse(&args)?
                .execute(
                    Some(&peer.endpoint),
                    None,
                    &mut Cursor::new(body.to_string()),
                    &mut Vec::new(),
                )
                .await?;
            let requests = peer.state.requests.lock().await;
            assert_eq!(requests.len(), 1);
            let sent: Value = serde_json::from_slice(&requests[0].body)?;
            for (key, value) in body.as_object().ok_or("body not object")? {
                assert_eq!(&sent[key], value, "native field {key}");
            }
            assert!(!requests[0].headers.contains_key(header::AUTHORIZATION));
        }
    }
    Ok(())
}

#[tokio::test]
async fn target_precedence_anonymous_and_endpoint_prefix() -> TestResult {
    let body = response("responses", "completed");
    let peer = Peer::json(body.clone()).await?;
    let prefix = format!("{}/prefix/v1", peer.endpoint);
    for (flags, expected) in [
        (vec![], Some("Bearer default-bearer")),
        (
            vec!["--api-key", "override-bearer"],
            Some("Bearer override-bearer"),
        ),
        (vec!["--anonymous"], None),
    ] {
        let mut args = vec![
            "--endpoint",
            &prefix,
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
        ];
        args.extend(flags);
        let cli = parse(&args)?;
        let mut output = Vec::new();
        cli.execute(
            Some("http://127.0.0.1:1"),
            Some("default-bearer"),
            &mut io::empty(),
            &mut output,
        )
        .await?;
        assert_eq!(serde_json::from_slice::<Value>(&output)?, body);
        let requests = peer.state.requests.lock().await;
        let sent = requests.last().ok_or("missing request")?;
        assert_eq!(sent.path, "/prefix/v1/responses");
        assert_eq!(sent.method, Method::POST);
        assert_eq!(
            sent.headers
                .get(header::AUTHORIZATION)
                .map(|header| header.to_str())
                .transpose()?,
            expected
        );
    }
    assert!(
        parse(&["responses", "create", "--model", "route", "--input", "hi"])?
            .target
            .client(None, None)
            .is_err()
    );
    assert!(
        parse(&[
            "--endpoint",
            "",
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi"
        ])?
        .target
        .client(Some(&peer.endpoint), None)
        .is_err()
    );
    assert!(
        parse(&[
            "--api-key",
            "",
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi"
        ])?
        .target
        .client(Some(&peer.endpoint), Some("fallback"))
        .is_err()
    );
    Ok(())
}

#[test]
fn clap_rejects_ambiguous_request_sources_and_missing_inputs() {
    for flag in [
        vec!["--model", "route"],
        vec!["--input", "hi"],
        vec!["--system", "system"],
        vec!["--max-tokens", "10"],
        vec!["--temperature", "0.3"],
        vec!["--stream"],
    ] {
        let mut args = vec!["responses", "create", "--body", "-"];
        args.extend(flag);
        assert!(parse(&args).is_err());
    }
    for args in [
        vec!["responses", "create"],
        vec!["messages", "create", "--model", "route"],
        vec![
            "--api-key",
            "key",
            "--anonymous",
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
        ],
        vec![
            "chat",
            "completions",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
            "--max-tokens",
            "0",
        ],
    ] {
        assert!(parse(&args).is_err());
    }
}

struct Unreadable;
impl Read for Unreadable {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("stdin must not be read"))
    }
}

#[tokio::test]
async fn invalid_inputs_fail_before_dispatch_and_do_not_read_implicit_stdin() -> TestResult {
    let peer = Peer::json(response("responses", "completed")).await?;
    for args in [
        vec![
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
            "--stream",
            "--output",
            "json",
        ],
        vec![
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
            "--output",
            "raw",
        ],
        vec![
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
            "--temperature",
            "NaN",
        ],
        vec!["messages", "create", "--model", "route", "--input", "hi"],
    ] {
        let result = parse(&args)?
            .execute(Some(&peer.endpoint), None, &mut Unreadable, &mut Vec::new())
            .await;
        assert!(matches!(result, Err(Error::Input(_))));
    }
    for body in [
        "[]",
        "not JSON",
        r#"{"input":"hi","stream":"yes"}"#,
        r#"{"model":"route","messages":"bad"}"#,
    ] {
        let result = parse(&["chat", "completions", "create", "--body", "-"])?
            .execute(
                Some(&peer.endpoint),
                None,
                &mut Cursor::new(body),
                &mut Vec::new(),
            )
            .await;
        assert!(result.is_err());
    }
    let too_large = vec![b' '; 16 * 1024 * 1024 + 1];
    let result = parse(&["responses", "create", "--body", "-"])?
        .execute(
            Some(&peer.endpoint),
            None,
            &mut Cursor::new(too_large),
            &mut Vec::new(),
        )
        .await;
    assert!(matches!(result, Err(Error::Input(_))));
    assert!(peer.state.requests.lock().await.is_empty());
    let error = parse(&["chat", "completions", "create", "--body", "-"])?
        .execute(
            Some(&peer.endpoint),
            None,
            &mut Cursor::new(r#"{"model":"route","messages":"private-prompt-marker"}"#),
            &mut Vec::new(),
        )
        .await
        .err()
        .ok_or("expected invalid native input")?;
    assert!(!format!("{error:?}").contains("private-prompt-marker"));
    parse(&["responses", "create", "--model", "route", "--input", "hi"])?
        .execute(Some(&peer.endpoint), None, &mut Unreadable, &mut Vec::new())
        .await?;
    Ok(())
}

#[tokio::test]
async fn streams_keep_event_metadata_extensions_and_explicit_terminal() -> TestResult {
    for protocol in ["responses", "messages", "chat"] {
        for output_mode in ["jsonl", "raw"] {
            let peer = Peer::sse(format!(
                "{}{}",
                delta(protocol),
                terminal(protocol, "completed")
            ))
            .await?;
            let mut args = generation(protocol);
            args.extend([
                "--model",
                "route",
                "--input",
                "hi",
                "--max-tokens",
                "12",
                "--stream",
                "--output",
                output_mode,
            ]);
            let mut output = Vec::new();
            parse(&args)?
                .execute(Some(&peer.endpoint), None, &mut io::empty(), &mut output)
                .await?;
            let output = String::from_utf8(output)?;
            if output_mode == "raw" {
                assert_eq!(output, "héllo");
            } else {
                let lines: Vec<Value> = output
                    .lines()
                    .map(serde_json::from_str)
                    .collect::<Result<_, _>>()?;
                assert_eq!(lines[0]["type"], "event");
                assert_eq!(lines[0]["id"], "evt-1");
                assert_eq!(lines[0]["data"]["extension"], true);
                assert_eq!(lines.last().ok_or("missing end")?["type"], "end");
                if protocol == "chat" {
                    assert!(lines[0]["data"]["choices"][0]["delta"]["tool_calls"].is_null());
                }
            }
            assert_eq!(peer.state.requests.lock().await.len(), 1);
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_incomplete_and_nonterminal_responses_never_report_success() -> TestResult {
    for status in ["failed", "incomplete", "queued", "in_progress"] {
        let peer = Peer::json(response("responses", status)).await?;
        let mut output = Vec::new();
        let result = parse(&["responses", "create", "--model", "route", "--input", "hi"])?
            .execute(Some(&peer.endpoint), None, &mut io::empty(), &mut output)
            .await;
        assert!(matches!(result, Err(Error::Generation(_))));
        assert_eq!(serde_json::from_slice::<Value>(&output)?["status"], status);
    }
    for status in ["failed", "incomplete"] {
        let peer = Peer::sse(terminal("responses", status)).await?;
        let mut output = Vec::new();
        let result = parse(&[
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
            "--stream",
        ])?
        .execute(Some(&peer.endpoint), None, &mut io::empty(), &mut output)
        .await;
        assert!(matches!(result, Err(Error::Generation(_))));
        assert!(String::from_utf8(output)?.contains(&format!("responses_{status}")));
        assert_eq!(peer.state.requests.lock().await.len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn raw_chat_rejects_ambiguous_choices_but_jsonl_retains_them() -> TestResult {
    let peer = Peer::sse(terminal("chat", "completed")).await?;
    let result = parse(&[
        "chat",
        "completions",
        "create",
        "--body",
        "-",
        "--output",
        "raw",
    ])?
    .execute(
        Some(&peer.endpoint),
        None,
        &mut Cursor::new(r#"{"model":"route","messages":[],"stream":true,"n":2}"#),
        &mut Vec::new(),
    )
    .await;
    assert!(matches!(result, Err(Error::Input(_))));
    assert!(peer.state.requests.lock().await.is_empty());
    for mode in ["raw", "jsonl"] {
        let chunk = event(
            "message",
            json!({
                "id":"c1","object":"chat.completion.chunk","model":"route",
                "choices":[{"index":1,"delta":{"content":"second"},"finish_reason":null}]
            }),
        );
        let peer = Peer::sse(format!("{chunk}{}", terminal("chat", "completed"))).await?;
        let mut output = Vec::new();
        let result = parse(&[
            "chat",
            "completions",
            "create",
            "--model",
            "route",
            "--input",
            "hi",
            "--stream",
            "--output",
            mode,
        ])?
        .execute(Some(&peer.endpoint), None, &mut io::empty(), &mut output)
        .await;
        if mode == "raw" {
            assert!(result.is_err());
            assert!(output.is_empty());
        } else {
            result?;
            assert!(String::from_utf8(output)?.contains("\"index\":1"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn truncated_malformed_and_error_streams_fail_without_replay() -> TestResult {
    for protocol in ["responses", "messages", "chat"] {
        for body in [
            delta(protocol),
            "data: not-json\n\n".to_owned(),
            event(
                "error",
                json!({"error":{"message":"secret service body","type":"upstream"}}),
            ),
        ] {
            let peer = Peer::sse(body).await?;
            let mut args = generation(protocol);
            args.extend([
                "--model",
                "route",
                "--input",
                "hi",
                "--max-tokens",
                "12",
                "--stream",
            ]);
            let mut output = Vec::new();
            let error = parse(&args)?
                .execute(Some(&peer.endpoint), None, &mut io::empty(), &mut output)
                .await
                .err()
                .ok_or("expected stream failure")?;
            let mut diagnostic = Vec::new();
            error.write_json(&mut diagnostic)?;
            assert!(!String::from_utf8(diagnostic)?.contains("secret service body"));
            assert!(!String::from_utf8(output)?.contains("\"type\":\"end\""));
            assert_eq!(peer.state.requests.lock().await.len(), 1);
        }
    }
    Ok(())
}

struct BrokenWriter;
impl Write for BrokenWriter {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "private path"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn service_errors_and_broken_output_stay_safe_and_do_not_retry() -> TestResult {
    let peer = Peer::new(
        json!({"error":{"message":"private service detail","type":"auth"}}).to_string(),
        "application/json",
        StatusCode::UNAUTHORIZED,
    )
    .await?;
    let cli = parse(&["responses", "create", "--model", "route", "--input", "hi"])?;
    let mut output = Vec::new();
    let error = cli
        .execute(
            Some(&peer.endpoint),
            Some("private bearer"),
            &mut io::empty(),
            &mut output,
        )
        .await
        .err()
        .ok_or("expected HTTP failure")?;
    let mut diagnostic = Vec::new();
    error.write_json(&mut diagnostic)?;
    let diagnostic: Value = serde_json::from_slice(&diagnostic)?;
    assert_eq!(diagnostic["error"]["status"], 401);
    assert!(!diagnostic.to_string().contains("private"));
    assert!(output.is_empty());
    assert_eq!(peer.state.requests.lock().await.len(), 1);
    let peer = Peer::sse(format!(
        "{}{}",
        delta("responses"),
        terminal("responses", "completed")
    ))
    .await?;
    let cli = parse(&[
        "responses",
        "create",
        "--model",
        "route",
        "--input",
        "hi",
        "--stream",
    ])?;
    let error = cli
        .execute(
            Some(&peer.endpoint),
            None,
            &mut io::empty(),
            &mut BrokenWriter,
        )
        .await
        .err()
        .ok_or("expected broken output")?;
    assert!(matches!(error, Error::Io(_)));
    let mut diagnostic = Vec::new();
    error.write_json(&mut diagnostic)?;
    assert!(!String::from_utf8(diagnostic)?.contains("private path"));
    assert_eq!(peer.state.requests.lock().await.len(), 1);
    Ok(())
}
