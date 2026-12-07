//! Known control action identities and their protocol requirements.
//!
//! These describe the wire contract. The server independently decides which
//! actions are configured and which grants the authenticated caller holds.

use super::ControlScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Status,
    Models,
    Route,
    Requests,
    Providers,
    Observe,
    PolicyStatus,
    PolicyShow,
    Agents,
    Reload,
}

impl Action {
    /// Absolute HTTP path of this built-in action on the management listener.
    pub const fn path(self) -> &'static str {
        match self {
            Self::Status => "/v1beta/control/status",
            Self::Models => "/v1beta/control/diagnostics/models",
            Self::Route => "/v1beta/control/diagnostics/route-preview",
            Self::Requests => "/v1beta/control/diagnostics/requests",
            Self::Providers => "/v1beta/control/diagnostics/providers",
            Self::Observe => "/v1beta/control/diagnostics/telemetry",
            Self::PolicyStatus => "/v1beta/control/diagnostics/policies/status",
            Self::PolicyShow => "/v1beta/control/diagnostics/policies/show",
            Self::Agents => "/v1beta/control/diagnostics/agents",
            Self::Reload => "/v1beta/control/reload",
        }
    }

    /// HTTP method of this action. Route preview is a read-only POST.
    pub const fn method(self) -> &'static str {
        match self {
            Self::Route | Self::Reload => "POST",
            _ => "GET",
        }
    }

    /// The key used in `CapabilitiesReport::action_descriptors`.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Models => "list_models",
            Self::Route => "route",
            Self::Requests => "requests",
            Self::Providers => "providers_list",
            Self::Observe => "observe_status",
            Self::PolicyStatus => "policy_status",
            Self::PolicyShow => "policy_show",
            Self::Agents => "agents_list",
            Self::Reload => "reload",
        }
    }

    /// Resolve a descriptor key without accepting unknown future operations.
    pub fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "status" => Self::Status,
            "list_models" => Self::Models,
            "route" => Self::Route,
            "requests" => Self::Requests,
            "providers_list" => Self::Providers,
            "observe_status" => Self::Observe,
            "policy_status" => Self::PolicyStatus,
            "policy_show" => Self::PolicyShow,
            "agents_list" => Self::Agents,
            "reload" => Self::Reload,
            _ => return None,
        })
    }

    /// Descriptor version understood for this action.
    pub const fn version(self) -> u32 {
        match self {
            Self::Models | Self::Route | Self::Reload | Self::PolicyStatus | Self::PolicyShow => 2,
            _ => 1,
        }
    }

    pub const fn required_scope(self) -> ControlScope {
        match self {
            Self::Reload => ControlScope::Reload,
            _ => ControlScope::Read,
        }
    }
}
