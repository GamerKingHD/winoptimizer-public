//! `system.state`: pending-reboot markers, Windows Update service state and fixed-volume
//! free space. Registry reads are presence checks only; values never reach facts.

use serde_json::json;
use windows::core::HSTRING;
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use super::{Probe, ProbeContext, ProbeCost, ProbeError, ProbeOutput};
use crate::core::bounded_process::RunControl;
use crate::core::evidence::EvidenceConfidence;
use crate::core::registry_helpers::{close_key, open_key_read, read_reg_raw};
use crate::diagnostics::fact::{FactDraft, SourceRef, Subject};

const CBS_REBOOT_KEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending";
const WU_REBOOT_KEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired";
const SESSION_MANAGER_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager";
const PENDING_RENAMES_VALUE: &str = "PendingFileRenameOperations";
const WU_SERVICE: &str = "wuauserv";
/// `DRIVE_FIXED` from WinBase.h (its windows-rs module is a feature we do not enable).
const DRIVE_FIXED: u32 = 3;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SystemSnapshot {
    pub cbs_reboot_pending: bool,
    pub wu_reboot_required: bool,
    pub pending_file_renames: bool,
    /// `(state, start_type)` as short lowercase labels.
    pub wu_service: Option<(String, String)>,
    /// `(drive letter, free_bytes, total_bytes)` for fixed volumes.
    pub volumes: Vec<(String, u64, u64)>,
}

fn draft(
    kind: &str,
    subject: Subject,
    now: i64,
    value: serde_json::Value,
    source_ref: SourceRef,
) -> FactDraft {
    FactDraft {
        kind: kind.to_string(),
        subject,
        observed_at: now,
        value,
        confidence: EvidenceConfidence::High,
        source_ref,
    }
}

fn snapshot_source(source: &str) -> SourceRef {
    SourceRef::Snapshot {
        source: source.to_string(),
    }
}

/// Free space changes by a few MB between runs. Rounding down to whole GiB
/// keeps the store's per-day snapshot dedupe from recording a new fact on
/// every collection while still showing real changes.
const GIB: u64 = 1 << 30;

fn round_down_gib(bytes: u64) -> u64 {
    bytes / GIB * GIB
}

pub fn to_facts(snapshot: &SystemSnapshot, now: i64) -> Vec<FactDraft> {
    let mut facts = Vec::new();
    let reasons: Vec<&str> = [
        (snapshot.cbs_reboot_pending, "cbs"),
        (snapshot.wu_reboot_required, "windows_update"),
        (snapshot.pending_file_renames, "file_rename"),
    ]
    .into_iter()
    .filter_map(|(set, reason)| set.then_some(reason))
    .collect();
    if !reasons.is_empty() {
        facts.push(draft(
            "system.pending_reboot",
            Subject::system(),
            now,
            json!({ "reasons": reasons }),
            SourceRef::Registry {
                key_class: "pending_reboot".to_string(),
            },
        ));
    }
    if let Some((state, start_type)) = &snapshot.wu_service {
        facts.push(draft(
            "system.wu_service",
            Subject::service(WU_SERVICE),
            now,
            json!({ "state": state, "start_type": start_type }),
            snapshot_source("scm"),
        ));
    }
    for (letter, free, total) in &snapshot.volumes {
        facts.push(draft(
            "volume.free_space",
            Subject::volume(letter),
            now,
            json!({ "free_bytes": round_down_gib(*free), "total_bytes": total }),
            snapshot_source("volume"),
        ));
    }
    facts
}

/// Maps `startup::services` status labels to short lowercase states.
pub fn service_state_label(status: &str) -> String {
    match status.trim().to_ascii_lowercase().as_str() {
        s @ ("running" | "stopped" | "paused") => s.to_string(),
        _ => "unknown".to_string(),
    }
}

/// Maps `startup::services` start types (`auto`/`demand`/`disabled`) to short labels.
pub fn start_type_label(start_type: &str) -> String {
    match start_type.trim().to_ascii_lowercase().as_str() {
        "auto" => "auto",
        "demand" | "manual" => "manual",
        "disabled" => "disabled",
        _ => "unknown",
    }
    .to_string()
}

/// True when a raw registry value holds any non-NUL data.
fn has_content(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| *b != 0)
}

fn hklm_key_exists(subkey: &str) -> bool {
    // SAFETY: HKEY_LOCAL_MACHINE is a predefined hive handle; a returned handle is closed below.
    match unsafe { open_key_read(HKEY_LOCAL_MACHINE, subkey) } {
        Some(key) => {
            // SAFETY: `key` was opened above and is closed exactly once.
            unsafe { close_key(key) };
            true
        }
        None => false,
    }
}

