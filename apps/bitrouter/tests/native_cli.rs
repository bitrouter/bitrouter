//! Native API commands in the actual service executable, without a local daemon.

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn generation(protocol: &str) -> Vec<&str> {
    match protocol {
        "responses" => vec!["responses", "create"],
        "messages" => vec!["messages", "create"],
        _ => vec!["chat", "completions", "create"],
    }
}

fn endpoint(protocol: &str) -> &'static str {
    match protocol {
        "responses" => "/v1/responses",
        "messages" => "/v1/messages",
        _ => "/v1/chat/completions",
    }
}

fn response(protocol: &str, status: &str) -> Value {
    match protocol {
        "responses" => json!({
            "id":"r1", "object":"response", "model":"route",
            "status":status, "output":[], "extension":{"retained":true}
        }),
        "messages" => json!({
            "id":"m1", "type":"message", "role":"assistant", "model":"route",
            "content":[{"type":"text","text":"hello"}], "stop_reason":"end_turn",
            "usage":{"input_tokens":2,"output_tokens":1}
        }),
        _ => json!({
            "id":"c1", "object":"chat.completion", "model":"route",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]
        }),
    }
}

fn delta(protocol: &str) -> String {
    let data = match protocol {
        "responses" => json!({"type":"response.output_text.delta","delta":"héllo"}),
        "messages" => json!({
            "type":"content_block_delta", "index":0,
            "delta":{"type":"text_delta","text":"héllo"}
        }),
        _ => json!({
            "id":"c1", "object":"chat.completion.chunk", "model":"route",
            "choices":[{"index":0,"delta":{"content":"héllo"},"finish_reason":"stop"}]
        }),
    };
    let name = data["type"].as_str().unwrap_or("message");
    format!("event: {name}\nid: evt-1\ndata: {data}\n\n")
}

fn terminal(protocol: &str, status: &str) -> String {
    match protocol {
        "responses" => {
            let data = json!({
                "type":format!("response.{status}"),
                "response":response(protocol, status)
            });
            format!("event: response.{status}\ndata: {data}\n\n")
        }
        "messages" => "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into(),
        _ => "data: [DONE]\n\n".into(),
    }
}

fn home() -> Result<tempfile::TempDir> {
    let home = tempfile::tempdir()?;
    // Any attempt to load local service configuration or account state must fail.
    std::fs::write(home.path().join("bitrouter.yaml"), ":\n invalid: [")?;
    std::fs::create_dir_all(home.path().join("bitrouter"))?;
    std::fs::write(
        home.path().join("bitrouter/account-credentials.json"),
        "invalid account credentials",
    )?;
    std::fs::write(
        home.path().join("bitrouter/contexts.toml"),
        "invalid Control context",
    )?;
    Ok(home)
}

