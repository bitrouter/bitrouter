//! Connect-time egress guard for tenancy-managed upstream requests.
//!
//! Configuration-time URL checks see only the literal host string. A tenant
//! route naming a hostname that resolves to a private, loopback, link-local
//! or cloud-metadata address — or that is rebound to one after validation —
//! would otherwise let the gateway reach the operator's internal network.
//!
//! When tenancy is enabled, every managed (tenancy or shared-admission) HTTP
//! client resolves names through [`GuardedResolver`]: all answers for a host
//! must be public, and the vetted addresses are the ones the connector uses
//! (no second lookup). IP-literal hosts bypass DNS, so [`EgressGuard::check_url`]
//! refuses non-public literals before a request is sent. Redirects are already
//! disabled for managed clients.
//!
//! Hosts the operator configured — provider and account `api_base`s, the
//! private adapter endpoints, and `tenancy.egress_private_hosts` — are trusted
//! and may resolve anywhere. Tenant-supplied hosts get no such exemption.
//! Local (non-tenancy) mode is unaffected.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// The egress policy shared by every managed client of one executor.
#[derive(Debug, Default)]
pub(crate) struct EgressGuard {
    /// `None` disables the guard (local mode, unit-test executors).
    trusted: RwLock<Option<Arc<HashSet<String>>>>,
}

/// Refused upstream destination. The message names no address or host so a
/// probe cannot learn the operator's internal topology from the error.
#[derive(Debug, thiserror::Error)]
#[error("upstream destination is not a public address")]
pub(crate) struct NonPublicDestination;

impl EgressGuard {
    /// Enforce public-only egress, exempting the operator's trusted hosts.
    #[cfg(test)]
    pub(crate) fn enforcing(trusted: HashSet<String>) -> Self {
        Self {
            trusted: RwLock::new(Some(Arc::new(normalize(trusted)))),
        }
    }

    /// Enable with the given trusted operator hosts, or disable with `None`.
    /// Clients built earlier share this guard, so the change applies to them.
    pub(crate) fn configure(&self, trusted: Option<HashSet<String>>) {
        let mut guard = match self.trusted.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = trusted.map(|hosts| Arc::new(normalize(hosts)));
    }

    fn snapshot(&self) -> Option<Arc<HashSet<String>>> {
        match self.trusted.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_enforcing(&self) -> bool {
        self.snapshot().is_some()
    }

    /// Refuse an IP-literal destination that is not public. Hostnames are
    /// checked by [`GuardedResolver`] at connect time.
    pub(crate) fn check_url(&self, url: &str) -> Result<(), NonPublicDestination> {
        let Some(trusted) = self.snapshot() else {
            return Ok(());
        };
        let parsed = url::Url::parse(url).map_err(|_| NonPublicDestination)?;
        let ip = match parsed.host() {
            Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
            Some(url::Host::Domain(_)) => return Ok(()),
            None => return Err(NonPublicDestination),
        };
        if trusted.contains(&ip.to_string()) || is_public(ip) {
            Ok(())
        } else {
            Err(NonPublicDestination)
        }
    }

    /// Vet one resolution: a trusted host passes; otherwise every address
    /// must be public, so a mixed public/private answer is refused.
    fn admit(
        &self,
        host: &str,
        addrs: Vec<SocketAddr>,
    ) -> Result<Vec<SocketAddr>, NonPublicDestination> {
        let Some(trusted) = self.snapshot() else {
            return Ok(addrs);
        };
        if trusted.contains(&host.trim_end_matches('.').to_ascii_lowercase()) {
            return Ok(addrs);
        }
        if addrs.is_empty() || !addrs.iter().all(|addr| is_public(addr.ip())) {
            return Err(NonPublicDestination);
        }
        Ok(addrs)
    }
}

fn normalize(hosts: HashSet<String>) -> HashSet<String> {
    hosts
        .into_iter()
        .map(|host| {
            host.trim_matches(|c| c == '[' || c == ']')
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
        .collect()
}

/// The egress policy for a configuration: `None` (disabled) unless tenancy is
/// enabled; otherwise the operator's own upstream hosts are trusted — every
/// file-configured provider and account `api_base`, the private adapter
/// endpoints and `tenancy.egress_private_hosts`.
pub(crate) fn trusted_hosts(config: &crate::config::Config) -> Option<HashSet<String>> {
    if !config.tenancy.enabled {
        return None;
    }
    let mut hosts: HashSet<String> = config
        .tenancy
        .egress_private_hosts
        .iter()
        .cloned()
        .collect();
    for provider in config.providers.values() {
        hosts.extend(host_of(&provider.api_base));
        hosts.extend(
            provider
                .accounts
                .iter()
                .filter_map(|account| host_of(&account.api_base)),
        );
    }
    if let Some(adapter) = &config.tenancy.private_adapter {
        hosts.extend(
            adapter
                .endpoints
                .iter()
                .filter_map(|endpoint| host_of(endpoint)),
        );
    }
    Some(hosts)
}

/// The host of an operator-configured URL, for the trusted set. Unparseable
/// values contribute nothing.
pub(crate) fn host_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    match parsed.host()? {
        url::Host::Domain(domain) => Some(domain.to_ascii_lowercase()),
        url::Host::Ipv4(ip) => Some(ip.to_string()),
        url::Host::Ipv6(ip) => Some(ip.to_string()),
    }
}

/// DNS resolution that applies [`EgressGuard`] to every answer.
pub(crate) struct GuardedResolver {
    guard: Arc<EgressGuard>,
}

impl GuardedResolver {
    pub(crate) fn new(guard: Arc<EgressGuard>) -> Self {
        Self { guard }
    }
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let guard = Arc::clone(&self.guard);
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let admitted = guard.admit(&host, addrs)?;
            let addrs: Addrs = Box::new(admitted.into_iter());
            Ok(addrs)
        })
    }
}

