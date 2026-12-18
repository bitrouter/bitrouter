//! The `server_tools.sandbox` deployment config: the operator's own sandbox
//! for hosted sandbox tools (Responses `shell` with a container environment,
//! Messages `code_execution`). See
//! `specs/behavior/gateway/hosted-sandbox-tools.md`. Plain data; the
//! application builds the driver from it.

use serde::Deserialize;

/// Idle seconds before a Responses container is destroyed (OpenAI's value).
pub const DEFAULT_RESPONSES_IDLE_TTL_SECS: u64 = 1200;
/// Idle seconds before a Messages container is destroyed (Anthropic's value).
pub const DEFAULT_MESSAGES_IDLE_TTL_SECS: u64 = 3600;
/// Command timeout when the model sets none.
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 120;
/// Longest timeout a model may set.
pub const DEFAULT_COMMAND_TIMEOUT_MAX_SECS: u64 = 600;
/// Characters kept of each output stream when the call sets no limit.
pub const DEFAULT_OUTPUT_CAP: u32 = 30_000;
/// Containers that may exist at once.
pub const DEFAULT_MAX_CONTAINERS: u32 = 32;
/// Containers one user may have at once.
pub const DEFAULT_MAX_CONTAINERS_PER_USER: u32 = 8;
/// Commands that may run at once in one container.
pub const DEFAULT_MAX_CONCURRENT_COMMANDS: u32 = 8;

/// `docker run` options that would break the driver's container lifecycle:
/// it supplies its own entrypoint, keeps stopped containers for archive and
/// creates many containers from one configuration.
const RESERVED_RUN_ARGS: [&str; 3] = ["--entrypoint", "--rm", "--name"];

/// The `server_tools.sandbox` section. Its presence makes the gateway execute
/// hosted sandbox tools itself instead of delegating them to the vendor.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxSettings {
    /// The sandbox provider and the owner's settings for it.
    pub driver: SandboxDriverSettings,
    /// The sandbox's real egress, as the owner configured it. There is no
    /// default. On `open`, requests that expect no network are refused unless
    /// `allow_network_mismatch` is set.
    pub network: SandboxNetwork,
    /// Serve requests that expect no network on an `open` sandbox anyway.
    #[serde(default)]
    pub allow_network_mismatch: bool,
    /// Idle seconds before a Responses container is destroyed. Each use
    /// restarts the clock.
    #[serde(default = "default_responses_idle_ttl_secs")]
    #[schemars(range(min = 1))]
    pub responses_idle_ttl_secs: u64,
    /// Idle seconds before a Messages container is destroyed. Each use
    /// restarts the clock.
    #[serde(default = "default_messages_idle_ttl_secs")]
    #[schemars(range(min = 1))]
    pub messages_idle_ttl_secs: u64,
    /// Seconds a command may run when the model sets no timeout.
    #[serde(default = "default_command_timeout_secs")]
    #[schemars(range(min = 1))]
    pub command_timeout_secs: u64,
    /// Longest timeout in seconds a model may set; at least
    /// `command_timeout_secs`.
    #[serde(default = "default_command_timeout_max_secs")]
    #[schemars(range(min = 1))]
    pub command_timeout_max_secs: u64,
    /// Characters kept of each output stream when the upstream call sets no
    /// `max_output_length`. Longer output keeps its first and last halves.
    #[serde(default = "default_output_cap")]
    #[schemars(range(min = 1))]
    pub output_cap: u32,
    /// Containers that may exist at once, in any state until destroyed. A
    /// call that needs a new container beyond the limit destroys the least
    /// recently used idle container, whoever owns it, once the new one
    /// exists; a container is in use while a call uses it and until the
    /// request that uses it ends. Over the limit, as after it was lowered,
    /// as many idle containers go as it takes to fit. When no container is
    /// idle, the call fails with a tool result that says so.
    #[serde(default = "default_max_containers")]
    #[schemars(range(min = 1))]
    pub max_containers: u32,
    /// Containers one user may have at once, counted like `max_containers`.
    /// Beyond it, the user's own least recently used idle containers are
    /// destroyed to make room, in the same way.
    #[serde(default = "default_max_containers_per_user")]
    #[schemars(range(min = 1))]
    pub max_containers_per_user: u32,
    /// Commands that run at once in one container. Further commands, of one
    /// `shell` call or of parallel calls, wait for a slot.
    #[serde(default = "default_max_concurrent_commands")]
    #[schemars(range(min = 1))]
    pub max_concurrent_commands: u32,
}

