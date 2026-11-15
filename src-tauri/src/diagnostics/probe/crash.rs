//! `event.crash`: unexpected shutdowns, bugchecks and WHEA hardware errors.

use serde_json::{json, Value};

use super::event_probe::{event_source, ChannelSpec, EventLogProbe};
use super::eventlog::RawEvent;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, Subject};

const KERNEL_POWER: &str = "Microsoft-Windows-Kernel-Power";
const EVENTLOG: &str = "EventLog";
const WER_BUGCHECK: &str = "Microsoft-Windows-WER-SystemErrorReporting";
const WHEA: &str = "Microsoft-Windows-WHEA-Logger";

pub const PROBE: EventLogProbe = EventLogProbe {
    id: "event.crash",
    version: 1,
    title: "Crashes and unexpected shutdowns",
    admin: false,
    emits: &[
        "power.unexpected_shutdown",
        "crash.bugcheck",
        "hardware.whea_error",
    ],
    channels: &[ChannelSpec {
        channel: "System",
        xpath: "*[System[(Provider[@Name='Microsoft-Windows-Kernel-Power'] and EventID=41) or (Provider[@Name='EventLog'] and EventID=6008) or (Provider[@Name='Microsoft-Windows-WER-SystemErrorReporting'] and EventID=1001) or Provider[@Name='Microsoft-Windows-WHEA-Logger']]]",
    }],
    map: map_event,
};

/// Accepts `0x`-prefixed and bare hex.
fn parse_hex(s: &str) -> Option<u64> {
    let s = s.trim();
    let digits = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u64::from_str_radix(digits, 16).ok()
}

/// Real layout: param1 = `CODE (P1, P2, P3, P4)`. Fallback: param1 = CODE and
/// param2..param5 = the parameters. Unparsable parameters become 0.
fn parse_bugcheck(ev: &RawEvent) -> Option<(u64, [u64; 4])> {
    let param1 = ev.data("param1")?.trim();
    let mut params = [0u64; 4];
    if let Some((code, rest)) = param1.split_once('(') {
        let code = parse_hex(code)?;
        let inner = rest.split(')').next().unwrap_or("");
        for (slot, part) in params.iter_mut().zip(inner.split(',')) {
            *slot = parse_hex(part).unwrap_or(0);
        }
        return Some((code, params));
    }
    let code = parse_hex(param1)?;
    for (slot, name) in params
        .iter_mut()
        .zip(["param2", "param3", "param4", "param5"])
    {
        *slot = ev.data(name).and_then(parse_hex).unwrap_or(0);
    }
    Some((code, params))
}

fn draft(
    channel: &str,
    ev: &RawEvent,
    kind: &str,
    value: Value,
    confidence: EvidenceConfidence,
) -> FactDraft {
    FactDraft {
        kind: kind.to_string(),
        subject: Subject::system(),
        observed_at: ev.time_created_ms,
        value,
        confidence,
        source_ref: event_source(channel, ev),
    }
}

