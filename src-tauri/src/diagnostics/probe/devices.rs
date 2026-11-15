//! `device.problems`: present device nodes that report a problem code (CfgMgr32).
//! The device instance id is only hashed into the subject; it is never stored.

use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use serde_json::json;
use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Registry_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_ID_ListW,
    CM_Get_Device_ID_List_SizeW, CM_Locate_DevNodeW, CM_DEVNODE_STATUS_FLAGS, CM_DRP_CLASS,
    CM_DRP_DEVICEDESC, CM_DRP_FRIENDLYNAME, CM_GETIDLIST_FILTER_PRESENT, CM_LOCATE_DEVNODE_NORMAL,
    CM_PROB, CONFIGRET, CR_BUFFER_SMALL, CR_SUCCESS, DN_HAS_PROBLEM,
};

use super::{Probe, ProbeContext, ProbeCost, ProbeError, ProbeOutput};
use crate::core::bounded_process::RunControl;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, SourceRef, Subject, SubjectKind};

const UNKNOWN_CLASS: &str = "unknown";
const ID_LIST_ATTEMPTS: usize = 4;
const DEADLINE_WARNING: &str = "deadline reached, partial device scan";
const UNKNOWN_NAME: &str = "unknown";
const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceSnapshot {
    pub instance_id: String,
    pub setup_class: String,
    /// Raw chosen name (see `choose_device_name`); sanitized before it reaches a fact.
    pub friendly_name: String,
    pub problem_code: u32,
}

pub fn to_facts(devices: &[DeviceSnapshot], now: i64) -> Vec<FactDraft> {
    devices
        .iter()
        .map(|d| {
            let class = d.setup_class.trim();
            let class = if class.is_empty() {
                UNKNOWN_CLASS
            } else {
                class
            };
            FactDraft {
                kind: "device.problem".to_string(),
                subject: Subject::hashed(
                    SubjectKind::Device,
                    &class.to_ascii_lowercase(),
                    &d.instance_id,
                ),
                observed_at: now,
                value: json!({
                    "problem_code": d.problem_code,
                    "setup_class": class,
                    "friendly_name": sanitize_device_name(&d.friendly_name),
                }),
                confidence: EvidenceConfidence::High,
                source_ref: SourceRef::Snapshot {
                    source: "cfgmgr32".to_string(),
                },
            }
        })
        .collect()
}

fn ipv4_literal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d{1,3}(\.\d{1,3}){3}\b").expect("valid regex"))
}

/// Two or more ':' between hex groups (e.g. `fe80::1`, `2001:db8:0:1`).
fn ipv6_literal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[0-9A-Fa-f]{0,4}(:[0-9A-Fa-f]{0,4}){2,}").expect("valid regex"))
}

/// Device names can carry IP or host names (WSD printers, UNC queues) or user-assigned
/// names (Bluetooth "Alice's phone"). Anything that looks like one becomes "unknown";
/// otherwise the name is trimmed and capped at `MAX_NAME_CHARS` chars.
pub fn sanitize_device_name(s: &str) -> String {
    // U+2019 RIGHT SINGLE QUOTATION MARK, built from its code so the source stays ASCII.
    let curly = char::from_u32(0x2019).expect("valid char");
    let lower = s.to_lowercase();
    let possessive = lower.contains("'s") || lower.contains(&format!("{curly}s"));
    if ipv4_literal_re().is_match(s)
        || ipv6_literal_re().is_match(s)
        || s.contains('\\')
        || s.contains('@')
        || possessive
    {
        return UNKNOWN_NAME.to_string();
    }
    let trimmed: String = s.trim().chars().take(MAX_NAME_CHARS).collect();
    trimmed.trim_end().to_string()
}

/// Value for `friendly_name`: the driver's generic DEVICEDESC is preferred because
/// FRIENDLYNAME is often user-assigned or embeds network names; FRIENDLYNAME is only a
/// fallback. The result is still passed through `sanitize_device_name` in `to_facts`.
fn choose_device_name(device_desc: Option<String>, friendly_name: Option<String>) -> String {
    device_desc.or(friendly_name).unwrap_or_default()
}

/// Splits a UTF-16 multi-string (NUL separated, double-NUL terminated).
fn split_multi_sz(buf: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    for part in buf.split(|c| *c == 0) {
        if part.is_empty() {
            // An empty element is the list terminator.
            break;
        }
        out.push(String::from_utf16_lossy(part));
    }
    out
}

fn cr_error(call: &str, cr: CONFIGRET) -> ProbeError {
    ProbeError::Failed(format!("{call} failed: CONFIGRET {}", cr.0))
}

