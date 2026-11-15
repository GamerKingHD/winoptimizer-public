//! `event.update`: Windows Update install and download results.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use super::event_probe::{event_source, ChannelSpec, EventLogProbe};
use super::eventlog::RawEvent;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, Subject};

const WU_CLIENT: &str = "Microsoft-Windows-WindowsUpdateClient";
/// Subject key used when the update title carries no KB number. Every update
/// fact keeps the declared `update` subject kind; `Subject::update` normalises
/// this to the key `UNKNOWN`, which groups all KB-less results together.
const UNKNOWN_UPDATE: &str = "unknown";

pub const PROBE: EventLogProbe = EventLogProbe {
    id: "event.update",
    version: 1,
    title: "Windows Update results",
    admin: false,
    emits: &[
        "update.install_succeeded",
        "update.install_failed",
        "update.download_failed",
    ],
    channels: &[ChannelSpec {
        channel: "Microsoft-Windows-WindowsUpdateClient/Operational",
        xpath: "*[System[Provider[@Name='Microsoft-Windows-WindowsUpdateClient'] and (EventID=19 or EventID=20 or EventID=25 or EventID=31)]]",
    }],
    map: map_event,
};

/// `0x` prefix -> hex; 8 hex digits -> bare hex; otherwise decimal, then hex.
fn parse_error_code(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u64::from_str_radix(h, 16).ok();
    }
    if s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return u64::from_str_radix(s, 16).ok();
    }
    s.parse::<u64>()
        .ok()
        .or_else(|| u64::from_str_radix(s, 16).ok())
}

/// KB number from the update title; the title itself is never kept.
fn extract_kb(title: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)KB\d+").expect("static regex"));
    re.find(title).map(|m| m.as_str().to_ascii_uppercase())
}

