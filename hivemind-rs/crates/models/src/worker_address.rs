//! Which Worker addresses Nodepool may dial.
//!
//! Nodepool dials the address a Worker registers and sends it inference requests and
//! task payloads. Strict overlay mode (`HIVEMIND_EXTERNAL_OVERLAY_MODE=strict`) accepts
//! only IPv4 addresses inside the overlay network (`vpn_network`, normally
//! 100.64.0.0/10), so traffic between nodes rides the authenticated Tailscale overlay.
//! Local mode keeps direct addresses for development and compose deployments. Both
//! modes refuse addresses that cannot name a Worker: unspecified, multicast, broadcast,
//! and link-local, where cloud metadata endpoints live.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};

/// An IPv4 network in CIDR notation, such as `100.64.0.0/10`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Cidr {
    network: u32,
    prefix: u8,
}

impl Ipv4Cidr {
    /// Parses `address/prefix`. Host bits in the address are ignored.
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid = || format!("`{}` is not an IPv4 network in CIDR notation", value.trim());
        let (address, prefix) = value.trim().split_once('/').ok_or_else(invalid)?;
        let address: Ipv4Addr = address.trim().parse().map_err(|_| invalid())?;
        let prefix: u8 = prefix.trim().parse().map_err(|_| invalid())?;
        if prefix > 32 {
            return Err(invalid());
        }
        Ok(Self {
            network: u32::from(address) & mask(prefix),
            prefix,
        })
    }

    /// The overlay network Headscale assigns by default, 100.64.0.0/10.
    pub const fn cgnat_overlay() -> Self {
        Self {
            network: 0x6440_0000,
            prefix: 10,
        }
    }

    pub fn contains(&self, address: Ipv4Addr) -> bool {
        u32::from(address) & mask(self.prefix) == self.network
    }
}

impl fmt::Display for Ipv4Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.network), self.prefix)
    }
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

/// Decides which Worker addresses Nodepool may dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerAddressPolicy {
    strict_overlay: bool,
    /// `None` when the configured overlay network is unusable. Strict mode then
    /// refuses every address instead of widening what Nodepool dials.
    overlay: Option<Ipv4Cidr>,
}

impl WorkerAddressPolicy {
    /// Local mode: direct addresses are allowed, except addresses that cannot name a Worker.
    pub fn local() -> Self {
        Self {
            strict_overlay: false,
            overlay: Some(Ipv4Cidr::cgnat_overlay()),
        }
    }

    /// Builds the policy from the configured mode and overlay network.
    pub fn from_settings(strict_overlay: bool, vpn_network: &str) -> Self {
        Self {
            strict_overlay,
            overlay: Ipv4Cidr::parse(vpn_network).ok(),
        }
    }

    /// Strict policy that reports an unusable overlay network instead of refusing quietly.
    pub fn strict_from_settings(vpn_network: &str) -> Result<Self, String> {
        Ok(Self {
            strict_overlay: true,
            overlay: Some(Ipv4Cidr::parse(vpn_network)?),
        })
    }

    pub fn is_strict(&self) -> bool {
        self.strict_overlay
    }

    /// Returns `Ok` when Nodepool may dial `address`, or the reason it may not.
    pub fn check(&self, address: &str) -> Result<(), String> {
        let host = host_of(address)?;
        let parsed = host.parse::<IpAddr>().ok();
        if let Some(ip) = parsed {
            refuse_non_worker_address(ip)?;
        }
        if !self.strict_overlay {
            return Ok(());
        }
        match self.overlay {
            None => Err("strict overlay mode has no usable vpn_network".to_owned()),
            Some(overlay) => match parsed {
                Some(IpAddr::V4(ip)) if overlay.contains(ip) => Ok(()),
                _ => Err(format!(
                    "strict overlay mode accepts only IPv4 addresses inside {overlay}"
                )),
            },
        }
    }
}

fn refuse_non_worker_address(ip: IpAddr) -> Result<(), String> {
    let refused = match ip {
        IpAddr::V4(ip) => {
            ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || ip.is_link_local()
        }
        IpAddr::V6(ip) => {
            ip.is_unspecified() || ip.is_multicast() || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
    };
    if refused {
        Err(format!("{ip} cannot be a Worker address"))
    } else {
        Ok(())
    }
}

/// The host part of `host:port`, `[v6]:port`, a bare IP, or either form behind http(s)://.
fn host_of(address: &str) -> Result<&str, String> {
    let trimmed = address.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let authority = without_scheme.split('/').next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed
            .split_once(']')
            .map(|(host, _)| host)
            .ok_or_else(|| format!("`{address}` has an unclosed IPv6 bracket"))?
    } else if authority.parse::<IpAddr>().is_ok() {
        authority
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host)
    };
    if host.is_empty() {
        Err(format!("`{address}` has no host"))
    } else {
        Ok(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_parses_and_matches_its_range() {
        let overlay = Ipv4Cidr::parse("100.64.0.0/10").expect("valid CIDR");
        assert!(overlay.contains("100.64.1.14".parse().expect("ip")));
        assert!(overlay.contains("100.127.255.255".parse().expect("ip")));
        assert!(!overlay.contains("100.128.0.0".parse().expect("ip")));
        assert!(!overlay.contains("172.16.100.148".parse().expect("ip")));
        assert!(Ipv4Cidr::parse("100.64.0.0").is_err());
        assert!(Ipv4Cidr::parse("100.64.0.0/33").is_err());
        assert!(Ipv4Cidr::parse("not-a-network/8").is_err());
        assert_eq!(
            Ipv4Cidr::parse("100.65.3.4/10").expect("valid").to_string(),
            "100.64.0.0/10",
            "host bits are dropped"
        );
    }

    #[test]
    fn strict_mode_accepts_only_the_overlay() {
        let policy = WorkerAddressPolicy::from_settings(true, "100.64.0.0/10");
        assert!(policy.check("100.64.1.14:50053").is_ok());
        assert!(policy.check("http://100.64.1.14:50053").is_ok());
        assert!(policy.check("172.16.100.148:50053").is_err());
        assert!(policy.check("127.0.0.1:50053").is_err());
        assert!(policy.check("[fd7a:115c:a1e0::4]:50053").is_err());
        assert!(policy.check("worker.example.com:50053").is_err());
    }

    #[test]
    fn local_mode_allows_direct_addresses_but_not_non_worker_ones() {
        let policy = WorkerAddressPolicy::local();
        assert!(policy.check("172.16.100.148:50053").is_ok());
        assert!(policy.check("127.0.0.1:50053").is_ok());
        assert!(policy.check("worker.example.com:50053").is_ok());
        assert!(policy.check("0.0.0.0:50053").is_err());
        assert!(policy.check("[::]:50053").is_err());
        assert!(policy.check("169.254.169.254:80").is_err());
        assert!(policy.check("http://169.254.169.254/latest").is_err());
        assert!(policy.check("[fe80::1]:50053").is_err());
        assert!(policy.check("224.0.0.1:50053").is_err());
        assert!(policy.check(":50053").is_err());
        assert!(policy.check("").is_err());
    }

    #[test]
    fn an_unusable_overlay_network_refuses_everything_in_strict_mode() {
        let policy = WorkerAddressPolicy::from_settings(true, "not-a-network");
        assert!(policy.check("100.64.1.14:50053").is_err());
        assert!(WorkerAddressPolicy::strict_from_settings("not-a-network").is_err());
    }
}
