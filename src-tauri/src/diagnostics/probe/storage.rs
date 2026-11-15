//! `event.storage`: disk and NTFS error events.

use serde_json::json;

use super::event_probe::{event_source, ChannelSpec, EventLogProbe};
use super::eventlog::RawEvent;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, Subject, SubjectKind};

const DISK: &str = "disk";
const NTFS: &str = "Microsoft-Windows-Ntfs";

pub const PROBE: EventLogProbe = EventLogProbe {
    id: "event.storage",
    version: 2,
    title: "Storage errors",
    admin: false,
    emits: &["storage.disk_error", "storage.ntfs_corruption"],
    channels: &[ChannelSpec {
        channel: "System",
        xpath: "*[System[(Provider[@Name='disk'] and (EventID=7 or EventID=51 or EventID=153)) or (Provider[@Name='Microsoft-Windows-Ntfs'] and (EventID=55 or (EventID=98 and Level>=1 and Level<=3)))]]",
    }],
    map: map_event,
};

fn is_drive_letter(s: &str) -> bool {
    let s = s.trim().trim_end_matches(['\\', '/']);
    let s = s.strip_suffix(':').unwrap_or(s);
    s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic()
}

fn ntfs_subject(ev: &RawEvent) -> Subject {
    let raw = ev
        .data("DriveName")
        .or_else(|| ev.data("VolumeName"))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match raw {
        Some(v) if is_drive_letter(v) => Subject::volume(v),
        Some(v) => Subject::hashed(SubjectKind::Volume, "vol", v),
        None => Subject::hashed(SubjectKind::Volume, "vol", "unknown"),
    }
}

/// Event levels 1 (critical), 2 (error) and 3 (warning).
fn is_warning_or_worse(level: Option<u8>) -> bool {
    matches!(level, Some(1..=3))
}

