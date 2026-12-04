use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutRecommendation {
    ReadyForEnforce,
    NeedsMoreMonitorSamples,
    ReviewMonitorFallbacks,
    ReviewErrors,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RolloutSummary {
    pub ready_for_enforce: bool,
    pub recommendation: RolloutRecommendation,
    pub min_monitor_samples: usize,
    pub samples: usize,
    pub monitor_samples: usize,
    pub monitor_would_skip: usize,
    pub monitor_would_native_fallback: usize,
    pub monitor_with_errors: usize,
    pub enforced_skips: usize,
    pub selective_executions: usize,
    pub native_fallbacks: usize,
    pub dry_runs: usize,
    pub state_updates: usize,
    pub reason_counts: BTreeMap<String, usize>,
    pub would_reason_counts: BTreeMap<String, usize>,
}

pub fn summarize(entries: &[serde_json::Value], min_monitor_samples: usize) -> RolloutSummary {
    let mut summary = RolloutSummary {
        ready_for_enforce: false,
        recommendation: RolloutRecommendation::NeedsMoreMonitorSamples,
        min_monitor_samples,
        samples: entries.len(),
        monitor_samples: 0,
        monitor_would_skip: 0,
        monitor_would_native_fallback: 0,
        monitor_with_errors: 0,
        enforced_skips: 0,
        selective_executions: 0,
        native_fallbacks: 0,
        dry_runs: 0,
        state_updates: 0,
        reason_counts: BTreeMap::new(),
        would_reason_counts: BTreeMap::new(),
    };

    for entry in entries {
        if entry
            .get("dry_run")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            summary.dry_runs += 1;
        }
        if entry
            .get("state_updated")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            summary.state_updates += 1;
        }

        let decision = entry.get("decision").unwrap_or(&serde_json::Value::Null);
        let action = string_field(decision, "action");
        let reason = string_field(decision, "reason");
        let would_action = string_field(decision, "would_action");
        let would_reason = string_field(decision, "would_reason");

        if let Some(reason) = reason {
            *summary.reason_counts.entry(reason.to_string()).or_insert(0) += 1;
        }
        if let Some(would_reason) = would_reason {
            *summary
                .would_reason_counts
                .entry(would_reason.to_string())
                .or_insert(0) += 1;
        }

        let selective_executed = entry
            .get("selective_executor_result")
            .is_some_and(|value| !value.is_null())
            && entry
                .get("selective_executor_error")
                .map(|value| value.is_null())
                .unwrap_or(true);

        // Schema 5 records what ran; older entries are inferred from the decision.
        let outcome_kind = entry
            .get("outcome")
            .and_then(|outcome| outcome.get("kind"))
            .and_then(|value| value.as_str());

        match (action, outcome_kind) {
            (Some("monitor_only"), _) => {}
            (_, Some("skipped")) => summary.enforced_skips += 1,
            (_, Some("selective")) => summary.selective_executions += 1,
            (_, Some("native" | "native_failed")) => summary.native_fallbacks += 1,
            (_, Some(_)) => {}
            (Some("skip"), None) => summary.enforced_skips += 1,
            (Some("native_fallback"), None) if selective_executed => {
                summary.selective_executions += 1
            }
            (Some("native_fallback"), None) => summary.native_fallbacks += 1,
            _ => {}
        }

        if action == Some("monitor_only") {
            summary.monitor_samples += 1;
            match would_action {
                Some("skip") => summary.monitor_would_skip += 1,
                Some("native_fallback") => summary.monitor_would_native_fallback += 1,
                _ => {}
            }
            if has_report_error(entry, decision) {
                summary.monitor_with_errors += 1;
            }
        }
    }

    summary.recommendation = if summary.monitor_with_errors > 0 {
        RolloutRecommendation::ReviewErrors
    } else if summary.monitor_samples < min_monitor_samples {
        RolloutRecommendation::NeedsMoreMonitorSamples
    } else if summary.monitor_would_native_fallback > 0
        || summary.monitor_would_skip != summary.monitor_samples
    {
        RolloutRecommendation::ReviewMonitorFallbacks
    } else {
        RolloutRecommendation::ReadyForEnforce
    };
    summary.ready_for_enforce = summary.recommendation == RolloutRecommendation::ReadyForEnforce;
    summary
}

