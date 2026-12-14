//! The decide step of an upgrade run: pure functions from gathered inputs to a plan.
//!
//! `run_upgrade` gathers inputs with IO in two reads (base inputs, then the recurring gate)
//! and calls these functions in between. Nothing here touches the filesystem, the database,
//! the clock or the environment, so every guard is covered by table tests without PHP.

use crate::changed_plan::{ChangedPlan, ChangedPlanRecommendation, PackageVerdict};
use crate::db::DbState;
use crate::decision::{self, Decision, DecisionAction, DecisionReason};
use crate::manifest::Manifest;
use crate::recurring::RecurringPlan;
use crate::recurring_executor::has_handlers_to_execute;
use crate::report::{Fallback, FallbackStage, PlannedPath};
use crate::selective_executor::metadata_only_module_names;
use crate::state::State;

/// The parts of the run configuration that decide the path.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub allow_selective: bool,
    pub monitor: bool,
    pub force_native: bool,
    pub has_unsupported_args: bool,
    pub keep_generated: bool,
}

impl Policy {
    /// Monitor, forced native and unsupported native arguments never take a fast path.
    fn fast_paths_allowed(&self) -> bool {
        self.allow_selective && !self.monitor && !self.force_native && !self.has_unsupported_args
    }

    /// The recurring gate only runs when a skip is still possible.
    pub fn runs_recurring_gate(&self) -> bool {
        !self.force_native && !self.has_unsupported_args
    }
}

/// First decision from the manifest, the stored state and the DB probe.
pub fn base_decision(
    policy: &Policy,
    manifest: &Manifest,
    state: Option<&State>,
    state_invalid: bool,
    db_state: Option<&DbState>,
    db_error: Option<String>,
) -> Decision {
    if policy.force_native {
        decision::forced_native(manifest, state, db_state, db_error)
    } else if policy.has_unsupported_args {
        decision::unsupported_native_args(manifest, state, db_state, db_error)
    } else if state_invalid {
        decision::state_invalid(manifest, db_state, db_error)
    } else {
        decision::evaluate(manifest, state, db_state, db_error)
    }
}

/// Whether gathering should build the changed plan (it reads module files).
pub fn wants_changed_plan(policy: &Policy, state_invalid: bool, decision: &Decision) -> bool {
    !policy.force_native
        && !policy.has_unsupported_args
        && !state_invalid
        && decision.reason == DecisionReason::ManifestChanged
}

/// Decision handed to the recurring gate, and how the gate may use its plan cache.
#[derive(Debug, Clone)]
pub struct PreGate {
    pub decision: Decision,
    /// The cached recurring plan must not be reused (vendor code changed).
    pub force_replan: bool,
}

pub fn pre_gate(
    policy: &Policy,
    decision: Decision,
    state: Option<&State>,
    db_state: Option<&DbState>,
    changed_plan: Option<&ChangedPlan>,
) -> PreGate {
    let explained_skip = policy.fast_paths_allowed()
        && is_changed_manifest(&decision)
        && changed_plan.map(|plan| plan.recommendation)
            == Some(ChangedPlanRecommendation::NoSetupChange)
        && db_state_matches_baseline(state, db_state);
    if !explained_skip {
        return PreGate {
            decision,
            force_replan: false,
        };
    }
    PreGate {
        decision: decision::explained_change_skip(decision),
        force_replan: changed_plan.is_some_and(explained_change_touches_code),
    }
}

/// What the recurring gate produced, as far as deciding is concerned.
#[derive(Debug, Clone, Copy)]
pub struct GateView<'a> {
    pub plan: Option<&'a RecurringPlan>,
    pub error: Option<&'a str>,
}

/// What to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Execute {
    /// Replay the cached native output; run the bridge first when the recurring plan has
    /// handlers to execute.
    Skip {
        execute_recurring: bool,
    },
    /// Enable metadata-only new modules without native Magento.
    Selective {
        modules: Vec<String>,
    },
    Native,
}

#[derive(Debug, Clone)]
pub struct RunPlan {
    /// Decision recorded in the report (monitor mode applied).
    pub decision: Decision,
    /// The path chosen before any fallback for missing inputs.
    pub planned: PlannedPath,
    pub execute: Execute,
    /// Reasons a planned fast path is already known to fall back to native.
    pub fallbacks: Vec<Fallback>,
}

