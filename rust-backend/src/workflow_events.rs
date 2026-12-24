//! Lightweight workflow event journal.
//!
//! The dashboard can infer most stages from a Signal, but exact timestamps for
//! Daily plan/trigger and RSI50 arm/pullback/trigger are only known inside the
//! workers. This module appends those events to a small JSONL file so the
//! Signal Workflow panel can show exact station times when available.

use crate::models::Signal;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Compact `workflow_events.jsonl` once it crosses 4 MiB so 24/7 operation
/// inside a 512 MiB container never accumulates unbounded log files.
const MAX_WORKFLOW_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WORKFLOW_RETAINED_LINES: usize = 5_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowEvent {
    pub signal_id: String,
    pub stage: String,
    pub at: DateTime<Utc>,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveOpenEvent {
    pub stage: &'static str,
    pub status: String,
    pub detail: String,
}

/// Exact workflow event definitions recorded when a new live signal is opened.
pub fn live_open_events(
    signal: &Signal,
    strategy_label: &str,
    delivery_status: &str,
    delivery_detail: &str,
) -> Vec<LiveOpenEvent> {
    vec![
        LiveOpenEvent {
            stage: "SETUP",
            status: "done".to_string(),
            detail: format!(
                "{strategy_label} · {} · setup confirmed",
                signal.signal_type.as_str()
            ),
        },
        LiveOpenEvent {
            stage: "SIGNAL",
            status: "done".to_string(),
            detail: format!(
                "{strategy_label} · E {:.2} · SL {:.2} · TP1 {:.2} · TP2 {:.2}",
                signal.entry_price, signal.stop_loss, signal.take_profit_1, signal.take_profit_2
            ),
        },
        LiveOpenEvent {
            stage: "TELEGRAM",
            status: delivery_status.to_string(),
            detail: delivery_detail.to_string(),
        },
    ]
}

/// Persist the open workflow events for a newly inserted live signal.
pub fn record_live_open(
    signal: &Signal,
    strategy_label: &str,
    delivery_status: &str,
    delivery_detail: &str,
) {
    for event in live_open_events(signal, strategy_label, delivery_status, delivery_detail) {
        record_at(
            &signal.id,
            event.stage,
            signal.created_at,
            event.status.as_str(),
            event.detail,
        );
    }
}

/// Map the result of persisting the dashboard signal notification into the
/// workflow `TELEGRAM` event status/detail (never report saved on error).
pub fn live_delivery_event_from_notification(result: Result<(), String>) -> (String, String) {
    match result {
        Ok(()) => (
            "skipped".to_string(),
            "dashboard-only · notification saved".to_string(),
        ),
        Err(err) => (
            "failed".to_string(),
            format!("notification persist failed: {err}"),
        ),
    }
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

fn append_event(path: &Path, event: &WorkflowEvent) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(line) = serde_json::to_string(event) {
            let _ = writeln!(file, "{line}");
        }
    }
    if fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_WORKFLOW_FILE_BYTES) {
        let _ = compact_events_file(path, MAX_WORKFLOW_RETAINED_LINES);
    }
}

/// Keep only the latest `max_lines` non-empty lines via an atomic durable write.
fn compact_events_file(path: &Path, max_lines: usize) -> std::io::Result<()> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut tail = VecDeque::with_capacity(max_lines.min(1024));
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if tail.len() == max_lines {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    let mut compacted = String::new();
    for line in tail {
        compacted.push_str(&line);
        compacted.push('\n');
    }
    crate::storage::write_atomic_durable(path, compacted.as_bytes())
}

pub fn load_for_signal(signal_id: &str, limit: usize) -> Vec<WorkflowEvent> {
    load_for_signal_at(&events_path(), signal_id, limit)
}

fn load_for_signal_at(path: &Path, signal_id: &str, limit: usize) -> Vec<WorkflowEvent> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut events: Vec<WorkflowEvent> = reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<WorkflowEvent>(&line).ok())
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

    #[test]
    fn compaction_retains_latest_events() {
        let path = std::env::temp_dir().join(format!(
            "workflow_events_compact_{}_{}.jsonl",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let base = Utc
            .with_ymd_and_hms(2026, 11, 27, 3, 15, 0)
            .single()
            .expect("time");
        for idx in 0..10 {
            append_event(
                &path,
                &WorkflowEvent {
                    signal_id: "SIG-COMPACT".to_string(),
                    stage: format!("STAGE-{idx}"),
                    at: base + chrono::Duration::seconds(idx),
                    status: "done".to_string(),
                    detail: format!("event {idx}"),
                },
            );
        }
        compact_events_file(&path, 4).expect("compact");
        let events = load_for_signal_at(&path, "SIG-COMPACT", 10);
        let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();
        assert_eq!(stages, vec!["STAGE-6", "STAGE-7", "STAGE-8", "STAGE-9"]);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn notification_delivery_event_marks_saved_skipped_and_error_failed() {
        let (status, detail) = live_delivery_event_from_notification(Ok(()));
        assert_eq!(status, "skipped");
        assert!(detail.contains("notification saved"));
        let (status, detail) = live_delivery_event_from_notification(Err("disk full".to_string()));
        assert_eq!(status, "failed");
        assert!(detail.contains("disk full"));
    }

    #[test]
    fn live_open_events_include_setup_signal_and_dashboard_telegram() {
        let mut signal =
            crate::storage::tests::sample_signal("SIG-LIVE", Utc::now(), false, "TOPDOWN_1");
        signal.entry_price = 4000.0;
        signal.stop_loss = 4015.0;
        signal.take_profit_1 = 3970.0;
        signal.take_profit_2 = 3970.0;
        let events = live_open_events(
            &signal,
            "Top-Down PA V2.2",
            "skipped",
            "dashboard-only · notification saved",
        );
        let stages: Vec<&str> = events.iter().map(|event| event.stage).collect();
        assert_eq!(stages, vec!["SETUP", "SIGNAL", "TELEGRAM"]);
        assert!(events[1].detail.contains("E 4000.00"));
        assert!(events[1].detail.contains("SL 4015.00"));
        assert_eq!(events[2].status, "skipped");
        assert!(events[2].detail.contains("dashboard-only"));
    }
}