pub fn map_event(channel: &str, ev: &RawEvent) -> Option<FactDraft> {
    if ev.provider != WU_CLIENT {
        return None;
    }
    let (kind, confidence) = match ev.event_id {
        19 => ("update.install_succeeded", EvidenceConfidence::Medium),
        20 => ("update.install_failed", EvidenceConfidence::High),
        25 | 31 => ("update.download_failed", EvidenceConfidence::High),
        _ => return None,
    };
    let value: Value = if ev.event_id == 19 {
        json!({})
    } else {
        let code = ev.data("errorCode").and_then(parse_error_code).unwrap_or(0);
        json!({ "error_code": code })
    };
    let subject = ev
        .data("updateTitle")
        .and_then(extract_kb)
        .map(|kb| Subject::update(&kb))
        .unwrap_or_else(|| Subject::update(UNKNOWN_UPDATE));
    Some(FactDraft {
        kind: kind.to_string(),
        subject,
        observed_at: ev.time_created_ms,
        value,
        confidence,
        source_ref: event_source(channel, ev),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::fact_kinds::{find_kind, validate_value};
    use crate::diagnostics::probe::eventlog::parse_event_xml;
    use crate::diagnostics::probe::{registry, ProbeCost};

    const WU_19: &str = include_str!("fixtures/wu_19.xml");
    const WU_20: &str = include_str!("fixtures/wu_20.xml");
    const WU_25: &str = include_str!("fixtures/wu_25.xml");
    const WHEA_18: &str = include_str!("fixtures/whea_18.xml");

    const CHANNEL: &str = "Microsoft-Windows-WindowsUpdateClient/Operational";

    fn map(xml: &str) -> Option<FactDraft> {
        map_event(CHANNEL, &parse_event_xml(xml).unwrap())
    }

    fn assert_valid(d: &FactDraft) {
        let kind = find_kind(&d.kind).expect("kind registered");
        validate_value(kind, &d.value).expect("value valid");
        assert!(PROBE.emits.contains(&d.kind.as_str()));
        assert_eq!(d.subject.kind, kind.subject, "{} subject kind", d.kind);
    }

    #[test]
    fn id_19_install_succeeded() {
        let d = map(WU_19).unwrap();
        assert_eq!(d.kind, "update.install_succeeded");
        assert_eq!(d.value, json!({}));
        assert_eq!(d.subject, Subject::update("KB5088888"));
        assert_eq!(d.confidence, EvidenceConfidence::Medium);
        assert_valid(&d);
    }

    #[test]
    fn id_20_install_failed() {
        let d = map(WU_20).unwrap();
        assert_eq!(d.kind, "update.install_failed");
        assert_eq!(d.value, json!({ "error_code": 0x80070643u64 }));
        assert_eq!(d.subject, Subject::update("KB5099999"));
        assert_eq!(d.confidence, EvidenceConfidence::High);
        assert_valid(&d);
    }

    #[test]
    fn id_25_and_31_download_failed() {
        for id in [25u32, 31] {
            let xml = WU_25.replace("<EventID>25<", &format!("<EventID>{id}<"));
            let d = map(&xml).unwrap();
            assert_eq!(d.kind, "update.download_failed");
            assert_eq!(d.value, json!({ "error_code": 0x80072EE2u64 }));
            assert_eq!(d.subject, Subject::update("KB2267602"));
            assert_eq!(d.confidence, EvidenceConfidence::High);
            assert_valid(&d);
        }
    }

    #[test]
    fn update_title_not_stored() {
        for xml in [WU_19, WU_20, WU_25] {
            let d = map(xml).unwrap();
            let text = format!("{d:?}");
            assert!(!text.contains("Cumulative"));
            assert!(!text.contains("Defender"));
            assert!(!text.contains("Framework"));
        }
    }

    #[test]
    fn no_kb_falls_back_to_unknown_update_subject() {
        let xml = WU_20.replace("(KB5099999)", "");
        let d = map(&xml).unwrap();
        assert_eq!(d.subject, Subject::update(UNKNOWN_UPDATE));
        assert_eq!(d.subject.key, "UNKNOWN");
        assert_valid(&d);
        let xml = WU_20.replace("updateTitle", "other");
        let d = map(&xml).unwrap();
        assert_eq!(d.subject, Subject::update(UNKNOWN_UPDATE));
        assert_valid(&d);
    }

    #[test]
    fn kb_match_is_case_insensitive() {
        let xml = WU_20.replace("(KB5099999)", "(kb5012345)");
        assert_eq!(map(&xml).unwrap().subject, Subject::update("KB5012345"));
    }

    #[test]
    fn error_code_formats() {
        assert_eq!(parse_error_code("0x80070643"), Some(0x80070643));
        assert_eq!(parse_error_code("80070643"), Some(0x80070643));
        assert_eq!(parse_error_code("2147942979"), Some(2147942979));
        assert_eq!(parse_error_code("12"), Some(12));
        assert_eq!(parse_error_code("zz"), None);
        let xml = WU_20.replace("0x80070643", "2147942979");
        assert_eq!(
            map(&xml).unwrap().value,
            json!({ "error_code": 2147942979u64 })
        );
    }

    #[test]
    fn missing_error_code_is_zero() {
        let xml = WU_20.replace("errorCode", "other");
        let d = map(&xml).unwrap();
        assert_eq!(d.value, json!({ "error_code": 0 }));
        assert_valid(&d);
    }

    #[test]
    fn unrelated_provider_or_id_is_none() {
        assert!(map(WHEA_18).is_none());
        assert!(map(&WU_20.replace("<EventID>20<", "<EventID>21<")).is_none());
    }

    #[test]
    fn registry_contains_event_update() {
        let probes = registry();
        let p = probes.iter().find(|p| p.id() == "event.update").unwrap();
        assert_eq!(p.version(), 1);
        assert!(!p.requires_admin());
        assert_eq!(p.cost(), ProbeCost::Moderate);
    }
}
