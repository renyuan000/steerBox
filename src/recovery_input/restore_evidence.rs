//! Pure classification of P8 v1 projections; this never authorizes recovery.
use serde::{Deserialize, Deserializer, Serialize};

const MAX_BYTES: usize = 65_536;
const KINDS: [&str; 7] = [
    "policy",
    "planned",
    "requested",
    "started",
    "consumed_reference",
    "completed",
    "finished",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub project_id: String,
    pub goal_id: String,
    pub task_run_id: String,
    pub loop_run_id: String,
    pub step_id: String,
    pub snapshot_id: String,
    pub request_id: String,
    pub approval_id: String,
    pub capability_sha256: String,
}

impl Identity {
    fn valid(&self) -> bool {
        [
            &self.project_id,
            &self.goal_id,
            &self.task_run_id,
            &self.loop_run_id,
            &self.step_id,
            &self.snapshot_id,
            &self.request_id,
            &self.approval_id,
        ]
        .iter()
        .all(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        }) && self
            .capability_sha256
            .strip_prefix("sha256:")
            .is_some_and(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    id: String,
    kind: String,
    identity: Identity,
    #[serde(deserialize_with = "required_nullable")]
    previous_id: Option<String>,
}

fn required_nullable<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
    Empty,
    PreConsume,
    ConsumptionUnverified,
    CompletionUnverified,
    Invalid,
}

/// Classifies supplied bytes only. All outcomes require independent review.
/// A PreConsume prefix does not prove that the underlying approval was not
/// consumed, and even a sealed prefix does not prove the source was complete.
pub fn classify(expected: &Identity, bytes: &[u8]) -> Classification {
    if !expected.valid() || bytes.len() > MAX_BYTES {
        return Classification::Invalid;
    }
    if bytes.is_empty() {
        return Classification::Empty;
    }
    if !bytes.ends_with(b"\n") {
        return Classification::Invalid;
    }
    let mut previous: Option<String> = None;
    let mut count = 0;
    for line in bytes[..bytes.len() - 1].split(|b| *b == b'\n') {
        let Some(kind) = KINDS.get(count) else {
            return Classification::Invalid;
        };
        let Ok(record) = serde_json::from_slice::<Record>(line) else {
            return Classification::Invalid;
        };
        let id = format!("{}:p8-v1:{kind}", expected.request_id);
        if record.version != 1
            || record.identity != *expected
            || record.kind != *kind
            || record.id != id
            || record.previous_id != previous
        {
            return Classification::Invalid;
        }
        previous = Some(id);
        count += 1;
    }
    match count {
        1..=4 => Classification::PreConsume,
        5 => Classification::ConsumptionUnverified,
        6..=7 => Classification::CompletionUnverified,
        _ => Classification::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn identity() -> Identity {
        Identity {
            project_id: "project".into(),
            goal_id: "goal".into(),
            task_run_id: "task".into(),
            loop_run_id: "loop".into(),
            step_id: "step".into(),
            snapshot_id: "snapshot".into(),
            request_id: "request".into(),
            approval_id: "approval".into(),
            capability_sha256: format!("sha256:{}", "a".repeat(64)),
        }
    }

    fn records() -> Vec<Value> {
        let identity = identity();
        KINDS
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                json!({
                    "version": 1, "kind": kind, "identity": identity,
                    "id": format!("request:p8-v1:{kind}"),
                    "previous_id": i.checked_sub(1).map(|n| format!("request:p8-v1:{}", KINDS[n])),
                })
            })
            .collect()
    }

    fn encode(records: &[Value]) -> Vec<u8> {
        let mut result = Vec::new();
        for record in records {
            result.extend(serde_json::to_vec(record).unwrap());
            result.push(b'\n');
        }
        result
    }

    #[test]
    fn every_prefix_remains_unverified() {
        let rows = records();
        for (n, expected) in [
            Classification::Empty,
            Classification::PreConsume,
            Classification::PreConsume,
            Classification::PreConsume,
            Classification::PreConsume,
            Classification::ConsumptionUnverified,
            Classification::CompletionUnverified,
            Classification::CompletionUnverified,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                classify(&identity(), &encode(&rows[..n])),
                expected,
                "prefix {n}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_out_of_order_and_wrong_reference() {
        let rows = records();
        let duplicate = vec![rows[0].clone(), rows[0].clone()];
        assert_eq!(
            classify(&identity(), &encode(&duplicate)),
            Classification::Invalid
        );
        assert_eq!(
            classify(&identity(), &encode(&[rows[1].clone()])),
            Classification::Invalid
        );
        let mut wrong = rows[..2].to_vec();
        wrong[1]["previous_id"] = json!("other");
        assert_eq!(
            classify(&identity(), &encode(&wrong)),
            Classification::Invalid
        );
    }

    #[test]
    fn rejects_identity_schema_and_id_mismatches() {
        for field in [
            "project_id",
            "goal_id",
            "task_run_id",
            "loop_run_id",
            "step_id",
            "snapshot_id",
            "request_id",
            "approval_id",
            "capability_sha256",
        ] {
            let mut row = records()[0].clone();
            row["identity"][field] = json!("other");
            assert_eq!(
                classify(&identity(), &encode(&[row])),
                Classification::Invalid,
                "{field}"
            );
        }
        let mut row = records()[0].clone();
        row["id"] = json!("other");
        assert_eq!(
            classify(&identity(), &encode(&[row])),
            Classification::Invalid
        );
        let mut row = records()[0].clone();
        row.as_object_mut().unwrap().remove("previous_id");
        assert_eq!(
            classify(&identity(), &encode(&[row])),
            Classification::Invalid
        );
        let mut row = records()[0].clone();
        row["extra"] = json!(true);
        assert_eq!(
            classify(&identity(), &encode(&[row])),
            Classification::Invalid
        );
    }

    #[test]
    fn rejects_truncation_corruption_and_oversize_without_accepting_prefix() {
        let mut bytes = encode(&records());
        bytes.pop();
        assert_eq!(classify(&identity(), &bytes), Classification::Invalid);
        let mut bytes = encode(&records()[..1]);
        bytes.extend_from_slice(b"{\n");
        assert_eq!(classify(&identity(), &bytes), Classification::Invalid);
        assert_eq!(
            classify(&identity(), &vec![b' '; MAX_BYTES + 1]),
            Classification::Invalid
        );
        let duplicate = encode(&records()[..1]);
        let duplicate = String::from_utf8(duplicate).unwrap().replacen(
            "\"version\":1",
            "\"version\":1,\"version\":1",
            1,
        );
        assert_eq!(
            classify(&identity(), duplicate.as_bytes()),
            Classification::Invalid
        );
    }
}
