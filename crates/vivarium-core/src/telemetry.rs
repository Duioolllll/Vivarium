//! Telemetry schema v1 types (ARCHITECTURE §7).
//!
//! Pure data contract only: no collection and no I/O live here. The JSON
//! rendering of [`TelemetryRecord`] is described by
//! `docs/v0.2/api/telemetry.schema.json`; a test in this module serializes a
//! sample record and checks its shape against that file.
//!
//! Invariants (T-2, D52, D68):
//! - a reading that cannot be measured is [`MetricValue::Unavailable`], never 0;
//! - an estimated reading is marked `approximate`, never presented as exact;
//! - reserved and current memory are always different metric keys;
//! - every record carries its `path` (Host → Harness → Session → Worker) and a
//!   monotonically increasing `seq` shared with the v0.1 event stream.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::runtime_model::Placement;

/// Current telemetry schema version (`schema` field of every record).
pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;

fn is_false(value: &bool) -> bool {
    !*value
}

/// One measured value, or the reason it could not be measured.
///
/// Serializes as `{"value": …}`, `{"value": …, "approximate": true}`, or
/// `{"unavailable": "<reason>"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetricValue<T> {
    /// A measured (or approximated) value.
    Value {
        /// The measured value.
        value: T,
        /// True when the value is estimated rather than measured exactly.
        #[serde(default, skip_serializing_if = "is_false")]
        approximate: bool,
        /// Optional provenance: the cgroup/path that bound this reading.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bound_by: Option<String>,
    },
    /// The reading could not be obtained on this host right now.
    Unavailable {
        /// Why the reading is unavailable (permission, missing file, …).
        unavailable: String,
    },
}

impl<T> MetricValue<T> {
    /// An exact measured value.
    pub fn value(value: T) -> Self {
        Self::Value {
            value,
            approximate: false,
            bound_by: None,
        }
    }

    /// An estimated value, always marked approximate.
    pub fn approximate(value: T) -> Self {
        Self::Value {
            value,
            approximate: true,
            bound_by: None,
        }
    }

    /// Record which cgroup/path bound this reading (no-op when unavailable).
    pub fn with_bound_by(mut self, bound_by: impl Into<String>) -> Self {
        if let Self::Value { bound_by: slot, .. } = &mut self {
            *slot = Some(bound_by.into());
        }
        self
    }

    /// A reading that could not be measured, with the reason.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            unavailable: reason.into(),
        }
    }

    /// True when no measurement exists (never substitute 0 for this).
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }

    /// True when this is an estimated rather than exact value.
    pub fn is_approximate(&self) -> bool {
        matches!(
            self,
            Self::Value {
                approximate: true,
                ..
            }
        )
    }

    /// The measured value, if one exists.
    pub fn as_value(&self) -> Option<&T> {
        match self {
            Self::Value { value, .. } => Some(value),
            Self::Unavailable { .. } => None,
        }
    }
}

/// Numeric payload of a telemetry metric. Integers stay integers in JSON;
/// ratios and percentages use [`MetricNumber::Float`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetricNumber {
    /// Non-negative integer reading (bytes, counts, microseconds).
    Unsigned(u64),
    /// Signed integer reading.
    Signed(i64),
    /// Fractional reading (percentages, ratios).
    Float(f64),
}

impl From<u64> for MetricNumber {
    fn from(value: u64) -> Self {
        Self::Unsigned(value)
    }
}

impl From<i64> for MetricNumber {
    fn from(value: i64) -> Self {
        Self::Signed(value)
    }
}

impl From<f64> for MetricNumber {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

/// Metric set of one telemetry record, keyed by metric name
/// (e.g. `memory_current_bytes`, `memory_reserved_bytes`, `cpu_percent`).
pub type TelemetryMetrics = BTreeMap<String, MetricValue<MetricNumber>>;

/// Which level of the Host → Harness → Session → Worker hierarchy a record
/// describes (Build and Docker hang below Worker).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryScope {
    /// Whole host.
    Host,
    /// One harness instance.
    Harness,
    /// One harness session/thread.
    Session,
    /// One worker.
    Worker,
    /// A build child of a worker.
    Build,
    /// A Docker container.
    Docker,
}

/// Position of a record in the telemetry hierarchy (D68). `session` is
/// `null` when the session id is unknown (then the session aggregate is
/// unavailable); `worker` is `null` above worker scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryPath {
    /// Host identifier (first 16 chars of sha256 of the machine id).
    pub host: String,
    /// Harness instance, e.g. `<name>:<instance>`; `vivarium-cli` when the
    /// worker was started without a harness.
    pub harness: String,
    /// Harness session/thread id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Vivarium worker id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

/// One telemetry snapshot record (schema v1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryRecord {
    /// Schema version; always [`TELEMETRY_SCHEMA_VERSION`] for this type.
    pub schema: u32,
    /// Monotonically increasing sequence number (shared with `events.follow`).
    pub seq: u64,
    /// Sample time, RFC 3339 UTC (e.g. `2026-12-10T01:02:03.456Z`).
    pub ts: String,
    /// Hierarchy position of this record.
    pub path: TelemetryPath,
    /// Hierarchy level this record describes.
    pub scope: TelemetryScope,
    /// Placement of the worker, when the record is about a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
    /// Metrics by name; reserved and current usage are distinct keys.
    pub metrics: TelemetryMetrics,
}

