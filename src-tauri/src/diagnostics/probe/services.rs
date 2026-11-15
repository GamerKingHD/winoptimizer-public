//! `event.services`: Service Control Manager start failures and crashes.

use serde_json::json;

use super::event_probe::{event_source, ChannelSpec, EventLogProbe};
use super::eventlog::RawEvent;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, Subject};

const SCM: &str = "Service Control Manager";

pub const PROBE: EventLogProbe = EventLogProbe {
    id: "event.services",
    version: 1,
    title: "Service failures",
    admin: false,
    emits: &["service.failure"],
    channels: &[ChannelSpec {
        channel: "System",
        xpath: "*[System[Provider[@Name='Service Control Manager'] and (EventID=7000 or EventID=7001 or EventID=7023 or EventID=7031 or EventID=7034)]]",
    }],
    map: map_event,
};

pub fn map_event(channel: &str, ev: &RawEvent) -> Option<FactDraft> {
    if ev.provider != SCM {
        return None;
    }
    let failure = match ev.event_id {
        7000 | 7001 | 7023 => "start_failed",
        7031 | 7034 => "crashed",
        _ => return None,
    };
    // param1 is the display name; the key name is not part of these events.
    let name = ev.data("param1").map(str::trim).filter(|s| !s.is_empty())?;
    Some(FactDraft {
        kind: "service.failure".to_string(),
        subject: Subject::service(name),
        observed_at: ev.time_created_ms,
        value: json!({ "event_id": ev.event_id, "failure": failure }),
        confidence: EvidenceConfidence::High,
        source_ref: event_source(channel, ev),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::fact_kinds::{find_kind, validate_value};
    use crate::diagnostics::probe::eventlog::parse_event_xml;
    use crate::diagnostics::probe::{registry, ProbeCost};

    const SERVICE_7031: &str = include_str!("fixtures/service_7031.xml");
    const WHEA_18: &str = include_str!("fixtures/whea_18.xml");

    fn map(xml: &str) -> Option<FactDraft> {
        map_event("System", &parse_event_xml(xml).unwrap())
    }

    fn assert_valid(d: &FactDraft) {
        let kind = find_kind(&d.kind).expect("kind registered");
        validate_value(kind, &d.value).expect("value valid");
        assert!(PROBE.emits.contains(&d.kind.as_str()));
        assert_eq!(d.subject.kind, kind.subject, "{} subject kind", d.kind);
    }

    fn with_id(id: u32) -> String {
        SERVICE_7031.replace(
            "<EventID Qualifiers='49152'>7031<",
            &format!("<EventID>{id}<"),
        )
    }

    #[test]
    fn crashed_ids() {
        for id in [7031u32, 7034] {
            let d = map(&with_id(id)).unwrap();
            assert_eq!(d.kind, "service.failure");
            assert_eq!(d.value, json!({ "event_id": id, "failure": "crashed" }));
            assert_eq!(d.subject, Subject::service("Windows Search"));
            assert_eq!(d.subject.key, "windows search");
            assert_eq!(d.confidence, EvidenceConfidence::High);
            assert_valid(&d);
        }
    }

    #[test]
    fn start_failed_ids() {
        for id in [7000u32, 7001, 7023] {
            let d = map(&with_id(id)).unwrap();
            assert_eq!(
                d.value,
                json!({ "event_id": id, "failure": "start_failed" })
            );
            assert_valid(&d);
        }
    }

    #[test]
    fn missing_param1_is_none() {
        assert!(map(&SERVICE_7031.replace("param1", "other")).is_none());
        assert!(map(&SERVICE_7031.replace(">Windows Search<", "><")).is_none());
    }

    #[test]
    fn unrelated_provider_or_id_is_none() {
        assert!(map(WHEA_18).is_none());
        assert!(map(&with_id(7036)).is_none());
    }

    #[test]
    fn registry_contains_event_services() {
        let probes = registry();
        let p = probes.iter().find(|p| p.id() == "event.services").unwrap();
        assert_eq!(p.version(), 1);
        assert!(!p.requires_admin());
        assert_eq!(p.cost(), ProbeCost::Moderate);
    }
}