/// Whether `ip` is a globally routable unicast address, per the IANA IPv4 and
/// IPv6 special-purpose address registries. Embedded IPv4 forms (mapped,
/// compatible, NAT64, 6to4) are judged by their IPv4 address.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0                                   // 0.0.0.0/8 "this network"
        || a == 10                             // 10/8 private
        || (a == 100 && (64..=127).contains(&b)) // 100.64/10 shared (CGNAT)
        || a == 127                            // loopback
        || (a == 169 && b == 254)              // link-local, cloud metadata
        || (a == 172 && (16..=31).contains(&b)) // 172.16/12 private
        || (a == 192 && b == 0 && c == 0)      // 192.0.0/24 IETF protocol
        || (a == 192 && b == 0 && c == 2)      // TEST-NET-1
        || (a == 192 && b == 88 && c == 99)    // 6to4 relay anycast
        || (a == 192 && b == 168)              // 192.168/16 private
        || (a == 198 && (18..=19).contains(&b)) // benchmarking
        || (a == 198 && b == 51 && c == 100)   // TEST-NET-2
        || (a == 203 && b == 0 && c == 113)    // TEST-NET-3
        || a >= 224) // multicast, reserved, broadcast
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    // IPv4-compatible (deprecated) ::a.b.c.d, excluding :: and ::1.
    if s[..6] == [0; 6] {
        return false;
    }
    // NAT64 well-known prefix 64:ff9b::/96 and local-use 64:ff9b:1::/48.
    if s[0] == 0x64 && s[1] == 0xff9b {
        if s[2..6] == [0; 4] {
            return is_public_v4(Ipv4Addr::new(
                (s[6] >> 8) as u8,
                s[6] as u8,
                (s[7] >> 8) as u8,
                s[7] as u8,
            ));
        }
        return false;
    }
    // 6to4 2002::/16 embeds an IPv4 address.
    if s[0] == 0x2002 {
        return is_public_v4(Ipv4Addr::new(
            (s[1] >> 8) as u8,
            s[1] as u8,
            (s[2] >> 8) as u8,
            s[2] as u8,
        ));
    }
    !(s[0] & 0xfe00 == 0xfc00          // unique local fc00::/7
        || s[0] & 0xffc0 == 0xfe80     // link-local fe80::/10
        || s[0] & 0xff00 == 0xff00     // multicast
        || (s[0] == 0x2001 && s[1] < 0x0200) // 2001::/23 IETF protocol (Teredo, ORCHID…)
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x0100 && s[1..4] == [0; 3]) // discard-only 100::/64
        || ip == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)) // AWS IMDS v6
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }

    #[test]
    fn classifies_special_purpose_ranges() {
        for private in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.7",
            "203.0.113.9",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::10.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "2002:0a00:0001::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "2001::1",
            "100::1",
        ] {
            assert!(!is_public(ip(private)), "{private} must not be public");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:0808:0808::1",
        ] {
            assert!(is_public(ip(public)), "{public} must be public");
        }
    }

    fn addrs(list: &[&str]) -> Vec<SocketAddr> {
        list.iter().map(|a| SocketAddr::new(ip(a), 0)).collect()
    }

    #[test]
    fn untrusted_hosts_must_resolve_only_to_public_addresses() {
        let guard = EgressGuard::enforcing(HashSet::from(["Adapter.Internal.".to_owned()]));
        assert!(guard.admit("api.example.com", addrs(&["8.8.8.8"])).is_ok());
        assert!(guard.admit("evil.example", addrs(&["10.0.0.5"])).is_err());
        assert!(
            guard
                .admit("mixed.example", addrs(&["8.8.8.8", "169.254.169.254"]))
                .is_err(),
            "a single non-public answer refuses the host"
        );
        assert!(guard.admit("empty.example", Vec::new()).is_err());
        assert!(
            guard
                .admit("adapter.internal", addrs(&["10.0.0.9"]))
                .is_ok(),
            "operator-trusted hosts may be private"
        );
    }

    #[test]
    fn literal_destinations_are_checked_before_sending() {
        let guard = EgressGuard::enforcing(HashSet::from(["127.0.0.1".to_owned()]));
        assert!(
            guard
                .check_url("https://api.example.com/v1/chat/completions")
                .is_ok()
        );
        assert!(guard.check_url("https://8.8.8.8/v1").is_ok());
        assert!(
            guard
                .check_url("http://169.254.169.254/latest/meta-data")
                .is_err()
        );
        assert!(guard.check_url("https://[::ffff:10.0.0.1]/v1").is_err());
        assert!(
            guard.check_url("http://127.0.0.1:8080/v1").is_ok(),
            "trusted literal"
        );
        assert!(guard.check_url("not a url").is_err());
    }

    #[test]
    fn a_disabled_guard_admits_everything() {
        let guard = EgressGuard::default();
        assert!(!guard.is_enforcing());
        assert!(guard.admit("lan.local", addrs(&["192.168.1.2"])).is_ok());
        assert!(guard.check_url("http://10.0.0.1/v1").is_ok());
        guard.configure(Some(HashSet::new()));
        assert!(guard.is_enforcing());
        assert!(guard.check_url("http://10.0.0.1/v1").is_err());
        guard.configure(None);
        assert!(guard.check_url("http://10.0.0.1/v1").is_ok());
    }

    #[test]
    fn reload_replaces_the_trusted_hosts() {
        let guard = EgressGuard::enforcing(HashSet::from(["old.internal".to_owned()]));
        guard.configure(Some(HashSet::from(["new.internal".to_owned()])));
        assert!(guard.admit("old.internal", addrs(&["10.0.0.1"])).is_err());
        assert!(guard.admit("new.internal", addrs(&["10.0.0.1"])).is_ok());
    }

    #[test]
    fn host_of_extracts_operator_hosts() {
        assert_eq!(
            host_of("https://API.Example.com:8443/v1").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(host_of("http://[::1]:9000/v1").as_deref(), Some("::1"));
        assert_eq!(host_of("${UNRESOLVED}"), None);
    }

    #[test]
    fn trusted_hosts_follow_tenancy_and_operator_configuration() -> anyhow::Result<()> {
        let local = crate::config::parse_resolved(
            "providers:\n  lan:\n    api_base: http://localhost:8000/v1\n    api_key: k\n",
        )?;
        assert_eq!(
            trusted_hosts(&local),
            None,
            "local mode keeps the guard off"
        );
        let tenancy = crate::config::parse_resolved(
            "tenancy: {enabled: true, egress_private_hosts: [vllm.lan]}\nserver: {skip_auth: false}\ncontrol:\n  enabled: true\n  credentials:\n    - id: tenancy-operator\n      token_env: TEST_TENANCY_OPERATOR\n      scopes: [control:tenancy]\nproviders:\n  lan:\n    api_base: https://gpu.internal/v1\n    api_key: k\n    accounts:\n      - label: second\n        api_key: k2\n        api_base: https://Second.Internal/v1\n",
        )?;
        let hosts = trusted_hosts(&tenancy).unwrap_or_default();
        for host in ["vllm.lan", "gpu.internal", "second.internal"] {
            assert!(hosts.contains(host), "{host} should be trusted: {hosts:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn resolver_refuses_loopback_names() {
        let guard = Arc::new(EgressGuard::enforcing(HashSet::new()));
        let resolver = GuardedResolver::new(Arc::clone(&guard));
        let name: Name = match "localhost".parse() {
            Ok(name) => name,
            Err(_) => return,
        };
        assert!(
            resolver.resolve(name).await.is_err(),
            "localhost resolves to loopback"
        );
        guard.configure(Some(HashSet::from(["localhost".to_owned()])));
        let name: Name = match "localhost".parse() {
            Ok(name) => name,
            Err(_) => return,
        };
        assert!(resolver.resolve(name).await.is_ok());
    }
}
