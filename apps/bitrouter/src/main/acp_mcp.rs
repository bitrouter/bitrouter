//! Private stdio relay. Its single-use socket grant is supplied by the ACP host.
use std::io::{BufRead, BufReader, Write};

use anyhow::{Context, Result, ensure};

pub(super) fn run() -> Result<()> {
    let address: std::net::SocketAddr = std::env::var("BITROUTER_ACP_BRIDGE_ADDRESS")?.parse()?;
    ensure!(address.ip().is_loopback(), "ACP bridge must be local");
    let token = std::env::var("BITROUTER_ACP_BRIDGE_TOKEN")?;
    let mut socket =
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(5))?;
    serde_json::to_writer(&mut socket, &serde_json::json!({"token":token}))?;
    socket.write_all(b"\n")?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let input = std::io::stdin();
    let mut input = input.lock();
    let output = std::io::stdout();
    let mut output = output.lock();
    loop {
        let mut line = Vec::new();
        std::io::Read::take(&mut input, 1024 * 1024 + 1).read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(());
        }
        ensure!(
            line.len() <= 1024 * 1024 && line.last() == Some(&b'\n'),
            "MCP request exceeds limit"
        );
        let request: serde_json::Value = serde_json::from_slice(&line)?;
        socket.write_all(&line)?;
        socket.flush()?;
        if request.get("id").is_none() {
            continue;
        }
        line.clear();
        std::io::Read::take(&mut reader, 1024 * 1024 + 1)
            .read_until(b'\n', &mut line)
            .context("ACP host disconnected")?;
        ensure!(
            !line.is_empty() && line.len() <= 1024 * 1024 && line.last() == Some(&b'\n'),
            "invalid ACP bridge response"
        );
        output.write_all(&line)?;
        output.flush()?;
    }
}
