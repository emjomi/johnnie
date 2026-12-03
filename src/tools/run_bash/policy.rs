use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
    sync::Arc,
};

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;

const DEFAULT_PORTS: [u16; 2] = [80, 443];

#[derive(Clone, Debug)]
enum Pattern {
    Name(String),
    Wildcard(String),
    Ip(IpAddr),
}

#[derive(Clone, Debug)]
pub struct Rule {
    pattern: Pattern,
    port: Option<u16>,
}

impl Rule {
    fn port_open(&self, port: u16) -> bool {
        match self.port {
            Some(open) => open == port,
            None => DEFAULT_PORTS.contains(&port),
        }
    }
}

impl FromStr for Rule {
    type Err = anyhow::Error;

    fn from_str(rule: &str) -> Result<Self> {
        let (host, port) = split_port(rule)?;
        let bad = || anyhow!("rule '{rule}' holds an invalid host");
        let pattern = if let Some(domain) = host.strip_prefix("*.") {
            let Host::Name(domain) = Host::parse(domain).ok_or_else(bad)? else {
                return Err(bad());
            };
            Pattern::Wildcard(domain.trim_end_matches('.').to_owned())
        } else {
            match Host::parse(host).ok_or_else(bad)? {
                Host::Ip(ip) => Pattern::Ip(ip),
                Host::Name(name) => Pattern::Name(name.trim_end_matches('.').to_owned()),
            }
        };
        Ok(Self { pattern, port })
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pattern {
            Pattern::Name(name) => f.write_str(name)?,
            Pattern::Wildcard(domain) => write!(f, "*.{domain}")?,
            Pattern::Ip(IpAddr::V6(v6)) => write!(f, "[{v6}]")?,
            Pattern::Ip(ip) => write!(f, "{ip}")?,
        }
        self.port.map_or(Ok(()), |port| write!(f, ":{port}"))
    }
}

pub(super) fn split_port(input: &str) -> Result<(&str, Option<u16>)> {
    let (host, suffix) = if input.starts_with('[') {
        let end = input
            .find(']')
            .ok_or_else(|| anyhow!("'{input}' leaves its IPv6 literal unterminated"))?;
        input.split_at(end + 1)
    } else if let Some(end) = input.find(':') {
        if input[end + 1..].contains(':') {
            bail!("'{input}' must bracket its IPv6 literal");
        }
        input.split_at(end)
    } else {
        (input, "")
    };
    if suffix.is_empty() {
        return Ok((host, None));
    }
    let port = suffix
        .strip_prefix(':')
        .and_then(|port| port.parse::<std::num::NonZeroU16>().ok())
        .ok_or_else(|| anyhow!("'{input}' holds an invalid port suffix '{suffix}'"))?;
    Ok((host, Some(port.get())))
}

// the host chars a name may hold: the letter/digit/hyphen set plus the
// underscore local DNSes allow
fn is_host_name(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Host {
    Ip(IpAddr),
    Name(String),
}

impl Host {
    pub(super) fn parse(host: &str) -> Option<Self> {
        let unbracketed = host.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
        if unbracketed.is_some() || host.contains(':') {
            return unbracketed
                .unwrap_or(host)
                .parse::<Ipv6Addr>()
                .ok()
                .map(|ip| Self::Ip(ip.into()));
        }
        let name = host.strip_suffix('.').unwrap_or(host);
        if let Ok(ip) = name.parse::<Ipv4Addr>() {
            return (name == host).then_some(Self::Ip(ip.into()));
        }
        (is_host_name(name) && name.split('.').all(|label| !label.is_empty()))
            .then(|| Self::Name(host.to_ascii_lowercase()))
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Name(a), Self::Name(b)) => a.trim_end_matches('.') == b.trim_end_matches('.'),
            _ => self == other,
        }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]"),
            Self::Ip(ip) => write!(f, "{ip}"),
            Self::Name(name) => f.write_str(name),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct EgressPolicy(Arc<[Rule]>);

#[cfg(test)]
impl std::iter::FromIterator<Rule> for EgressPolicy {
    fn from_iter<I: IntoIterator<Item = Rule>>(rules: I) -> Self {
        Self(rules.into_iter().collect())
    }
}

