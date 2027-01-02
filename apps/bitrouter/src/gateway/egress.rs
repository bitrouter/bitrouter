//! Connect-time egress guard for tenancy-managed upstream requests.
//!
//! Configuration-time URL checks see only the literal host string. A tenant
//! route naming a hostname that resolves to a private, loopback, link-local
//! or cloud-metadata address — or that is rebound to one after validation —
//! would otherwise let the gateway reach the operator's internal network.
//!
//! When tenancy is enabled, every tenancy-managed HTTP client resolves names
//! through [`GuardedResolver`]: all answers for a host must be public, and the
//! vetted addresses are the ones the connector uses (no second lookup). Before
//! any managed request is sent, [`EgressGuard::check_url`] refuses non-public
//! IP literals (which bypass DNS) and enforces the trusted origins' ports.
//! Redirects and environment proxies are disabled for managed clients.
//!
//! The operator's own destinations are trusted and may resolve anywhere:
//! provider and account `api_base`s, approved `tenancy.resource_origins` and
//! `tenancy.secret_env` origins by exact origin (host and port), and
//! `tenancy.egress_private_hosts` by host on any port. Tenant-supplied hosts get no such exemption. Local (non-tenancy)
//! mode is unaffected.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// The operator's trusted destinations. Hosts are normalized: lowercase, no
/// brackets or trailing dot, IP literals in canonical form.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Trusted {
    /// Trusted on every port (`tenancy.egress_private_hosts`).
    hosts: HashSet<String>,
    /// Trusted only on these ports (configured `api_base`s and origins).
    origins: HashMap<String, HashSet<u16>>,
}

impl Trusted {
    /// Trust every port of each host.
    pub(crate) fn hosts<I: IntoIterator<Item = String>>(hosts: I) -> Self {
        Self {
            hosts: hosts.into_iter().map(|host| normalize(&host)).collect(),
            origins: HashMap::new(),
        }
    }

    /// Whether the operator listed this normalized host itself.
    #[cfg(feature = "server-tools")]
    pub(crate) fn names(&self, host: &str) -> bool {
        self.hosts.contains(host)
    }

    /// Trust one exact origin taken from an operator-configured URL.
    /// Unparseable values contribute nothing.
    fn add_origin(&mut self, url: &str) {
        if let Some((host, port)) = origin_of(url) {
            self.origins.entry(host).or_default().insert(port);
        }
    }

    /// Whether DNS for `host` may answer with non-public addresses. The
    /// resolver cannot see the port; [`EgressGuard::check_url`] enforces it.
    fn trusts_host(&self, host: &str) -> bool {
        self.hosts.contains(host) || self.origins.contains_key(host)
    }
}

/// The egress policy shared by every managed client of one executor.
#[derive(Debug, Default)]
pub(crate) struct EgressGuard {
    /// `None` disables the guard (local mode, unit-test executors).
    trusted: RwLock<Option<Arc<Trusted>>>,
}

/// Refused upstream destination. The message names no address or host so a
/// probe cannot learn the operator's internal topology from the error.
#[derive(Debug, thiserror::Error)]
#[error("upstream destination is not a public address")]
pub(crate) struct NonPublicDestination;

impl EgressGuard {
    /// Enforce public-only egress, exempting the operator's trusted hosts.
    #[cfg(test)]
    pub(crate) fn enforcing(trusted: Trusted) -> Self {
        Self {
            trusted: RwLock::new(Some(Arc::new(trusted))),
        }
    }

    /// Enable with the given trusted destinations, or disable with `None`.
    /// Clients built earlier share this guard, so the change applies to them.
    pub(crate) fn configure(&self, trusted: Option<Trusted>) {
        let mut guard = match self.trusted.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = trusted.map(Arc::new);
    }

