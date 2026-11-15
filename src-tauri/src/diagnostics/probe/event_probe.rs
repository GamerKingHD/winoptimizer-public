//! Generic event-log probe: runs an XPath per channel and maps events to facts.

use super::eventlog::{query, EventBatchResult, RawEvent};
use super::{Probe, ProbeContext, ProbeCost, ProbeError, ProbeOutput};
use crate::core::bounded_process::RunControl;
use crate::diagnostics::fact::{FactDraft, SourceRef};

pub struct ChannelSpec {
    pub channel: &'static str,
    pub xpath: &'static str,
}

pub struct EventLogProbe {
    pub id: &'static str,
    pub version: u32,
    pub title: &'static str,
    pub admin: bool,
    pub emits: &'static [&'static str],
    pub channels: &'static [ChannelSpec],
    pub map: fn(channel: &str, &RawEvent) -> Option<FactDraft>,
}

/// The `SourceRef::Event` for an event read from `channel`.
pub fn event_source(channel: &str, ev: &RawEvent) -> SourceRef {
    SourceRef::Event {
        channel: channel.to_string(),
        provider: ev.provider.clone(),
        event_id: ev.event_id,
        record_id: ev.record_id,
    }
}

impl Probe for EventLogProbe {
    fn id(&self) -> &'static str {
        self.id
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn title(&self) -> &'static str {
        self.title
    }

    fn cost(&self) -> ProbeCost {
        ProbeCost::Moderate
    }

    fn requires_admin(&self) -> bool {
        self.admin
    }

    fn emits(&self) -> &'static [&'static str] {
        self.emits
    }

    fn collect(
        &self,
        ctx: &ProbeContext,
        control: &RunControl,
    ) -> std::result::Result<ProbeOutput, ProbeError> {
        let mut out = ProbeOutput::default();
        let lookback_from = ctx.now - ctx.lookback_ms;
        for spec in self.channels {
            let batch = query(
                spec.channel,
                spec.xpath,
                ctx.cursors.get(spec.channel).map(String::as_str),
                lookback_from,
                ctx,
                control,
            )?;
            merge_batch(&mut out, spec.channel, batch, self.map);
        }
        Ok(out)
    }
}

/// Folds one channel's batch into the probe output.
fn merge_batch(
    out: &mut ProbeOutput,
    channel: &str,
    batch: EventBatchResult,
    map: fn(&str, &RawEvent) -> Option<FactDraft>,
) {
    out.facts
        .extend(batch.events.iter().filter_map(|ev| map(channel, ev)));
    out.warnings.extend(batch.warnings);
    match batch.bookmark {
        Some(bookmark) => {
            out.cursors.insert(channel.to_string(), bookmark);
        }
        // A dead bookmark with nothing to replace it is deleted, so the next
        // run reads by lookback without repeating the invalid-bookmark warning.
        None if batch.bookmark_invalid => out.cleared_cursors.push(channel.to_string()),
        // No bookmark means nothing to advance; the stored cursor stays.
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::evidence::EvidenceConfidence;
    use crate::diagnostics::fact::Subject;

    fn ev(record_id: u64) -> RawEvent {
        RawEvent {
            provider: "P".into(),
            event_id: 1,
            record_id,
            time_created_ms: 1,
            level: None,
            data: Vec::new(),
        }
    }

    fn map_all(channel: &str, e: &RawEvent) -> Option<FactDraft> {
        Some(FactDraft {
            kind: "power.unexpected_shutdown".into(),
            subject: Subject::system(),
            observed_at: e.time_created_ms,
            value: serde_json::json!({ "source": "kernel_power_41" }),
            confidence: EvidenceConfidence::High,
            source_ref: event_source(channel, e),
        })
    }

    #[test]
    fn invalid_bookmark_without_new_events_clears_cursor() {
        let mut out = ProbeOutput::default();
        let batch = EventBatchResult {
            events: Vec::new(),
            bookmark: None,
            warnings: vec!["bookmark invalid, using lookback".into()],
            bookmark_invalid: true,
        };
        merge_batch(&mut out, "System", batch, map_all);
        assert_eq!(out.cleared_cursors, vec!["System".to_string()]);
        assert!(out.cursors.is_empty());
        assert_eq!(out.warnings, vec!["bookmark invalid, using lookback"]);
    }

    #[test]
    fn invalid_bookmark_with_new_events_replaces_cursor() {
        let mut out = ProbeOutput::default();
        let batch = EventBatchResult {
            events: vec![ev(7)],
            bookmark: Some("<new>".into()),
            warnings: vec!["bookmark invalid, using lookback".into()],
            bookmark_invalid: true,
        };
        merge_batch(&mut out, "System", batch, map_all);
        assert!(out.cleared_cursors.is_empty());
        assert_eq!(out.cursors.get("System").map(String::as_str), Some("<new>"));
        assert_eq!(out.facts.len(), 1);
    }

    #[test]
    fn valid_cursor_without_new_events_is_kept() {
        let mut out = ProbeOutput::default();
        merge_batch(&mut out, "System", EventBatchResult::default(), map_all);
        assert!(out.cleared_cursors.is_empty());
        assert!(out.cursors.is_empty());
    }
}