impl<'de> Deserialize<'de> for Rule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

pub(super) enum AllowedTarget {
    Ip(SocketAddr),
    Name {
        host: String,
        port: u16,
        explicit_ips: Vec<IpAddr>,
    },
}

impl AllowedTarget {
    pub(super) fn allows_ip(&self, ip: IpAddr) -> bool {
        match self {
            Self::Ip(allowed) => allowed.ip() == ip,
            Self::Name { explicit_ips, .. } => globally_routable(ip) || explicit_ips.contains(&ip),
        }
    }
}

impl EgressPolicy {
    pub(super) fn authorize(&self, host: Host, port: u16) -> Option<AllowedTarget> {
        let mut rules = self.0.iter().filter(|rule| rule.port_open(port));
        match host {
            Host::Ip(ip) => rules
                .any(|rule| matches!(rule.pattern, Pattern::Ip(addr) if addr == ip))
                .then_some(AllowedTarget::Ip(SocketAddr::new(ip, port))),
            Host::Name(host) => {
                let name = host.trim_end_matches('.');
                let name_allowed = rules.clone().any(|rule| match &rule.pattern {
                    Pattern::Name(exact) => exact == name,
                    Pattern::Wildcard(domain) => name
                        .strip_suffix(domain.as_str())
                        .is_some_and(|prefix| prefix.ends_with('.')),
                    Pattern::Ip(_) => false,
                });
                name_allowed.then(|| AllowedTarget::Name {
                    host,
                    port,
                    explicit_ips: rules
                        .filter_map(|rule| match rule.pattern {
                            Pattern::Ip(ip) => Some(ip),
                            _ => None,
                        })
                        .collect(),
                })
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn allows(&self, host: &str, port: u16) -> bool {
        Host::parse(host).is_some_and(|host| self.authorize(host, port).is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

// IANA special-purpose registries: exclude non-global ranges
fn globally_routable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => globally_routable_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => globally_routable_v4(v4),
            None => globally_routable_v6(v6),
        },
    }
}

fn globally_routable_v4(ip: Ipv4Addr) -> bool {
    let [first, second, third, last] = ip.octets();
    let protocol_assignments = (first, second, third) == (192, 0, 0) && !matches!(last, 9 | 10);
    let deprecated_relay = first == 192 && second == 88 && third == 99;
    let carrier_grade_nat = first == 100 && (64..=127).contains(&second); // shared, RFC 6598
    let benchmarking = first == 198 && (18..=19).contains(&second); // RFC 2544
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || benchmarking
        || carrier_grade_nat
        || protocol_assignments
        || deprecated_relay
        || first == 0 // this host on this network
        || first >= 240) // reserved for future use
}

fn globally_routable_v6(ip: Ipv6Addr) -> bool {
    match ip.segments() {
        // globally reachable exceptions within the IETF assignments (2001::/23)
        [0x2001, 1, 0, 0, 0, 0, 0, 1..=3]
        | [0x2001, 3, ..]
        | [0x2001, 4, 0x112, ..]
        | [0x2001, 0x20..=0x3f, ..] => true,
        [0x2001, 0..=0x1ff | 0x0db8, ..] => false,
        // 6to4 has no global-reachability guarantee; 3fff::/20 is documentation
        [0x2002, ..] | [0x3fff, 0..=0x0fff, ..] => false,
        [0x2000..=0x3fff, ..] => true,
        _ => false,
    }
}

impl fmt::Display for EgressPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, rule) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            rule.fmt(f)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(rules: &[&str]) -> EgressPolicy {
        rules
            .iter()
            .map(|rule| rule.parse().expect("the rule parses"))
            .collect()
    }

    #[test]
    fn every_rule_shape_parses_and_shows_itself_back() {
        for rule in [
            "example.org",
            "*.pythonhosted.org",
            "example.org:8080",
            "*.example.org:8080",
            "127.0.0.1",
            "127.0.0.1:9931",
            "[2001:db8::1]",
            "[2001:db8::1]:1234",
        ] {
            assert_eq!(&rule.parse::<Rule>().unwrap().to_string(), rule, "{rule}");
        }
    }

