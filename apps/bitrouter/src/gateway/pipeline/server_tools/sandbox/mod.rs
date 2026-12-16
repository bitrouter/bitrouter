//! Bring-your-own sandbox execution for hosted sandbox tools.
//!
//! See `specs/behavior/gateway/hosted-sandbox-tools.md`. A
//! [`driver::SandboxDriver`] supplies the sandbox lifecycle and two shell
//! primitives: run a POSIX `sh` script to completion, and keep one running.
//! [`exec::Sandbox`] builds the execution semantics on top of them with shell
//! scripts, so every driver gets the same process groups, timeouts, output
//! capture and persistent session. The sandbox image needs only `/bin/sh`,
//! `setsid` and the usual `head`, `tail`, `wc`, `cat`, `mkdir` and `dirname`.

pub mod docker;
pub mod driver;
pub mod edit;
pub mod exec;
pub mod output;
pub mod patch;
pub mod registry;
mod session;

#[cfg(test)]
mod docker_tests;
#[cfg(test)]
mod fake;
