use crate::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::Value;

use crate::core::bounded_process::RunControl;
use crate::core::error::WinOptimizerError;
use crate::diagnostics::fact::Fact;
use crate::diagnostics::fact_kinds;
use crate::diagnostics::probe::{self, CollectionReport, ProbeInfo};
use crate::diagnostics::store::{TimelinePage, TimelineQuery};

const DIAGNOSTICS_CANCEL_KEY: &str = "diagnostics";
const PROBE_DEADLINE: Duration = Duration::from_secs(15);
/// 32-bit codes shown as `0x%08X`.
const HEX32_FIELDS: &[&str] = &["code", "bugcheck_code", "hresult", "error_code"];
/// 64-bit bugcheck parameters shown as `0x%016X`.
const HEX64_FIELDS: &[&str] = &["p1", "p2", "p3", "p4"];
/// Byte counts shown in binary units, as Windows Explorer does ("143.0 GB").
const BYTES_FIELDS: &[&str] = &["free_bytes", "total_bytes", "size_bytes"];

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Number of registered fact kinds; a kind filter can never legitimately exceed it.
fn max_kind_filters() -> usize {
    fact_kinds::all_kinds().len()
}

/// A fact as sent to the UI. `display` holds one server-rendered string per
/// value field; it is authoritative because u64 members above 2^53 lose
/// precision once JSON.parse turns them into JS numbers.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FactDto {
    #[serde(flatten)]
    pub fact: Fact,
    pub title: String,
    pub display: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TimelinePageDto {
    pub facts: Vec<FactDto>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FactKindInfo {
    pub id: String,
    pub title: String,
}

fn display_value(field: &str, value: &Value) -> String {
    match value {
        Value::Number(n) => match n.as_u64() {
            Some(v) if HEX32_FIELDS.contains(&field) => format!("0x{v:08X}"),
            Some(v) if HEX64_FIELDS.contains(&field) => format!("0x{v:016X}"),
            Some(v) if BYTES_FIELDS.contains(&field) => format_bytes(v),
            _ => n.to_string(),
        },
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Array(items) => items
            .iter()
            .map(|item| display_value(field, item))
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => String::new(),
        Value::Object(_) => value.to_string(),
    }
}

impl FactDto {
    fn from_fact(fact: Fact) -> FactDto {
        let title = fact_kinds::find_kind(&fact.kind)
            .map(|k| k.title.to_string())
            .unwrap_or_else(|| fact.kind.clone());
        let display = fact
            .value
            .as_object()
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| (k.clone(), display_value(k, v)))
                    .collect()
            })
            .unwrap_or_default();
        FactDto {
            fact,
            title,
            display,
        }
    }
}

impl From<TimelinePage> for TimelinePageDto {
    fn from(page: TimelinePage) -> TimelinePageDto {
        TimelinePageDto {
            facts: page.facts.into_iter().map(FactDto::from_fact).collect(),
            next_cursor: page.next_cursor,
        }
    }
}

// ============================================================
// Tauri Commands - Diagnostics (read-only)
// ============================================================