    #[test]
    fn a_broken_rule_is_an_error_never_a_quiet_widening() {
        for rule in [
            "",
            " ",
            "*",
            "*.",
            ".example.org",
            "example..org",
            "example.org..",
            "*.1.2.3.4",
            "*.[::1]",
            "*.exämple.org",
            "exämple.org",
            "exa mple.org",
            "example.org:",
            "example.org:0",
            "example.org:-1",
            "example.org:99999",
            "example.org:80,443",
            "::1",
            "2001:db8::1",
            "[::1",
            "[::1]x",
            "[fe80::1%eth0]:443",
            "[fe80::1%eth0]",
            "[example.org]",
            "[127.0.0.1]",
            "127.0.0.1.",
            ":80",
        ] {
            assert!(rule.parse::<Rule>().is_err(), "{rule} must not parse");
        }
    }

    #[test]
    fn a_portless_rule_opens_the_standard_ports_and_those_only() {
        let pypi = policy(&["pypi.org"]);
        assert!(pypi.allows("pypi.org", 80));
        assert!(pypi.allows("pypi.org", 443));
        assert!(!pypi.allows("pypi.org", 8080));
        assert!(!pypi.allows("pypi.org", 22));
    }

    #[test]
    fn a_rule_with_a_port_opens_exactly_that_port() {
        let github = policy(&["github.com:22"]);
        assert!(github.allows("github.com", 22));
        assert!(!github.allows("github.org", 22));
        assert!(!github.allows("github.com", 80));
        assert!(!github.allows("github.com", 443));
    }

    #[test]
    fn a_wildcard_covers_every_subdomain_but_never_its_apex() {
        let crates = policy(&["*.crates.io"]);
        assert!(crates.allows("static.crates.io", 443));
        assert!(crates.allows("a.b.crates.io", 80));
        assert!(!crates.allows("crates.io", 443));
        assert!(!crates.allows(".crates.io", 443));
        assert!(!crates.allows("notcrates.io", 443));
        assert!(!crates.allows("crates.io.evil.org", 443));
    }

    #[test]
    fn a_direct_ip_requires_an_ip_rule_on_the_requested_port() {
        let rules = policy(&["*.113", "192.0.2.113:443"]);
        assert!(rules.allows("host.113", 80));
        assert!(!rules.allows("192.0.2.113", 80));
        assert!(rules.allows("192.0.2.113", 443));
    }

    #[test]
    fn hosts_are_matched_case_insensitively_and_dot_insensitively() {
        let rule = policy(&["Example.ORG."]);
        assert!(rule.allows("example.org", 443));
        assert!(rule.allows("EXAMPLE.ORG", 80));
        assert!(rule.allows("example.org.", 443));
    }

    #[test]
    fn ip_rules_match_their_address_however_it_is_written() {
        let v4 = policy(&["127.0.0.1:9931"]);
        assert!(v4.allows("127.0.0.1", 9931));
        assert!(!v4.allows("127.0.0.2", 9931));
        assert!(!v4.allows("127.0.0.1", 443));
        let v6 = policy(&["[2001:DB8::1]"]);
        assert!(v6.allows("2001:db8::1", 443));
        assert!(v6.allows("2001:0db8:0000:0000:0000:0000:0000:0001", 80));
        assert!(!v6.allows("2001:db8::2", 443));
    }

    #[test]
    fn matching_rules_union() {
        for rules in [["a.org:443", "a.org:9931"], ["a.org:9931", "a.org:443"]] {
            let both = policy(&rules);
            assert!(both.allows("a.org", 443));
            assert!(both.allows("a.org", 9931));
            assert!(!both.allows("a.org", 80));
        }
    }

    #[test]
    fn the_empty_policy_denies_everything() {
        let nothing = policy(&[]);
        assert!(nothing.is_empty());
        assert!(!nothing.allows("example.org", 443));
        assert!(!nothing.allows("127.0.0.1", 80));
    }

