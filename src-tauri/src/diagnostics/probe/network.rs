//! `network.config`: per-adapter link, gateway, DHCP and DNS classification.
//! Addresses are only counted as public/private; no address text is stored.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde_json::json;
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
    GAA_FLAG_SKIP_MULTICAST, GAA_FLAG_SKIP_UNICAST, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL,
    IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_DHCP_ENABLED, IP_ADAPTER_DNS_SERVER_ADDRESS_XP,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
};

use super::{Probe, ProbeContext, ProbeCost, ProbeError, ProbeOutput};
use crate::core::bounded_process::RunControl;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, SourceRef, Subject, SubjectKind};

const INITIAL_BUFFER_BYTES: usize = 16 * 1024;
const QUERY_ATTEMPTS: usize = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct AdapterSnapshot {
    pub adapter_guid: String,
    pub if_type: u32,
    pub oper_up: bool,
    pub has_gateway: bool,
    pub dhcp: bool,
    pub dns: Vec<IpAddr>,
}

fn is_private_v4(ip: &Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local() || ip.is_loopback()
}

fn is_private_v6(ip: &Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    ip.is_loopback()
        || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (first & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
        || (first & 0xfe00) == 0xfc00 // ULA fc00::/7
}

/// RFC1918, link-local, loopback, IPv6 ULA `fc00::/7` (and the deprecated
/// site-local `fec0::/10` Windows uses as placeholder resolvers) are private.
pub fn is_private_dns(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_private_v4(&v4),
            None => is_private_v6(v6),
        },
    }
}

pub fn to_facts(adapters: &[AdapterSnapshot], now: i64) -> Vec<FactDraft> {
    adapters
        .iter()
        .map(|a| {
            let private = a.dns.iter().filter(|ip| is_private_dns(ip)).count() as u64;
            let public = a.dns.len() as u64 - private;
            FactDraft {
                kind: "network.adapter_state".to_string(),
                subject: Subject::hashed(
                    SubjectKind::Adapter,
                    &a.if_type.to_string(),
                    &a.adapter_guid,
                ),
                observed_at: now,
                value: json!({
                    "oper_up": a.oper_up,
                    "has_gateway": a.has_gateway,
                    "dhcp": a.dhcp,
                    "dns_public": public,
                    "dns_private": private,
                }),
                confidence: EvidenceConfidence::High,
                source_ref: SourceRef::Snapshot {
                    source: "iphlpapi".to_string(),
                },
            }
        })
        .collect()
}

/// # Safety
/// `sa` must be null or point to a valid socket address of its declared family.
unsafe fn sockaddr_ip(sa: *const SOCKADDR) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    let family = (*sa).sa_family;
    if family == AF_INET {
        let v4 = &*(sa as *const SOCKADDR_IN);
        Some(IpAddr::V4(Ipv4Addr::from(
            v4.sin_addr.S_un.S_addr.to_ne_bytes(),
        )))
    } else if family == AF_INET6 {
        let v6 = &*(sa as *const SOCKADDR_IN6);
        Some(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.u.Byte)))
    } else {
        None
    }
}

/// # Safety
/// `ptr` must be null or the head of a DNS server list owned by a live adapter buffer.
unsafe fn dns_servers(mut ptr: *const IP_ADAPTER_DNS_SERVER_ADDRESS_XP) -> Vec<IpAddr> {
    let mut out = Vec::new();
    while !ptr.is_null() {
        out.extend(sockaddr_ip((*ptr).Address.lpSockaddr));
        ptr = (*ptr).Next;
    }
    out
}

/// Raw adapter list in a u64 buffer (keeps the structures 8-byte aligned).
fn query_adapters() -> Result<Vec<u64>, ProbeError> {
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_UNICAST
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST;
    let mut bytes = INITIAL_BUFFER_BYTES as u32;
    for _ in 0..QUERY_ATTEMPTS {
        let mut buf = vec![0u64; (bytes as usize).div_ceil(8)];
        let mut len = (buf.len() * 8) as u32;
        // SAFETY: `buf` provides `len` writable bytes and outlives the call.
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                &mut len,
            )
        };
        if rc == NO_ERROR.0 {
            return Ok(buf);
        }
        if rc == ERROR_NO_DATA.0 {
            return Ok(Vec::new());
        }
        if rc != ERROR_BUFFER_OVERFLOW.0 {
            return Err(ProbeError::Failed(format!(
                "GetAdaptersAddresses failed: {rc}"
            )));
        }
        bytes = len;
    }
    Err(ProbeError::Failed(
        "adapter list kept changing size".to_string(),
    ))
}

fn read_adapters(control: &RunControl) -> Result<Vec<AdapterSnapshot>, ProbeError> {
    let buf = query_adapters()?;
    let mut adapters = Vec::new();
    if buf.is_empty() {
        return Ok(adapters);
    }
    let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !cur.is_null() {
        if control.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        // SAFETY: `cur` is the head or a `Next` link of the list GetAdaptersAddresses
        // wrote into `buf`, which stays alive and unmodified for this loop.
        let a = unsafe { &*cur };
        if a.IfType != IF_TYPE_SOFTWARE_LOOPBACK && a.IfType != IF_TYPE_TUNNEL {
            let adapter_guid = if a.AdapterName.is_null() {
                String::new()
            } else {
                // SAFETY: AdapterName is a NUL-terminated ANSI string inside `buf`.
                unsafe { a.AdapterName.to_string() }.unwrap_or_default()
            };
            // SAFETY: both union views are a plain u32; reading Flags is always valid.
            let flags = unsafe { a.Anonymous2.Flags };
            adapters.push(AdapterSnapshot {
                adapter_guid,
                if_type: a.IfType,
                oper_up: a.OperStatus == IfOperStatusUp,
                has_gateway: !a.FirstGatewayAddress.is_null(),
                dhcp: flags & IP_ADAPTER_DHCP_ENABLED != 0,
                // SAFETY: the DNS list lives inside `buf`.
                dns: unsafe { dns_servers(a.FirstDnsServerAddress) },
            });
        }
        cur = a.Next;
    }
    Ok(adapters)
}