pub const CACHED_OUTPUT_MISSING_FOR_SKIP: &str = "matching state does not contain cached native output for requested generated-file mode; executing native setup:upgrade to refresh output-compatible state";
pub const CACHED_OUTPUT_MISSING_FOR_SELECTIVE: &str =
    "selective metadata-only path requires cached native output for requested generated-file mode";

/// Final decision after the recurring gate.
pub fn decide(
    policy: &Policy,
    gated_decision: Decision,
    state: Option<&State>,
    db_state: Option<&DbState>,
    changed_plan: Option<&ChangedPlan>,
    gate: GateView<'_>,
) -> RunPlan {
    let decision = if policy.monitor {
        decision::monitor_decision(gated_decision)
    } else {
        gated_decision
    };
    let mut fallbacks = Vec::new();
    if let Some(error) = gate.error {
        fallbacks.push(Fallback {
            stage: FallbackStage::RecurringGate,
            error: error.to_string(),
        });
    }
    let has_cached_output = state
        .and_then(|state| state.native_output_for(policy.keep_generated))
        .is_some();

    if let Some(modules) = selective_modules(policy, &decision, state, db_state, changed_plan) {
        if has_cached_output {
            return RunPlan {
                decision,
                planned: PlannedPath::Selective,
                execute: Execute::Selective { modules },
                fallbacks,
            };
        }
        fallbacks.push(Fallback {
            stage: FallbackStage::CachedOutputMissing,
            error: CACHED_OUTPUT_MISSING_FOR_SELECTIVE.to_string(),
        });
        return RunPlan {
            decision,
            planned: PlannedPath::Selective,
            execute: Execute::Native,
            fallbacks,
        };
    }

    if decision.action == DecisionAction::Skip {
        if has_cached_output {
            let execute_recurring = gate.plan.is_some_and(has_handlers_to_execute);
            return RunPlan {
                decision,
                planned: PlannedPath::Skip,
                execute: Execute::Skip { execute_recurring },
                fallbacks,
            };
        }
        fallbacks.push(Fallback {
            stage: FallbackStage::CachedOutputMissing,
            error: CACHED_OUTPUT_MISSING_FOR_SKIP.to_string(),
        });
        return RunPlan {
            decision,
            planned: PlannedPath::Skip,
            execute: Execute::Native,
            fallbacks,
        };
    }

    RunPlan {
        decision,
        planned: PlannedPath::Native,
        execute: Execute::Native,
        fallbacks,
    }
}

fn selective_modules(
    policy: &Policy,
    decision: &Decision,
    state: Option<&State>,
    db_state: Option<&DbState>,
    changed_plan: Option<&ChangedPlan>,
) -> Option<Vec<String>> {
    if !policy.fast_paths_allowed() || !is_changed_manifest(decision) {
        return None;
    }
    let plan = changed_plan?;
    if plan.recommendation != ChangedPlanRecommendation::CandidateSelectiveFastPath {
        return None;
    }
    let modules = metadata_only_module_names(plan)?;
    db_state_matches_baseline(state, db_state).then_some(modules)
}

fn is_changed_manifest(decision: &Decision) -> bool {
    decision.action == DecisionAction::NativeFallback
        && decision.reason == DecisionReason::ManifestChanged
}

/// An explained lock change with an updated module package changed vendor code that recurring
/// handlers might reach, so the cached recurring plan must not be reused. Metadata-only and
/// metapackage changes, and new libraries nothing references, keep the cache valid.
pub fn explained_change_touches_code(plan: &ChangedPlan) -> bool {
    plan.composer_lock.as_ref().is_some_and(|lock| {
        lock.packages
            .iter()
            .any(|package| package.verdict != PackageVerdict::Neutral)
    }) || plan
        .config_files
        .as_ref()
        .is_some_and(|config| config.touches_setup_inputs())
}

fn db_state_matches_baseline(state: Option<&State>, db_state: Option<&DbState>) -> bool {
    let Some(previous_db) = state.and_then(|state| state.last_success_db_state.as_ref()) else {
        return false;
    };
    let Some(current_db) = db_state else {
        return false;
    };
    previous_db.hash == current_db.hash
}
