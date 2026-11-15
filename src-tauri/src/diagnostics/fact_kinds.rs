//! Registry of known fact kinds and their typed value fields.
//! Kind ids are stable; renaming one is a breaking change needing a schema migration.

use serde_json::Value;

use super::fact::SubjectKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    U64,
    I64,
    Str,
    Bool,
    Enum(&'static [&'static str]),
    ListOf(&'static [&'static str]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    pub name: &'static str,
    pub ty: FieldType,
    pub optional: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FactKindSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub subject: SubjectKind,
    /// Snapshot kinds are state samples: observed_at is collection time.
    pub snapshot: bool,
    pub fields: &'static [FieldSpec],
}

const fn req(name: &'static str, ty: FieldType) -> FieldSpec {
    FieldSpec {
        name,
        ty,
        optional: false,
    }
}

const fn opt(name: &'static str, ty: FieldType) -> FieldSpec {
    FieldSpec {
        name,
        ty,
        optional: true,
    }
}

use FieldType::{Bool, Str, U64};

static KINDS: &[FactKindSpec] = &[
    FactKindSpec {
        id: "power.unexpected_shutdown",
        title: "Unexpected shutdown observed",
        subject: SubjectKind::System,
        snapshot: false,
        fields: &[
            req(
                "source",
                FieldType::Enum(&["kernel_power_41", "eventlog_6008"]),
            ),
            opt("bugcheck_code", U64),
        ],
    },
    FactKindSpec {
        id: "crash.bugcheck",
        title: "Bugcheck recorded",
        subject: SubjectKind::System,
        snapshot: false,
        fields: &[
            req("code", U64),
            req("p1", U64),
            req("p2", U64),
            req("p3", U64),
            req("p4", U64),
        ],
    },
    FactKindSpec {
        id: "hardware.whea_error",
        title: "WHEA hardware error recorded",
        subject: SubjectKind::System,
        snapshot: false,
        fields: &[req("event_id", U64), req("error_source", Str)],
    },
    FactKindSpec {
        id: "storage.disk_error",
        title: "Disk error recorded",
        subject: SubjectKind::Disk,
        snapshot: false,
        fields: &[req("event_id", U64)],
    },
    FactKindSpec {
        id: "storage.ntfs_corruption",
        title: "NTFS corruption event recorded",
        subject: SubjectKind::Volume,
        snapshot: false,
        fields: &[req("event_id", U64)],
    },
    FactKindSpec {
        id: "service.failure",
        title: "Service failure recorded",
        subject: SubjectKind::Service,
        snapshot: false,
        fields: &[
            req("event_id", U64),
            req(
                "failure",
                FieldType::Enum(&["start_failed", "timeout", "crashed", "hung"]),
            ),
        ],
    },
    FactKindSpec {
        id: "update.install_failed",
        title: "Update install failure recorded",
        subject: SubjectKind::Update,
        snapshot: false,
        fields: &[req("error_code", U64)],
    },
    FactKindSpec {
        id: "update.install_succeeded",
        title: "Update install success recorded",
        subject: SubjectKind::Update,
        snapshot: false,
        fields: &[],
    },
    FactKindSpec {
        id: "update.download_failed",
        title: "Update download failure recorded",
        subject: SubjectKind::Update,
        snapshot: false,
        fields: &[req("error_code", U64)],
    },
    FactKindSpec {
        id: "boot.performance",
        title: "Boot performance recorded",
        subject: SubjectKind::System,
        snapshot: false,
        fields: &[
            req("boot_ms", U64),
            req("main_path_ms", U64),
            req("post_boot_ms", U64),
        ],
    },
    FactKindSpec {
        id: "boot.degradation",
        title: "Boot degradation recorded",
        subject: SubjectKind::Component,
        snapshot: false,
        fields: &[
            req("event_id", U64),
            req("component", Str),
            req("degradation_ms", U64),
        ],
    },
    FactKindSpec {
        id: "minidump.present",
        title: "Crash dump present",
        subject: SubjectKind::Component,
        snapshot: false,
        fields: &[
            req("size_bytes", U64),
            req("kind", FieldType::Enum(&["mini", "full"])),
        ],
    },
    FactKindSpec {
        id: "servicing.error_signature",
        title: "Servicing error signature recorded",
        subject: SubjectKind::System,
        snapshot: false,
        fields: &[
            req("log", FieldType::Enum(&["cbs", "dism"])),
            req("hresult", U64),
        ],
    },
    FactKindSpec {
        id: "system.pending_reboot",
        title: "Pending reboot state observed",
        subject: SubjectKind::System,
        snapshot: true,
        fields: &[req(
            "reasons",
            FieldType::ListOf(&["cbs", "windows_update", "file_rename"]),
        )],
    },
    FactKindSpec {
        id: "system.wu_service",
        title: "Windows Update service state observed",
        subject: SubjectKind::Service,
        snapshot: true,
        fields: &[req("state", Str), req("start_type", Str)],
    },
    FactKindSpec {
        id: "volume.free_space",
        title: "Volume free space observed",
        subject: SubjectKind::Volume,
        snapshot: true,
        fields: &[req("free_bytes", U64), req("total_bytes", U64)],
    },
    FactKindSpec {
        id: "device.problem",
        title: "Device problem code observed",
        subject: SubjectKind::Device,
        snapshot: true,
        fields: &[
            req("problem_code", U64),
            req("setup_class", Str),
            req("friendly_name", Str),
        ],
    },
    FactKindSpec {
        id: "network.adapter_state",
        title: "Network adapter state observed",
        subject: SubjectKind::Adapter,
        snapshot: true,
        fields: &[
            req("oper_up", Bool),
            req("has_gateway", Bool),
            req("dhcp", Bool),
            req("dns_public", U64),
            req("dns_private", U64),
        ],
    },
];

