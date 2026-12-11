//! Hosts flatten these definitions into their own Clap root.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};

#[derive(Subcommand)]
pub enum ApiCommand {
    /// Native Responses API.
    Responses {
        #[command(subcommand)]
        command: GenerationCommand,
    },
    /// Native Messages API.
    Messages {
        #[command(subcommand)]
        command: GenerationCommand,
    },
    /// Native Chat API.
    Chat {
        #[command(subcommand)]
        command: ChatCommand,
    },
    /// Query gateway model discovery.
    Models {
        #[command(subcommand)]
        command: ModelsCommand,
    },
}

#[derive(Subcommand)]
pub enum GenerationCommand {
    /// Send one generation request. Routing and tool execution are not client loops.
    Create(CreateArgs),
}

#[derive(Subcommand)]
pub enum ChatCommand {
    /// Chat Completions API.
    Completions {
        #[command(subcommand)]
        command: GenerationCommand,
    },
}

#[derive(Subcommand)]
pub enum ModelsCommand {
    /// List models advertised by the selected gateway (JSON).
    List,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Output {
    /// One native JSON response; not valid for streaming requests.
    Json,
    /// Stream event envelopes and an explicit protocol end, one JSON object per line.
    Jsonl,
    /// Streaming text deltas only; omits tools, reasoning, usage and terminal metadata.
    Raw,
}

#[derive(Args, Default)]
pub struct CreateArgs {
    /// Complete native JSON body from a file, or "-" for injected stdin.
    /// Conflicts with all request-building flags; never merged.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["model", "input", "system", "max_tokens", "temperature", "stream"])]
    pub body: Option<PathBuf>,
    /// Gateway route/model identifier, not a local provider selection.
    #[arg(long, required_unless_present = "body")]
    pub model: Option<String>,
    /// User text. Use --body for tools, multimodal or multi-turn input.
    #[arg(long, required_unless_present = "body")]
    pub input: Option<String>,
    /// System text (Responses instructions, Messages system, Chat system message).
    #[arg(long)]
    pub system: Option<String>,
    /// Native output token limit. Required for Messages flag-built requests.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_tokens: Option<u32>,
    #[arg(long)]
    pub temperature: Option<f64>,
    /// Request SSE. With --body, set the native body's stream field instead.
    #[arg(long)]
    pub stream: bool,
    /// Defaults to json for JSON responses and jsonl for SSE.
    #[arg(long, value_enum)]
    pub output: Option<Output>,
}