/// Presence only: the rename list is checked for non-empty data and then dropped.
fn pending_file_renames() -> bool {
    // SAFETY: HKEY_LOCAL_MACHINE is a predefined hive handle; a returned handle is closed below.
    let Some(key) = (unsafe { open_key_read(HKEY_LOCAL_MACHINE, SESSION_MANAGER_KEY) }) else {
        return false;
    };
    // SAFETY: `key` is a valid open handle for the duration of this call.
    let raw = unsafe { read_reg_raw(key, PENDING_RENAMES_VALUE) };
    // SAFETY: `key` was opened above and is closed exactly once.
    unsafe { close_key(key) };
    raw.is_some_and(|(_, bytes)| has_content(&bytes))
}

fn fixed_volumes(warnings: &mut Vec<String>) -> Vec<(String, u64, u64)> {
    let mut volumes = Vec::new();
    // SAFETY: takes no arguments and only returns a drive bitmask.
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u8 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i) as char);
        let root = HSTRING::from(format!("{letter}\\"));
        // SAFETY: `root` is a NUL-terminated wide string that outlives the call.
        if unsafe { GetDriveTypeW(&root) } != DRIVE_FIXED {
            continue;
        }
        let (mut free, mut total) = (0u64, 0u64);
        // SAFETY: `root` outlives the call; both out pointers reference live locals.
        match unsafe { GetDiskFreeSpaceExW(&root, None, Some(&mut total), Some(&mut free)) } {
            Ok(()) => volumes.push((letter, free, total)),
            Err(_) => warnings.push(format!("volume {letter} free space unavailable")),
        }
    }
    volumes
}

fn wu_service_state(warnings: &mut Vec<String>) -> Option<(String, String)> {
    match crate::startup::services::inspect(WU_SERVICE) {
        Ok(info) => Some((
            service_state_label(&info.status),
            start_type_label(&info.start_type),
        )),
        Err(_) => {
            warnings.push("windows update service state unavailable".to_string());
            None
        }
    }
}

pub struct SystemStateProbe;