    #[test]
    fn an_opened_name_never_opens_a_special_use_address() {
        let example = policy(&["example.org", "*.example.org"]);
        let target = example
            .authorize(Host::parse("example.org").unwrap(), 443)
            .unwrap();
        for addr in [
            "127.0.0.1",
            "127.0.0.53",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "192.0.0.8",
            "192.0.0.11",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "192.88.99.2",
            "240.0.0.1",
            "255.255.255.255",
            "0.0.0.0",
            "::",
            "0100::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001::1",
            "2001:1::4",
            "2001:2::1",
            "2001:db8::1",
            "3fff::1",
            "3fff:fff:ffff::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "2002:7f00:0001::",
            "2002:808:808::",
        ] {
            let ip = addr.parse::<IpAddr>().expect("the address parses");
            assert!(!target.allows_ip(ip), "a name rule must not open {addr}");
        }
    }

    #[test]
    fn an_opened_name_opens_every_public_address_it_resolves_to() {
        let example = policy(&["example.org"]);
        let target = example
            .authorize(Host::parse("example.org").unwrap(), 443)
            .unwrap();
        for addr in [
            "93.184.216.34",
            "151.101.0.1",
            "192.0.0.9",
            "192.0.0.10",
            "::ffff:8.8.8.8",
            "2001:1::3",
            "2001:3::1",
            "2001:4:112::1",
            "2606:2800:220:1:248:1893:25c8:1946",
            "3fff:1000::1",
        ] {
            let ip = addr.parse::<IpAddr>().expect("the address parses");
            assert!(target.allows_ip(ip), "a name rule must open {addr}");
        }
    }

    #[test]
    fn an_address_named_by_a_rule_opens_however_special() {
        let loopback = policy(&["127.0.0.1:9931"]);
        assert!(!loopback.allows("127.0.0.1", 443));
        let target = loopback
            .authorize(Host::parse("127.0.0.1").unwrap(), 9931)
            .unwrap();
        assert!(target.allows_ip(Ipv4Addr::LOCALHOST.into()));
        assert!(!target.allows_ip("93.184.216.34".parse().unwrap()));
    }

    #[test]
    fn an_explicit_ip_rule_also_allows_that_answer_for_an_allowed_name() {
        let policy = policy(&["example.org", "127.0.0.1:443", "[fec0::1]:443"]);
        let site_local = "fec0::1".parse().unwrap();
        assert!(
            policy
                .authorize(Host::parse("example.org").unwrap(), 443)
                .unwrap()
                .allows_ip(site_local)
        );
        assert!(
            !policy
                .authorize(Host::parse("example.org").unwrap(), 80)
                .unwrap()
                .allows_ip(site_local)
        );
        let loopback = Ipv4Addr::LOCALHOST.into();
        assert!(
            policy
                .authorize(Host::parse("example.org").unwrap(), 443)
                .unwrap()
                .allows_ip(loopback)
        );
        assert!(
            !policy
                .authorize(Host::parse("example.org").unwrap(), 80)
                .unwrap()
                .allows_ip(loopback)
        );
        assert!(!policy.allows("other.example.org", 443));
    }

    #[test]
    fn a_wildcard_covers_only_its_subdomains_even_through_the_ip_gate() {
        let crates = policy(&["*.crates.io"]);
        let public = "151.101.0.1".parse::<IpAddr>().unwrap();
        let target = crates
            .authorize(Host::parse("static.crates.io").unwrap(), 443)
            .unwrap();
        assert!(target.allows_ip(public));
        assert!(!target.allows_ip(Ipv4Addr::LOCALHOST.into()));
    }

    #[test]
    fn a_toml_array_of_rules_deserializes_and_a_broken_rule_fails_it() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fixture {
            allowed_hosts: EgressPolicy,
        }

        let fixture: Fixture = toml::from_str(
            r#"allowed_hosts = ["pypi.org", "*.pythonhosted.org", "github.com:22", "[2001:db8::1]:1234", "127.0.0.1:9931"]"#,
        )
        .unwrap();
        assert!(fixture.allowed_hosts.allows("files.pythonhosted.org", 443));
        assert!(fixture.allowed_hosts.allows("127.0.0.1", 9931));
        assert!(
            toml::from_str::<Fixture>(r#"allowed_hosts = ["exämple.org"]"#).is_err(),
            "a broken rule must fail deserialization, not silently deny later"
        );
    }
}