/// The sandbox provider.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SandboxDriverSettings {
    /// Containers driven by a Docker-compatible command-line client.
    Docker {
        /// Image the containers start from. It needs `/bin/sh`, `setsid`,
        /// `head`, `tail`, `wc`, `cat`, `mkdir` and `dirname`.
        image: String,
        /// The client to run, for example `podman`.
        #[serde(default = "default_docker_cli")]
        cli: String,
        /// The owner's `docker run` options, such as the user, resources,
        /// network and isolation, passed through unchanged. `--entrypoint`,
        /// `--rm` and `--name` are reserved for the driver.
        #[serde(default)]
        run_args: Vec<String>,
    },
}

/// The egress a sandbox has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetwork {
    /// No network access.
    None,
    /// Network access as the owner configured it.
    Open,
}

impl SandboxSettings {
    /// Check the relations the schema cannot express.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("responses_idle_ttl_secs", self.responses_idle_ttl_secs),
            ("messages_idle_ttl_secs", self.messages_idle_ttl_secs),
            ("command_timeout_secs", self.command_timeout_secs),
            ("command_timeout_max_secs", self.command_timeout_max_secs),
            ("output_cap", u64::from(self.output_cap)),
            ("max_containers", u64::from(self.max_containers)),
            (
                "max_containers_per_user",
                u64::from(self.max_containers_per_user),
            ),
            (
                "max_concurrent_commands",
                u64::from(self.max_concurrent_commands),
            ),
        ] {
            if value == 0 {
                return Err(format!("{name} must be positive"));
            }
        }
        if self.command_timeout_max_secs < self.command_timeout_secs {
            return Err(
                "command_timeout_max_secs must be at least command_timeout_secs".to_owned(),
            );
        }
        match &self.driver {
            SandboxDriverSettings::Docker {
                image,
                cli,
                run_args,
            } => {
                if image.trim().is_empty() {
                    return Err("driver.image must not be empty".to_owned());
                }
                if cli.trim().is_empty() {
                    return Err("driver.cli must not be empty".to_owned());
                }
                if let Some(arg) = run_args.iter().find(|arg| {
                    RESERVED_RUN_ARGS.iter().any(|reserved| {
                        arg.as_str() == *reserved
                            || arg
                                .strip_prefix(reserved)
                                .is_some_and(|rest| rest.starts_with('='))
                    })
                }) {
                    return Err(format!(
                        "driver.run_args must not set {arg}; the driver reserves --entrypoint, --rm and --name"
                    ));
                }
            }
        }
        Ok(())
    }
}

fn default_responses_idle_ttl_secs() -> u64 {
    DEFAULT_RESPONSES_IDLE_TTL_SECS
}

fn default_messages_idle_ttl_secs() -> u64 {
    DEFAULT_MESSAGES_IDLE_TTL_SECS
}

fn default_command_timeout_secs() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_SECS
}

fn default_command_timeout_max_secs() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_MAX_SECS
}

fn default_output_cap() -> u32 {
    DEFAULT_OUTPUT_CAP
}

fn default_max_containers() -> u32 {
    DEFAULT_MAX_CONTAINERS
}

fn default_max_containers_per_user() -> u32 {
    DEFAULT_MAX_CONTAINERS_PER_USER
}

fn default_max_concurrent_commands() -> u32 {
    DEFAULT_MAX_CONCURRENT_COMMANDS
}

