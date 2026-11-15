//! Evidence store: append-only SQLite store of facts, probe runs and probe cursors.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, ErrorCode};
use serde::{Deserialize, Serialize};

use super::fact::{Fact, FactDraft, SourceRef, Subject, SubjectKind};
use super::fact_kinds::{find_kind, validate_value};
use crate::core::error::{Result, WinOptimizerError};

pub const EVIDENCE_SCHEMA_VERSION: i64 = 1;
pub const RETENTION_MS: i64 = 90 * 86_400_000;
pub const MAX_FACTS: i64 = 200_000;
const DAY_MS: i64 = 86_400_000;
const MAX_TIMELINE_LIMIT: u32 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    Ok,
    Partial,
    Denied,
    TimedOut,
    Cancelled,
    Failed,
}

impl ProbeStatus {
    /// The snake_case name, identical to the serde form.
    pub fn as_str(self) -> &'static str {
        match self {
            ProbeStatus::Ok => "ok",
            ProbeStatus::Partial => "partial",
            ProbeStatus::Denied => "denied",
            ProbeStatus::TimedOut => "timed_out",
            ProbeStatus::Cancelled => "cancelled",
            ProbeStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeRunRecord {
    pub run_id: String,
    pub group_id: String,
    pub probe_id: String,
    pub probe_version: u32,
    pub started_at: i64,
    pub ended_at: i64,
    pub status: ProbeStatus,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitStats {
    pub facts_new: u32,
    pub facts_seen: u32,
    pub rejected: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineQuery {
    pub from: i64,
    pub to: i64,
    pub kinds: Option<Vec<String>>,
    pub subject_kind: Option<SubjectKind>,
    pub subject_key: Option<String>,
    pub cursor: Option<String>,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelinePage {
    pub facts: Vec<Fact>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionStats {
    pub facts_deleted: u64,
    pub runs_deleted: u64,
}

pub struct EvidenceStore {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS probe_runs (
  run_id TEXT PRIMARY KEY, group_id TEXT NOT NULL, probe_id TEXT NOT NULL,
  probe_version INTEGER NOT NULL, started_at INTEGER NOT NULL, ended_at INTEGER,
  status TEXT NOT NULL, facts_new INTEGER NOT NULL, facts_seen INTEGER NOT NULL,
  detail TEXT);
CREATE TABLE IF NOT EXISTS facts (
  fact_id TEXT PRIMARY KEY, dedupe_key BLOB NOT NULL UNIQUE, run_id TEXT NOT NULL,
  probe_id TEXT NOT NULL, kind TEXT NOT NULL, subject_kind TEXT NOT NULL,
  subject_key TEXT NOT NULL, observed_at INTEGER NOT NULL, recorded_at INTEGER NOT NULL,
  value_json TEXT NOT NULL, confidence TEXT NOT NULL, source_ref_json TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS facts_time ON facts(observed_at);
CREATE INDEX IF NOT EXISTS facts_kind_time ON facts(kind, observed_at);
CREATE INDEX IF NOT EXISTS facts_subject_time ON facts(subject_kind, subject_key, observed_at);
CREATE TABLE IF NOT EXISTS probe_cursors (
  probe_id TEXT NOT NULL, channel TEXT NOT NULL, bookmark TEXT NOT NULL,
  updated_at INTEGER NOT NULL, PRIMARY KEY (probe_id, channel));
INSERT INTO meta(key, value) VALUES ('schema_version', '1') ON CONFLICT(key) DO NOTHING;
";

fn is_corruption(error: &WinOptimizerError) -> bool {
    matches!(
        error,
        WinOptimizerError::Database(rusqlite::Error::SqliteFailure(e, _))
            if matches!(e.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn open_connection(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    // journal_mode returns a row, so read it instead of executing it.
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;")?;
    let check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok" {
        return Err(WinOptimizerError::Database(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("quick_check failed".into()),
        )));
    }
    conn.execute_batch(SCHEMA)?;
    let version: String = conn.query_row(
        "SELECT value FROM meta WHERE key = 'schema_version'",
        [],
        |row| row.get(0),
    )?;
    let version = version
        .parse::<i64>()
        .map_err(|_| WinOptimizerError::Other("evidence store schema version is invalid".into()))?;
    if version > EVIDENCE_SCHEMA_VERSION {
        return Err(WinOptimizerError::Other(
            "evidence store schema is newer than this build".into(),
        ));
    }
    Ok(conn)
}

/// Moves a damaged store aside, keeping at most one quarantined copy.
fn quarantine(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| WinOptimizerError::Other("invalid evidence store path".into()))?
        .to_string();
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let prefix = format!("{name}.corrupt-");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S");
    std::fs::rename(path, dir.join(format!("{prefix}{stamp}")))?;
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.join(format!("{name}{suffix}")));
    }
    Ok(())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn to_text<T: Serialize>(value: &T) -> Result<String> {
    let json = serde_json::to_value(value)?;
    json.as_str()
        .map(str::to_string)
        .ok_or_else(|| WinOptimizerError::Other("expected a string-valued enum".into()))
}

fn from_text<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    Ok(serde_json::from_value(serde_json::Value::String(
        text.to_string(),
    ))?)
}

fn dedupe_key(
    probe_id: &str,
    draft: &FactDraft,
    value_json: &str,
    snapshot: bool,
) -> Result<Vec<u8>> {
    let mut hasher = blake3::Hasher::new();
    for part in [
        probe_id,
        draft.kind.as_str(),
        to_text(&draft.subject.kind)?.as_str(),
        draft.subject.key.as_str(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    let by_value = |hasher: &mut blake3::Hasher| {
        let value_hash = blake3::hash(value_json.as_bytes()).to_hex();
        hasher.update(value_hash.as_bytes());
        hasher.update(&[0]);
        hasher.update((draft.observed_at / DAY_MS).to_string().as_bytes());
    };
    match (&draft.source_ref, snapshot) {
        (_, true) => by_value(&mut hasher),
        (
            SourceRef::Event {
                channel, record_id, ..
            },
            false,
        ) => {
            hasher.update(channel.as_bytes());
            hasher.update(&[0]);
            hasher.update(record_id.to_string().as_bytes());
        }
        (SourceRef::LogLine { line_hash, .. }, false) => {
            hasher.update(line_hash.as_bytes());
        }
        (_, false) => by_value(&mut hasher),
    }
    Ok(hasher.finalize().as_bytes().to_vec())
}

impl EvidenceStore {
    pub fn open_at(path: &Path) -> Result<EvidenceStore> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = match open_connection(path) {
            Ok(conn) => conn,
            Err(error) if is_corruption(&error) => {
                quarantine(path)?;
                open_connection(path)?
            }
            Err(error) => return Err(error),
        };
        Ok(EvidenceStore {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Facts, the run row, cursor updates and cursor deletions (`cleared`
    /// channel names) commit in one transaction. A run that had facts
    /// rejected is recorded as `Partial`.
    pub fn commit_probe_run(
        &self,
        run: &ProbeRunRecord,
        facts: &[FactDraft],
        cursors: &HashMap<String, String>,
        cleared: &[String],
    ) -> Result<CommitStats> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let recorded_at = now_ms();
        let mut stats = CommitStats::default();
        {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO facts(fact_id, dedupe_key, run_id, probe_id, kind,
                    subject_kind, subject_key, observed_at, recorded_at, value_json,
                    confidence, source_ref_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for draft in facts {
                let Some(spec) = find_kind(&draft.kind) else {
                    stats
                        .rejected
                        .push(format!("unknown kind '{}'", draft.kind));
                    continue;
                };
                if let Err(reason) = validate_value(spec, &draft.value) {
                    stats.rejected.push(reason);
                    continue;
                }
                let value_json = serde_json::to_string(&draft.value)?;
                let key = dedupe_key(&run.probe_id, draft, &value_json, spec.snapshot)?;
                let changed = insert.execute(params![
                    uuid::Uuid::new_v4().to_string(),
                    key,
                    run.run_id,
                    run.probe_id,
                    draft.kind,
                    to_text(&draft.subject.kind)?,
                    draft.subject.key,
                    draft.observed_at,
                    recorded_at,
                    value_json,
                    to_text(&draft.confidence)?,
                    serde_json::to_string(&draft.source_ref)?,
                ])?;
                if changed == 1 {
                    stats.facts_new += 1;
                } else {
                    stats.facts_seen += 1;
                }
            }
        }
        for channel in cleared {
            tx.execute(
                "DELETE FROM probe_cursors WHERE probe_id = ?1 AND channel = ?2",
                params![run.probe_id, channel],
            )?;
        }
        let mut recorded = run.clone();
        if !stats.rejected.is_empty() && recorded.status == ProbeStatus::Ok {
            recorded.status = ProbeStatus::Partial;
        }
        insert_run(&tx, &recorded, stats.facts_new, stats.facts_seen)?;
        for (channel, bookmark) in cursors {
            tx.execute(
                "INSERT INTO probe_cursors(probe_id, channel, bookmark, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(probe_id, channel) DO UPDATE SET
                     bookmark = excluded.bookmark, updated_at = excluded.updated_at",
                params![run.probe_id, channel, bookmark, recorded_at],
            )?;
        }
        tx.commit()?;
        Ok(stats)
    }

    /// Records the run only: no facts, cursors untouched.
    pub fn record_failed_run(&self, run: &ProbeRunRecord) -> Result<()> {
        let conn = self.lock();
        insert_run(&conn, run, 0, 0)
    }

    pub fn cursors(&self, probe_id: &str) -> Result<HashMap<String, String>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT channel, bookmark FROM probe_cursors WHERE probe_id = ?1")?;
        let rows = stmt.query_map(params![probe_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (channel, bookmark): (String, String) = row?;
            out.insert(channel, bookmark);
        }
        Ok(out)
    }

    pub fn query_timeline(&self, q: &TimelineQuery) -> Result<TimelinePage> {
        if q.limit == 0 || q.limit > MAX_TIMELINE_LIMIT {
            return Err(WinOptimizerError::Other(format!(
                "timeline limit must be between 1 and {MAX_TIMELINE_LIMIT}"
            )));
        }
        let mut sql = String::from(
            "SELECT fact_id, probe_id, kind, subject_kind, subject_key, observed_at,
                    recorded_at, value_json, confidence, source_ref_json
             FROM facts WHERE observed_at >= ? AND observed_at <= ?",
        );
        let mut args: Vec<SqlValue> = vec![q.from.into(), q.to.into()];
        if let Some(kinds) = &q.kinds {
            if kinds.is_empty() {
                return Ok(TimelinePage {
                    facts: Vec::new(),
                    next_cursor: None,
                });
            }
            sql.push_str(&format!(
                " AND kind IN ({})",
                vec!["?"; kinds.len()].join(",")
            ));
            args.extend(kinds.iter().cloned().map(SqlValue::from));
        }
        if let Some(kind) = q.subject_kind {
            sql.push_str(" AND subject_kind = ?");
            args.push(to_text(&kind)?.into());
        }
        if let Some(key) = &q.subject_key {
            sql.push_str(" AND subject_key = ?");
            args.push(key.clone().into());
        }
        if let Some(cursor) = &q.cursor {
            let (obs, id) = cursor
                .split_once(':')
                .and_then(|(o, i)| Some((o.parse::<i64>().ok()?, i)))
                .ok_or_else(|| WinOptimizerError::Other("invalid timeline cursor".into()))?;
            sql.push_str(" AND (observed_at < ? OR (observed_at = ? AND fact_id > ?))");
            args.push(obs.into());
            args.push(obs.into());
            args.push(id.to_string().into());
        }
        sql.push_str(" ORDER BY observed_at DESC, fact_id ASC LIMIT ?");
        args.push((i64::from(q.limit) + 1).into());

        let conn = self.lock();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(args))?;
        let mut facts = Vec::new();
        while let Some(row) = rows.next()? {
            let subject_kind: String = row.get(3)?;
            let value_json: String = row.get(7)?;
            let confidence: String = row.get(8)?;
            let source_json: String = row.get(9)?;
            facts.push(Fact {
                id: row.get(0)?,
                probe: row.get(1)?,
                kind: row.get(2)?,
                subject: Subject {
                    kind: from_text(&subject_kind)?,
                    key: row.get(4)?,
                },
                observed_at: row.get(5)?,
                recorded_at: row.get(6)?,
                value: serde_json::from_str(&value_json)?,
                confidence: from_text(&confidence)?,
                source_ref: serde_json::from_str(&source_json)?,
            });
        }
        let next_cursor = if facts.len() > q.limit as usize {
            facts.truncate(q.limit as usize);
            facts.last().map(|f| format!("{}:{}", f.observed_at, f.id))
        } else {
            None
        };
        Ok(TimelinePage { facts, next_cursor })
    }

    pub fn apply_retention(&self, now: i64) -> Result<RetentionStats> {
        self.apply_retention_with(now, RETENTION_MS, MAX_FACTS)
    }

    fn apply_retention_with(
        &self,
        now: i64,
        retention_ms: i64,
        max_facts: i64,
    ) -> Result<RetentionStats> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let cutoff = now - retention_ms;
        let mut facts_deleted =
            tx.execute("DELETE FROM facts WHERE observed_at < ?1", params![cutoff])? as u64;
        facts_deleted += tx.execute(
            "DELETE FROM facts WHERE fact_id IN (
                 SELECT fact_id FROM facts ORDER BY observed_at DESC, fact_id ASC
                 LIMIT -1 OFFSET ?1)",
            params![max_facts],
        )? as u64;
        let runs_deleted = tx.execute(
            "DELETE FROM probe_runs WHERE started_at < ?1",
            params![cutoff],
        )? as u64;
        tx.commit()?;
        Ok(RetentionStats {
            facts_deleted,
            runs_deleted,
        })
    }
}

fn insert_run(conn: &Connection, run: &ProbeRunRecord, new: u32, seen: u32) -> Result<()> {
    conn.execute(
        "INSERT INTO probe_runs(run_id, group_id, probe_id, probe_version, started_at,
             ended_at, status, facts_new, facts_seen, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            run.run_id,
            run.group_id,
            run.probe_id,
            run.probe_version,
            run.started_at,
            run.ended_at,
            run.status.as_str(),
            new,
            seen,
            run.detail,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::*;
    use crate::core::evidence::EvidenceConfidence;
    use crate::diagnostics::fact::{FactDraft, SourceRef, Subject, SubjectKind};

    const DAY: i64 = 86_400_000;
    const BASE: i64 = 20_000 * DAY + 2 * 3_600_000;

    fn event_draft(record_id: u64, observed_at: i64) -> FactDraft {
        FactDraft {
            kind: "power.unexpected_shutdown".into(),
            subject: Subject::system(),
            observed_at,
            value: json!({"source": "kernel_power_41"}),
            confidence: EvidenceConfidence::High,
            source_ref: SourceRef::Event {
                channel: "System".into(),
                provider: "Microsoft-Windows-Kernel-Power".into(),
                event_id: 41,
                record_id,
            },
        }
    }

    fn free_draft(free: u64, observed_at: i64) -> FactDraft {
        FactDraft {
            kind: "volume.free_space".into(),
            subject: Subject::volume("C:"),
            observed_at,
            value: json!({"free_bytes": free, "total_bytes": 1000u64}),
            confidence: EvidenceConfidence::High,
            source_ref: SourceRef::Snapshot {
                source: "volume".into(),
            },
        }
    }

    fn run(id: &str, started: i64) -> ProbeRunRecord {
        ProbeRunRecord {
            run_id: id.into(),
            group_id: "g1".into(),
            probe_id: "p1".into(),
            probe_version: 1,
            started_at: started,
            ended_at: started + 5,
            status: ProbeStatus::Ok,
            detail: None,
        }
    }

    fn query_all() -> TimelineQuery {
        TimelineQuery {
            from: i64::MIN,
            to: i64::MAX,
            kinds: None,
            subject_kind: None,
            subject_key: None,
            cursor: None,
            limit: 500,
        }
    }

    fn open_temp() -> (tempfile::TempDir, EvidenceStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = EvidenceStore::open_at(&dir.path().join("evidence.db")).unwrap();
        (dir, store)
    }

    fn no_cursors() -> HashMap<String, String> {
        HashMap::new()
    }

    #[test]
    fn commit_is_idempotent() {
        let (_d, s) = open_temp();
        let facts = vec![event_draft(1, BASE), event_draft(2, BASE + 1)];
        let a = s
            .commit_probe_run(&run("r1", BASE), &facts, &no_cursors(), &[])
            .unwrap();
        assert_eq!((a.facts_new, a.facts_seen), (2, 0));
        let b = s
            .commit_probe_run(&run("r2", BASE), &facts, &no_cursors(), &[])
            .unwrap();
        assert_eq!((b.facts_new, b.facts_seen), (0, 2));
        assert_eq!(s.query_timeline(&query_all()).unwrap().facts.len(), 2);
    }

    #[test]
    fn snapshot_dedupes_per_day() {
        let (_d, s) = open_temp();
        let c = |id: &str, d: FactDraft| {
            s.commit_probe_run(&run(id, BASE), &[d], &no_cursors(), &[])
                .unwrap();
        };
        c("r1", free_draft(500, BASE));
        c("r2", free_draft(500, BASE + 3_600_000));
        assert_eq!(s.query_timeline(&query_all()).unwrap().facts.len(), 1);
        c("r3", free_draft(400, BASE + 3_600_000));
        assert_eq!(s.query_timeline(&query_all()).unwrap().facts.len(), 2);
        c("r4", free_draft(500, BASE + DAY));
        assert_eq!(s.query_timeline(&query_all()).unwrap().facts.len(), 3);
    }

    #[test]
    fn invalid_fact_rejected_not_stored() {
        let (_d, s) = open_temp();
        let mut bad = event_draft(1, BASE);
        bad.kind = "no.such_kind".into();
        let stats = s
            .commit_probe_run(&run("r1", BASE), &[bad], &no_cursors(), &[])
            .unwrap();
        assert_eq!(stats.rejected.len(), 1);
        assert_eq!(stats.facts_new, 0);
        assert!(s.query_timeline(&query_all()).unwrap().facts.is_empty());
    }

    #[test]
    fn cursor_advances_only_with_commit() {
        let (_d, s) = open_temp();
        let mut cur = HashMap::new();
        cur.insert("System".to_string(), "<b1>".to_string());
        s.commit_probe_run(&run("r1", BASE), &[event_draft(1, BASE)], &cur, &[])
            .unwrap();
        assert_eq!(s.cursors("p1").unwrap(), cur);
        s.record_failed_run(&ProbeRunRecord {
            status: ProbeStatus::Failed,
            ..run("r2", BASE + 10)
        })
        .unwrap();
        assert_eq!(s.cursors("p1").unwrap(), cur);
        assert!(s.cursors("other").unwrap().is_empty());
    }

    #[test]
    fn cleared_cursor_deleted_with_commit() {
        let (_d, s) = open_temp();
        let mut cur = HashMap::new();
        cur.insert("System".to_string(), "<b1>".to_string());
        cur.insert("Application".to_string(), "<b2>".to_string());
        s.commit_probe_run(&run("r1", BASE), &[], &cur, &[])
            .unwrap();
        assert_eq!(s.cursors("p1").unwrap().len(), 2);

        let cleared = vec!["System".to_string()];
        let stats = s
            .commit_probe_run(
                &run("r2", BASE + 1),
                &[event_draft(1, BASE)],
                &no_cursors(),
                &cleared,
            )
            .unwrap();
        assert_eq!(stats.facts_new, 1);
        let left = s.cursors("p1").unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left.get("Application").map(String::as_str), Some("<b2>"));

        // The run insert fails after the delete (duplicate run id); the
        // delete rolls back with it.
        let cleared = vec!["Application".to_string()];
        assert!(s
            .commit_probe_run(&run("r2", BASE + 2), &[], &no_cursors(), &cleared)
            .is_err());
        assert_eq!(s.cursors("p1").unwrap().len(), 1);
    }

    #[test]
    fn rejected_fact_marks_run_partial() {
        let (_d, s) = open_temp();
        let mut bad = event_draft(1, BASE);
        bad.kind = "no.such_kind".into();
        s.commit_probe_run(&run("r1", BASE), &[bad], &no_cursors(), &[])
            .unwrap();
        let status: String = s
            .lock()
            .query_row(
                "SELECT status FROM probe_runs WHERE run_id = 'r1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "partial");
    }

    #[test]
    fn probe_status_as_str_matches_serde() {
        for status in [
            ProbeStatus::Ok,
            ProbeStatus::Partial,
            ProbeStatus::Denied,
            ProbeStatus::TimedOut,
            ProbeStatus::Cancelled,
            ProbeStatus::Failed,
        ] {
            assert_eq!(to_text(&status).unwrap(), status.as_str());
        }
    }

    #[test]
    fn timeline_filters_and_paginates() {
        let (_d, s) = open_temp();
        let mut facts: Vec<FactDraft> = (0..5).map(|i| event_draft(i, BASE + i as i64)).collect();
        facts.push(free_draft(1, BASE + 10));
        facts.push(free_draft(2, BASE + 11));
        s.commit_probe_run(&run("r1", BASE), &facts, &no_cursors(), &[])
            .unwrap();

        let mut q = TimelineQuery {
            limit: 3,
            ..query_all()
        };
        let mut sizes = Vec::new();
        let mut ids = Vec::new();
        loop {
            let page = s.query_timeline(&q).unwrap();
            sizes.push(page.facts.len());
            ids.extend(page.facts.iter().map(|f| f.id.clone()));
            match page.next_cursor {
                Some(c) => q.cursor = Some(c),
                None => break,
            }
        }
        assert_eq!(sizes, vec![3, 3, 1]);
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), 7);

        let by_kind = TimelineQuery {
            kinds: Some(vec!["volume.free_space".into()]),
            ..query_all()
        };
        assert_eq!(s.query_timeline(&by_kind).unwrap().facts.len(), 2);
        let by_subject = TimelineQuery {
            subject_kind: Some(SubjectKind::System),
            subject_key: Some("local".into()),
            ..query_all()
        };
        assert_eq!(s.query_timeline(&by_subject).unwrap().facts.len(), 5);
        let by_range = TimelineQuery {
            from: BASE + 10,
            to: BASE + 10,
            ..query_all()
        };
        assert_eq!(s.query_timeline(&by_range).unwrap().facts.len(), 1);

        assert!(s
            .query_timeline(&TimelineQuery {
                limit: 0,
                ..query_all()
            })
            .is_err());
        assert!(s
            .query_timeline(&TimelineQuery {
                limit: 501,
                ..query_all()
            })
            .is_err());
    }

    #[test]
    fn retention_by_age_and_count() {
        let (_d, s) = open_temp();
        let now = BASE;
        let facts = vec![
            event_draft(1, now - 91 * DAY),
            event_draft(2, now - DAY),
            event_draft(3, now + DAY),
        ];
        s.commit_probe_run(&run("old", now - 91 * DAY), &facts, &no_cursors(), &[])
            .unwrap();
        s.commit_probe_run(&run("new", now - DAY), &[], &no_cursors(), &[])
            .unwrap();
        let stats = s.apply_retention(now).unwrap();
        assert_eq!(stats.facts_deleted, 1);
        assert_eq!(stats.runs_deleted, 1);
        let all = s.query_timeline(&query_all()).unwrap().facts;
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].observed_at, now + DAY);

        let many: Vec<FactDraft> = (10..18)
            .map(|i| event_draft(i, now - 1000 + i as i64))
            .collect();
        s.commit_probe_run(&run("many", now), &many, &no_cursors(), &[])
            .unwrap();
        // 10 facts now; cap at 5 keeps the newest 5.
        let stats = s.apply_retention_with(now, RETENTION_MS, 5).unwrap();
        assert_eq!(stats.facts_deleted, 5);
        let left = s.query_timeline(&query_all()).unwrap().facts;
        assert_eq!(left.len(), 5);
        assert_eq!(left[0].observed_at, now + DAY);
    }

    #[test]
    fn newer_schema_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evidence.db");
        drop(EvidenceStore::open_at(&path).unwrap());
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute(
                "UPDATE meta SET value = '2' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        }
        assert!(EvidenceStore::open_at(&path).is_err());
        assert!(path.exists());
        let corrupt = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .count();
        assert_eq!(corrupt, 0);
    }

    #[test]
    fn corrupt_file_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evidence.db");
        let count = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("evidence.db.corrupt-")
                })
                .count()
        };
        for _ in 0..2 {
            std::fs::write(&path, vec![0xFFu8; 4096]).unwrap();
            let s = EvidenceStore::open_at(&path).unwrap();
            assert!(s.query_timeline(&query_all()).unwrap().facts.is_empty());
            drop(s);
            assert_eq!(count(), 1);
        }
    }
}