    fn snapshot(&self) -> Option<Arc<Trusted>> {
        match self.trusted.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_enforcing(&self) -> bool {
        self.snapshot().is_some()
    }

    /// Check a managed request URL before it is sent: a host trusted by
    /// origin passes only on a trusted port, and an untrusted IP literal must
    /// be public. Untrusted hostnames are vetted by [`GuardedResolver`].
    pub(crate) fn check_url(&self, url: &str) -> Result<(), NonPublicDestination> {
        let Some(trusted) = self.snapshot() else {
            return Ok(());
        };
        let parsed = url::Url::parse(url).map_err(|_| NonPublicDestination)?;
        let (host, literal) = match parsed.host() {
            Some(url::Host::Domain(domain)) => (normalize(domain), None),
            Some(url::Host::Ipv4(ip)) => (ip.to_string(), Some(IpAddr::V4(ip))),
            Some(url::Host::Ipv6(ip)) => (ip.to_string(), Some(IpAddr::V6(ip))),
            None => return Err(NonPublicDestination),
        };
        if trusted.hosts.contains(&host) {
            return Ok(());
        }
        if let Some(ports) = trusted.origins.get(&host) {
            let port = parsed.port_or_known_default().ok_or(NonPublicDestination)?;
            return if ports.contains(&port) {
                Ok(())
            } else {
                Err(NonPublicDestination)
            };
        }
        match literal {
            Some(ip) if !is_public(ip) => Err(NonPublicDestination),
            _ => Ok(()),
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
        if trusted.trusts_host(&normalize(host)) {
            return Ok(addrs);
        }
        if addrs.is_empty() || !addrs.iter().all(|addr| is_public(addr.ip())) {
            return Err(NonPublicDestination);
        }
        Ok(addrs)
    }
}

/// Lowercase, without brackets or a trailing dot; IP literals canonical.
fn normalize(host: &str) -> String {
    let host = host
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => host,
    }
}

/// The egress policy for a configuration: `None` (disabled) unless tenancy is
/// enabled; otherwise the operator's own destinations are trusted — every
/// file-configured provider and account `api_base`, approved
/// `tenancy.resource_origins` and `tenancy.secret_env` origins by origin, and
/// `tenancy.egress_private_hosts`.
pub(crate) fn trusted_hosts(config: &crate::config::Config) -> Option<Trusted> {
    if !config.tenancy.enabled {
        return None;
    }
    let mut trusted = Trusted::hosts(config.tenancy.egress_private_hosts.iter().cloned());
    for provider in config.providers.values() {
        trusted.add_origin(&provider.api_base);
        for account in &provider.accounts {
            trusted.add_origin(&account.api_base);
        }
    }
    for origin in &config.tenancy.resource_origins {
        trusted.add_origin(origin);
    }
    for secret in config.tenancy.secret_env.values() {
        for origin in &secret.origins {
            trusted.add_origin(origin);
        }
    }
    Some(trusted)
}

/// The normalized host and effective port of an operator-configured URL.
pub(crate) fn origin_of(url: &str) -> Option<(String, u16)> {
    let parsed = url::Url::parse(url).ok()?;
    let host = match parsed.host()? {
        url::Host::Domain(domain) => normalize(domain),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    Some((host, parsed.port_or_known_default()?))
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
        || ip == Ipv4Addr::new(168, 63, 129, 16) // Azure host wire server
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
        || s[0] & 0xffc0 == 0xfec0     // deprecated site-local fec0::/10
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
            "168.63.129.16",
            "fec0::1",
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

    fn hosts(list: &[&str]) -> Trusted {
        Trusted::hosts(list.iter().map(|host| (*host).to_owned()))
    }

    #[test]
    fn untrusted_hosts_must_resolve_only_to_public_addresses() {
        let guard = EgressGuard::enforcing(hosts(&["Adapter.Internal."]));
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
        let guard = EgressGuard::enforcing(hosts(&["127.0.0.1", "[FD00:0::1]"]));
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
        assert!(
            guard.check_url("http://[fd00::1]/v1").is_ok(),
            "trusted literals match in canonical form"
        );
        assert!(guard.check_url("not a url").is_err());
    }

    #[test]
    fn origin_trust_covers_only_the_configured_port() {
        let mut trusted = Trusted::default();
        trusted.add_origin("http://localhost:11434/v1");
        trusted.add_origin("https://GPU.internal/v1");
        let guard = EgressGuard::enforcing(trusted);
        assert!(guard.check_url("http://localhost:11434/v1/chat").is_ok());
        assert!(
            guard.check_url("http://localhost:6379/").is_err(),
            "another port of a trusted origin's host is refused"
        );
        assert!(guard.check_url("https://gpu.internal:443/v1").is_ok());
        assert!(guard.check_url("http://gpu.internal/v1").is_err());
        // The resolver cannot see ports, so the host itself may resolve privately.
        assert!(guard.admit("gpu.internal.", addrs(&["10.0.0.7"])).is_ok());
        let guard = EgressGuard::enforcing(hosts(&["vllm.lan"]));
        assert!(
            guard.check_url("http://vllm.lan:8001/v1").is_ok(),
            "egress_private_hosts are trusted on every port"
        );
    }

    #[test]
    fn a_disabled_guard_admits_everything() {
        let guard = EgressGuard::default();
        assert!(!guard.is_enforcing());
        assert!(guard.admit("lan.local", addrs(&["192.168.1.2"])).is_ok());
        assert!(guard.check_url("http://10.0.0.1/v1").is_ok());
        guard.configure(Some(Trusted::default()));
        assert!(guard.is_enforcing());
        assert!(guard.check_url("http://10.0.0.1/v1").is_err());
        guard.configure(None);
        assert!(guard.check_url("http://10.0.0.1/v1").is_ok());
    }

    #[test]
    fn reload_replaces_the_trusted_hosts() {
        let guard = EgressGuard::enforcing(hosts(&["old.internal"]));
        guard.configure(Some(hosts(&["new.internal"])));
        assert!(guard.admit("old.internal", addrs(&["10.0.0.1"])).is_err());
        assert!(guard.admit("new.internal", addrs(&["10.0.0.1"])).is_ok());
    }

    #[test]
    fn origin_of_extracts_operator_origins() {
        assert_eq!(
            origin_of("https://API.Example.com:8443/v1"),
            Some(("api.example.com".to_owned(), 8443))
        );
        assert_eq!(
            origin_of("https://api.example.com/v1"),
            Some(("api.example.com".to_owned(), 443))
        );
        assert_eq!(
            origin_of("http://[::1]:9000/v1"),
            Some(("::1".to_owned(), 9000))
        );
        assert_eq!(origin_of("${UNRESOLVED}"), None);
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
            "tenancy: {enabled: true, egress_private_hosts: [vllm.lan], resource_origins: ['http://models.lan:8000'], secret_env: {POOL_KEY: {origins: ['https://pool.lan:9443']}}}\nserver: {skip_auth: false}\ncontrol:\n  enabled: true\n  credentials:\n    - id: tenancy-operator\n      token_env: TEST_TENANCY_OPERATOR\n      scopes: [control:tenancy]\nproviders:\n  lan:\n    api_base: https://gpu.internal/v1\n    api_key: k\n    accounts:\n      - label: second\n        api_key: k2\n        api_base: https://Second.Internal:8443/v1\n",
        )?;
        let guard = EgressGuard::enforcing(trusted_hosts(&tenancy).unwrap_or_default());
        for url in [
            "http://vllm.lan:9999/v1",
            "https://gpu.internal/v1",
            "https://second.internal:8443/v1",
            "http://models.lan:8000/v1",
            "https://pool.lan:9443/v1",
        ] {
            assert!(guard.check_url(url).is_ok(), "{url} should be trusted");
        }
        for url in [
            "https://second.internal/v1",
            "http://models.lan/v1",
            "https://pool.lan/v1",
        ] {
            assert!(guard.check_url(url).is_err(), "{url} is another port");
        }
        Ok(())
    }

    #[tokio::test]
    async fn resolver_refuses_loopback_names() {
        let guard = Arc::new(EgressGuard::enforcing(Trusted::default()));
        let resolver = GuardedResolver::new(Arc::clone(&guard));
        let name: Name = match "localhost".parse() {
            Ok(name) => name,
            Err(_) => return,
        };
        assert!(
            resolver.resolve(name).await.is_err(),
            "localhost resolves to loopback"
        );
        guard.configure(Some(hosts(&["localhost"])));
        let name: Name = match "localhost".parse() {
            Ok(name) => name,
            Err(_) => return,
        };
        assert!(resolver.resolve(name).await.is_ok());
    }
}
