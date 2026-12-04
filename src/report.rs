use crate::changed_plan::ChangedPlan;
use crate::decision::Decision;
use crate::recurring::RecurringPlan;
use crate::recurring_executor::RecurringExecutorResult;
use crate::recurring_runtime::RecurringRuntimeState;
use crate::selective_executor::SelectiveExecutorResult;
use crate::util::unix_now;
use serde::{Deserialize, Serialize};

pub const REPORT_SCHEMA_VERSION: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Upgrade,
    Prime,
}

/// What a run actually did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Skipped,
    Selective,
    Native,
    NativeFailed,
    /// `--dry-run`: nothing executed.
    PlannedOnly,
}

/// The path chosen before execution started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlannedPath {
    Skip,
    Selective,
    Native,
}

/// Where a planned skip or selective run gave up and handed over to native.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackStage {
    SelectiveExecutor,
    RecurringExecutor,
    SkipSideEffects,
    CachedOutputMissing,
    RecurringGate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fallback {
    pub stage: FallbackStage,
    pub error: String,
}

/// Recorded outcome of a run (report schema 5). `kind` differs from `planned` only when
/// `fallbacks` is non-empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOutcome {
    pub kind: OutcomeKind,
    pub planned: PlannedPath,
    pub fallbacks: Vec<Fallback>,
    pub warnings: Vec<String>,
}

impl RunOutcome {
    pub fn fallback(&mut self, stage: FallbackStage, error: impl Into<String>) {
        self.fallbacks.push(Fallback {
            stage,
            error: error.into(),
        });
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunMetrics {
    pub lock_wait_ms: Option<u128>,
    pub manifest_ms: Option<u128>,
    pub state_load_ms: Option<u128>,
    pub db_probe_ms: Option<u128>,
    pub decision_ms: Option<u128>,
    pub recurring_plan_ms: Option<u128>,
    pub recurring_runtime_ms: Option<u128>,
    pub selective_plan_ms: Option<u128>,
    pub selective_execute_ms: Option<u128>,
    pub selective_output_ms: Option<u128>,
    pub recurring_execute_ms: Option<u128>,
    pub native_ms: Option<u128>,
    pub skip_side_effect_ms: Option<u128>,
    pub post_native_manifest_ms: Option<u128>,
    pub post_native_db_probe_ms: Option<u128>,
    pub state_write_ms: Option<u128>,
    pub total_ms: Option<u128>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub schema_version: u32,
    pub tool_version: String,
    pub generated_at_unix: u64,
    pub operation: Operation,
    pub dry_run: bool,
    pub monitor: bool,
    pub force_native: bool,
    pub keep_generated: bool,
    pub allow_selective: bool,
    pub lock_path: Option<String>,
    pub native_command: Vec<String>,
    pub native_executed: bool,
    pub state_load_error: Option<String>,
    pub native_exit_code: Option<i32>,
    pub native_error: Option<String>,
    pub state_capture_error: Option<String>,
    pub recurring_plan_error: Option<String>,
    pub recurring_plan_source: Option<String>,
    pub recurring_runtime_state: Option<RecurringRuntimeState>,
    pub recurring_plan: Option<RecurringPlan>,
    pub recurring_executor_error: Option<String>,
    pub recurring_executor_result: Option<RecurringExecutorResult>,
    pub changed_plan: Option<ChangedPlan>,
    pub selective_executor_error: Option<String>,
    pub selective_executor_result: Option<SelectiveExecutorResult>,
    pub skip_side_effect_strategy: Option<String>,
    pub state_updated: bool,
    pub outcome: RunOutcome,
    pub decision: Decision,
    pub metrics: RunMetrics,
}

/// Longest error text stored in a report; longer text is cut with a marker.
pub const MAX_ERROR_TEXT: usize = 4096;

fn cap(text: &mut String) {
    if text.len() <= MAX_ERROR_TEXT {
        return;
    }
    let mut end = MAX_ERROR_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let cut = text.len() - end;
    text.truncate(end);
    text.push_str(&format!(" [... {cut} bytes truncated]"));
}

impl RunReport {
    /// Caps every stored error text (error fields, fallbacks, warnings) at MAX_ERROR_TEXT.
    pub fn cap_error_text(&mut self) {
        for field in [
            &mut self.state_load_error,
            &mut self.native_error,
            &mut self.state_capture_error,
            &mut self.recurring_plan_error,
            &mut self.recurring_executor_error,
            &mut self.selective_executor_error,
            &mut self.decision.db_error,
        ] {
            if let Some(text) = field.as_mut() {
                cap(text);
            }
        }
        for fallback in &mut self.outcome.fallbacks {
            cap(&mut fallback.error);
        }
        for warning in &mut self.outcome.warnings {
            cap(warning);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        operation: Operation,
        dry_run: bool,
        monitor: bool,
        force_native: bool,
        keep_generated: bool,
        allow_selective: bool,
        lock_path: Option<String>,
        native_command: Vec<String>,
        decision: Decision,
        metrics: RunMetrics,
    ) -> Self {
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            generated_at_unix: unix_now(),
            operation,
            dry_run,
            monitor,
            force_native,
            keep_generated,
            allow_selective,
            lock_path,
            native_command,
            native_executed: false,
            state_load_error: None,
            native_exit_code: None,
            native_error: None,
            state_capture_error: None,
            recurring_plan_error: None,
            recurring_plan_source: None,
            recurring_runtime_state: None,
            recurring_plan: None,
            recurring_executor_error: None,
            recurring_executor_result: None,
            changed_plan: None,
            selective_executor_error: None,
            selective_executor_result: None,
            skip_side_effect_strategy: None,
            state_updated: false,
            // Every exit path of run_upgrade overwrites this; native is the fail-closed default.
            outcome: RunOutcome {
                kind: OutcomeKind::Native,
                planned: PlannedPath::Native,
                fallbacks: Vec::new(),
                warnings: Vec::new(),
            },
            decision,
            metrics,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_error_text_is_capped() {
        let mut text = "é".repeat(3000);
        cap(&mut text);
        assert!(text.len() < MAX_ERROR_TEXT + 40, "{}", text.len());
        assert!(text.ends_with("bytes truncated]"));

        let mut short = "short".to_string();
        cap(&mut short);
        assert_eq!(short, "short");
    }
}
