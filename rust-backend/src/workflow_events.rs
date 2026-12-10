//! Lightweight workflow event journal.
//!
//! The dashboard can infer most stages from a Signal, but exact timestamps for
//! Daily plan/trigger and RSI50 arm/pullback/trigger are only known inside the
//! workers. This module appends those events to a small JSONL file so the
//! Signal Workflow panel can show exact station times when available.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowEvent {
    pub signal_id: String,
    pub stage: String,
    pub at: DateTime<Utc>,
    pub status: String,
    pub detail: String,
}

fn events_path() -> PathBuf {
    std::env::var("WORKFLOW_EVENTS_PATH")
        .unwrap_or_else(|_| "data/workflow_events.jsonl".to_string())
        .into()
}

/// Append one event. Failures are non-fatal: the workflow panel falls back to
/// inferred timestamps.
pub fn record(signal_id: &str, stage: &str, status: &str, detail: impl Into<String>) {
    record_at(signal_id, stage, Utc::now(), status, detail);
}

/// Append one event at a known timestamp (e.g. Daily plan generation or M15
/// trigger close).
pub fn record_at(
    signal_id: &str,
    stage: &str,
    at: DateTime<Utc>,
    status: &str,
    detail: impl Into<String>,
) {
    if signal_id.trim().is_empty() || stage.trim().is_empty() {
        return;
    }
    let event = WorkflowEvent {
        signal_id: signal_id.to_string(),
        stage: stage.to_string(),
        at,
        status: status.to_string(),
        detail: detail.into(),
    };
    append_event(&events_path(), &event);
}

fn append_event(path: &std::path::Path, event: &WorkflowEvent) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(line) = serde_json::to_string(event) {
            let _ = writeln!(file, "{line}");
        }
    }
}

pub fn load_for_signal(signal_id: &str, limit: usize) -> Vec<WorkflowEvent> {
    load_for_signal_at(&events_path(), signal_id, limit)
}

fn load_for_signal_at(path: &std::path::Path, signal_id: &str, limit: usize) -> Vec<WorkflowEvent> {
    let content = fs::read_to_string(path).unwrap_or_default();
    let mut events: Vec<WorkflowEvent> = content
        .lines()
        .filter_map(|line| serde_json::from_str::<WorkflowEvent>(line).ok())
        .filter(|event| event.signal_id == signal_id)
        .collect();
    events.sort_by_key(|event| event.at);
    let limit = limit.clamp(1, 200);
    if events.len() > limit {
        events.split_off(events.len() - limit)
    } else {
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn append_and_load_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "workflow_events_test_{}_{}.jsonl",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let at = Utc
            .with_ymd_and_hms(2026, 11, 27, 3, 15, 0)
            .single()
            .expect("time");
        append_event(
            &path,
            &WorkflowEvent {
                signal_id: "SIG-TEST".to_string(),
                stage: "SIGNAL".to_string(),
                at,
                status: "done".to_string(),
                detail: "entry 1".to_string(),
            },
        );
        append_event(
            &path,
            &WorkflowEvent {
                signal_id: "SIG-OTHER".to_string(),
                stage: "SIGNAL".to_string(),
                at,
                status: "done".to_string(),
                detail: "other".to_string(),
            },
        );
        let events = load_for_signal_at(&path, "SIG-TEST", 10);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "SIGNAL");
        assert_eq!(events[0].detail, "entry 1");
        let _ = fs::remove_file(path);
    }
}
