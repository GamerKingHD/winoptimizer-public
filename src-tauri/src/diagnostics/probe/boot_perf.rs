//! `event.boot_perf`: boot duration and boot degradation events (admin).

use serde_json::json;

use super::event_probe::{event_source, ChannelSpec, EventLogProbe};
use super::eventlog::RawEvent;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, Subject, SubjectKind};

const DIAG_PERF: &str = "Microsoft-Windows-Diagnostics-Performance";

pub const PROBE: EventLogProbe = EventLogProbe {
    id: "event.boot_perf",
    version: 1,
    title: "Boot performance",
    admin: true,
    emits: &["boot.performance", "boot.degradation"],
    channels: &[ChannelSpec {
        channel: "Microsoft-Windows-Diagnostics-Performance/Operational",
        xpath: "*[System[Provider[@Name='Microsoft-Windows-Diagnostics-Performance'] and EventID>=100 and EventID<=110]]",
    }],
    map: map_event,
};

fn ms(ev: &RawEvent, name: &str) -> Option<u64> {
    ev.data(name).and_then(|s| s.trim().parse::<u64>().ok())
}

/// File name part of a path, accepting both separators.
fn file_part(s: &str) -> &str {
    s.rsplit(['\\', '/']).next().unwrap_or(s)
}

pub fn map_event(channel: &str, ev: &RawEvent) -> Option<FactDraft> {
    if ev.provider != DIAG_PERF {
        return None;
    }
    let (kind, subject, value, confidence) = match ev.event_id {
        100 => {
            let boot = ms(ev, "BootTime")?;
            (
                "boot.performance",
                Subject::system(),
                json!({
                    "boot_ms": boot,
                    "main_path_ms": ms(ev, "MainPathBootTime").unwrap_or(0),
                    "post_boot_ms": ms(ev, "BootPostBootTime").unwrap_or(0),
                }),
                EvidenceConfidence::High,
            )
        }
        101..=110 => {
            let component = ["Name", "FileName"]
                .iter()
                .filter_map(|n| ev.data(n))
                .map(|s| file_part(s.trim()))
                .find(|s| !s.is_empty())
                .unwrap_or("unknown");
            (
                "boot.degradation",
                Subject::hashed(SubjectKind::Component, "comp", &component.to_lowercase()),
                json!({
                    "event_id": ev.event_id,
                    "component": component,
                    "degradation_ms": ms(ev, "DegradationTime").unwrap_or(0),
                }),
                EvidenceConfidence::Medium,
            )
        }
        _ => return None,
    };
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

    const BOOT_100: &str = include_str!("fixtures/boot_100.xml");
    const BOOT_101: &str = include_str!("fixtures/boot_101.xml");
    const WHEA_18: &str = include_str!("fixtures/whea_18.xml");

    const CHANNEL: &str = "Microsoft-Windows-Diagnostics-Performance/Operational";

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
    fn id_100_boot_performance() {
        let d = map(BOOT_100).unwrap();
        assert_eq!(d.kind, "boot.performance");
        assert_eq!(
            d.value,
            json!({ "boot_ms": 90500, "main_path_ms": 40200, "post_boot_ms": 50300 })
        );
        assert_eq!(d.subject, Subject::system());
        assert_eq!(d.confidence, EvidenceConfidence::High);
        assert_valid(&d);
    }

    #[test]
    fn boot_100_missing_fields() {
        let xml = BOOT_100
            .replace("MainPathBootTime", "x1")
            .replace("BootPostBootTime", "x2");
        let d = map(&xml).unwrap();
        assert_eq!(
            d.value,
            json!({ "boot_ms": 90500, "main_path_ms": 0, "post_boot_ms": 0 })
        );
        assert_valid(&d);
        assert!(map(&BOOT_100.replace("'BootTime'", "'x3'")).is_none());
    }

    #[test]
    fn ids_101_to_110_degradation() {
        for id in 101u32..=110 {
            let xml = BOOT_101.replace("<EventID>101<", &format!("<EventID>{id}<"));
            let d = map(&xml).unwrap();
            assert_eq!(d.kind, "boot.degradation");
            assert_eq!(
                d.value,
                json!({ "event_id": id, "component": "Contoso Sync Helper", "degradation_ms": 12000 })
            );
            assert_eq!(d.confidence, EvidenceConfidence::Medium);
            assert_valid(&d);
        }
    }

    #[test]
    fn component_strips_directories() {
        let xml = BOOT_101.replace(
            "<Data Name='Name'>Contoso Sync Helper</Data>",
            "<Data Name='Name'>C:\\Windows\\System32\\drivers\\x.sys</Data>",
        );
        let d = map(&xml).unwrap();
        assert_eq!(d.value["component"], json!("x.sys"));
        assert!(!d.value.to_string().contains("drivers"));
        assert_valid(&d);

        let xml = BOOT_101
            .replace("<Data Name='Name'>Contoso Sync Helper</Data>", "")
            .replace(
                "C:\\Program Files\\Contoso\\sync.exe",
                "C:/Program Files/a/sync.exe",
            );
        assert_eq!(map(&xml).unwrap().value["component"], json!("sync.exe"));
    }

    #[test]
    fn degradation_missing_names_and_time() {
        let xml = BOOT_101
            .replace("'Name'", "'n1'")
            .replace("'FileName'", "'n2'")
            .replace("DegradationTime", "x4");
        let d = map(&xml).unwrap();
        assert_eq!(
            d.value,
            json!({ "event_id": 101, "component": "unknown", "degradation_ms": 0 })
        );
        assert_valid(&d);
    }

    #[test]
    fn unrelated_provider_or_id_is_none() {
        assert!(map(WHEA_18).is_none());
        assert!(map(&BOOT_100.replace("<EventID>100<", "<EventID>111<")).is_none());
        assert!(map(&BOOT_100.replace("<EventID>100<", "<EventID>99<")).is_none());
    }

    #[test]
    fn registry_contains_event_boot_perf() {
        let probes = registry();
        let p = probes.iter().find(|p| p.id() == "event.boot_perf").unwrap();
        assert_eq!(p.version(), 1);
        assert!(p.requires_admin());
        assert_eq!(p.cost(), ProbeCost::Moderate);
    }
}
