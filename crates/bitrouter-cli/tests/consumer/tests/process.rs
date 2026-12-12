//! Real standalone CLI process coverage; std-only loopback fixture.
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_consumer-fixture"));
    command
        .env_remove("BITROUTER_ENDPOINT")
        .env_remove("BITROUTER_API_KEY");
    command
}

fn peer(
    content_type: &'static str,
    response: &'static str,
) -> std::io::Result<(String, std::thread::JoinHandle<std::io::Result<String>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error),
            }
        };
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut request = Vec::new();
        let mut bytes = [0; 4096];
        loop {
            let count = socket.read(&mut bytes)?;
            if count == 0 {
                return Err(std::io::Error::other("request ended before its body"));
            }
            request.extend_from_slice(&bytes[..count]);
            if let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + 4 + length {
                    break;
                }
            }
        }
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )?;
        String::from_utf8(request).map_err(std::io::Error::other)
    });
    Ok((endpoint, thread))
}

#[test]
fn binary_composes_help_host_command_and_safe_target_failure() -> TestResult {
    let help = command().arg("--help").output()?;
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout)?;
    assert!(help.contains("consumer-fixture"));
    assert!(help.contains("responses"));
    assert!(help.contains("fixture-info"));
    let own = command().arg("fixture-info").output()?;
    assert!(own.status.success());
    assert_eq!(own.stdout, b"{\"fixture\":true}\n");
    let missing = command().args(["models", "list"]).output()?;
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8(missing.stderr)?.contains("a gateway endpoint is required"));
    Ok(())
}

#[test]
fn binary_sends_stdin_native_body_with_host_injected_endpoint_and_key() -> TestResult {
    let (endpoint, server) = peer(
        "application/json",
        r#"{"id":"r1","object":"response","model":"route","status":"completed","output":[]}"#,
    )?;
    let mut child = command()
        .env("BITROUTER_ENDPOINT", &endpoint)
        .env("BITROUTER_API_KEY", "fixture-only-bearer")
        .args(["responses", "create", "--body", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin not piped")?.write_all(
        br#"{"model":"route","input":"hello","stream":false,"metadata":{"keep":true}}"#,
    )?;
    let output = child.wait_with_output()?;
    let request = server.join().map_err(|_| "server thread failed")??;
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8(output.stdout)?.contains("\"status\":\"completed\""));
    assert!(request.starts_with("POST /v1/responses "));
    assert!(request.contains("Bearer fixture-only-bearer"));
    assert!(request.contains("\"metadata\":{\"keep\":true}"));
    Ok(())
}

#[test]
fn binary_raw_truncation_is_failure_even_after_text() -> TestResult {
    for (generation, path, body) in [
        (
            vec!["responses", "create"],
            "/v1/responses",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        ),
        (
            vec!["messages", "create"],
            "/v1/messages",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
        ),
        (
            vec!["chat", "completions", "create"],
            "/v1/chat/completions",
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"route\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"stop\"}]}\n\n",
        ),
    ] {
        let (endpoint, server) = peer("text/event-stream", body)?;
        let output = command()
            .args(["--endpoint", &endpoint, "--anonymous"])
            .args(generation)
            .args([
                "--model",
                "route",
                "--input",
                "hello",
                "--max-tokens",
                "12",
                "--stream",
                "--output",
                "raw",
            ])
            .output()?;
        let request = server.join().map_err(|_| "server thread failed")??;
        assert!(request.starts_with(&format!("POST {path} ")));
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"partial");
        assert!(String::from_utf8(output.stderr)?.contains("incomplete_stream"));
    }
    Ok(())
}

#[test]
fn binary_native_stream_errors_exit_nonzero_without_private_diagnostics() -> TestResult {
    for generation in [
        vec!["responses", "create"],
        vec!["messages", "create"],
        vec!["chat", "completions", "create"],
    ] {
        let (endpoint, server) = peer(
            "text/event-stream",
            "event: error\ndata: {\"error\":{\"type\":\"upstream\",\"message\":\"private-body-marker\"}}\n\n",
        )?;
        let output = command()
            .env("BITROUTER_API_KEY", "private-bearer-marker")
            .args(["--endpoint", &endpoint])
            .args(generation)
            .args([
                "--model",
                "route",
                "--input",
                "hello",
                "--max-tokens",
                "12",
                "--stream",
            ])
            .output()?;
        let _ = server.join().map_err(|_| "server thread failed")??;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let diagnostic = String::from_utf8(output.stderr)?;
        assert!(diagnostic.contains("\"type\":\"gateway\""));
        assert!(!diagnostic.contains("private-body-marker"));
        assert!(!diagnostic.contains("private-bearer-marker"));
    }
    Ok(())
}
