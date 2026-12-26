//! Offline format and replay only; neither a writer nor an authorization gate.
//! V1 decoding here rejects unknown fields and blank lines; the ordinary
//! ApprovalStore reader ignores unknown fields and skips blank lines. This
//! component does not implement a ledger-wide version fence.
// Remove when the versioned history is integrated into the approval store.
#![allow(dead_code)]

use crate::approval_contract::{
    replay_snapshot, ApprovalRecord, ApprovalRequest, ApprovalScope, ApprovalStatus,
};
use crate::recovery_input::{decode_strict, UniqueJson};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const SNAPSHOT_SCHEMA: &str = "steerbox-approval-snapshot:2";
const ANCHOR_SCHEMA: &str = "linux-boottime-anchor:1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClockAnchor {
    schema: String,
    boot_id: String,
    namespace_device: u64,
    namespace_inode: u64,
    created_boottime_ns: u64,
    expires_boottime_ns: u64,
}

impl ClockAnchor {
    fn valid(&self) -> bool {
        let bytes = self.boot_id.as_bytes();
        self.schema == ANCHOR_SCHEMA
            && bytes.len() == 36
            && bytes.iter().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    *b == b'-'
                } else {
                    b.is_ascii_digit() || (b'a'..=b'f').contains(b)
                }
            })
            && bytes.iter().any(|&b| b != b'0' && b != b'-')
            && self.namespace_inode != 0
            && self.created_boottime_ns < self.expires_boottime_ns
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    V1,
    V2(ClockAnchor),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryRecord {
    pub(crate) record: ApprovalRecord,
    pub(crate) source: Source,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2Envelope {
    schema: String,
    record: V2Record,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2Record {
    request: V2Request,
    status: ApprovalStatus,
    scope: Option<ApprovalScope>,
    resolved_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, Deserialize)]
struct V2Request {
    #[serde(flatten)]
    request: ApprovalRequest,
    clock_anchor: ClockAnchor,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InvalidHistory {
    pub(crate) line: usize,
}

// Require all v2 fields, including explicit nulls; compare object keys only,
// so equivalent timestamp representations do not need byte-identical encoding.
fn exact_keys(raw: &serde_json::Value, encoded: &serde_json::Value) -> bool {
    match (raw, encoded) {
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|w| exact_keys(v, w)))
        }
        (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(v, w)| exact_keys(v, w))
        }
        (serde_json::Value::Object(_) | serde_json::Value::Array(_), _) => false,
        (_, serde_json::Value::Object(_) | serde_json::Value::Array(_)) => false,
        _ => true,
    }
}

fn decode(line: &[u8]) -> Option<HistoryRecord> {
    let raw: UniqueJson = serde_json::from_slice(line).ok()?;
    if raw.0.get("schema").is_some() {
        let v2: V2Envelope = serde_json::from_value(raw.0.clone()).ok()?;
        let request = &v2.record.request.request;
        let anchor = &v2.record.request.clock_anchor;
        let ttl_ns = request
            .expires_at
            .signed_duration_since(request.created_at)
            .num_nanoseconds()
            .and_then(|value| u64::try_from(value).ok());
        if v2.schema != SNAPSHOT_SCHEMA
            || !anchor.valid()
            || v2
                .record
                .resolved_at
                .is_some_and(|at| at < request.created_at || at >= request.expires_at)
            || ttl_ns
                != anchor
                    .expires_boottime_ns
                    .checked_sub(anchor.created_boottime_ns)
            || !exact_keys(&raw.0, &serde_json::to_value(&v2).ok()?)
        {
            return None;
        }
        Some(HistoryRecord {
            record: ApprovalRecord {
                request: v2.record.request.request,
                status: v2.record.status,
                scope: v2.record.scope,
                resolved_at: v2.record.resolved_at,
            },
            source: Source::V2(v2.record.request.clock_anchor),
        })
    } else {
        Some(HistoryRecord {
            record: decode_strict(line).ok()?,
            source: Source::V1,
        })
    }
}