pub fn map_event(channel: &str, ev: &RawEvent) -> Option<FactDraft> {
    let (kind, subject) = match (ev.provider.as_str(), ev.event_id) {
        (DISK, 7 | 51 | 153) => {
            let device = ev
                .data("#0")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            (
                "storage.disk_error",
                Subject::hashed(SubjectKind::Disk, "disk", device),
            )
        }
        (NTFS, 55) => ("storage.ntfs_corruption", ntfs_subject(ev)),
        // Ntfs 98 is logged at every mount, usually as Information
        // ("Volume C: is healthy. No action is needed."). Only a warning
        // or worse reports a problem; a missing Level fails closed.
        (NTFS, 98) if is_warning_or_worse(ev.level) => {
            ("storage.ntfs_corruption", ntfs_subject(ev))
        }
        _ => return None,
    };
    Some(FactDraft {
        kind: kind.to_string(),
        subject,
        observed_at: ev.time_created_ms,
        value: json!({ "event_id": ev.event_id }),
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

    const DISK_51: &str = include_str!("fixtures/disk_51.xml");
    const NTFS_55: &str = include_str!("fixtures/ntfs_55.xml");
    const SERVICE_7031: &str = include_str!("fixtures/service_7031.xml");

    fn map(xml: &str) -> Option<FactDraft> {
        map_event("System", &parse_event_xml(xml).unwrap())
    }

    fn assert_valid(d: &FactDraft) {
        let kind = find_kind(&d.kind).expect("kind registered");
        validate_value(kind, &d.value).expect("value valid");
        assert!(PROBE.emits.contains(&d.kind.as_str()));
        assert_eq!(d.subject.kind, kind.subject, "{} subject kind", d.kind);
    }

    #[test]
    fn disk_events_map_each_id() {
        let expected = Subject::hashed(SubjectKind::Disk, "disk", "\\Device\\Harddisk0\\DR0");
        for id in [7u32, 51, 153] {
            let xml = DISK_51.replace("<EventID>51<", &format!("<EventID>{id}<"));
            let d = map(&xml).unwrap();
            assert_eq!(d.kind, "storage.disk_error");
            assert_eq!(d.value, json!({ "event_id": id }));
            assert_eq!(d.subject, expected);
            assert_eq!(d.confidence, EvidenceConfidence::High);
            assert_valid(&d);
        }
    }

    #[test]
    fn disk_subject_does_not_store_device_path() {
        let d = map(DISK_51).unwrap();
        assert!(d.subject.key.starts_with("disk:"));
        assert!(!d.subject.key.contains("Harddisk"));
        assert!(!d.value.to_string().contains("Harddisk"));
    }

    #[test]
    fn disk_without_device_uses_unknown() {
        // Drop every unnamed Data element (device path and message text).
        let start = DISK_51.find("<EventData>").unwrap();
        let end = DISK_51.find("<Binary>").unwrap();
        let xml = format!("{}<EventData>{}", &DISK_51[..start], &DISK_51[end..]);
        let d = map(&xml).unwrap();
        assert_eq!(
            d.subject,
            Subject::hashed(SubjectKind::Disk, "disk", "unknown")
        );
        assert_valid(&d);
    }

    #[test]
    fn ntfs_events_map_each_id_with_drive_letter() {
        // The fixture is Level 2 (error), so 98 maps too.
        for id in [55u32, 98] {
            let xml = NTFS_55.replace("<EventID>55<", &format!("<EventID>{id}<"));
            let d = map(&xml).unwrap();
            assert_eq!(d.kind, "storage.ntfs_corruption");
            assert_eq!(d.value, json!({ "event_id": id }));
            assert_eq!(d.subject, Subject::volume("C:"));
            assert_eq!(d.confidence, EvidenceConfidence::High);
            assert_valid(&d);
        }
    }

    #[test]
    fn ntfs_98_healthy_information_is_not_corruption() {
        let healthy = NTFS_55
            .replace("<EventID>55<", "<EventID>98<")
            .replace("<Level>2<", "<Level>4<");
        assert!(map(&healthy).is_none());
        let no_level = NTFS_55
            .replace("<EventID>55<", "<EventID>98<")
            .replace("<Level>2</Level>", "");
        assert!(map(&no_level).is_none());
        let warning = NTFS_55
            .replace("<EventID>55<", "<EventID>98<")
            .replace("<Level>2<", "<Level>3<");
        assert_eq!(map(&warning).unwrap().kind, "storage.ntfs_corruption");
    }

    #[test]
    fn ntfs_volume_name_drive_letter_and_hashed_fallbacks() {
        let xml = NTFS_55
            .replace("DriveName", "VolumeName")
            .replace(">C:<", ">d:\\<");
        assert_eq!(map(&xml).unwrap().subject, Subject::volume("D:"));

        let guid = "\\\\?\\Volume{1234-abcd}";
        let xml = NTFS_55.replace(">C:<", &format!(">{guid}<"));
        let d = map(&xml).unwrap();
        assert_eq!(d.subject, Subject::hashed(SubjectKind::Volume, "vol", guid));
        assert!(!d.subject.key.contains("Volume{"));

        let xml = NTFS_55.replace("<Data Name='DriveName'>C:</Data>", "");
        let d = map(&xml).unwrap();
        assert_eq!(
            d.subject,
            Subject::hashed(SubjectKind::Volume, "vol", "unknown")
        );
        assert_valid(&d);
    }

    #[test]
    fn unrelated_provider_or_id_is_none() {
        assert!(map(SERVICE_7031).is_none());
        assert!(map(&DISK_51.replace("<EventID>51<", "<EventID>52<")).is_none());
        assert!(map(&NTFS_55.replace("<EventID>55<", "<EventID>56<")).is_none());
    }

    #[test]
    fn registry_contains_event_storage() {
        let probes = registry();
        let p = probes.iter().find(|p| p.id() == "event.storage").unwrap();
        assert_eq!(p.version(), 2);
        assert!(!p.requires_admin());
        assert_eq!(p.cost(), ProbeCost::Moderate);
    }
}
