//! Fixture-owned root, custom command, executable name and explicit I/O.
use std::io::{Read, Write};

use bitrouter_cli::command::ApiCommand;
use bitrouter_cli::error::Error;
use bitrouter_cli::target::TargetArgs;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "consumer-fixture",
    about = "Non-product native API composition fixture"
)]
pub struct Cli {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// A host-owned command alongside the shared API tree.
    FixtureInfo,
    #[command(flatten)]
    Api(ApiCommand),
}

impl Cli {
    pub async fn execute(
        &self,
        default_endpoint: Option<&str>,
        default_credential: Option<&str>,
        stdin: &mut impl Read,
        stdout: &mut impl Write,
    ) -> Result<(), Error> {
        match &self.command {
            Command::FixtureInfo => {
                writeln!(stdout, "{{\"fixture\":true}}")?;
                Ok(())
            }
            Command::Api(command) => {
                let client = self.target.client(default_endpoint, default_credential)?;
                command.execute(&client, stdin, stdout).await
            }
        }
    }
}
