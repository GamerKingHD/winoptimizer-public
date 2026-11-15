//! `cbs.signatures`: HRESULT signatures from the tail of the CBS and DISM logs.
//!
//! Only the HRESULT and a hash of the line are stored; raw log text is dropped.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use chrono::{Local, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::json;

use super::{map_io_error, system_root, Probe, ProbeContext, ProbeCost, ProbeError, ProbeOutput};
use crate::core::bounded_process::RunControl;
use crate::core::evidence::EvidenceConfidence;
use crate::diagnostics::fact::{FactDraft, SourceRef, Subject};

const TAIL_BYTES: u64 = 4 * 1024 * 1024;
const CHECK_EVERY_LINES: usize = 10_000;
const TIMESTAMP_LEN: usize = 19;
const DEADLINE_WARNING: &str = "deadline reached, partial read";

pub struct CbsProbe {
    pub logs: Vec<(&'static str, PathBuf)>,
}

impl Default for CbsProbe {
    fn default() -> Self {
        let root = system_root();
        Self {
            logs: vec![
                ("cbs", root.join("Logs").join("CBS").join("CBS.log")),
                ("dism", root.join("Logs").join("DISM").join("dism.log")),
            ],
        }
    }
}

/// Last `max_bytes` of the file as lossy UTF-8, starting at a line boundary.
/// Opened read-only with full sharing so a live servicing log can be read.
pub fn read_tail(path: &Path, max_bytes: u64) -> io::Result<String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        opts.share_mode(1 | 2 | 4);
    }
    let mut file = opts.open(path)?;
    let len = file.metadata()?.len();
    let mut buf = Vec::new();
    if len > max_bytes {
        // One extra leading byte tells whether the cut landed on a line start.
        file.seek(SeekFrom::Start(len - max_bytes - 1))?;
        file.take(max_bytes + 1).read_to_end(&mut buf)?;
        let skip = buf
            .iter()
            .position(|b| *b == b'\n')
            .map_or(buf.len(), |i| i + 1);
        buf.drain(..skip);
    } else {
        file.read_to_end(&mut buf)?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn hresult_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b0[xX](8[0-9a-fA-F]{7})\b").expect("valid regex"))
}

/// Leading `YYYY-MM-DD HH:MM:SS` in local time to UTC milliseconds.
fn line_timestamp_ms(line: &str) -> Option<i64> {
    let head = line.get(..TIMESTAMP_LEN)?;
    let naive = NaiveDateTime::parse_from_str(head, "%Y-%m-%d %H:%M:%S").ok()?;
    let local = Local.from_local_datetime(&naive).earliest()?;
    Some(local.timestamp_millis())
}

enum Stop {
    Deadline,
    Cancelled,
}

fn scan_impl(
    log: &str,
    text: &str,
    mut check: impl FnMut() -> Option<Stop>,
) -> (Vec<FactDraft>, Option<Stop>) {
    let mut facts = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if idx % CHECK_EVERY_LINES == 0 {
            if let Some(stop) = check() {
                return (facts, Some(stop));
            }
        }
        let Some(observed_at) = line_timestamp_ms(line) else {
            continue;
        };
        let mut seen: Vec<u64> = Vec::new();
        for cap in hresult_re().captures_iter(line) {
            let Ok(hresult) = u64::from_str_radix(&cap[1], 16).map(|v| v | 0x8000_0000) else {
                continue;
            };
            if seen.contains(&hresult) {
                continue;
            }
            seen.push(hresult);
            // Hash line + NUL + hresult so two HRESULTs on one line stay distinct
            // under the store's dedupe, which keys on the line hash.
            let mut hasher = blake3::Hasher::new();
            hasher.update(line.as_bytes());
            hasher.update(b"\0");
            hasher.update(format!("{hresult:08x}").as_bytes());
            facts.push(FactDraft {
                kind: "servicing.error_signature".to_string(),
                subject: Subject::system(),
                observed_at,
                value: json!({ "log": log, "hresult": hresult }),
                confidence: EvidenceConfidence::Medium,
                source_ref: SourceRef::LogLine {
                    log: log.to_string(),
                    line_hash: hasher.finalize().to_hex().to_string(),
                },
            });
        }
    }
    (facts, None)
}

pub fn scan_lines(log: &str, text: &str) -> Vec<FactDraft> {
    scan_impl(log, text, || None).0
}