/// Present device instance ids as a raw multi-string; retries when the list grows.
fn device_id_list() -> Result<Vec<u16>, ProbeError> {
    for _ in 0..ID_LIST_ATTEMPTS {
        let mut len = 0u32;
        // SAFETY: `len` is a live out pointer; a null filter is allowed with FILTER_PRESENT.
        let cr = unsafe {
            CM_Get_Device_ID_List_SizeW(&mut len, PCWSTR::null(), CM_GETIDLIST_FILTER_PRESENT)
        };
        if cr != CR_SUCCESS {
            return Err(cr_error("CM_Get_Device_ID_List_SizeW", cr));
        }
        let mut buf = vec![0u16; len as usize];
        // SAFETY: `buf` is a live mutable slice; the API writes at most `buf.len()` chars.
        let cr = unsafe {
            CM_Get_Device_ID_ListW(PCWSTR::null(), &mut buf, CM_GETIDLIST_FILTER_PRESENT)
        };
        if cr == CR_SUCCESS {
            return Ok(buf);
        }
        if cr != CR_BUFFER_SMALL {
            return Err(cr_error("CM_Get_Device_ID_ListW", cr));
        }
    }
    Err(ProbeError::Failed(
        "device id list kept changing size".to_string(),
    ))
}

/// A string devnode registry property, or `None` when absent or empty.
fn devnode_string(devinst: u32, property: u32) -> Option<String> {
    let mut len = 0u32;
    // SAFETY: size query with no buffer; `len` is a live out pointer.
    let cr =
        unsafe { CM_Get_DevNode_Registry_PropertyW(devinst, property, None, None, &mut len, 0) };
    if (cr != CR_BUFFER_SMALL && cr != CR_SUCCESS) || len == 0 {
        return None;
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2)];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` holds `len` bytes and outlives the call; `len` is a live out pointer.
    let cr = unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            devinst,
            property,
            None,
            Some(buf.as_mut_ptr().cast()),
            &mut len,
            0,
        )
    };
    if cr != CR_SUCCESS {
        return None;
    }
    let s = split_multi_sz(&buf).into_iter().next()?;
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// `(devinst, problem_code)` for a present device with DN_HAS_PROBLEM set, else `None`.
fn problem_of(instance_id: &str) -> Option<(u32, u32)> {
    let wide: Vec<u16> = instance_id.encode_utf16().chain(Some(0)).collect();
    let mut devinst = 0u32;
    // SAFETY: `wide` is NUL-terminated and outlives the call; `devinst` is a live out pointer.
    let cr = unsafe {
        CM_Locate_DevNodeW(
            &mut devinst,
            PCWSTR(wide.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        )
    };
    if cr != CR_SUCCESS {
        // Device vanished between the list and the lookup.
        return None;
    }
    let mut status = CM_DEVNODE_STATUS_FLAGS(0);
    let mut problem = CM_PROB(0);
    // SAFETY: both out pointers reference live locals; `devinst` came from CM_Locate_DevNodeW.
    let cr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) };
    if cr != CR_SUCCESS || status.0 & DN_HAS_PROBLEM.0 == 0 {
        return None;
    }
    Some((devinst, problem.0))
}

pub struct DeviceProblemsProbe;

impl Probe for DeviceProblemsProbe {
    fn id(&self) -> &'static str {
        "device.problems"
    }
    fn version(&self) -> u32 {
        1
    }
    fn title(&self) -> &'static str {
        "Device problem codes"
    }
    fn cost(&self) -> ProbeCost {
        ProbeCost::Moderate
    }
    fn requires_admin(&self) -> bool {
        false
    }
    fn emits(&self) -> &'static [&'static str] {
        &["device.problem"]
    }

    fn collect(&self, ctx: &ProbeContext, control: &RunControl) -> Result<ProbeOutput, ProbeError> {
        let mut out = ProbeOutput::default();
        if control.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        let ids = split_multi_sz(&device_id_list()?);
        let mut devices = Vec::new();
        for instance_id in ids {
            if control.is_cancelled() {
                return Err(ProbeError::Cancelled);
            }
            if Instant::now() >= ctx.deadline {
                out.warnings.push(DEADLINE_WARNING.to_string());
                break;
            }
            let Some((devinst, problem_code)) = problem_of(&instance_id) else {
                continue;
            };
            let setup_class =
                devnode_string(devinst, CM_DRP_CLASS).unwrap_or_else(|| UNKNOWN_CLASS.to_string());
            let device_desc = devnode_string(devinst, CM_DRP_DEVICEDESC);
            let fallback = if device_desc.is_none() {
                devnode_string(devinst, CM_DRP_FRIENDLYNAME)
            } else {
                None
            };
            let friendly_name = choose_device_name(device_desc, fallback);
            devices.push(DeviceSnapshot {
                instance_id,
                setup_class,
                friendly_name,
                problem_code,
            });
        }
        out.facts = to_facts(&devices, ctx.now);
        Ok(out)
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

    const INSTANCE: &str = r"PCI\VEN_8086&DEV_15B8&SUBSYS_00000000&REV_31\3&11583659&0&FE";

    fn sample() -> DeviceSnapshot {
        DeviceSnapshot {
            instance_id: INSTANCE.to_string(),
            setup_class: "Net".to_string(),
            friendly_name: "Ethernet Connection".to_string(),
            problem_code: 28,
        }
    }

    #[test]
    fn device_problem_hashes_instance_id() {
        let facts = to_facts(&[sample()], 5);
        assert_eq!(facts.len(), 1);
        let f = &facts[0];
        assert_valid(f);
        assert_eq!(f.kind, "device.problem");
        assert_eq!(f.observed_at, 5);
        assert_eq!(
            f.subject,
            Subject::hashed(SubjectKind::Device, "net", INSTANCE)
        );
        assert!(f.subject.key.starts_with("net:"));
        assert_eq!(f.value["problem_code"], 28);
        assert_eq!(f.value["setup_class"], "Net");
        assert_eq!(f.value["friendly_name"], "Ethernet Connection");
        assert_eq!(
            f.source_ref,
            SourceRef::Snapshot {
                source: "cfgmgr32".into()
            }
        );
        let serialized = serde_json::to_string(f).unwrap();
        for needle in ["VEN_8086", "PCI", "11583659", "DEV_15B8"] {
            assert!(!serialized.contains(needle), "leaked {needle}");
        }
    }

    #[test]
    fn missing_class_uses_unknown_prefix() {
        let mut d = sample();
        d.setup_class = String::new();
        let f = &to_facts(&[d], 1)[0];
        assert_valid(f);
        assert!(f.subject.key.starts_with("unknown:"));
        assert_eq!(f.value["setup_class"], "unknown");
    }

    #[test]
    fn device_names_with_network_or_user_names_are_unknown() {
        let curly = char::from_u32(0x2019).unwrap();
        for name in [
            "Printer at 192.168.1.20",
            "Alice's iPhone",
            &format!("Bob{curly}s AirPods"),
            r"\\HOST\printer",
            "fe80::1%3 printer",
            "2001:db8:0:1 scanner",
            "scan@office",
        ] {
            assert_eq!(sanitize_device_name(name), "unknown", "{name}");
        }
    }

    #[test]
    fn generic_device_names_are_kept_trimmed_and_capped() {
        assert_eq!(sanitize_device_name("WSD Print Device"), "WSD Print Device");
        assert_eq!(
            sanitize_device_name("  USB Composite Device "),
            "USB Composite Device"
        );
        assert_eq!(sanitize_device_name("Port 1: Hub"), "Port 1: Hub");
        let long = "A".repeat(100);
        assert_eq!(sanitize_device_name(&long).len(), 64);
    }

    #[test]
    fn device_desc_preferred_over_friendly_name() {
        assert_eq!(
            choose_device_name(
                Some("Generic Bluetooth Device".into()),
                Some("Alice".into())
            ),
            "Generic Bluetooth Device"
        );
        assert_eq!(
            choose_device_name(None, Some("Fallback".into())),
            "Fallback"
        );
        assert_eq!(choose_device_name(None, None), "");
    }

    #[test]
    fn to_facts_sanitizes_friendly_name() {
        let mut d = sample();
        d.friendly_name = "Alice's iPhone".into();
        let f = &to_facts(&[d], 1)[0];
        assert_valid(f);
        assert_eq!(f.value["friendly_name"], "unknown");
    }

    #[test]
    fn multi_sz_split() {
        let mut buf: Vec<u16> = "A\\1".encode_utf16().collect();
        buf.push(0);
        buf.extend("B\\2".encode_utf16());
        buf.extend([0, 0]);
        assert_eq!(split_multi_sz(&buf), vec!["A\\1", "B\\2"]);
        assert!(split_multi_sz(&[0, 0]).is_empty());
        assert!(split_multi_sz(&[]).is_empty());
        let no_terminator: Vec<u16> = "C".encode_utf16().collect();
        assert_eq!(split_multi_sz(&no_terminator), vec!["C"]);
    }

    #[test]
    fn registered_in_registry() {
        let probe = DeviceProblemsProbe;
        assert!(super::super::registry()
            .iter()
            .any(|p| p.id() == probe.id()));
        assert!(!probe.requires_admin());
        assert_eq!(probe.cost(), ProbeCost::Moderate);
    }

    #[cfg(windows)]
    #[test]
    fn live_collect_is_ok_and_valid() {
        use std::collections::HashMap;
        use std::time::Duration;
        let ctx = ProbeContext {
            now: 1_000,
            lookback_ms: 0,
            cursors: HashMap::new(),
            is_elevated: false,
            max_records_per_channel: 5000,
            deadline: Instant::now() + Duration::from_secs(15),
        };
        let out = DeviceProblemsProbe
            .collect(&ctx, &RunControl::unbounded_cancel())
            .expect("device.problems collect");
        for f in &out.facts {
            assert_valid(f);
            assert_eq!(f.observed_at, 1_000);
            assert!(!f.subject.key.contains('\\'));
        }
        // The present-device list itself must be readable non-elevated.
        assert!(!split_multi_sz(&device_id_list().unwrap()).is_empty());
    }
}
