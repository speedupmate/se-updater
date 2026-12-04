//! The recurring gate: reads the recurring runtime state and plan (cached when its key still
//! matches) and turns a skip into native when a recurring handler is not proven clean.

use crate::decision;
use crate::decision::{Decision, DecisionAction};
use crate::manifest::Manifest;
use crate::orchestrator::*;
use crate::profiles_dir;
use crate::recurring::RecurringPlan;
use crate::recurring_executor::can_execute_plan;
use crate::recurring_profiles::{
    build_recurring_plan_with_profile_payload, recurring_profile_payload,
};
use crate::recurring_runtime::{
    profile_payload_hash, read_recurring_runtime_state, RecurringRuntimeState, RuntimeKeyInputs,
};
use crate::state::State;
use std::path::Path;
use std::time::Instant;

/// Recurring plan, runtime state and timings. Shared by the recurring gate and the selective
/// executor; a failure is recorded in `error`, never returned.
#[derive(Debug, Default)]
pub(crate) struct RecurringRead {
    pub(crate) plan: Option<RecurringPlan>,
    pub(crate) runtime_state: Option<RecurringRuntimeState>,
    pub(crate) error: Option<String>,
    pub(crate) plan_ms: Option<u128>,
    pub(crate) runtime_ms: Option<u128>,
    pub(crate) plan_source: Option<String>,
}

/// Reads the recurring runtime state and builds the recurring plan, reusing the plan cached in
/// `cache_state` when its runtime key still matches.
pub(crate) fn read_recurring(
    root: &Path,
    manifest: &Manifest,
    cache_state: Option<&State>,
    fresh_source: &str,
) -> RecurringRead {
    let mut read = RecurringRead::default();
    let profile_payload = match recurring_profile_payload(root, profiles_dir().as_deref()) {
        Ok(payload) => payload,
        Err(error) => {
            read.error = Some(error.to_string());
            return read;
        }
    };
    let profile_hash = profile_payload_hash(profile_payload.as_deref());

    let runtime_start = Instant::now();
    let runtime_state = RuntimeKeyInputs::collect(root, manifest, profile_hash)
        .and_then(|key_inputs| read_recurring_runtime_state(root, &key_inputs));
    read.runtime_ms = Some(elapsed_ms(runtime_start));
    let runtime_state = match runtime_state {
        Ok(runtime_state) => runtime_state,
        Err(error) => {
            read.error = Some(error.to_string());
            return read;
        }
    };

    if let Some(plan) = cached_recurring_plan(cache_state, &runtime_state) {
        read.plan = Some(plan);
        read.plan_ms = Some(0);
        read.plan_source = Some("cached_runtime_match".to_string());
    } else {
        let plan_start = Instant::now();
        match build_recurring_plan_with_profile_payload(root, profile_payload.as_deref()) {
            Ok(plan) => read.plan = Some(plan),
            Err(error) => read.error = Some(error.to_string()),
        }
        read.plan_ms = Some(elapsed_ms(plan_start));
        read.plan_source = Some(fresh_source.to_string());
    }
    read.runtime_state = Some(runtime_state);
    read
}

#[derive(Debug)]
pub(crate) struct RecurringGateResult {
    pub(crate) decision: Decision,
    pub(crate) plan: Option<RecurringPlan>,
    pub(crate) runtime_state: Option<RecurringRuntimeState>,
    pub(crate) error: Option<String>,
    pub(crate) plan_ms: Option<u128>,
    pub(crate) runtime_ms: Option<u128>,
    pub(crate) plan_source: Option<String>,
}

impl RecurringGateResult {
    pub(crate) fn skipped(decision: Decision) -> Self {
        Self::from_read(decision, RecurringRead::default())
    }

    pub(crate) fn from_read(decision: Decision, read: RecurringRead) -> Self {
        Self {
            decision,
            plan: read.plan,
            runtime_state: read.runtime_state,
            error: read.error,
            plan_ms: read.plan_ms,
            runtime_ms: read.runtime_ms,
            plan_source: read.plan_source,
        }
    }
}

/// A skip must pass the recurring gate: every recurring handler is proven clean or
/// bridge-executable. Any failure to read or plan turns the skip into native.
pub(crate) fn apply_recurring_gate(
    root: &Path,
    manifest: &Manifest,
    decision: Decision,
    state: Option<&State>,
) -> RecurringGateResult {
    if decision.action != DecisionAction::Skip {
        return RecurringGateResult::skipped(decision);
    }
    let read = read_recurring(root, manifest, state, "planner");
    let decision = match (&read.error, &read.plan) {
        (None, Some(plan)) => recurring_decision_for_plan(decision, plan),
        _ => decision::recurring_setup_required(decision),
    };
    RecurringGateResult::from_read(decision, read)
}

pub(crate) fn cached_recurring_plan(
    state: Option<&State>,
    runtime_state: &RecurringRuntimeState,
) -> Option<RecurringPlan> {
    let state = state?;
    if state.tool_version != env!("CARGO_PKG_VERSION") {
        return None;
    }
    let cached_runtime = state.last_success_recurring_runtime_state.as_ref()?;
    if !cached_runtime.cache_key_matches(runtime_state) {
        return None;
    }
    state.last_success_recurring_plan.clone()
}

pub(crate) fn recurring_decision_for_plan(decision: Decision, plan: &RecurringPlan) -> Decision {
    if plan.has_blockers() && !can_execute_plan(plan) {
        decision::recurring_setup_required(decision)
    } else {
        decision
    }
}