pub fn all_kinds() -> &'static [FactKindSpec] {
    KINDS
}

pub fn find_kind(id: &str) -> Option<&'static FactKindSpec> {
    KINDS.iter().find(|k| k.id == id)
}

fn type_matches(ty: &FieldType, v: &Value) -> bool {
    match ty {
        FieldType::U64 => v.is_u64(),
        FieldType::I64 => v.is_i64(),
        FieldType::Str => v.is_string(),
        FieldType::Bool => v.is_boolean(),
        FieldType::Enum(allowed) => v.as_str().is_some_and(|s| allowed.contains(&s)),
        FieldType::ListOf(allowed) => v.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|i| i.as_str().is_some_and(|s| allowed.contains(&s)))
        }),
    }
}

/// Validates a fact value against its kind: must be an object, required fields present
/// with matching types, unknown fields rejected.
pub fn validate_value(spec: &FactKindSpec, value: &Value) -> std::result::Result<(), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("{}: value must be an object", spec.id))?;
    for key in obj.keys() {
        if !spec.fields.iter().any(|f| f.name == key) {
            return Err(format!("{}: unknown field '{key}'", spec.id));
        }
    }
    for field in spec.fields {
        match obj.get(field.name) {
            None if field.optional => {}
            None => return Err(format!("{}: missing field '{}'", spec.id, field.name)),
            Some(v) if type_matches(&field.ty, v) => {}
            Some(_) => return Err(format!("{}: wrong type for '{}'", spec.id, field.name)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kind(id: &str) -> &'static FactKindSpec {
        find_kind(id).expect("kind exists")
    }

    #[test]
    fn registry_ids_are_unique_and_ascii() {
        let kinds = all_kinds();
        assert_eq!(kinds.len(), 18);
        let mut seen = std::collections::HashSet::new();
        for k in kinds {
            assert!(k.id.is_ascii());
            assert!(seen.insert(k.id), "duplicate {}", k.id);
        }
    }

    #[test]
    fn validate_accepts_well_formed_bugcheck() {
        let v = json!({"code":209,"p1":0,"p2":2,"p3":0,"p4":0});
        assert!(validate_value(kind("crash.bugcheck"), &v).is_ok());
    }

    #[test]
    fn validate_rejects_missing_wrong_type_and_unknown_field() {
        let k = kind("crash.bugcheck");
        assert!(validate_value(k, &json!({"p1":0,"p2":2,"p3":0,"p4":0})).is_err());
        assert!(validate_value(k, &json!({"code":"x","p1":0,"p2":2,"p3":0,"p4":0})).is_err());
        assert!(
            validate_value(k, &json!({"code":1,"p1":0,"p2":2,"p3":0,"p4":0,"msg":"hi"})).is_err()
        );
        assert!(validate_value(k, &json!([1])).is_err());
    }

    #[test]
    fn validate_enum_and_list() {
        let k = kind("system.pending_reboot");
        assert!(validate_value(k, &json!({"reasons":["cbs","windows_update"]})).is_ok());
        assert!(validate_value(k, &json!({"reasons":["other"]})).is_err());
        assert!(validate_value(k, &json!({"reasons":"cbs"})).is_err());
    }

    #[test]
    fn optional_field_may_be_absent() {
        let k = kind("power.unexpected_shutdown");
        assert!(validate_value(k, &json!({"source":"eventlog_6008"})).is_ok());
        assert!(validate_value(k, &json!({"source":"kernel_power_41","bugcheck_code":1})).is_ok());
        assert!(validate_value(k, &json!({"source":"nope"})).is_err());
    }

    #[test]
    fn snapshot_flags_and_empty_fields() {
        assert!(kind("system.wu_service").snapshot);
        assert!(!kind("crash.bugcheck").snapshot);
        assert!(validate_value(kind("update.install_succeeded"), &json!({})).is_ok());
    }
}