impl Probe for CbsProbe {
    fn id(&self) -> &'static str {
        "cbs.signatures"
    }
    fn version(&self) -> u32 {
        1
    }
    fn title(&self) -> &'static str {
        "Servicing log error signatures"
    }
    fn cost(&self) -> ProbeCost {
        ProbeCost::Moderate
    }
    fn requires_admin(&self) -> bool {
        false
    }
    fn emits(&self) -> &'static [&'static str] {
        &["servicing.error_signature"]
    }

    fn collect(&self, ctx: &ProbeContext, control: &RunControl) -> Result<ProbeOutput, ProbeError> {
        let mut out = ProbeOutput::default();
        let mut read_ok = 0usize;
        let mut denied = 0usize;
        let mut failed: Option<String> = None;

        for (log, path) in &self.logs {
            if control.is_cancelled() {
                return Err(ProbeError::Cancelled);
            }
            if Instant::now() >= ctx.deadline {
                out.warnings.push(DEADLINE_WARNING.to_string());
                return Ok(out);
            }
            let text = match read_tail(path, TAIL_BYTES) {
                Ok(t) => t,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    match map_io_error(&e) {
                        ProbeError::Denied(reason) => {
                            denied += 1;
                            out.warnings.push(format!("{log}: {reason}"));
                        }
                        other => {
                            out.warnings.push(format!("{log}: read failed"));
                            failed.get_or_insert_with(|| other.to_string());
                        }
                    }
                    continue;
                }
            };
            read_ok += 1;
            let (facts, stop) = scan_impl(log, &text, || {
                if control.is_cancelled() {
                    Some(Stop::Cancelled)
                } else if Instant::now() >= ctx.deadline {
                    Some(Stop::Deadline)
                } else {
                    None
                }
            });
            out.facts.extend(facts);
            match stop {
                Some(Stop::Cancelled) => return Err(ProbeError::Cancelled),
                Some(Stop::Deadline) => {
                    out.warnings.push(DEADLINE_WARNING.to_string());
                    return Ok(out);
                }
                None => {}
            }
        }

        if read_ok == 0 {
            if denied > 0 {
                return Err(ProbeError::Denied("servicing logs not readable".into()));
            }
            if let Some(msg) = failed {
                return Err(ProbeError::Failed(msg));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::fact_kinds::{find_kind, validate_value};
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::Duration;

    fn ctx_with(deadline: Instant) -> ProbeContext {
        ProbeContext {
            now: 0,
            lookback_ms: 0,
            cursors: HashMap::new(),
            is_elevated: false,
            max_records_per_channel: 5000,
            deadline,
        }
    }

    fn ctx() -> ProbeContext {
        ctx_with(Instant::now() + Duration::from_secs(15))
    }

    fn assert_valid(d: &FactDraft) {
        let kind = find_kind(&d.kind).expect("kind registered");
        validate_value(kind, &d.value).expect("value valid");
        assert_eq!(d.subject.kind, kind.subject, "{} subject kind", d.kind);
    }

    const SAMPLE: &str = "2026-10-01 08:15:30, Info                  CBS    Starting TrustedInstaller\n\
2026-10-01 08:15:31, Error                 CBS    Failed to process package [HRESULT = 0x800f0922 - CBS_E_INSTALLERS_FAILED]\n\
2026-10-01 08:15:32, Error                 CBS    Exec failed hr: 0x80073712 secondary 0x800F0922\n\
    Error                 CBS    continuation with 0x80070005 but no timestamp\n\
2026-10-01 08:15:33, Info                  CBS    value 0x00000005 not an error\n";

    #[test]
    fn scan_extracts_hresults() {
        let facts = scan_lines("cbs", SAMPLE);
        let values: Vec<u64> = facts
            .iter()
            .map(|f| f.value["hresult"].as_u64().unwrap())
            .collect();
        // Line 3 carries two distinct hresults; line 2 one; others ignored.
        assert_eq!(values, vec![0x800f0922, 0x80073712, 0x800f0922]);
        for f in &facts {
            assert_valid(f);
            assert_eq!(f.value["log"], "cbs");
            assert_eq!(f.confidence, EvidenceConfidence::Medium);
            assert_eq!(f.subject, Subject::system());
            match &f.source_ref {
                SourceRef::LogLine { log, line_hash } => {
                    assert_eq!(log, "cbs");
                    assert_eq!(line_hash.len(), 64);
                }
                other => panic!("unexpected source {other:?}"),
            }
            assert!(!f.value.to_string().contains("CBS_E_INSTALLERS"));
        }
        assert_ne!(facts[0].source_ref, facts[2].source_ref);
        assert_ne!(facts[1].source_ref, facts[2].source_ref);
    }

    #[test]
    fn two_hresults_on_one_line_do_not_collide() {
        let line = "2026-10-01 08:15:32, Error CBS a 0x80073712 b 0x800f0922 c 0x80073712";
        let facts = scan_lines("dism", line);
        assert_eq!(facts.len(), 2);
        assert_ne!(facts[0].source_ref, facts[1].source_ref);
        assert_eq!(facts[0].observed_at, facts[1].observed_at);
    }

    #[test]
    fn timestamp_converts_via_local_time() {
        let facts = scan_lines("cbs", "2026-10-01 08:15:31, Error CBS 0x800f0922");
        let expected = Local
            .with_ymd_and_hms(2026, 10, 1, 8, 15, 31)
            .earliest()
            .unwrap()
            .timestamp_millis();
        assert_eq!(facts[0].observed_at, expected);
    }

    #[test]
    fn tail_reads_only_last_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.log");
        let mut content = String::new();
        let mut n = 0u32;
        while content.len() < 5 * 1024 * 1024 {
            content.push_str(&format!("line-{n:08} some padding text here\n"));
            n += 1;
        }
        fs::write(&path, &content).unwrap();
        let max = 4 * 1024 * 1024;
        let tail = read_tail(&path, max).unwrap();
        assert!(tail.len() as u64 <= max);
        assert!(tail.starts_with("line-"));
        assert!(tail.lines().next().unwrap().ends_with("here"));
        assert_eq!(tail.lines().last(), content.lines().last());
    }

    #[test]
    fn tail_small_file_returned_whole_and_cuts_respect_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.log");
        fs::write(&path, "aaa\nbbb\nccc\n").unwrap();
        assert_eq!(read_tail(&path, 100).unwrap(), "aaa\nbbb\nccc\n");
        // Cut lands exactly on the start of "bbb": nothing complete is dropped.
        assert_eq!(read_tail(&path, 8).unwrap(), "bbb\nccc\n");
        // Cut lands inside "bbb": the partial line is dropped.
        assert_eq!(read_tail(&path, 6).unwrap(), "ccc\n");
    }

    #[test]
    fn locked_file_maps_to_denied() {
        assert!(matches!(
            map_io_error(&io::Error::from_raw_os_error(32)),
            ProbeError::Denied(_)
        ));
        assert!(matches!(
            map_io_error(&io::Error::from_raw_os_error(5)),
            ProbeError::Denied(_)
        ));
        assert!(matches!(
            map_io_error(&io::Error::from_raw_os_error(2)),
            ProbeError::Failed(_)
        ));
    }

    fn probe_in(dir: &Path) -> CbsProbe {
        CbsProbe {
            logs: vec![("cbs", dir.join("CBS.log")), ("dism", dir.join("dism.log"))],
        }
    }

    #[test]
    fn missing_logs_yield_ok_without_facts() {
        let dir = tempfile::tempdir().unwrap();
        let out = probe_in(dir.path())
            .collect(&ctx(), &RunControl::unbounded_cancel())
            .unwrap();
        assert!(out.facts.is_empty());
        assert!(out.warnings.is_empty());
    }

    #[test]
    fn collects_from_both_logs() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("CBS.log"), SAMPLE).unwrap();
        fs::write(
            dir.path().join("dism.log"),
            "2026-10-01 09:00:00, Error DISM 0x800f081f\n",
        )
        .unwrap();
        let out = probe_in(dir.path())
            .collect(&ctx(), &RunControl::unbounded_cancel())
            .unwrap();
        assert_eq!(out.facts.len(), 4);
        assert_eq!(out.facts[3].value["log"], "dism");
    }

    #[test]
    fn unreadable_log_is_error_alone_and_partial_with_a_good_log() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where a file is expected: open fails with a non-NotFound error.
        fs::create_dir(dir.path().join("CBS.log")).unwrap();
        let probe = probe_in(dir.path());
        let err = probe.collect(&ctx(), &RunControl::unbounded_cancel());
        assert!(matches!(
            err,
            Err(ProbeError::Denied(_)) | Err(ProbeError::Failed(_))
        ));
        fs::write(
            dir.path().join("dism.log"),
            "2026-10-01 09:00:00, E 0x800f081f\n",
        )
        .unwrap();
        let out = probe
            .collect(&ctx(), &RunControl::unbounded_cancel())
            .unwrap();
        assert_eq!(out.facts.len(), 1);
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn deadline_returns_partial_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("CBS.log"), SAMPLE).unwrap();
        let past = Instant::now() - Duration::from_secs(1);
        let out = probe_in(dir.path())
            .collect(&ctx_with(past), &RunControl::unbounded_cancel())
            .unwrap();
        assert!(out.facts.is_empty());
        assert_eq!(out.warnings, vec!["deadline reached, partial read"]);
    }

    #[test]
    fn cancel_returns_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("CBS.log"), SAMPLE).unwrap();
        let control = RunControl::new(Arc::new(AtomicBool::new(true)), Duration::from_secs(5));
        let err = probe_in(dir.path()).collect(&ctx(), &control);
        assert!(matches!(err, Err(ProbeError::Cancelled)));
    }

    #[test]
    fn registered_in_registry() {
        let probe = CbsProbe::default();
        assert!(super::super::registry()
            .iter()
            .any(|p| p.id() == probe.id()));
        assert!(!probe.requires_admin());
        assert_eq!(probe.cost(), ProbeCost::Moderate);
    }
}