fn default_docker_cli() -> String {
    "docker".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const MINIMAL: &str = "driver: {kind: docker, image: sandbox:latest}\nnetwork: none\n";

    fn config(sandbox: &str) -> String {
        let indented: String = sandbox
            .lines()
            .map(|line| format!("    {line}\n"))
            .collect();
        format!("server_tools:\n  sandbox:\n{indented}")
    }

    fn rejection(sandbox: &str) -> String {
        match crate::config::parse_with(&config(sandbox), |_| None) {
            Ok(_) => String::new(),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn a_minimal_docker_sandbox_takes_the_documented_defaults() -> TestResult {
        let settings: SandboxSettings = serde_saphyr::from_str(MINIMAL)?;
        assert_eq!(
            settings,
            SandboxSettings {
                driver: SandboxDriverSettings::Docker {
                    image: "sandbox:latest".into(),
                    cli: "docker".into(),
                    run_args: Vec::new(),
                },
                network: SandboxNetwork::None,
                allow_network_mismatch: false,
                responses_idle_ttl_secs: 1200,
                messages_idle_ttl_secs: 3600,
                command_timeout_secs: 120,
                command_timeout_max_secs: 600,
                output_cap: 30_000,
                max_containers: 32,
                max_containers_per_user: 8,
                max_concurrent_commands: 8,
            }
        );
        let parsed = crate::config::parse_with(&config(MINIMAL), |_| None)?;
        assert_eq!(parsed.server_tools.sandbox, Some(settings));
        Ok(())
    }

    #[test]
    fn an_omitted_section_leaves_the_sandbox_off() -> TestResult {
        let parsed = crate::config::parse_with("server_tools: {advisor: true}\n", |_| None)?;
        assert_eq!(parsed.server_tools.sandbox, None);
        Ok(())
    }

    #[test]
    fn tenancy_deployments_cannot_configure_a_sandbox() {
        let yaml = format!("tenancy: {{enabled: true}}\n{}", config(MINIMAL));
        let error = match crate::config::parse_with(&yaml, |_| None) {
            Ok(_) => String::new(),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("single-owner"), "{error}");
    }

    #[test]
    fn network_has_no_default() {
        let error = rejection("driver: {kind: docker, image: sandbox:latest}");
        assert!(error.contains("network"), "{error}");
    }

    #[test]
    fn unknown_keys_are_rejected_in_the_section_and_the_driver() {
        for sandbox in [
            format!("{MINIMAL}output_limit: 10"),
            "driver: {kind: docker, image: sandbox:latest, memory: 2g}\nnetwork: none".to_owned(),
            "driver: {kind: firecracker, image: sandbox:latest}\nnetwork: none".to_owned(),
            "driver: {kind: docker, image: sandbox:latest}\nnetwork: allowlist".to_owned(),
        ] {
            assert!(!rejection(&sandbox).is_empty(), "accepted {sandbox}");
        }
    }

    #[test]
    fn relations_the_schema_cannot_express_are_validated() {
        for (extra, message) in [
            (
                "responses_idle_ttl_secs: 0",
                "responses_idle_ttl_secs must be positive",
            ),
            ("output_cap: 0", "output_cap must be positive"),
            ("max_containers: 0", "max_containers must be positive"),
            (
                "max_containers_per_user: 0",
                "max_containers_per_user must be positive",
            ),
            (
                "max_concurrent_commands: 0",
                "max_concurrent_commands must be positive",
            ),
            (
                "command_timeout_secs: 300\ncommand_timeout_max_secs: 200",
                "command_timeout_max_secs must be at least command_timeout_secs",
            ),
        ] {
            let error = rejection(&format!("{MINIMAL}{extra}"));
            assert!(error.contains(message), "{extra}: {error}");
        }
        let error = rejection("driver: {kind: docker, image: ' '}\nnetwork: open");
        assert!(error.contains("driver.image must not be empty"), "{error}");
        for reserved in ["--rm", "--entrypoint=/bin/bash", "--name"] {
            let error = rejection(&format!(
                "driver: {{kind: docker, image: sandbox:latest, run_args: ['{reserved}']}}\nnetwork: none"
            ));
            assert!(error.contains("driver reserves"), "{reserved}: {error}");
        }
        assert!(
            rejection(
                "driver: {kind: docker, image: sandbox:latest, run_args: ['--network=none', '--rmi']}\nnetwork: none"
            )
            .is_empty()
        );
    }
}