/// Request cancellation of the running diagnostics collection.
#[tauri::command]
pub(crate) fn cancel_diagnostics(state: tauri::State<'_, Arc<AppState>>) -> Result<()> {
    let flags = state.cancel_flags.lock().map_err(|_| {
        WinOptimizerError::Other("diagnostics cancellation state is unavailable".into())
    })?;
    let flag = flags.get(DIAGNOSTICS_CANCEL_KEY).ok_or_else(|| {
        WinOptimizerError::Other("no diagnostics collection is currently running".into())
    })?;
    flag.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
pub(crate) fn list_diagnostic_probes() -> Vec<ProbeInfo> {
    probe::probe_infos(&probe::registry(), core::elevation::is_elevated())
}

/// Every registered fact kind with its display title, for the kind filter.
#[tauri::command]
pub(crate) fn list_fact_kinds() -> Vec<FactKindInfo> {
    fact_kinds::all_kinds()
        .iter()
        .map(|k| FactKindInfo {
            id: k.id.to_string(),
            title: k.title.to_string(),
        })
        .collect()
}

/// Register the `diagnostics` cancel flag, refusing a second concurrent run.
fn try_register_flag(flags: &Mutex<HashMap<String, Arc<AtomicBool>>>) -> Result<Arc<AtomicBool>> {
    let mut flags = flags.lock().map_err(|_| {
        WinOptimizerError::Other("diagnostics cancellation state is unavailable".into())
    })?;
    if flags.contains_key(DIAGNOSTICS_CANCEL_KEY) {
        return Err(WinOptimizerError::Other(
            "diagnostics collection already running".into(),
        ));
    }
    let flag = Arc::new(AtomicBool::new(false));
    flags.insert(DIAGNOSTICS_CANCEL_KEY.to_string(), Arc::clone(&flag));
    Ok(flag)
}

fn remove_flag(flags: &Mutex<HashMap<String, Arc<AtomicBool>>>) {
    if let Ok(mut flags) = flags.lock() {
        flags.remove(DIAGNOSTICS_CANCEL_KEY);
    }
}

fn emit_progress(app: &tauri::AppHandle, phase: &str, percent: Option<f64>, message: String) {
    app.emit(
        "progress-event",
        ProgressEvent {
            operation: "diagnostics".into(),
            phase: phase.into(),
            percent,
            message: Some(message),
            bytes_processed: None,
            bytes_total: None,
        },
    )
    .ok();
}

#[tauri::command]
pub(crate) async fn collect_diagnostic_evidence(
    state: tauri::State<'_, Arc<AppState>>,
    app_handle: tauri::AppHandle,
    probe_ids: Option<Vec<String>>,
) -> Result<CollectionReport> {
    if !state.runtime.allows_host_operations() {
        return Err(WinOptimizerError::Other(
            "diagnostics collection is unavailable in fixture runtime".into(),
        ));
    }
    if let Some(ids) = &probe_ids {
        if ids.len() > probe::registry().len() {
            return Err(WinOptimizerError::Other("too many probe ids".into()));
        }
    }
    let store = state.ensure_evidence_store()?;
    let flag = try_register_flag(&state.cancel_flags)?;
    let control = RunControl::new(flag, PROBE_DEADLINE);
    let is_elevated = core::elevation::is_elevated();

    emit_progress(
        &app_handle,
        "started",
        None,
        "Checking diagnostic sources...".into(),
    );
    let progress_handle = app_handle.clone();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let probes = probe::registry();
        let mut on_probe = |summary: &probe::ProbeRunSummary| {
            emit_progress(
                &progress_handle,
                "progress",
                None,
                format!("{}: {}", summary.probe_id, summary.status.as_str()),
            );
        };
        probe::collect(
            &store,
            &probes,
            probe_ids.as_deref(),
            is_elevated,
            &control,
            &mut on_probe,
        )
    })
    .await;
    // Removed on every exit path after registration, including a probe panic.
    remove_flag(&state.cancel_flags);
    let report = joined
        .map_err(|e| WinOptimizerError::Other(format!("diagnostics collection failed: {e}")))??;
    emit_progress(
        &app_handle,
        "completed",
        Some(100.0),
        format!("{} sources checked", report.probes.len()),
    );
    Ok(report)
}

