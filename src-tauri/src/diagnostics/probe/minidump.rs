//! `minidump.inventory`: crash dump metadata only. Dump contents are never opened.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::json;

use super::{map_io_error, system_root, Probe, ProbeContext, ProbeCost, ProbeError, ProbeOutput};
use crate::core::bounded_process::RunControl;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, SourceRef, Subject, SubjectKind};

pub struct MinidumpProbe {
    pub root: PathBuf,
}

impl Default for MinidumpProbe {
    fn default() -> Self {
        Self {
            root: system_root(),
        }
    }
}

fn is_dmp(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("dmp"))
}

/// Metadata only; returns `None` when the entry is not a regular file or vanished.
fn dump_fact(path: &Path, kind: &str) -> Result<Option<FactDraft>, ProbeError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(map_io_error(&e)),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let observed_at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .ok_or_else(|| ProbeError::Failed("dump modified time unavailable".into()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    Ok(Some(FactDraft {
        kind: "minidump.present".to_string(),
        subject: Subject::hashed(SubjectKind::Component, "dump", name),
        observed_at,
        value: json!({ "size_bytes": meta.len(), "kind": kind }),
        confidence: EvidenceConfidence::High,
        source_ref: SourceRef::Snapshot {
            source: "minidump".to_string(),
        },
    }))
}

impl Probe for MinidumpProbe {
    fn id(&self) -> &'static str {
        "minidump.inventory"
    }
    fn version(&self) -> u32 {
        1
    }
    fn title(&self) -> &'static str {
        "Crash dump inventory"
    }
    fn cost(&self) -> ProbeCost {
        ProbeCost::Cheap
    }
    fn requires_admin(&self) -> bool {
        true
    }
    fn emits(&self) -> &'static [&'static str] {
        &["minidump.present"]
    }

    fn collect(
        &self,
        _ctx: &ProbeContext,
        control: &RunControl,
    ) -> Result<ProbeOutput, ProbeError> {
        let mut out = ProbeOutput::default();
        let mini_dir = self.root.join("Minidump");
        match fs::read_dir(&mini_dir) {
            Ok(entries) => {
                let mut paths: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| is_dmp(p))
                    .collect();
                paths.sort();
                for path in paths {
                    if control.is_cancelled() {
                        return Err(ProbeError::Cancelled);
                    }
                    out.facts.extend(dump_fact(&path, "mini")?);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(map_io_error(&e)),
        }
        if control.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        out.facts
            .extend(dump_fact(&self.root.join("MEMORY.DMP"), "full")?);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::fact_kinds::{find_kind, validate_value};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    fn ctx() -> ProbeContext {
        ProbeContext {
            now: 0,
            lookback_ms: 0,
            cursors: HashMap::new(),
            is_elevated: true,
            max_records_per_channel: 5000,
            deadline: Instant::now() + Duration::from_secs(15),
        }
    }

    fn assert_valid(d: &FactDraft) {
        let kind = find_kind(&d.kind).expect("kind registered");
        validate_value(kind, &d.value).expect("value valid");
        assert_eq!(d.subject.kind, kind.subject, "{} subject kind", d.kind);
    }

    #[test]
    fn minidump_lists_metadata_only() {
        let dir = tempfile::tempdir().unwrap();
        let mini = dir.path().join("Minidump");
        fs::create_dir(&mini).unwrap();
        fs::write(mini.join("100126-1.dmp"), vec![0u8; 10]).unwrap();
        fs::write(mini.join("100226-2.DMP"), vec![0u8; 20]).unwrap();
        fs::write(mini.join("notes.txt"), b"ignored").unwrap();
        fs::write(dir.path().join("MEMORY.DMP"), vec![0u8; 300]).unwrap();

        let probe = MinidumpProbe {
            root: dir.path().to_path_buf(),
        };
        let out = probe
            .collect(&ctx(), &RunControl::unbounded_cancel())
            .unwrap();
        assert_eq!(out.facts.len(), 3);
        let kinds: Vec<_> = out.facts.iter().map(|f| f.value["kind"].clone()).collect();
        assert_eq!(kinds, vec!["mini", "mini", "full"]);
        let sizes: Vec<_> = out
            .facts
            .iter()
            .map(|f| f.value["size_bytes"].as_u64().unwrap())
            .collect();
        assert_eq!(sizes, vec![10, 20, 300]);
        for f in &out.facts {
            assert_valid(f);
            assert!(f.observed_at > 0);
            assert_eq!(
                f.source_ref,
                SourceRef::Snapshot {
                    source: "minidump".into()
                }
            );
            assert!(!f.subject.key.contains("dmp"));
        }
        assert_ne!(out.facts[0].subject, out.facts[1].subject);
    }

    #[test]
    fn missing_dirs_yield_no_facts() {
        let dir = tempfile::tempdir().unwrap();
        let probe = MinidumpProbe {
            root: dir.path().to_path_buf(),
        };
        let out = probe
            .collect(&ctx(), &RunControl::unbounded_cancel())
            .unwrap();
        assert!(out.facts.is_empty());
        assert!(out.warnings.is_empty());
    }

    #[test]
    fn registered_in_registry() {
        let probe = MinidumpProbe::default();
        assert!(super::super::registry()
            .iter()
            .any(|p| p.id() == probe.id()));
        assert!(probe.requires_admin());
        assert_eq!(probe.cost(), ProbeCost::Cheap);
    }
}
