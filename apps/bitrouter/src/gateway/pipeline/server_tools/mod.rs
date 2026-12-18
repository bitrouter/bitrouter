//! Server-side tool loop — BitRouter as the tool executor.
//!
//! BitRouter injects tools into an outbound `Prompt`, intercepts the model's
//! calls to them, executes them itself, feeds the results back, and re-calls
//! the upstream — looping until the model stops calling router-owned tools,
//! all behind a single caller-visible response. A router tool looks like an
//! ordinary function tool to the upstream provider and like a server-resolved
//! tool to the caller.
//!
//! [`toolset::RouterToolset`] is the provider-agnostic executor seam; the MCP
//! implementation bridges the [`crate::gateway::mcp`] routing module (an MCP *client*
//! consuming upstream MCP servers) into the LLM request loop.
//!
//! Per crate guideline 2, this module does not `pub use` from its submodules;
//! downstream reaches types directly (e.g. `server_tools::toolset::RouterToolset`).

pub mod advisor;
pub mod approval;
pub mod candidate;
pub mod classify;
pub mod config;
pub mod declarations;
pub mod fusion;
pub mod loop_controller;
pub mod mcp_toolset;
pub mod nested;
pub mod sandbox;
#[cfg(test)]
pub(crate) mod scripted;
pub mod stream;
pub mod sub_agent;
pub mod toolset;
pub mod web_fetch;
pub mod web_search;