fn validate_timeline_query(query: &TimelineQuery) -> Result<()> {
    if query.from > query.to {
        return Err(WinOptimizerError::Other("invalid time range".into()));
    }
    if let Some(kinds) = &query.kinds {
        if kinds.len() > max_kind_filters() {
            return Err(WinOptimizerError::Other("too many fact kinds".into()));
        }
        for kind in kinds {
            if fact_kinds::find_kind(kind).is_none() {
                return Err(WinOptimizerError::Other(format!(
                    "unknown fact kind: {kind}"
                )));
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn query_evidence_timeline(
    state: tauri::State<'_, Arc<AppState>>,
    query: TimelineQuery,
) -> Result<TimelinePageDto> {
    validate_timeline_query(&query)?;
    let store = state.ensure_evidence_store()?;
    let page = tauri::async_runtime::spawn_blocking(move || store.query_timeline(&query))
        .await
        .map_err(|e| WinOptimizerError::Other(format!("evidence query failed: {e}")))??;
    Ok(TimelinePageDto::from(page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::evidence::EvidenceConfidence;
    use crate::diagnostics::fact::{SourceRef, Subject};

    #[test]
    fn collect_twice_is_refused() {
        let flags = Mutex::new(HashMap::new());
        let first = try_register_flag(&flags).expect("first registration");
        assert!(!first.load(Ordering::SeqCst));
        let err = try_register_flag(&flags).unwrap_err();
        assert!(err
            .to_string()
            .contains("diagnostics collection already running"));
        remove_flag(&flags);
        assert!(try_register_flag(&flags).is_ok());
    }

    fn query(from: i64, to: i64, kinds: Option<Vec<String>>) -> TimelineQuery {
        TimelineQuery {
            from,
            to,
            kinds,
            subject_kind: None,
            subject_key: None,
            cursor: None,
            limit: 50,
        }
    }

    #[test]
    fn timeline_query_validation() {
        assert!(validate_timeline_query(&query(1, 2, None)).is_ok());
        assert!(validate_timeline_query(&query(3, 2, None)).is_err());
        let bad = validate_timeline_query(&query(1, 2, Some(vec!["nope".into()])));
        assert!(bad
            .unwrap_err()
            .to_string()
            .contains("unknown fact kind: nope"));
        let many = vec!["nope".to_string(); max_kind_filters() + 1];
        assert!(validate_timeline_query(&query(1, 2, Some(many))).is_err());
        let known = fact_kinds::all_kinds()[0].id.to_string();
        assert!(validate_timeline_query(&query(1, 2, Some(vec![known]))).is_ok());
        let every: Vec<String> = fact_kinds::all_kinds()
            .iter()
            .map(|k| k.id.to_string())
            .collect();
        assert_eq!(every.len(), max_kind_filters());
        assert!(validate_timeline_query(&query(1, 2, Some(every))).is_ok());
    }

    fn fact(kind: &str, value: serde_json::Value) -> Fact {
        Fact {
            id: "f1".into(),
            probe: "p".into(),
            kind: kind.into(),
            subject: Subject::system(),
            observed_at: 1,
            recorded_at: 2,
            value,
            confidence: EvidenceConfidence::High,
            source_ref: SourceRef::Snapshot {
                source: "test".into(),
            },
        }
    }

    #[test]
    fn display_renders_codes_as_hex() {
        let dto = FactDto::from_fact(fact(
            "crash.bugcheck",
            serde_json::json!({
                "code": 0xd1u64, "p1": 0u64, "p2": 2u64, "p3": 1u64,
                "p4": 0xfffff80012345678u64
            }),
        ));
        assert_eq!(dto.title, "Bugcheck recorded");
        assert_eq!(dto.display["code"], "0x000000D1");
        assert_eq!(dto.display["p1"], "0x0000000000000000");
        assert_eq!(dto.display["p4"], "0xFFFFF80012345678");
        assert_eq!(dto.display.len(), 5);

        let wu = FactDto::from_fact(fact(
            "update.install_failed",
            serde_json::json!({ "error_code": 0x80070643u64 }),
        ));
        assert_eq!(wu.display["error_code"], "0x80070643");
        let cbs = FactDto::from_fact(fact(
            "servicing.error_signature",
            serde_json::json!({ "log": "cbs", "hresult": 0x800f0922u64 }),
        ));
        assert_eq!(cbs.display["hresult"], "0x800F0922");
        assert_eq!(cbs.display["log"], "cbs");
        let power = FactDto::from_fact(fact(
            "power.unexpected_shutdown",
            serde_json::json!({ "source": "kernel_power_41", "bugcheck_code": 0x9fu64 }),
        ));
        assert_eq!(power.display["bugcheck_code"], "0x0000009F");
    }

    #[test]
    fn display_renders_byte_counts_in_binary_units() {
        let space = FactDto::from_fact(fact(
            "volume.free_space",
            serde_json::json!({ "free_bytes": 143u64 << 30, "total_bytes": 510_840_008_704u64 }),
        ));
        assert_eq!(space.display["free_bytes"], "143.0 GB");
        assert_eq!(space.display["total_bytes"], "475.8 GB");
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(256 << 20), "256.0 MB");
    }

    #[test]
    fn display_renders_plain_fields_and_lists() {
        let reboot = FactDto::from_fact(fact(
            "system.pending_reboot",
            serde_json::json!({ "reasons": ["cbs", "windows_update"] }),
        ));
        assert_eq!(reboot.display["reasons"], "cbs, windows_update");
        let net = FactDto::from_fact(fact(
            "network.adapter_state",
            serde_json::json!({
                "oper_up": true, "has_gateway": false, "dhcp": true,
                "dns_public": 2u64, "dns_private": 18446744073709551615u64
            }),
        ));
        assert_eq!(net.display["oper_up"], "true");
        assert_eq!(net.display["has_gateway"], "false");
        assert_eq!(net.display["dns_private"], "18446744073709551615");
        let unknown = FactDto::from_fact(fact("no.such_kind", serde_json::json!({})));
        assert_eq!(unknown.title, "no.such_kind");
        assert!(unknown.display.is_empty());
    }

    #[test]
    fn fact_dto_serializes_flat_camel_case() {
        let dto = FactDto::from_fact(fact(
            "update.install_failed",
            serde_json::json!({ "error_code": 1u64 }),
        ));
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["id"], "f1");
        assert_eq!(json["observedAt"], 1);
        assert_eq!(json["title"], "Update install failure recorded");
        assert_eq!(json["display"]["error_code"], "0x00000001");
        let page = serde_json::to_value(TimelinePageDto::from(TimelinePage {
            facts: vec![fact("update.install_succeeded", serde_json::json!({}))],
            next_cursor: Some("1:f1".into()),
        }))
        .unwrap();
        assert_eq!(page["nextCursor"], "1:f1");
        assert_eq!(page["facts"][0]["title"], "Update install success recorded");
    }

    #[test]
    fn fact_kind_infos_cover_registry() {
        let infos = list_fact_kinds();
        assert_eq!(infos.len(), fact_kinds::all_kinds().len());
        assert_eq!(infos[0].id, fact_kinds::all_kinds()[0].id);
        assert_eq!(infos[0].title, fact_kinds::all_kinds()[0].title);
        let json = serde_json::to_value(&infos[0]).unwrap();
        assert!(json.get("id").is_some() && json.get("title").is_some());
    }
}
