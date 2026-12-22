//! BitRouter gateway and operator command-line interface.

#[path = "main/local/mod.rs"]
mod local;

#[path = "main/acp_mcp.rs"]
mod acp_mcp;

#[cfg(windows)]
#[path = "main/windows.rs"]
mod windows;

fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--internal-acp-mcp")
    {
        if let Err(error) = acp_mcp::run() {
            eprintln!("ACP MCP worker: {error}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--internal-local-tool")
    {
        if let Err(error) = local::run() {
            eprintln!("local tool worker: {error}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(windows)]
    if let Err(error) = windows::prevent_stdio_inheritance() {
        eprintln!("error: failed to prepare CLI standard handles: {error}");
        std::process::exit(1);
    }
    bitrouter::run_cli();
}