impl Probe for SystemStateProbe {
    fn id(&self) -> &'static str {
        "system.state"
    }
    fn version(&self) -> u32 {
        2
    }
    fn title(&self) -> &'static str {
        "System state snapshot"
    }
    fn cost(&self) -> ProbeCost {
        ProbeCost::Cheap
    }
    fn requires_admin(&self) -> bool {
        false
    }
    fn emits(&self) -> &'static [&'static str] {
        &[
            "system.pending_reboot",
            "system.wu_service",
            "volume.free_space",
        ]
    }

    fn collect(&self, ctx: &ProbeContext, control: &RunControl) -> Result<ProbeOutput, ProbeError> {
        let mut out = ProbeOutput::default();
        if control.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        let mut snapshot = SystemSnapshot {
            cbs_reboot_pending: hklm_key_exists(CBS_REBOOT_KEY),
            wu_reboot_required: hklm_key_exists(WU_REBOOT_KEY),
            pending_file_renames: pending_file_renames(),
            ..Default::default()
        };
        if control.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        snapshot.wu_service = wu_service_state(&mut out.warnings);
        if control.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        snapshot.volumes = fixed_volumes(&mut out.warnings);
        out.facts = to_facts(&snapshot, ctx.now);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::evidence::EvidenceConfidence;
    use crate::diagnostics::fact::{SourceRef, Subject};
    use crate::diagnostics::fact_kinds::{find_kind, validate_value};

    fn assert_valid(d: &FactDraft) {
        let kind = find_kind(&d.kind).expect("kind registered");
        validate_value(kind, &d.value).expect("value valid");
        assert_eq!(d.subject.kind, kind.subject, "{} subject kind", d.kind);
        assert_eq!(d.confidence, EvidenceConfidence::High);
    }

    #[test]
    fn pending_reboot_reasons() {
        let snap = SystemSnapshot {
            cbs_reboot_pending: true,
            pending_file_renames: true,
            ..Default::default()
        };
        let facts = to_facts(&snap, 42);
        assert_eq!(facts.len(), 1);
        let f = &facts[0];
        assert_valid(f);
        assert_eq!(f.kind, "system.pending_reboot");
        assert_eq!(
            f.value["reasons"],
            serde_json::json!(["cbs", "file_rename"])
        );
        assert_eq!(f.subject, Subject::system());
        assert_eq!(f.observed_at, 42);
        assert_eq!(
            f.source_ref,
            SourceRef::Registry {
                key_class: "pending_reboot".into()
            }
        );

        let all = SystemSnapshot {
            cbs_reboot_pending: true,
            wu_reboot_required: true,
            pending_file_renames: true,
            ..Default::default()
        };
        assert_eq!(
            to_facts(&all, 1)[0].value["reasons"],
            serde_json::json!(["cbs", "windows_update", "file_rename"])
        );
        assert!(to_facts(&SystemSnapshot::default(), 1).is_empty());
    }

    #[test]
    fn wu_service_fact() {
        let snap = SystemSnapshot {
            wu_service: Some(("running".into(), "manual".into())),
            ..Default::default()
        };
        let facts = to_facts(&snap, 7);
        assert_eq!(facts.len(), 1);
        let f = &facts[0];
        assert_valid(f);
        assert_eq!(f.kind, "system.wu_service");
        assert_eq!(f.subject, Subject::service("wuauserv"));
        assert_eq!(f.value["state"], "running");
        assert_eq!(f.value["start_type"], "manual");
        assert_eq!(
            f.source_ref,
            SourceRef::Snapshot {
                source: "scm".into()
            }
        );
    }

    #[test]
    fn free_space_per_volume() {
        let snap = SystemSnapshot {
            volumes: vec![
                ("C:".into(), 10 * GIB + 123_456, 100 * GIB),
                ("d".into(), 5 * GIB, 50 * GIB),
            ],
            ..Default::default()
        };
        let facts = to_facts(&snap, 9);
        assert_eq!(facts.len(), 2);
        for f in &facts {
            assert_valid(f);
            assert_eq!(f.kind, "volume.free_space");
            assert_eq!(f.observed_at, 9);
            assert_eq!(
                f.source_ref,
                SourceRef::Snapshot {
                    source: "volume".into()
                }
            );
        }
        assert_eq!(facts[0].subject, Subject::volume("C:"));
        assert_eq!(facts[1].subject.key, "D:");
        assert_eq!(facts[0].value["free_bytes"], 10 * GIB);
        assert_eq!(facts[0].value["total_bytes"], 100 * GIB);
        assert_eq!(facts[1].value["free_bytes"], 5 * GIB);
    }

    #[test]
    fn small_free_space_changes_produce_identical_values() {
        let at = |free| SystemSnapshot {
            volumes: vec![("C:".into(), free, 500 * GIB)],
            ..Default::default()
        };
        let a = to_facts(&at(143 * GIB + 10_000_000), 1);
        let b = to_facts(&at(143 * GIB + 900_000_000), 2);
        assert_eq!(a[0].value, b[0].value);
        let c = to_facts(&at(142 * GIB + 900_000_000), 3);
        assert_ne!(a[0].value, c[0].value);
    }

    #[test]
    fn service_labels_are_short_lowercase() {
        assert_eq!(service_state_label("Running"), "running");
        assert_eq!(service_state_label("Stopped"), "stopped");
        assert_eq!(service_state_label("Paused"), "paused");
        assert_eq!(service_state_label("Weird"), "unknown");
        assert_eq!(start_type_label("auto"), "auto");
        assert_eq!(start_type_label("demand"), "manual");
        assert_eq!(start_type_label("Manual"), "manual");
        assert_eq!(start_type_label("disabled"), "disabled");
        assert_eq!(start_type_label("boot"), "unknown");
    }

    #[test]
    fn pending_rename_presence_only() {
        assert!(!has_content(&[]));
        assert!(!has_content(&[0, 0, 0, 0]));
        assert!(has_content(&[b'\\', 0, b'?', 0, 0, 0, 0, 0]));
    }

    #[test]
    fn registered_in_registry() {
        let probe = SystemStateProbe;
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
        let out = SystemStateProbe
            .collect(&ctx, &RunControl::unbounded_cancel())
            .expect("system.state collect");
        for f in &out.facts {
            assert_valid(f);
            assert_eq!(f.observed_at, 1_000);
        }
        // The system drive is always a fixed volume.
        assert!(out.facts.iter().any(|f| f.kind == "volume.free_space"));
        // Either the SCM read succeeded or a warning explains its absence.
        let has_wu = out.facts.iter().any(|f| f.kind == "system.wu_service");
        assert!(has_wu || !out.warnings.is_empty());
    }
}