pub struct NetworkConfigProbe;

impl Probe for NetworkConfigProbe {
    fn id(&self) -> &'static str {
        "network.config"
    }
    fn version(&self) -> u32 {
        1
    }
    fn title(&self) -> &'static str {
        "Network adapter configuration"
    }
    fn cost(&self) -> ProbeCost {
        ProbeCost::Cheap
    }
    fn requires_admin(&self) -> bool {
        false
    }
    fn emits(&self) -> &'static [&'static str] {
        &["network.adapter_state"]
    }

    fn collect(&self, ctx: &ProbeContext, control: &RunControl) -> Result<ProbeOutput, ProbeError> {
        if control.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        let adapters = read_adapters(control)?;
        Ok(ProbeOutput {
            facts: to_facts(&adapters, ctx.now),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::evidence::EvidenceConfidence;
    use crate::diagnostics::fact::{SourceRef, Subject, SubjectKind};
    use crate::diagnostics::fact_kinds::{find_kind, validate_value};

    fn assert_valid(d: &FactDraft) {
        let kind = find_kind(&d.kind).expect("kind registered");
        validate_value(kind, &d.value).expect("value valid");
        assert_eq!(d.subject.kind, kind.subject, "{} subject kind", d.kind);
        assert_eq!(d.confidence, EvidenceConfidence::High);
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    const GUID: &str = "{4D36E972-E325-11CE-BFC1-08002BE10318}";

    fn sample() -> AdapterSnapshot {
        AdapterSnapshot {
            adapter_guid: GUID.to_string(),
            if_type: 6,
            oper_up: true,
            has_gateway: true,
            dhcp: true,
            dns: vec![ip("8.8.8.8"), ip("192.168.1.1"), ip("fd00::1")],
        }
    }

    #[test]
    fn dns_classification() {
        assert!(!is_private_dns(&ip("8.8.8.8")));
        assert!(!is_private_dns(&ip("2001:4860:4860::8888")));
        for s in [
            "192.168.1.1",
            "10.0.0.1",
            "172.16.0.1",
            "169.254.1.1",
            "127.0.0.1",
            "fe80::1",
            "fd00::1",
            "fc00::1",
            "::1",
            "fec0:0:0:ffff::1",
            "::ffff:192.168.1.1",
        ] {
            assert!(is_private_dns(&ip(s)), "{s} should be private");
        }
        assert!(!is_private_dns(&ip("172.32.0.1")));
    }

    #[test]
    fn adapter_state_fact() {
        let facts = to_facts(&[sample()], 11);
        assert_eq!(facts.len(), 1);
        let f = &facts[0];
        assert_valid(f);
        assert_eq!(f.kind, "network.adapter_state");
        assert_eq!(f.observed_at, 11);
        assert_eq!(f.subject, Subject::hashed(SubjectKind::Adapter, "6", GUID));
        assert_eq!(f.value["oper_up"], true);
        assert_eq!(f.value["has_gateway"], true);
        assert_eq!(f.value["dhcp"], true);
        assert_eq!(f.value["dns_public"], 1);
        assert_eq!(f.value["dns_private"], 2);
        assert_eq!(
            f.source_ref,
            SourceRef::Snapshot {
                source: "iphlpapi".into()
            }
        );
    }

    #[test]
    fn adapter_value_has_no_addresses() {
        let facts = to_facts(&[sample()], 1);
        let f = &facts[0];
        let obj = f.value.as_object().unwrap();
        assert!(obj.values().all(|v| v.is_boolean() || v.is_u64()));
        let serialized = serde_json::to_string(f).unwrap();
        for needle in ["8.8.8.8", "192.168", "fd00", "4D36E972", "4d36e972"] {
            assert!(!serialized.contains(needle), "leaked {needle}");
        }
        // No dotted-quad or colon-separated address text in the value itself.
        for v in obj.values() {
            let text = v.to_string();
            assert!(!text.contains('.') && !text.contains(':'), "{text}");
        }
        assert!(!f.subject.key.contains('{'));
    }

    #[test]
    fn registered_in_registry() {
        let probe = NetworkConfigProbe;
        assert!(super::super::registry()
            .iter()
            .any(|p| p.id() == probe.id()));
        assert!(!probe.requires_admin());
        assert_eq!(probe.cost(), ProbeCost::Cheap);
    }

    #[cfg(windows)]
    #[test]
    fn live_collect_is_ok_and_valid() {
        use std::collections::HashMap;
        use std::time::{Duration, Instant};
        let ctx = ProbeContext {
            now: 1_000,
            lookback_ms: 0,
            cursors: HashMap::new(),
            is_elevated: false,
            max_records_per_channel: 5000,
            deadline: Instant::now() + Duration::from_secs(15),
        };
        let out = NetworkConfigProbe
            .collect(&ctx, &RunControl::unbounded_cancel())
            .expect("network.config collect");
        for f in &out.facts {
            assert_valid(f);
            assert_eq!(f.observed_at, 1_000);
            assert!(!f.subject.key.contains('{'));
        }
    }
}
