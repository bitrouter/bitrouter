//! Wire revision admission shared by the independently installed readers.

/// Configuration format implemented by the application and its schema.
pub const CONFIGURATION: &str = "configuration/1.0.0-beta.10";

/// Qualified version of the published Registry format.
pub const REGISTRY: &str = "registry/1.0.0-beta.8";

/// Unqualified revision carried by Registry v1 documents.
pub const REGISTRY_SPEC_REVISION: &str = REGISTRY.split_at("registry/".len()).1;

/// BitRouter Service API specification revision. Service records retain their own wire tags.
#[cfg(feature = "contracts")]
pub const SERVICE_API: &str = "service-api/1.0.0-beta.7";

/// Check the revision gate before validating the message and required features.
/// Qualified identifiers must use the installed namespace. Registry readers admit
/// same-major peers during beta, subject to structural and feature checks.
pub fn accepts(installed: &str, incoming: &str) -> bool {
    fn parts(value: &str) -> (Option<&str>, &str) {
        value
            .split_once('/')
            .map_or((None, value), |(namespace, revision)| {
                (Some(namespace), revision)
            })
    }
    let (namespace, installed) = parts(installed);
    let (peer_namespace, incoming) = parts(incoming);
    if namespace != peer_namespace {
        return false;
    }
    let Ok(local) = semver::Version::parse(installed) else {
        return false;
    };
    if namespace == Some("registry") && !local.pre.is_empty() {
        return semver::Version::parse(incoming).is_ok_and(|peer| peer.major == local.major);
    }
    if !local.pre.is_empty() || installed == incoming {
        return installed == incoming;
    }
    semver::Version::parse(incoming)
        .is_ok_and(|peer| peer.pre.is_empty() && local.major == peer.major)
}

#[cfg(test)]
mod tests {
    use super::accepts;

    #[test]
    fn only_registry_opts_into_same_major_beta_admission() {
        assert!(accepts(super::REGISTRY, "registry/1.7.0-beta.1"));
        assert!(accepts(super::REGISTRY, "registry/1.0.0"));
        assert!(!accepts(super::REGISTRY, "policy/1.0.0"));
        assert!(!accepts(super::REGISTRY, "registry/2.0.0-beta.1"));
        assert!(!accepts("policy/1.0.0-beta.1", "policy/1.0.0-beta.2"));
    }

    #[test]
    fn stable_reads_both_directions_within_its_own_family_and_major() {
        for peer in ["policy/1.0.0", "policy/1.7.0+build.1", "policy/1.99.1"] {
            assert!(accepts("policy/1.7.0", peer));
            assert!(accepts(peer, "policy/1.7.0"));
        }
        for peer in [
            "eval/1.7.0",
            "policy/2.0.0",
            "policy/1.8.0-rc.1",
            "1.7.0",
            "policy/1.07.0",
            "policy/1.7",
        ] {
            assert!(!accepts("policy/1.7.0", peer));
        }
    }
}
