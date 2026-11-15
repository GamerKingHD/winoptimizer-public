//! Probe framework: read-only collectors and the sequential collection orchestrator.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::fact::FactDraft;
use super::store::{EvidenceStore, ProbeRunRecord, ProbeStatus};
use crate::core::bounded_process::RunControl;
use crate::core::error::{Result, WinOptimizerError};

pub mod boot_perf;
pub mod cbs;
pub mod crash;
pub mod devices;
pub mod event_probe;
pub mod eventlog;
pub mod minidump;
pub mod network;
pub mod services;
pub mod storage;
pub mod system_state;
pub mod update;

const LOOKBACK_MS: i64 = 30 * 86_400_000;
const MAX_RECORDS_PER_CHANNEL: u32 = 5000;
const PROBE_DEADLINE: Duration = Duration::from_secs(15);
const REQUIRES_ADMIN_DETAIL: &str = "requires_administrator";
const PANICKED_DETAIL: &str = "probe panicked";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeCost {
    Cheap,
    Moderate,
    Expensive,
}

pub struct ProbeContext {
    pub now: i64,
    pub lookback_ms: i64,
    pub cursors: HashMap<String, String>,
    pub is_elevated: bool,
    pub max_records_per_channel: u32,
    pub deadline: Instant,
}

#[derive(Debug, Default)]
pub struct ProbeOutput {
    pub facts: Vec<FactDraft>,
    pub cursors: HashMap<String, String>,
    pub warnings: Vec<String>,
    /// Channels whose stored cursor is dead (invalid bookmark, nothing new to
    /// replace it); deleted with the commit so the next run reads by lookback.
    pub cleared_cursors: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("access denied: {0}")]
    Denied(String),
    #[error("probe timed out")]
    TimedOut,
    #[error("probe cancelled")]
    Cancelled,
    #[error("probe failed: {0}")]
    Failed(String),
}