pub fn map_event(channel: &str, ev: &RawEvent) -> Option<FactDraft> {
    match (ev.provider.as_str(), ev.event_id) {
        (KERNEL_POWER, 41) => {
            let mut value = json!({ "source": "kernel_power_41" });
            let code = ev
                .data("BugcheckCode")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|c| *c != 0);
            if let Some(code) = code {
                value["bugcheck_code"] = json!(code);
            }
            Some(draft(
                channel,
                ev,
                "power.unexpected_shutdown",
                value,
                EvidenceConfidence::High,
            ))
        }
        (EVENTLOG, 6008) => Some(draft(
            channel,
            ev,
            "power.unexpected_shutdown",
            json!({ "source": "eventlog_6008" }),
            EvidenceConfidence::Medium,
        )),
        (WER_BUGCHECK, 1001) => {
            // param2 (dump path) and param3 (report id) are never read.
            let (code, [p1, p2, p3, p4]) = parse_bugcheck(ev)?;
            Some(draft(
                channel,
                ev,
                "crash.bugcheck",
                json!({ "code": code, "p1": p1, "p2": p2, "p3": p3, "p4": p4 }),
                EvidenceConfidence::High,
            ))
        }
        (WHEA, id) => Some(draft(
            channel,
            ev,
            "hardware.whea_error",
            json!({
                "event_id": id,
                "error_source": ev.data("ErrorSource").unwrap_or("unknown"),
            }),
            EvidenceConfidence::High,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::fact::SourceRef;
    use crate::diagnostics::fact_kinds::{find_kind, validate_value};
    use crate::diagnostics::probe::eventlog::parse_event_xml;
    use crate::diagnostics::probe::{registry, ProbeCost};

    const KERNEL_POWER_41: &str = include_str!("fixtures/kernel_power_41.xml");
    const BUGCHECK_1001: &str = include_str!("fixtures/bugcheck_1001.xml");
    const WHEA_18: &str = include_str!("fixtures/whea_18.xml");
    const EVENTLOG_6008: &str = include_str!("fixtures/eventlog_6008.xml");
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
    fn kernel_power_41_without_bugcheck() {
        let d = map(KERNEL_POWER_41).unwrap();
        assert_eq!(d.kind, "power.unexpected_shutdown");
        assert_eq!(d.value, json!({ "source": "kernel_power_41" }));
        assert_eq!(d.confidence, EvidenceConfidence::High);
        assert_eq!(d.subject, Subject::system());
        assert_eq!(d.observed_at, 1_790_842_530_123);
        assert_eq!(
            d.source_ref,
            SourceRef::Event {
                channel: "System".into(),
                provider: KERNEL_POWER.into(),
                event_id: 41,
                record_id: 123456,
            }
        );
        assert_valid(&d);
    }

    #[test]
    fn kernel_power_41_with_bugcheck_code() {
        let xml = KERNEL_POWER_41.replace(
            "<Data Name='BugcheckCode'>0</Data>",
            "<Data Name='BugcheckCode'>209</Data>",
        );
        let d = map(&xml).unwrap();
        assert_eq!(
            d.value,
            json!({ "source": "kernel_power_41", "bugcheck_code": 209 })
        );
        assert_valid(&d);
    }

    #[test]
    fn eventlog_6008_is_medium() {
        let d = map(EVENTLOG_6008).unwrap();
        assert_eq!(d.kind, "power.unexpected_shutdown");
        assert_eq!(d.value, json!({ "source": "eventlog_6008" }));
        assert_eq!(d.confidence, EvidenceConfidence::Medium);
        assert_valid(&d);
    }

    #[test]
    fn bugcheck_1001_parses_combined_param1() {
        let d = map(BUGCHECK_1001).unwrap();
        assert_eq!(d.kind, "crash.bugcheck");
        assert_eq!(
            d.value,
            json!({
                "code": 0xd1,
                "p1": 0,
                "p2": 2,
                "p3": 0,
                "p4": 0xfffff80012345678u64,
            })
        );
        assert_eq!(d.confidence, EvidenceConfidence::High);
        assert_valid(&d);
        let text = d.value.to_string();
        assert!(!text.contains("MEMORY.DMP"));
        assert!(!text.contains("2222-3333"));
    }

    #[test]
    fn bugcheck_combined_tolerates_whitespace_bare_hex_and_gaps() {
        let xml = BUGCHECK_1001.replace(
            "0x000000d1 (0x0000000000000000, 0x0000000000000002, 0x0000000000000000, 0xfffff80012345678)",
            "  d1(  ff ,zz )",
        );
        let d = map(&xml).unwrap();
        assert_eq!(
            d.value,
            json!({ "code": 0xd1, "p1": 0xff, "p2": 0, "p3": 0, "p4": 0 })
        );
        assert_valid(&d);
    }

    #[test]
    fn bugcheck_fallback_separate_params() {
        let xml = "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><Provider Name='Microsoft-Windows-WER-SystemErrorReporting'/><EventID>1001</EventID><TimeCreated SystemTime='2026-10-02T09:30:45.5000000Z'/><EventRecordID>9</EventRecordID></System><EventData><Data Name='param1'>0x000000d1</Data><Data Name='param2'>0x10</Data><Data Name='param3'>2</Data><Data Name='param4'>zz</Data><Data Name='param5'>0xfffff80012345678</Data></EventData></Event>";
        let d = map(xml).unwrap();
        assert_eq!(
            d.value,
            json!({ "code": 0xd1, "p1": 0x10, "p2": 2, "p3": 0, "p4": 0xfffff80012345678u64 })
        );
        assert_valid(&d);
    }

    #[test]
    fn bugcheck_with_unparsable_or_missing_code_is_none() {
        assert!(map(&BUGCHECK_1001.replace("0x000000d1 (", "bogus (")).is_none());
        assert!(map(&BUGCHECK_1001.replace("param1", "other")).is_none());
    }

    #[test]
    fn whea_maps_any_event_id() {
        let d = map(WHEA_18).unwrap();
        assert_eq!(d.kind, "hardware.whea_error");
        assert_eq!(
            d.value,
            json!({ "event_id": 18, "error_source": "Machine Check Exception" })
        );
        assert_valid(&d);

        let xml = WHEA_18
            .replace("<EventID>18</EventID>", "<EventID>47</EventID>")
            .replace(
                "<Data Name='ErrorSource'>Machine Check Exception</Data>",
                "",
            );
        let d = map(&xml).unwrap();
        assert_eq!(
            d.value,
            json!({ "event_id": 47, "error_source": "unknown" })
        );
        assert_valid(&d);
    }

    #[test]
    fn unrelated_provider_or_id_is_none() {
        assert!(map(SERVICE_7031).is_none());
        assert!(map(&KERNEL_POWER_41.replace("<EventID>41<", "<EventID>42<")).is_none());
        assert!(map(&EVENTLOG_6008.replace("6008", "6009")).is_none());
    }

    #[test]
    fn hex_parsing() {
        assert_eq!(parse_hex("0xFF"), Some(255));
        assert_eq!(parse_hex(" ff "), Some(255));
        assert_eq!(parse_hex("0x"), None);
        assert_eq!(parse_hex("xyz"), None);
    }

    #[test]
    fn registry_contains_event_crash() {
        let probes = registry();
        let p = probes.iter().find(|p| p.id() == "event.crash").unwrap();
        assert_eq!(p.version(), 1);
        assert!(!p.requires_admin());
        assert_eq!(p.cost(), ProbeCost::Moderate);
    }
}
