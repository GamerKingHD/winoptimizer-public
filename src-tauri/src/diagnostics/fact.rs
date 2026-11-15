//! Fact model: typed observations with a normalised subject and a source reference.
//! Facts never carry raw message text, IP addresses, host names or user paths.

use serde::{Deserialize, Serialize};

use crate::core::evidence::EvidenceConfidence;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fact {
    pub id: String,
    pub probe: String,
    pub kind: String,
    pub subject: Subject,
    pub observed_at: i64,
    pub recorded_at: i64,
    pub value: serde_json::Value,
    pub confidence: EvidenceConfidence,
    pub source_ref: SourceRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactDraft {
    pub kind: String,
    pub subject: Subject,
    pub observed_at: i64,
    pub value: serde_json::Value,
    pub confidence: EvidenceConfidence,
    pub source_ref: SourceRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subject {
    pub kind: SubjectKind,
    pub key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKind {
    System,
    Service,
    Device,
    Volume,
    Disk,
    Update,
    Adapter,
    Component,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SourceRef {
    Event {
        channel: String,
        provider: String,
        event_id: u32,
        record_id: u64,
    },
    /// `line_hash` is the blake3 of the line, never the line itself.
    LogLine {
        log: String,
        line_hash: String,
    },
    Registry {
        key_class: String,
    },
    Snapshot {
        source: String,
    },
}

impl Subject {
    pub fn service(name: &str) -> Subject {
        Subject {
            kind: SubjectKind::Service,
            key: name.trim().to_ascii_lowercase(),
        }
    }

    /// Normalises to the drive-letter form, e.g. `C:`.
    pub fn volume(letter: &str) -> Subject {
        let letter = letter.trim().trim_end_matches(['\\', '/']);
        let letter = letter.trim_end_matches(':').to_ascii_uppercase();
        Subject {
            kind: SubjectKind::Volume,
            key: format!("{letter}:"),
        }
    }

    pub fn update(kb: &str) -> Subject {
        Subject {
            kind: SubjectKind::Update,
            key: kb.trim().to_ascii_uppercase(),
        }
    }

    /// `<prefix>:<first 12 hex of blake3(raw_id)>`; the raw id is never stored.
    pub fn hashed(kind: SubjectKind, prefix: &str, raw_id: &str) -> Subject {
        let hex = blake3::hash(raw_id.as_bytes()).to_hex();
        Subject {
            kind,
            key: format!("{prefix}:{}", &hex.as_str()[..12]),
        }
    }

    pub fn system() -> Subject {
        Subject {
            kind: SubjectKind::System,
            key: "local".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_normalisers() {
        assert_eq!(Subject::service("WUAUServ").key, "wuauserv");
        assert_eq!(Subject::update("kb5034441").key, "KB5034441");
        let a = Subject::hashed(SubjectKind::Device, "net", "PCI\\VEN_1");
        let b = Subject::hashed(SubjectKind::Device, "net", "PCI\\VEN_1");
        assert_eq!(a, b);
        let hex = a.key.strip_prefix("net:").expect("prefix");
        assert_eq!(hex.len(), 12);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(Subject::volume("c:").key, "C:");
        assert_eq!(Subject::system().key, "local");
    }

    #[test]
    fn source_ref_serde_roundtrip() {
        let refs = vec![
            SourceRef::Event {
                channel: "System".into(),
                provider: "Microsoft-Windows-Kernel-Power".into(),
                event_id: 41,
                record_id: 99,
            },
            SourceRef::LogLine {
                log: "cbs".into(),
                line_hash: "abc".into(),
            },
            SourceRef::Registry {
                key_class: "pending_reboot.cbs".into(),
            },
            SourceRef::Snapshot {
                source: "iphlpapi".into(),
            },
        ];
        for r in refs {
            let json = serde_json::to_string(&r).unwrap();
            let back: SourceRef = serde_json::from_str(&json).unwrap();
            assert_eq!(r, back);
        }
        let json = serde_json::to_value(SourceRef::Event {
            channel: "System".into(),
            provider: "p".into(),
            event_id: 1,
            record_id: 2,
        })
        .unwrap();
        assert_eq!(json["type"], "event");
        assert_eq!(json["eventId"], 1);
    }
}