/// Fold already separated complete JSON lines, without reading or writing a file.
/// The caller must independently enforce file bounds, sealing and locking.
pub(crate) fn replay<'a>(
    lines: impl IntoIterator<Item = &'a [u8]>,
) -> Result<BTreeMap<String, HistoryRecord>, InvalidHistory> {
    let mut records: BTreeMap<String, HistoryRecord> = BTreeMap::new();
    for (index, line) in lines.into_iter().enumerate() {
        let number = index + 1;
        let row = decode(line).ok_or(InvalidHistory { line: number })?;
        let id = row.record.request.request_id.clone();
        let mut previous = BTreeMap::new();
        if let Some(existing) = records.get(&id) {
            if existing.source != row.source {
                return Err(InvalidHistory { line: number });
            }
            previous.insert(id.clone(), existing.record.clone());
        }
        replay_snapshot(&mut previous, row.record.clone(), number)
            .map_err(|_| InvalidHistory { line: number })?;
        records.insert(id, row);
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn v1() -> Value {
        json!({"request": {"request_id":"synthetic", "project_id":"p", "session_id":"s",
            "task_run_id":"t", "tool_id":"tool", "capability":"read", "data_class":"metadata_only",
            "summary":"synthetic", "created_at":"2026-01-01T00:00:00Z", "expires_at":"2026-01-01T00:15:00Z"},
            "status":"pending", "scope":null, "resolved_at":null})
    }

    fn v2() -> Value {
        let mut record = v1();
        record["request"]["clock_anchor"] = json!({"schema": ANCHOR_SCHEMA,
            "boot_id":"12345678-1234-1234-1234-123456789abc", "namespace_device":4,
            "namespace_inode":8, "created_boottime_ns":100, "expires_boottime_ns":900000000100u64});
        json!({"schema": SNAPSHOT_SCHEMA, "record":record})
    }

    fn approved(mut row: Value, version2: bool) -> Value {
        let record = if version2 {
            &mut row["record"]
        } else {
            &mut row
        };
        record["status"] = json!("approved");
        record["scope"] = json!("once");
        record["resolved_at"] = json!("2026-01-01T00:01:00Z");
        row
    }

    fn run(rows: &[Value]) -> Result<BTreeMap<String, HistoryRecord>, InvalidHistory> {
        let lines: Vec<Vec<u8>> = rows
            .iter()
            .map(|v| serde_json::to_vec(v).unwrap())
            .collect();
        replay(lines.iter().map(Vec::as_slice))
    }

    #[test]
    fn v1_and_v2_replay_preserve_source_and_terminal_state() {
        let old = run(&[v1(), approved(v1(), false)]).unwrap();
        assert_eq!(old["synthetic"].source, Source::V1);
        let pending = v2();
        let grant = approved(pending.clone(), true);
        let mut consumed = grant.clone();
        consumed["record"]["status"] = json!("consumed");
        let rows = run(&[pending, grant, consumed.clone(), consumed]).unwrap();
        assert_eq!(rows["synthetic"].record.status, ApprovalStatus::Consumed);
        assert!(matches!(rows["synthetic"].source, Source::V2(_)));
    }

    #[test]
    fn current_approval_record_parser_rejects_v2_envelope() {
        let bytes = serde_json::to_vec(&v2()).unwrap();
        assert!(serde_json::from_slice::<ApprovalRecord>(&bytes).is_err());
        assert!(decode(&bytes).is_some());
    }

    #[test]
    fn v2_decision_time_is_in_request_window_without_changing_v1() {
        for (timestamp, allowed) in [
            ("2025-12-31T23:59:59.999999999Z", false),
            ("2026-01-01T00:00:00Z", true),
            ("2026-01-01T00:14:59.999999999Z", true),
            ("2026-01-01T00:15:00Z", false),
            ("2026-01-01T00:15:01Z", false),
        ] {
            for status in ["approved", "rejected"] {
                let mut decision = approved(v2(), true);
                decision["record"]["status"] = json!(status);
                if status == "rejected" {
                    decision["record"]["scope"] = Value::Null;
                }
                decision["record"]["resolved_at"] = json!(timestamp);
                assert_eq!(
                    run(&[v2(), decision]).is_ok(),
                    allowed,
                    "{status} {timestamp}"
                );
            }
        }
        // Legacy replay validates shape and transitions but does not impose
        // the new decision-time window on historic v1 records.
        let mut legacy = approved(v1(), false);
        legacy["resolved_at"] = json!("2026-01-01T00:15:00Z");
        assert!(run(&[v1(), legacy]).is_ok());
    }

    #[test]
    fn rejects_cross_version_changed_anchor_and_illegal_transitions() {
        assert_eq!(
            run(&[v1(), approved(v2(), true)]),
            Err(InvalidHistory { line: 2 })
        );
        assert_eq!(
            run(&[v2(), approved(v1(), false)]),
            Err(InvalidHistory { line: 2 })
        );
        let mut changed = approved(v2(), true);
        changed["record"]["request"]["clock_anchor"]["expires_boottime_ns"] = json!(42);
        assert_eq!(run(&[v2(), changed]), Err(InvalidHistory { line: 2 }));
        let mut changed = approved(v2(), true);
        changed["record"]["request"]["clock_anchor"]["namespace_inode"] = json!(9);
        assert_eq!(run(&[v2(), changed]), Err(InvalidHistory { line: 2 }));
        let mut consumed = v2();
        consumed["record"]["status"] = json!("consumed");
        consumed["record"]["scope"] = json!("once");
        consumed["record"]["resolved_at"] = json!("2026-01-01T00:01:00Z");
        assert_eq!(run(&[v2(), consumed]), Err(InvalidHistory { line: 2 }));
        let mut altered = approved(v2(), true);
        altered["record"]["request"]["summary"] = json!("different");
        assert_eq!(run(&[v2(), altered]), Err(InvalidHistory { line: 2 }));
    }

    #[test]
    fn rejects_unknown_duplicate_missing_and_invalid_anchor() {
        let mut row = v2();
        row["schema"] = json!("unknown");
        assert!(run(&[row]).is_err());
        let mut row = v2();
        row["record"]["request"]["extra"] = json!(1);
        assert!(run(&[row]).is_err());
        let mut row = v2();
        row["record"].as_object_mut().unwrap().remove("scope");
        assert!(run(&[row]).is_err());
        for (key, value) in [
            ("boot_id", json!("00000000-0000-0000-0000-000000000000")),
            ("namespace_inode", json!(0)),
            ("expires_boottime_ns", json!(100)),
            ("schema", json!("other")),
        ] {
            let mut row = v2();
            row["record"]["request"]["clock_anchor"][key] = value;
            assert!(run(&[row]).is_err());
        }
        let duplicate = br#"{"schema":"steerbox-approval-snapshot:2","schema":"steerbox-approval-snapshot:2","record":{}}"#;
        assert_eq!(
            replay([duplicate.as_slice()]),
            Err(InvalidHistory { line: 1 })
        );
        let duplicate_v1 = br#"{"request":{},"status":"pending","status":"pending"}"#;
        assert_eq!(
            replay([duplicate_v1.as_slice()]),
            Err(InvalidHistory { line: 1 })
        );
        let mut row = v1();
        row["extra"] = json!(1);
        assert!(run(&[row]).is_err());
        let mut row = v2();
        row["record"]["request"]["clock_anchor"]["expires_boottime_ns"] = json!(900000000101u64);
        assert!(run(&[row]).is_err());
    }
}