impl TelemetryRecord {
    /// Build a record at the current schema version.
    pub fn new(
        seq: u64,
        ts: impl Into<String>,
        path: TelemetryPath,
        scope: TelemetryScope,
        placement: Option<Placement>,
        metrics: TelemetryMetrics,
    ) -> Self {
        Self {
            schema: TELEMETRY_SCHEMA_VERSION,
            seq,
            ts: ts.into(),
            path,
            scope,
            placement,
            metrics,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn sample_record() -> TelemetryRecord {
        let mut metrics = TelemetryMetrics::new();
        metrics.insert(
            "memory_current_bytes".into(),
            MetricValue::value(734_003_200_u64.into()),
        );
        metrics.insert(
            "memory_reserved_bytes".into(),
            MetricValue::value(1_073_741_824_u64.into()),
        );
        metrics.insert(
            "memory_limit_effective_bytes".into(),
            MetricValue::value(2_147_483_648_u64.into()).with_bound_by("app-example-agents.slice"),
        );
        metrics.insert(
            "cpu_percent".into(),
            MetricValue::unavailable("no cgroup cpu.stat"),
        );
        metrics.insert(
            "memory_current_approximate_bytes".into(),
            MetricValue::approximate(12_345_u64.into()),
        );
        TelemetryRecord::new(
            81_234,
            "2026-12-10T01:02:03.456Z",
            TelemetryPath {
                host: "0123456789abcdef".into(),
                harness: "example-harness:instance-1".into(),
                session: Some("thread-1".into()),
                worker: Some("a3f2".into()),
            },
            TelemetryScope::Worker,
            Some(Placement::Nested),
            metrics,
        )
    }

    #[test]
    fn serializes_like_the_architecture_example() {
        let value = serde_json::to_value(sample_record()).unwrap();
        assert_eq!(value["schema"], json!(1));
        assert_eq!(value["seq"], json!(81_234));
        assert_eq!(value["ts"], json!("2026-12-10T01:02:03.456Z"));
        assert_eq!(value["scope"], json!("worker"));
        assert_eq!(value["placement"], json!("nested"));
        assert_eq!(value["path"]["host"], json!("0123456789abcdef"));
        assert_eq!(
            value["path"]["harness"],
            json!("example-harness:instance-1")
        );
        assert_eq!(value["path"]["session"], json!("thread-1"));
        assert_eq!(value["path"]["worker"], json!("a3f2"));
        // Exact measurement: no approximate/bound_by keys.
        let current = &value["metrics"]["memory_current_bytes"];
        assert_eq!(current, &json!({"value": 734_003_200}));
        // Bound provenance is carried when present.
        let bound = &value["metrics"]["memory_limit_effective_bytes"];
        assert_eq!(
            bound,
            &json!({"value": 2_147_483_648_u64, "bound_by": "app-example-agents.slice"})
        );
        // Unavailable is a reason, never a zero.
        let cpu = &value["metrics"]["cpu_percent"];
        assert_eq!(cpu, &json!({"unavailable": "no cgroup cpu.stat"}));
        assert!(cpu.get("value").is_none());
        // Approximate is explicit.
        let approx = &value["metrics"]["memory_current_approximate_bytes"];
        assert_eq!(approx, &json!({"value": 12_345, "approximate": true}));
    }

    #[test]
    fn round_trips_through_json() {
        let record = sample_record();
        let text = serde_json::to_string(&record).unwrap();
        let back: TelemetryRecord = serde_json::from_str(&text).unwrap();
        assert_eq!(back, record);
    }

    #[test]
    fn path_omits_unknown_session_and_worker() {
        let mut record = sample_record();
        record.path.session = None;
        record.path.worker = None;
        record.placement = None;
        let value = serde_json::to_value(&record).unwrap();
        assert!(value["path"].get("session").is_none());
        assert!(value["path"].get("worker").is_none());
        assert!(value.get("placement").is_none());
    }

    /// Hand-rolled subset validator: reads the published JSON Schema and
    /// checks the serialized sample against the constraints it declares
    /// (required fields, scope/placement enums, metric one-of shape).
    /// Keeps the Rust types and docs/v0.2/api/telemetry.schema.json in sync
    /// without adding a schema-validator dependency to the workspace.
    #[test]
    fn sample_validates_against_published_schema_shape() {
        let schema_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/v0.2/api/telemetry.schema.json");
        let schema_text = std::fs::read_to_string(&schema_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", schema_path.display()));
        let schema: Value = serde_json::from_str(&schema_text).unwrap();
        let record = sample_record();
        let value = serde_json::to_value(&record).unwrap();

        let object = value.as_object().expect("record is an object");
        for field in schema["required"].as_array().expect("required list") {
            let field = field.as_str().unwrap();
            assert!(object.contains_key(field), "missing required {field}");
        }
        assert_eq!(value["schema"], schema["properties"]["schema"]["const"]);

        let scopes: Vec<&str> = schema["properties"]["scope"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(scopes.contains(&value["scope"].as_str().unwrap()));

        let placements: Vec<&str> = schema["properties"]["placement"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(placements.contains(&value["placement"].as_str().unwrap()));

        let metric_schema = &schema["$defs"]["metric"];
        assert!(metric_schema["oneOf"].is_array(), "metric oneOf declared");
        for (name, metric) in value["metrics"].as_object().unwrap() {
            let metric = metric.as_object().unwrap();
            let has_value = metric.contains_key("value");
            let has_unavailable = metric.contains_key("unavailable");
            assert!(
                has_value ^ has_unavailable,
                "metric {name} must carry exactly one of value/unavailable: {metric:?}"
            );
            if has_value {
                assert!(metric["value"].is_number(), "metric {name} value numeric");
            } else {
                assert!(
                    metric["unavailable"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty()),
                    "metric {name} unavailable reason non-empty"
                );
            }
        }

        for field in schema["$defs"]["path"]["required"]
            .as_array()
            .expect("path required")
        {
            assert!(
                value["path"]
                    .as_object()
                    .unwrap()
                    .contains_key(field.as_str().unwrap()),
                "path missing {field}"
            );
        }
    }
}