fn string_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|value| value.as_str())
}

fn has_report_error(entry: &serde_json::Value, decision: &serde_json::Value) -> bool {
    entry
        .get("state_load_error")
        .is_some_and(|value| !value.is_null())
        || entry
            .get("native_error")
            .is_some_and(|value| !value.is_null())
        || entry
            .get("state_capture_error")
            .is_some_and(|value| !value.is_null())
        || decision
            .get("db_error")
            .is_some_and(|value| !value.is_null())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ready_when_enough_monitor_samples_would_skip_without_errors() {
        let entries = vec![
            json!({"monitor": true, "decision": {"action": "monitor_only", "reason": "monitor_mode", "would_action": "skip", "would_reason": "manifest_match"}}),
            json!({"monitor": true, "decision": {"action": "monitor_only", "reason": "monitor_mode", "would_action": "skip", "would_reason": "manifest_match"}}),
        ];

        let summary = summarize(&entries, 2);

        assert!(summary.ready_for_enforce);
        assert_eq!(
            summary.recommendation,
            RolloutRecommendation::ReadyForEnforce
        );
        assert_eq!(summary.monitor_would_skip, 2);
    }

    #[test]
    fn not_ready_when_monitor_observed_fallback() {
        let entries = vec![
            json!({"monitor": true, "decision": {"action": "monitor_only", "reason": "monitor_mode", "would_action": "native_fallback", "would_reason": "manifest_missing"}}),
        ];

        let summary = summarize(&entries, 1);

        assert!(!summary.ready_for_enforce);
        assert_eq!(
            summary.recommendation,
            RolloutRecommendation::ReviewMonitorFallbacks
        );
        assert_eq!(summary.monitor_would_native_fallback, 1);
    }

    #[test]
    fn errors_block_enforce_recommendation() {
        let entries = vec![
            json!({"monitor": true, "state_load_error": "bad", "decision": {"action": "monitor_only", "reason": "monitor_mode", "would_action": "skip", "would_reason": "manifest_match"}}),
        ];

        let summary = summarize(&entries, 1);

        assert!(!summary.ready_for_enforce);
        assert_eq!(summary.recommendation, RolloutRecommendation::ReviewErrors);
        assert_eq!(summary.monitor_with_errors, 1);
    }

    #[test]
    fn selective_execution_is_not_counted_as_native_fallback() {
        let entries = vec![json!({
            "decision": {"action": "native_fallback", "reason": "manifest_changed"},
            "selective_executor_result": {"strategy": "metadata_only_module_enable"},
            "selective_executor_error": null,
        })];

        let summary = summarize(&entries, 1);

        assert_eq!(summary.selective_executions, 1);
        assert_eq!(summary.native_fallbacks, 0);
    }

    #[test]
    fn schema_5_outcome_is_used_directly() {
        let entries = vec![
            json!({"decision": {"action": "skip", "reason": "manifest_match"},
                   "outcome": {"kind": "skipped", "planned": "skip", "fallbacks": [], "warnings": []}}),
            json!({"decision": {"action": "native_fallback", "reason": "manifest_changed"},
                   "outcome": {"kind": "selective", "planned": "selective", "fallbacks": [], "warnings": []}}),
            // A planned skip that fell back: the decision says skip, the outcome says native.
            json!({"decision": {"action": "skip", "reason": "manifest_match"},
                   "outcome": {"kind": "native", "planned": "skip",
                               "fallbacks": [{"stage": "skip_side_effects", "error": "x"}], "warnings": []}}),
            json!({"decision": {"action": "native_fallback", "reason": "manifest_changed"},
                   "outcome": {"kind": "native_failed", "planned": "native", "fallbacks": [], "warnings": []}}),
            json!({"dry_run": true, "decision": {"action": "skip", "reason": "manifest_match"},
                   "outcome": {"kind": "planned_only", "planned": "skip", "fallbacks": [], "warnings": []}}),
        ];

        let summary = summarize(&entries, 1);

        assert_eq!(summary.enforced_skips, 1);
        assert_eq!(summary.selective_executions, 1);
        assert_eq!(summary.native_fallbacks, 2);
        assert_eq!(summary.dry_runs, 1);
    }

    #[test]
    fn mixed_schemas_count_old_entries_as_before() {
        let old = vec![
            json!({"decision": {"action": "skip", "reason": "manifest_match"}}),
            json!({"decision": {"action": "native_fallback", "reason": "manifest_changed"},
                   "selective_executor_result": {"strategy": "metadata_only_module_enable"},
                   "selective_executor_error": null}),
            json!({"decision": {"action": "native_fallback", "reason": "manifest_changed"}}),
        ];
        let old_summary = summarize(&old, 1);

        let mut mixed = old.clone();
        mixed.push(json!({"decision": {"action": "skip", "reason": "manifest_match"},
                          "outcome": {"kind": "skipped", "planned": "skip", "fallbacks": [], "warnings": []}}));
        let mixed_summary = summarize(&mixed, 1);

        assert_eq!(
            (
                old_summary.enforced_skips,
                old_summary.selective_executions,
                old_summary.native_fallbacks
            ),
            (1, 1, 1)
        );
        assert_eq!(mixed_summary.enforced_skips, old_summary.enforced_skips + 1);
        assert_eq!(
            mixed_summary.selective_executions,
            old_summary.selective_executions
        );
        assert_eq!(mixed_summary.native_fallbacks, old_summary.native_fallbacks);
    }

    #[test]
    fn failed_selective_attempt_counts_as_native_fallback() {
        let entries = vec![json!({
            "decision": {"action": "native_fallback", "reason": "manifest_changed"},
            "selective_executor_result": {"strategy": "metadata_only_module_enable"},
            "selective_executor_error": "selective metadata-only path failed",
            "state_capture_error": null,
        })];

        let summary = summarize(&entries, 1);

        assert_eq!(summary.selective_executions, 0);
        assert_eq!(summary.native_fallbacks, 1);
    }

    #[test]
    fn rollout_reads_fields_written_by_run_report() {
        let decision: crate::decision::Decision = serde_json::from_value(json!({
            "action": "skip",
            "reason": "manifest_match",
            "manifest_hash": "m",
            "state_manifest_hash": "m",
            "file_manifest_match": true,
            "db_hash": null,
            "state_db_hash": null,
            "db_state_match": null,
            "db_error": null,
            "changes": {"added": [], "changed": [], "removed": [],
                        "missing_required_added": [], "missing_required_removed": []}
        }))
        .expect("decision");
        let mut report = crate::report::RunReport::new(
            crate::report::Operation::Upgrade,
            false,
            false,
            false,
            true,
            true,
            None,
            Vec::new(),
            decision,
            Default::default(),
        );
        report.outcome.planned = crate::report::PlannedPath::Skip;
        report.outcome.kind = crate::report::OutcomeKind::Skipped;
        let value = serde_json::to_value(&report).expect("report json");

        assert_eq!(
            value["schema_version"],
            json!(crate::report::REPORT_SCHEMA_VERSION)
        );
        for key in [
            "state_load_error",
            "native_error",
            "state_capture_error",
            "selective_executor_error",
            "selective_executor_result",
            "state_updated",
            "allow_selective",
            "outcome",
        ] {
            assert!(value.get(key).is_some(), "report is missing {key}");
        }
        let summary = summarize(&[value], 1);
        assert_eq!(summary.enforced_skips, 1);
    }
}