pub trait Probe: Send + Sync {
    fn id(&self) -> &'static str;
    fn version(&self) -> u32;
    fn title(&self) -> &'static str;
    fn cost(&self) -> ProbeCost;
    fn requires_admin(&self) -> bool;
    /// Fact kind ids this probe may emit; each must exist in `fact_kinds`.
    fn emits(&self) -> &'static [&'static str];
    fn collect(
        &self,
        ctx: &ProbeContext,
        control: &RunControl,
    ) -> std::result::Result<ProbeOutput, ProbeError>;
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeInfo {
    pub id: String,
    pub title: String,
    pub cost: ProbeCost,
    pub requires_admin: bool,
    pub available: bool,
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeRunSummary {
    pub probe_id: String,
    pub status: ProbeStatus,
    pub facts_new: u32,
    pub facts_seen: u32,
    pub warnings: Vec<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionReport {
    pub group_id: String,
    pub probes: Vec<ProbeRunSummary>,
}

/// All built-in probes. Concrete probes are appended by later tasks.
pub fn registry() -> Vec<Box<dyn Probe>> {
    vec![
        Box::new(crash::PROBE),
        Box::new(storage::PROBE),
        Box::new(services::PROBE),
        Box::new(update::PROBE),
        Box::new(boot_perf::PROBE),
        Box::new(minidump::MinidumpProbe::default()),
        Box::new(cbs::CbsProbe::default()),
        Box::new(system_state::SystemStateProbe),
        Box::new(devices::DeviceProblemsProbe),
        Box::new(network::NetworkConfigProbe),
    ]
}

/// `%SystemRoot%`, falling back to `C:\Windows`.
pub(crate) fn system_root() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
}

/// Access denied (5) and sharing violation (32) are `Denied`. Callers handle
/// `NotFound` themselves (no facts), so it is not special-cased here.
pub(crate) fn map_io_error(e: &std::io::Error) -> ProbeError {
    match e.raw_os_error() {
        Some(5) => ProbeError::Denied("access denied".to_string()),
        Some(32) => ProbeError::Denied("file locked by another process".to_string()),
        _ => ProbeError::Failed(format!("io error: {}", e.kind())),
    }
}

pub fn probe_infos(probes: &[Box<dyn Probe>], is_elevated: bool) -> Vec<ProbeInfo> {
    probes
        .iter()
        .map(|p| {
            let blocked = p.requires_admin() && !is_elevated;
            ProbeInfo {
                id: p.id().to_string(),
                title: p.title().to_string(),
                cost: p.cost(),
                requires_admin: p.requires_admin(),
                available: !blocked,
                unavailable_reason: blocked.then(|| REQUIRES_ADMIN_DETAIL.to_string()),
            }
        })
        .collect()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn collect(
    store: &EvidenceStore,
    probes: &[Box<dyn Probe>],
    selected: Option<&[String]>,
    is_elevated: bool,
    control: &RunControl,
    on_probe: &mut dyn FnMut(&ProbeRunSummary),
) -> Result<CollectionReport> {
    if let Some(ids) = selected {
        for id in ids {
            if !probes.iter().any(|p| p.id() == id) {
                return Err(WinOptimizerError::Other(format!("unknown probe id: {id}")));
            }
        }
    }
    let group_id = uuid::Uuid::new_v4().to_string();
    let mut report = CollectionReport {
        group_id: group_id.clone(),
        probes: Vec::new(),
    };

    for probe in probes {
        if let Some(ids) = selected {
            if !ids.iter().any(|i| i == probe.id()) {
                continue;
            }
        }
        let started = Instant::now();
        let started_at = now_ms();
        let mut run = ProbeRunRecord {
            run_id: uuid::Uuid::new_v4().to_string(),
            group_id: group_id.clone(),
            probe_id: probe.id().to_string(),
            probe_version: probe.version(),
            started_at,
            ended_at: started_at,
            status: ProbeStatus::Ok,
            detail: None,
        };
        let mut summary = ProbeRunSummary {
            probe_id: probe.id().to_string(),
            status: ProbeStatus::Ok,
            facts_new: 0,
            facts_seen: 0,
            warnings: Vec::new(),
            duration_ms: 0,
        };

        // A set failure means the probe ends without committing facts.
        let mut failure: Option<(ProbeStatus, Option<String>)> = None;
        if control.is_cancelled() {
            failure = Some((ProbeStatus::Cancelled, None));
        } else if probe.requires_admin() && !is_elevated {
            failure = Some((ProbeStatus::Denied, Some(REQUIRES_ADMIN_DETAIL.to_string())));
        }

        let mut output = None;
        if failure.is_none() {
            let ctx = ProbeContext {
                now: started_at,
                lookback_ms: LOOKBACK_MS,
                cursors: store.cursors(probe.id())?,
                is_elevated,
                max_records_per_channel: MAX_RECORDS_PER_CHANNEL,
                deadline: Instant::now() + PROBE_DEADLINE,
            };
            // A panicking probe is recorded as Failed; the remaining probes still run.
            let collected =
                std::panic::catch_unwind(AssertUnwindSafe(|| probe.collect(&ctx, control)))
                    .unwrap_or_else(|_| Err(ProbeError::Failed(PANICKED_DETAIL.to_string())));
            match collected {
                Ok(out) => output = Some(out),
                Err(ProbeError::Denied(m)) => failure = Some((ProbeStatus::Denied, Some(m))),
                Err(ProbeError::TimedOut) => failure = Some((ProbeStatus::TimedOut, None)),
                Err(ProbeError::Cancelled) => failure = Some((ProbeStatus::Cancelled, None)),
                Err(ProbeError::Failed(m)) => failure = Some((ProbeStatus::Failed, Some(m))),
            }
        }

        if let Some((status, detail)) = failure {
            run.status = status;
            run.ended_at = now_ms();
            if matches!(status, ProbeStatus::Denied | ProbeStatus::Failed) {
                if let Some(d) = &detail {
                    summary.warnings.push(d.clone());
                }
            }
            run.detail = detail;
            store.record_failed_run(&run)?;
            summary.status = status;
        } else if let Some(out) = output {
            let mut warnings = out.warnings;
            run.status = if warnings.is_empty() {
                ProbeStatus::Ok
            } else {
                ProbeStatus::Partial
            };
            run.ended_at = now_ms();
            let stats =
                store.commit_probe_run(&run, &out.facts, &out.cursors, &out.cleared_cursors)?;
            // Rejected facts make the run Partial (the store records it the same way).
            if !stats.rejected.is_empty() {
                run.status = ProbeStatus::Partial;
            }
            warnings.extend(stats.rejected);
            summary.status = run.status;
            summary.facts_new = stats.facts_new;
            summary.facts_seen = stats.facts_seen;
            summary.warnings = warnings;
        }
        summary.duration_ms = started.elapsed().as_millis() as u64;
        on_probe(&summary);
        report.probes.push(summary);
    }

    store.apply_retention(now_ms())?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::evidence::EvidenceConfidence;
    use crate::diagnostics::fact::{SourceRef, Subject};
    use crate::diagnostics::store::TimelineQuery;

    type Behavior = Box<dyn Fn() -> std::result::Result<ProbeOutput, ProbeError> + Send + Sync>;

    struct FakeProbe {
        id: &'static str,
        admin: bool,
        result: Behavior,
    }

    impl Probe for FakeProbe {
        fn id(&self) -> &'static str {
            self.id
        }
        fn version(&self) -> u32 {
            1
        }
        fn title(&self) -> &'static str {
            "Fake"
        }
        fn cost(&self) -> ProbeCost {
            ProbeCost::Cheap
        }
        fn requires_admin(&self) -> bool {
            self.admin
        }
        fn emits(&self) -> &'static [&'static str] {
            &["power.unexpected_shutdown"]
        }
        fn collect(
            &self,
            _ctx: &ProbeContext,
            _control: &RunControl,
        ) -> std::result::Result<ProbeOutput, ProbeError> {
            (self.result)()
        }
    }

    fn draft(record_id: u64) -> FactDraft {
        FactDraft {
            kind: "power.unexpected_shutdown".into(),
            subject: Subject::system(),
            observed_at: chrono::Utc::now().timestamp_millis() + record_id as i64,
            value: serde_json::json!({ "source": "kernel_power_41" }),
            confidence: EvidenceConfidence::High,
            source_ref: SourceRef::Event {
                channel: "System".into(),
                provider: "Kernel-Power".into(),
                event_id: 41,
                record_id,
            },
        }
    }

    fn ok_probe(id: &'static str, admin: bool, warnings: Vec<String>) -> Box<dyn Probe> {
        Box::new(FakeProbe {
            id,
            admin,
            result: Box::new(move || {
                Ok(ProbeOutput {
                    facts: vec![draft(1)],
                    cursors: HashMap::from([("System".to_string(), "9".to_string())]),
                    warnings: warnings.clone(),
                    cleared_cursors: Vec::new(),
                })
            }),
        })
    }

    fn cancelled_probe() -> Box<dyn Probe> {
        Box::new(FakeProbe {
            id: "p",
            admin: false,
            result: Box::new(|| Err(ProbeError::Cancelled)),
        })
    }

    fn open_temp() -> (tempfile::TempDir, EvidenceStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = EvidenceStore::open_at(&dir.path().join("evidence.db")).unwrap();
        (dir, store)
    }

    fn timeline_len(store: &EvidenceStore) -> usize {
        store
            .query_timeline(&TimelineQuery {
                from: 0,
                to: i64::MAX,
                kinds: None,
                subject_kind: None,
                subject_key: None,
                cursor: None,
                limit: 500,
            })
            .unwrap()
            .facts
            .len()
    }

    fn run(
        store: &EvidenceStore,
        probes: &[Box<dyn Probe>],
        selected: Option<&[String]>,
        elevated: bool,
    ) -> Result<CollectionReport> {
        collect(
            store,
            probes,
            selected,
            elevated,
            &RunControl::unbounded_cancel(),
            &mut |_| {},
        )
    }

    #[test]
    fn admin_probe_denied_when_not_elevated() {
        let (_d, store) = open_temp();
        let probes = vec![
            ok_probe("admin", true, vec![]),
            ok_probe("normal", false, vec![]),
        ];
        let report = run(&store, &probes, None, false).unwrap();
        let statuses: Vec<_> = report.probes.iter().map(|p| p.status).collect();
        assert_eq!(statuses, vec![ProbeStatus::Denied, ProbeStatus::Ok]);
        assert_eq!(report.probes[0].warnings, vec!["requires_administrator"]);
        assert_eq!(timeline_len(&store), 1);
        assert!(store.cursors("admin").unwrap().is_empty());
    }

    #[test]
    fn cancelled_probe_commits_nothing() {
        let (_d, store) = open_temp();
        let report = run(&store, &[cancelled_probe()], None, false).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Cancelled);
        assert_eq!(timeline_len(&store), 0);
        assert!(store.cursors("p").unwrap().is_empty());
    }

    #[test]
    fn cancelled_probe_leaves_existing_cursor() {
        let (_d, store) = open_temp();
        run(&store, &[ok_probe("p", false, vec![])], None, false).unwrap();
        let before = store.cursors("p").unwrap();
        assert_eq!(before.len(), 1);
        let report = run(&store, &[cancelled_probe()], None, false).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Cancelled);
        assert_eq!(store.cursors("p").unwrap(), before);
        assert_eq!(timeline_len(&store), 1);
    }

    #[test]
    fn pre_cancelled_control_skips_probes() {
        let (_d, store) = open_temp();
        let probes = vec![ok_probe("p", false, vec![])];
        let control = RunControl::new(
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            Duration::from_secs(5),
        );
        let report = collect(&store, &probes, None, false, &control, &mut |_| {}).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Cancelled);
        assert_eq!(timeline_len(&store), 0);
    }

    #[test]
    fn failed_probe_maps_status_and_warns() {
        let (_d, store) = open_temp();
        let probes: Vec<Box<dyn Probe>> = vec![Box::new(FakeProbe {
            id: "p",
            admin: false,
            result: Box::new(|| Err(ProbeError::Failed("boom".into()))),
        })];
        let report = run(&store, &probes, None, false).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Failed);
        assert_eq!(report.probes[0].warnings, vec!["boom"]);
    }

    #[test]
    fn warnings_make_partial() {
        let (_d, store) = open_temp();
        let probes = vec![ok_probe("p", false, vec!["channel missing".into()])];
        let report = run(&store, &probes, None, false).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Partial);
        assert_eq!(report.probes[0].facts_new, 1);
        assert_eq!(report.probes[0].warnings, vec!["channel missing"]);
        assert_eq!(timeline_len(&store), 1);
    }

    #[test]
    fn cleared_cursor_removed_after_run() {
        let (_d, store) = open_temp();
        run(&store, &[ok_probe("p", false, vec![])], None, false).unwrap();
        assert_eq!(store.cursors("p").unwrap().len(), 1);
        let probes: Vec<Box<dyn Probe>> = vec![Box::new(FakeProbe {
            id: "p",
            admin: false,
            result: Box::new(|| {
                Ok(ProbeOutput {
                    warnings: vec!["bookmark invalid, using lookback".into()],
                    cleared_cursors: vec!["System".into()],
                    ..ProbeOutput::default()
                })
            }),
        })];
        let report = run(&store, &probes, None, false).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Partial);
        assert!(store.cursors("p").unwrap().is_empty());
        // The next run has no dead cursor, so a clean read is Ok again.
        let report = run(&store, &[ok_probe("p", false, vec![])], None, false).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Ok);
    }

    #[test]
    fn rejected_facts_make_partial() {
        let (_d, store) = open_temp();
        let probes: Vec<Box<dyn Probe>> = vec![Box::new(FakeProbe {
            id: "p",
            admin: false,
            result: Box::new(|| {
                let mut bad = draft(1);
                bad.kind = "no.such_kind".into();
                Ok(ProbeOutput {
                    facts: vec![bad, draft(2)],
                    ..ProbeOutput::default()
                })
            }),
        })];
        let report = run(&store, &probes, None, false).unwrap();
        assert_eq!(report.probes[0].status, ProbeStatus::Partial);
        assert_eq!(report.probes[0].facts_new, 1);
        assert_eq!(
            report.probes[0].warnings,
            vec!["unknown kind 'no.such_kind'"]
        );
    }

    #[test]
    fn panicking_probe_is_failed_and_others_continue() {
        let (_d, store) = open_temp();
        let probes: Vec<Box<dyn Probe>> = vec![
            Box::new(FakeProbe {
                id: "boom",
                admin: false,
                result: Box::new(|| panic!("synthetic probe panic")),
            }),
            ok_probe("after", false, vec![]),
        ];
        let report = run(&store, &probes, None, false).unwrap();
        assert_eq!(report.probes.len(), 2);
        assert_eq!(report.probes[0].status, ProbeStatus::Failed);
        assert_eq!(report.probes[0].warnings, vec!["probe panicked"]);
        assert_eq!(report.probes[1].status, ProbeStatus::Ok);
        assert_eq!(timeline_len(&store), 1);
    }

    #[test]
    fn unknown_selected_id_rejected() {
        let (_d, store) = open_temp();
        let probes = vec![ok_probe("p", false, vec![])];
        let sel = vec!["p".to_string(), "nope".to_string()];
        let err = run(&store, &probes, Some(&sel), false).unwrap_err();
        assert!(err.to_string().contains("unknown probe id: nope"));
        assert_eq!(timeline_len(&store), 0);
    }

    #[test]
    fn selection_filters_probes() {
        let (_d, store) = open_temp();
        let probes = vec![ok_probe("a", false, vec![]), ok_probe("b", false, vec![])];
        let sel = vec!["b".to_string()];
        let report = run(&store, &probes, Some(&sel), false).unwrap();
        assert_eq!(report.probes.len(), 1);
        assert_eq!(report.probes[0].probe_id, "b");
    }

    #[test]
    fn on_probe_called_once_per_probe() {
        let (_d, store) = open_temp();
        let probes = vec![ok_probe("a", true, vec![]), ok_probe("b", false, vec![])];
        let mut seen = Vec::new();
        collect(
            &store,
            &probes,
            None,
            false,
            &RunControl::unbounded_cancel(),
            &mut |s| seen.push(s.probe_id.clone()),
        )
        .unwrap();
        assert_eq!(seen, vec!["a", "b"]);
    }

    #[test]
    fn probe_infos_flags_admin_unavailable() {
        let probes = vec![ok_probe("a", true, vec![])];
        let info = probe_infos(&probes, false);
        assert!(!info[0].available);
        assert_eq!(
            info[0].unavailable_reason.as_deref(),
            Some("requires_administrator")
        );
        assert!(probe_infos(&probes, true)[0].available);
    }

    #[test]
    fn registry_has_ten_unique_probes() {
        let probes = registry();
        assert_eq!(probes.len(), 10);
        let mut ids = std::collections::HashSet::new();
        for p in &probes {
            assert!(ids.insert(p.id()), "duplicate probe id {}", p.id());
        }
    }

    #[test]
    fn emits_are_registered() {
        for probe in registry() {
            for kind in probe.emits() {
                assert!(
                    crate::diagnostics::fact_kinds::find_kind(kind).is_some(),
                    "probe {} emits unregistered kind {kind}",
                    probe.id()
                );
            }
        }
    }
}
