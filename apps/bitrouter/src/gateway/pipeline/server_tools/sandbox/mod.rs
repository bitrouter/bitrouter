//! Bring-your-own sandbox execution for hosted sandbox tools.
//!
//! See `specs/behavior/gateway/hosted-sandbox-tools.md`. A
//! [`driver::SandboxDriver`] supplies the sandbox lifecycle and two shell
//! primitives: run a POSIX `sh` script to completion, and keep one running.
//! [`exec::Sandbox`] builds the execution semantics on top of them with shell
//! scripts, so every driver gets the same process groups, timeouts, output
//! capture and persistent session. The sandbox image needs only `/bin/sh`,
//! `setsid` and the usual `cat`, `head`, `tail`, `wc`, `mkdir`, `dirname`,
//! `rm`, `sleep`, `find` and `sort`.
//!
//! [`selection`] decides before routing whether the gateway emulates a
//! request's hosted tool, and [`toolset`] gives each upstream target its
//! dialect of the tools inside the server tool loop. It runs each call
//! (`calls`) in a container leased from [`registry`] and shapes the result
//! for the upstream (`results`). A Messages client sees each call as hosted
//! blocks with self-contained ids (`rendering`), and its replayed history is
//! turned back into upstream calls and results (`history`). Every operation
//! a call runs in a container is audited ([`audit`]).

pub mod audit;
mod calls;
pub mod docker;
pub mod driver;
pub mod edit;
pub mod exec;
mod history;
pub mod output;
pub mod patch;
pub mod registry;
mod rendering;
mod results;
pub mod selection;
mod session;
pub mod toolset;

#[cfg(test)]
mod docker_tests;
#[cfg(test)]
pub(crate) mod fake;