async fn run(home: &Path, args: &[&str], target: &str, stdin: Option<&[u8]>) -> Result<Output> {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_bitrouter"));
    command
        .env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("BITROUTER_HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("LOCALAPPDATA", home)
        .env("BITROUTER_ENDPOINT", target)
        .env("BITROUTER_API_KEY", "fixture-environment-bearer")
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    let mut child = command.spawn()?;
    tokio::time::timeout(Duration::from_secs(20), async {
        if let Some(input) = stdin {
            let mut pipe = child.stdin.take().context("child stdin")?;
            pipe.write_all(input).await?;
            pipe.shutdown().await?;
        }
        child.wait_with_output().await.context("native CLI process")
    })
    .await
    .context("native CLI timed out")?
}

async fn peer(protocol: &str, template: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(endpoint(protocol)))
        .respond_with(template)
        .expect(1)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn native_commands_send_one_request_without_loading_local_service_state() -> Result<()> {
    let home = home()?;
    for protocol in ["responses", "messages", "chat"] {
        let server = peer(
            protocol,
            ResponseTemplate::new(200).set_body_json(response(protocol, "completed")),
        )
        .await;
        let mut args = generation(protocol);
        args.extend([
            "--model",
            "route",
            "--input",
            "hello",
            "--system",
            "be brief",
            "--max-tokens",
            "12",
        ]);
        let output = run(home.path(), &args, &server.uri(), None).await?;
        ensure!(output.status.success(), "{protocol}: {output:?}");
        ensure!(output.stderr.is_empty(), "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout)?;
        ensure!(value["model"] == "route");
        let requests = server.received_requests().await.context("requests")?;
        ensure!(requests.len() == 1);
        let request = &requests[0];
        ensure!(
            request
                .headers
                .get("authorization")
                .context("authorization")?
                == "Bearer fixture-environment-bearer"
        );
        let body: Value = serde_json::from_slice(&request.body)?;
        ensure!(body["model"] == "route" && body["stream"] == false);
        match protocol {
            "responses" => {
                ensure!(body["input"] == "hello" && body["instructions"] == "be brief");
                ensure!(body["max_output_tokens"] == 12);
            }
            "messages" => {
                ensure!(body["messages"][0]["content"] == "hello");
                ensure!(body["system"] == "be brief" && body["max_tokens"] == 12);
            }
            _ => {
                ensure!(body["messages"][0]["role"] == "system");
                ensure!(body["messages"][1]["content"] == "hello");
                ensure!(body["max_completion_tokens"] == 12);
            }
        }
    }
    ensure!(!home.path().join("bitrouter.pid").exists());
    ensure!(!home.path().join("bitrouter.sock").exists());
    ensure!(!home.path().join("bitrouter.db").exists());
    ensure!(!home.path().join(".bro").exists());
    Ok(())
}

#[tokio::test]
async fn explicit_target_and_authorization_override_environment_without_fallback() -> Result<()> {
    let home = home()?;
    let unused = MockServer::start().await;
    let server = peer(
        "responses",
        ResponseTemplate::new(200).set_body_json(response("responses", "completed")),
    )
    .await;
    let output = run(
        home.path(),
        &[
            "responses",
            "--endpoint",
            &server.uri(),
            "--api-key",
            "fixture-explicit-bearer",
            "create",
            "--model",
            "route",
            "--input",
            "hello",
        ],
        &unused.uri(),
        None,
    )
    .await?;
    ensure!(output.status.success(), "{output:?}");
    let requests = server.received_requests().await.context("requests")?;
    ensure!(
        requests[0]
            .headers
            .get("authorization")
            .context("authorization")?
            == "Bearer fixture-explicit-bearer"
    );
    ensure!(
        unused
            .received_requests()
            .await
            .context("requests")?
            .is_empty()
    );
    let invalid = run(
        home.path(),
        &[
            "responses",
            "create",
            "--endpoint",
            "",
            "--model",
            "route",
            "--input",
            "hi",
        ],
        &unused.uri(),
        None,
    )
    .await?;
    ensure!(!invalid.status.success() && invalid.stdout.is_empty());
    ensure!(
        unused
            .received_requests()
            .await
            .context("requests")?
            .is_empty()
    );
    let refused = peer(
        "responses",
        ResponseTemplate::new(403).set_body_json(json!({"error":{"message":"refused"}})),
    )
    .await;
    let output = run(
        home.path(),
        &[
            "responses",
            "create",
            "--endpoint",
            &refused.uri(),
            "--model",
            "route",
            "--input",
            "hello",
        ],
        &unused.uri(),
        None,
    )
    .await?;
    ensure!(!output.status.success() && output.stdout.is_empty());
    ensure!(refused.received_requests().await.context("requests")?.len() == 1);
    ensure!(
        unused
            .received_requests()
            .await
            .context("requests")?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn native_help_exposes_shared_inputs_and_scoped_target_flags() -> Result<()> {
    let home = home()?;
    for protocol in ["responses", "messages", "chat"] {
        let mut args = generation(protocol);
        args.push("--help");
        let output = run(home.path(), &args, "http://unused.invalid", None).await?;
        ensure!(
            output.status.success() && output.stderr.is_empty(),
            "{output:?}"
        );
        let help = std::str::from_utf8(&output.stdout)?;
        for flag in [
            "--body",
            "--model",
            "--input",
            "--output",
            "--endpoint",
            "--anonymous",
        ] {
            ensure!(help.contains(flag), "{protocol} help omits {flag}: {help}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn oss_cli_rejects_cloud_root_and_exclusive_aliases_without_touching_credentials()
-> Result<()> {
    let home = home()?;
    let account_path = home.path().join("bitrouter/account-credentials.json");
    let account = std::fs::read(&account_path)?;
    let config = std::fs::read(home.path().join("bitrouter.yaml"))?;
    let server = MockServer::start().await;
    for leaf in [
        "login",
        "logout",
        "whoami",
        "api",
        "namespace",
        "keys",
        "usage",
        "requests",
        "billing",
        "policy",
        "budget",
        "preset",
        "byok",
    ] {
        let output = run(home.path(), &["cloud", leaf], &server.uri(), None).await?;
        ensure!(!output.status.success(), "cloud {leaf}: {output:?}");
        ensure!(output.stdout.is_empty(), "{output:?}");
        ensure!(
            std::str::from_utf8(&output.stderr)?.contains("unrecognized subcommand 'cloud'"),
            "{output:?}"
        );
    }
    for args in [
        vec!["login"],
        vec!["logout"],
        vec!["whoami"],
        vec!["api", "/v1/models"],
        vec!["namespace", "list"],
        vec!["keys", "list"],
        vec!["usage"],
        vec!["billing"],
        vec!["budget", "list"],
        vec!["preset", "list"],
        vec!["byok", "list"],
        vec!["providers", "login", "bitrouter"],
        vec!["providers", "login", "bitrouter", "--key-stdin"],
        vec![
            "providers",
            "login",
            "bitrouter",
            "--api-key",
            "brk_private.fixture",
        ],
        vec!["providers", "logout", "bitrouter"],
        vec!["init", "--yes", "--cloud-login"],
        vec!["init", "--yes", "--api-key", "brk_private.fixture"],
        vec![
            "init",
            "--yes",
            "--reset",
            "--provider",
            "bitrouter",
            "--provider-api-key",
            "brk_private.fixture",
        ],
    ] {
        let output = run(home.path(), &args, &server.uri(), None).await?;
        ensure!(!output.status.success(), "{args:?}: {output:?}");
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(
            !diagnostic.contains("brk_private.fixture"),
            "{args:?}: {output:?}"
        );
        ensure!(std::fs::read(&account_path)? == account);
        ensure!(std::fs::read(home.path().join("bitrouter.yaml"))? == config);
    }
    for args in [
        vec!["--help"],
        vec!["init", "--help"],
        vec!["providers", "login", "--help"],
    ] {
        let output = run(home.path(), &args, &server.uri(), None).await?;
        ensure!(output.status.success(), "{output:?}");
        let help = std::str::from_utf8(&output.stdout)?;
        ensure!(!help.contains("cloud login") && !help.contains("--cloud-login"));
        ensure!(
            !help
                .lines()
                .any(|line| line.trim_start().starts_with("cloud "))
        );
    }
    ensure!(
        server
            .received_requests()
            .await
            .context("requests")?
            .is_empty(),
        "rejected CLI workflows must not discover, authenticate or contact an API"
    );
    Ok(())
}

#[tokio::test]
async fn native_bodies_use_stdin_or_files_without_merging_or_file_expansion() -> Result<()> {
    let home = home()?;
    for protocol in ["responses", "messages", "chat"] {
        let server = peer(
            protocol,
            ResponseTemplate::new(200).set_body_json(response(protocol, "completed")),
        )
        .await;
        let body = if protocol == "responses" {
            json!({"model":"route","input":"@not-a-file","metadata":{"literal":"${NOT_EXPANDED}"}})
        } else if protocol == "chat" {
            // Chat's existing DTO emits its default empty tool_calls array.
            // Assert the supported typed shape, not byte-for-byte forwarding.
            json!({"model":"route","max_tokens":12,"messages":[{"role":"user","content":"@not-a-file","tool_calls":[]}]})
        } else {
            json!({"model":"route","max_tokens":12,"messages":[{"role":"user","content":"@not-a-file"}]})
        };
        let bytes = serde_json::to_vec(&body)?;
        let file = home.path().join("request.json");
        std::fs::write(&file, &bytes)?;
        let source = if protocol == "messages" {
            file.to_str().context("body path")?
        } else {
            "-"
        };
        let mut args = generation(protocol);
        args.extend(["--body", source, "--anonymous"]);
        let output = run(
            home.path(),
            &args,
            &server.uri(),
            (source == "-").then_some(bytes.as_slice()),
        )
        .await?;
        ensure!(output.status.success(), "{protocol}: {output:?}");
        let requests = server.received_requests().await.context("requests")?;
        ensure!(!requests[0].headers.contains_key("authorization"));
        let sent: Value = serde_json::from_slice(&requests[0].body)?;
        ensure!(sent["model"] == body["model"]);
        if protocol == "responses" {
            ensure!(sent["input"] == body["input"] && sent["metadata"] == body["metadata"]);
        } else {
            ensure!(sent["messages"] == body["messages"], "{protocol}: {sent}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn native_streams_render_jsonl_or_text_and_require_terminal_evidence() -> Result<()> {
    let home = home()?;
    for protocol in ["responses", "messages", "chat"] {
        for mode in ["jsonl", "raw"] {
            for complete in [true, false] {
                let stream = format!(
                    "{}{}",
                    delta(protocol),
                    if complete {
                        terminal(protocol, "completed")
                    } else {
                        String::new()
                    }
                );
                let server = peer(
                    protocol,
                    ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"),
                )
                .await;
                let mut args = generation(protocol);
                args.extend([
                    "--model",
                    "route",
                    "--input",
                    "hello",
                    "--max-tokens",
                    "12",
                    "--stream",
                    "--output",
                    mode,
                ]);
                let output = run(home.path(), &args, &server.uri(), None).await?;
                ensure!(
                    output.status.success() == complete,
                    "{protocol}/{mode}: {output:?}"
                );
                if mode == "raw" {
                    ensure!(output.stdout == "héllo".as_bytes(), "{output:?}");
                } else {
                    let text = std::str::from_utf8(&output.stdout)?;
                    let lines: Vec<Value> = text
                        .lines()
                        .map(serde_json::from_str)
                        .collect::<Result<_, _>>()?;
                    ensure!(lines[0]["type"] == "event" && lines[0]["id"] == "evt-1");
                    let last = lines.last().context("stream output")?;
                    ensure!((last["type"] == "end") == complete);
                }
                if complete {
                    ensure!(output.stderr.is_empty());
                } else {
                    let error: Value = serde_json::from_slice(&output.stderr)?;
                    ensure!(error["error"]["type"] == "incomplete_stream", "{error}");
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn native_failures_use_safe_stderr_without_response_pollution_or_retry() -> Result<()> {
    let home = home()?;
    for protocol in ["responses", "messages", "chat"] {
        for streaming in [false, true] {
            let body = json!({"error":{"type":"upstream","message":"private-service-marker"}});
            let template = if streaming {
                ResponseTemplate::new(200).set_body_raw(
                    format!("event: error\ndata: {body}\n\n"),
                    "text/event-stream",
                )
            } else {
                ResponseTemplate::new(401).set_body_json(body)
            };
            let server = peer(protocol, template).await;
            let mut args = generation(protocol);
            args.extend([
                "--model",
                "route",
                "--input",
                "private-input-marker",
                "--max-tokens",
                "12",
            ]);
            if streaming {
                args.push("--stream");
            }
            let output = run(home.path(), &args, &server.uri(), None).await?;
            ensure!(
                !output.status.success() && output.stdout.is_empty(),
                "{output:?}"
            );
            let text = std::str::from_utf8(&output.stderr)?;
            let error: Value = serde_json::from_str(text)?;
            ensure!(error["error"]["type"] == "gateway", "{error}");
            for private in [
                "private-service-marker",
                "private-input-marker",
                "fixture-environment-bearer",
            ] {
                ensure!(!text.contains(private));
            }
            ensure!(server.received_requests().await.context("requests")?.len() == 1);
        }
    }
    for status in ["failed", "incomplete"] {
        for streaming in [false, true] {
            let template = if streaming {
                ResponseTemplate::new(200)
                    .set_body_raw(terminal("responses", status), "text/event-stream")
            } else {
                ResponseTemplate::new(200).set_body_json(response("responses", status))
            };
            let server = peer("responses", template).await;
            let mut args = generation("responses");
            args.extend(["--model", "route", "--input", "hello"]);
            if streaming {
                args.push("--stream");
            }
            let output = run(home.path(), &args, &server.uri(), None).await?;
            ensure!(
                !output.status.success() && !output.stdout.is_empty(),
                "{output:?}"
            );
            let error: Value = serde_json::from_slice(&output.stderr)?;
            ensure!(error["error"]["type"] == "generation", "{error}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn native_commands_reject_control_contexts_formats_and_ambiguous_input_before_dispatch()
-> Result<()> {
    let home = home()?;
    let server = MockServer::start().await;
    for prefix in [
        vec!["--context", "missing-context"],
        vec!["--context", "local"],
        vec!["--human"],
        vec!["--json"],
        vec!["-H"],
    ] {
        let mut args = prefix;
        args.extend([
            "responses",
            "create",
            "--model",
            "route",
            "--input",
            "hello",
        ]);
        let output = run(home.path(), &args, &server.uri(), None).await?;
        ensure!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        let error: Value = serde_json::from_slice(&output.stderr)?;
        ensure!(error["error"]["type"] == "input", "{error}");
    }
    for args in [
        vec!["messages", "create", "--model", "route", "--input", "hi"],
        vec!["responses", "create", "--body", "-", "--input", "hi"],
        vec![
            "responses",
            "create",
            "--config",
            "bitrouter.yaml",
            "--model",
            "route",
            "--input",
            "hi",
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
    ] {
        let output = run(home.path(), &args, &server.uri(), None).await?;
        ensure!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
    }
    ensure!(
        server
            .received_requests()
            .await
            .context("requests")?
            .is_empty()
    );
    Ok(())
}
