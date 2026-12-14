//! An upgrade or prime run: gather and decide (src/plan.rs), then execute the plan with a
//! single native fallback edge, and record state and the run report.

use crate::changed_plan::{build_changed_plan, ChangedPlan};
use crate::cleanup::{run_skip_side_effects, CleanupOutput};
use crate::cli::*;
use crate::db::DbState;
use crate::error::{Error, Result};
use crate::lock::SetupLock;
use crate::manifest::{build_manifest, Manifest};
use crate::native::{
    replay_native_output, replay_native_output_with_cleanup, run_native_upgrade, NativeOutput,
    NativeUpgrade,
};
use crate::print::*;
use crate::recurring::RecurringPlan;
use crate::recurring_executor::{
    can_execute_plan, execute_recurring_handlers, has_handlers_to_execute,
};
use crate::recurring_gate::*;
use crate::recurring_runtime::RecurringRuntimeState;
use crate::report::{FallbackStage, OutcomeKind, PlannedPath, RunMetrics, RunReport};
use crate::selective_executor::{execute_metadata_only_modules, synthesize_native_output};
use crate::state::{append_history, load_state, write_last_decision, write_state, State};
use crate::util::normalize_path;
use crate::{composer_lock, config_files, db, lock, php, plan, recurring_runtime, state};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Everything gathered and decided before execution. Gathering is read-only: nothing here
/// changes Magento, `state.json` or the run report.
pub(crate) struct Gathered {
    pub(crate) manifest: Manifest,
    pub(crate) state: Option<State>,
    pub(crate) state_load_error: Option<String>,
    pub(crate) db_state: Option<DbState>,
    pub(crate) changed_plan: Option<ChangedPlan>,
    pub(crate) recurring_gate: RecurringGateResult,
    pub(crate) run_plan: plan::RunPlan,
    pub(crate) metrics: RunMetrics,
}

/// First read: manifest, trusted state and the DB probe (skipped when native is forced).
struct BaseInputs {
    manifest: Manifest,
    state: Option<State>,
    state_load_error: Option<String>,
    db_state: Option<DbState>,
    db_error: Option<String>,
}

fn read_base_inputs(
    root: &Path,
    policy: &plan::Policy,
    metrics: &mut RunMetrics,
) -> Result<BaseInputs> {
    let manifest_start = Instant::now();
    let manifest = build_manifest(root)?;
    metrics.manifest_ms = Some(elapsed_ms(manifest_start));

    let state_start = Instant::now();
    let (state, state_load_error) = load_state_for_decision(root);
    metrics.state_load_ms = Some(elapsed_ms(state_start));

    let (db_state, db_error) = if policy.force_native {
        (
            None,
            Some("not checked because native execution was forced".to_string()),
        )
    } else {
        let db_start = Instant::now();
        let result = probe_db_state_for_decision(root);
        metrics.db_probe_ms = Some(elapsed_ms(db_start));
        result
    };
    Ok(BaseInputs {
        manifest,
        state,
        state_load_error,
        db_state,
        db_error,
    })
}

/// Gathers inputs in two reads (base inputs, then the recurring gate, which needs the pure
/// pre-decision) and decides. Shared by `upgrade`, `prime`, `status` and `explain`.
pub(crate) fn gather_and_decide(root: &Path, policy: &plan::Policy) -> Result<Gathered> {
    let mut metrics = RunMetrics::default();
    let BaseInputs {
        manifest,
        state,
        state_load_error,
        db_state,
        db_error,
    } = read_base_inputs(root, policy, &mut metrics)?;
    let state_invalid = state_load_error.is_some();

    let decision_start = Instant::now();
    let base_decision = plan::base_decision(
        policy,
        &manifest,
        state.as_ref(),
        state_invalid,
        db_state.as_ref(),
        db_error,
    );
    metrics.decision_ms = Some(elapsed_ms(decision_start));

    // First read: the changed plan (reads module files).
    let changed_plan = if plan::wants_changed_plan(policy, state_invalid, &base_decision) {
        let selective_plan_start = Instant::now();
        let plan = build_changed_plan(root, &manifest, state.as_ref());
        metrics.selective_plan_ms = Some(elapsed_ms(selective_plan_start));
        Some(plan)
    } else {
        None
    };

    let pre_gate = plan::pre_gate(
        policy,
        base_decision,
        state.as_ref(),
        db_state.as_ref(),
        changed_plan.as_ref(),
    );

    // Second read: the recurring gate (runtime probe, planner).
    let recurring_gate = if policy.runs_recurring_gate() {
        let plan_cache_state = if pre_gate.force_replan {
            None
        } else {
            state.as_ref()
        };
        apply_recurring_gate(root, &manifest, pre_gate.decision, plan_cache_state)
    } else {
        RecurringGateResult::skipped(pre_gate.decision)
    };
    metrics.recurring_plan_ms = recurring_gate.plan_ms;
    metrics.recurring_runtime_ms = recurring_gate.runtime_ms;

    let run_plan = plan::decide(
        policy,
        recurring_gate.decision.clone(),
        state.as_ref(),
        db_state.as_ref(),
        changed_plan.as_ref(),
        plan::GateView {
            plan: recurring_gate.plan.as_ref(),
            error: recurring_gate.error.as_deref(),
        },
    );

    Ok(Gathered {
        manifest,
        state,
        state_load_error,
        db_state,
        changed_plan,
        recurring_gate,
        run_plan,
        metrics,
    })
}

/// Policy for `status` and `explain`: what a plain `upgrade` would decide.
pub(crate) fn default_upgrade_policy() -> plan::Policy {
    plan::Policy {
        allow_selective: true,
        monitor: false,
        force_native: false,
        has_unsupported_args: false,
        keep_generated: false,
    }
}

/// Policy for an `upgrade` or `prime` run.
fn run_policy(config: &RunConfig, native_upgrade: &NativeUpgrade) -> plan::Policy {
    plan::Policy {
        allow_selective: config.allow_selective,
        monitor: config.monitor,
        force_native: config.force_native,
        has_unsupported_args: native_upgrade.has_unsupported_args(),
        keep_generated: config.keep_generated,
    }
}

fn native_upgrade_for(config: &RunConfig) -> NativeUpgrade {
    NativeUpgrade {
        php: php::binary(),
        keep_generated: config.keep_generated,
        color: config.color,
        extra_args: config.native_args.clone(),
    }
}

pub(crate) fn run_upgrade(root: PathBuf, config: RunConfig) -> Result<()> {
    let total_start = Instant::now();
    // Before the lock: a wrong --root must not get a var/se-updater directory.
    crate::manifest::validate_magento_root(&root)?;
    let (setup_lock, lock_wait_ms) = acquire_run_lock(&root, &config)?;

    let native_upgrade = native_upgrade_for(&config);
    let policy = run_policy(&config, &native_upgrade);

    let mut gathered = gather_and_decide(&root, &policy)?;
    gathered.metrics.lock_wait_ms = Some(lock_wait_ms);
    let mut report = new_run_report(&config, &native_upgrade, &gathered, setup_lock.as_ref());

    if config.explain || config.dry_run {
        print_gathered(&gathered, config.explain || config.dry_run);
    }

    if config.dry_run {
        let message = dry_run_message(&gathered.run_plan.execute, &native_upgrade);
        report.outcome.kind = OutcomeKind::PlannedOnly;
        if setup_lock.is_some() {
            finish_report(&root, &mut report, total_start);
        }
        println!("{message}");
        return Ok(());
    }

    let context = RunContext {
        root: &root,
        config: &config,
        gathered: &gathered,
        total_start,
    };
    match try_fast_path(&context, &mut report) {
        FastPath::Completed => {
            if config.skip_notice {
                if let Some(notice) = skip_notice(&report) {
                    eprintln!("{notice}");
                }
            }
            Ok(())
        }
        // The single native edge: planned native, or a fast path that fell back.
        FastPath::FallBack => run_native_path(
            &root,
            &native_upgrade,
            gathered.state.as_ref(),
            &mut report,
            total_start,
        ),
    }
}

/// Takes the setup lock. A dry run only reads, so it never waits: when another run holds the
/// lock it still computes and prints the decision, but writes no report.
fn acquire_run_lock(root: &Path, config: &RunConfig) -> Result<(Option<SetupLock>, u128)> {
    let lock_start = Instant::now();
    let setup_lock = if config.dry_run {
        SetupLock::try_acquire(root)?
    } else {
        Some(SetupLock::acquire_with(
            root,
            config.lock_timeout.map(std::time::Duration::from_secs),
            |path| eprintln!("se-updater: waiting for lock {}", normalize_path(path)),
        )?)
    };
    let lock_wait_ms = elapsed_ms(lock_start);
    if setup_lock.is_none() {
        eprintln!(
            "se-updater: another se-updater run is in progress ({}); dry-run decision computed without the lock and not recorded",
            normalize_path(&lock::lock_path(root))
        );
    }
    Ok((setup_lock, lock_wait_ms))
}

/// The run report as far as gathering and deciding filled it.
fn new_run_report(
    config: &RunConfig,
    native_upgrade: &NativeUpgrade,
    gathered: &Gathered,
    setup_lock: Option<&SetupLock>,
) -> RunReport {
    let mut report = RunReport::new(
        config.operation,
        config.dry_run,
        config.monitor,
        config.force_native,
        config.keep_generated,
        config.allow_selective,
        setup_lock.map(|lock| normalize_path(lock.path())),
        native_upgrade.command_preview(),
        gathered.run_plan.decision.clone(),
        gathered.metrics.clone(),
    );
    report.state_load_error = gathered.state_load_error.clone();
    report.recurring_plan = gathered.recurring_gate.plan.clone();
    report.recurring_runtime_state = gathered.recurring_gate.runtime_state.clone();
    report.changed_plan = gathered.changed_plan.clone();
    report.recurring_plan_source = gathered.recurring_gate.plan_source.clone();
    report.recurring_plan_error = gathered.recurring_gate.error.clone();
    report.outcome.planned = gathered.run_plan.planned;
    report.outcome.fallbacks = gathered.run_plan.fallbacks.clone();
    if gathered.run_plan.planned == PlannedPath::Selective {
        // Schema 4 field, kept for existing readers.
        if let Some(fallback) = gathered
            .run_plan
            .fallbacks
            .iter()
            .find(|fallback| fallback.stage == FallbackStage::CachedOutputMissing)
        {
            report.selective_executor_error = Some(fallback.error.clone());
        }
    }
    report
}

fn dry_run_message(execute: &plan::Execute, native_upgrade: &NativeUpgrade) -> String {
    match execute {
        plan::Execute::Selective { modules } => format!(
            "se-updater: dry-run would execute selective metadata-only setup path for module(s): {}",
            modules.join(", ")
        ),
        plan::Execute::Skip {
            execute_recurring: true,
        } => "se-updater: dry-run would execute recurring bridge handlers and skip native setup:upgrade".to_string(),
        plan::Execute::Skip {
            execute_recurring: false,
        } => "se-updater: dry-run would skip native setup:upgrade".to_string(),
        plan::Execute::Native => format!(
            "se-updater: dry-run would execute: {}",
            native_upgrade.command_preview().join(" ")
        ),
    }
}

/// One stderr line after a skip or selective run, so a replay is not mistaken for a real
/// native run. `None` when native ran.
pub(crate) fn skip_notice(report: &RunReport) -> Option<String> {
    let reason = serde_json::to_value(report.decision.reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    match report.outcome.kind {
        OutcomeKind::Skipped => Some(format!(
            "se-updater: native setup:upgrade was not run ({reason}); the output above is its recorded output"
        )),
        OutcomeKind::Selective => Some(
            "se-updater: native setup:upgrade was not run (new metadata-only modules enabled by the selective path); the output above is synthesized from its recorded output".to_string(),
        ),
        _ => None,
    }
}

pub(crate) enum FastPath {
    Completed,
    FallBack,
}

/// What the execution steps of one run share.
pub(crate) struct RunContext<'a> {
    pub(crate) root: &'a Path,
    pub(crate) config: &'a RunConfig,
    pub(crate) gathered: &'a Gathered,
    pub(crate) total_start: Instant,
}

/// Runs a planned skip or selective path. Any failure before the point of no return records a
/// fallback and returns `FallBack`; the caller then runs native.
pub(crate) fn try_fast_path(context: &RunContext<'_>, report: &mut RunReport) -> FastPath {
    let Some(cached_output) = context
        .gathered
        .state
        .as_ref()
        .and_then(|state| state.native_output_for(context.config.keep_generated))
    else {
        // decide() only plans a fast path with cached output; anything else is native.
        return FastPath::FallBack;
    };

    match &context.gathered.run_plan.execute {
        plan::Execute::Native => FastPath::FallBack,
        plan::Execute::Selective { .. } => try_selective(context, cached_output, report),
        plan::Execute::Skip { execute_recurring } => {
            try_skip(context, cached_output, *execute_recurring, report)
        }
    }
}

fn try_selective(
    context: &RunContext<'_>,
    cached_output: &NativeOutput,
    report: &mut RunReport,
) -> FastPath {
    let Some(plan) = context.gathered.changed_plan.as_ref() else {
        return FastPath::FallBack;
    };
    let selective_execute_start = Instant::now();
    match run_selective_metadata_path(context, cached_output, plan, report) {
        Ok(()) => FastPath::Completed,
        Err(error) => {
            report.metrics.selective_execute_ms = Some(elapsed_ms(selective_execute_start));
            report.selective_executor_error = Some(format!(
                "selective metadata-only path failed; executing native setup:upgrade: {error}"
            ));
            report
                .outcome
                .fallback(FallbackStage::SelectiveExecutor, error.to_string());
            FastPath::FallBack
        }
    }
}

fn try_skip(
    context: &RunContext<'_>,
    cached_output: &NativeOutput,
    execute_recurring: bool,
    report: &mut RunReport,
) -> FastPath {
    let root = context.root;
    let gathered = context.gathered;
    if execute_recurring && !run_skip_bridge(context, report) {
        return FastPath::FallBack;
    }

    let side_effect_start = Instant::now();
    let cleanup_output = match run_skip_side_effects(root, context.config.keep_generated) {
        Ok(cleanup_output) => cleanup_output,
        Err(error) => {
            report.metrics.skip_side_effect_ms = Some(elapsed_ms(side_effect_start));
            report
                .outcome
                .fallback(FallbackStage::SkipSideEffects, error.to_string());
            return FastPath::FallBack;
        }
    };
    // Point of no return: the skip's side effects are done.
    report.metrics.skip_side_effect_ms = Some(elapsed_ms(side_effect_start));
    report.skip_side_effect_strategy = cleanup_output.cache_strategy.clone();
    let state = match (
        gathered.db_state.clone(),
        gathered.recurring_gate.plan.clone(),
        gathered.recurring_gate.runtime_state.clone(),
    ) {
        (Some(current_db_state), Some(recurring_plan), Some(runtime_state)) => Some(
            State::new_after_skip(
                gathered.manifest.clone(),
                Some(current_db_state),
                recurring_plan,
                runtime_state,
                gathered.state.as_ref(),
            )
            .with_baselines(capture_baselines(root, &gathered.manifest)),
        ),
        _ => None,
    };
    report.outcome.kind = OutcomeKind::Skipped;
    complete_fast_path(context, report, state, cached_output, &cleanup_output);
    FastPath::Completed
}

/// Runs the recurring handlers the plan marks dirty through the bridge. False (with the
/// fallback recorded) when it failed; some handlers may have run, and native Magento is the
/// fail-closed completion path for partial bridge failures.
fn run_skip_bridge(context: &RunContext<'_>, report: &mut RunReport) -> bool {
    let Some(plan) = context.gathered.recurring_gate.plan.as_ref() else {
        return false;
    };
    let recurring_execute_start = Instant::now();
    let result = execute_recurring_handlers(context.root, plan);
    report.metrics.recurring_execute_ms = Some(elapsed_ms(recurring_execute_start));
    match result {
        Ok(result) => {
            report.recurring_executor_result = Some(result);
            true
        }
        Err(error) => {
            report.recurring_executor_error = Some(format!(
                "recurring executor failed; executing native setup:upgrade: {error}"
            ));
            report
                .outcome
                .fallback(FallbackStage::RecurringExecutor, error.to_string());
            false
        }
    }
}

/// The shared end of a skip or selective run, after the point of no return: record the trusted
/// state (if there is one to record), write the report, replay the output.
fn complete_fast_path(
    context: &RunContext<'_>,
    report: &mut RunReport,
    state: Option<State>,
    output: &NativeOutput,
    cleanup_output: &CleanupOutput,
) {
    if let Some(state) = state {
        record_state(context.root, report, state);
    }
    finish_report(context.root, report, context.total_start);
    if crate::native::is_quiet(&context.config.native_args) {
        return;
    }
    if context.config.keep_generated {
        replay_native_output(output, context.config.color);
    } else {
        replay_native_output_with_cleanup(output, &cleanup_output.messages, context.config.color);
    }
}

/// Runs native `setup:upgrade` and records the trusted state after success.
pub(crate) fn run_native_path(
    root: &Path,
    native_upgrade: &NativeUpgrade,
    previous_state: Option<&State>,
    report: &mut RunReport,
    total_start: Instant,
) -> Result<()> {
    report.native_executed = true;
    let native_start = Instant::now();
    let native_result = run_native_upgrade(root, native_upgrade);
    report.metrics.native_ms = Some(elapsed_ms(native_start));

    let native_output = match native_result {
        Ok(output) => output,
        Err(error) => {
            if let Error::NativeExit(code) = &error {
                report.native_exit_code = Some(*code);
            }
            report.native_error = Some(error.to_string());
            report.outcome.kind = OutcomeKind::NativeFailed;
            finish_report(root, report, total_start);
            return Err(error);
        }
    };
    report.native_exit_code = Some(0);
    report.outcome.kind = OutcomeKind::Native;

    // Point of no return: native succeeded. Everything below is bookkeeping.
    let (successful_manifest, successful_db_state) =
        capture_after_success(root, report, "native setup:upgrade");

    if let Some(successful_manifest) = successful_manifest {
        let baselines = capture_baselines(root, &successful_manifest);
        record_state(
            root,
            report,
            State::new_after_native(
                successful_manifest,
                successful_db_state,
                // A quiet run printed nothing; keep the earlier recording as the replay source.
                (!native_upgrade.is_quiet()).then_some(native_output),
                previous_state,
            )
            .with_baselines(baselines),
        );
    }

    finish_report(root, report, total_start);
    Ok(())
}

/// Rebuilds the manifest and probes the DB after successful work, for the new trusted state.
/// Failures are warnings (`what` names the work that succeeded): no manifest means no state
/// write, no DB state means a state without one.
fn capture_after_success(
    root: &Path,
    report: &mut RunReport,
    what: &str,
) -> (Option<Manifest>, Option<DbState>) {
    let post_manifest_start = Instant::now();
    let manifest = match build_manifest(root) {
        Ok(manifest) => Some(manifest),
        Err(error) => {
            warn(
                report,
                format!("{what} succeeded, but se-updater could not rebuild the manifest, so state.json is not updated: {error}"),
            );
            None
        }
    };
    report.metrics.post_native_manifest_ms = Some(elapsed_ms(post_manifest_start));

    let post_db_start = Instant::now();
    let db_state = match db::read_db_state(root) {
        Ok(db_state) => Some(db_state),
        Err(error) => {
            let message =
                format!("{what} succeeded, but se-updater could not capture DB state: {error}");
            report.state_capture_error = Some(message.clone());
            warn(report, message);
            None
        }
    };
    report.metrics.post_native_db_probe_ms = Some(elapsed_ms(post_db_start));
    (manifest, db_state)
}

/// Baselines recorded with every successful state. A failure to read one only means a later
/// change of that input cannot be explained and runs native.
pub(crate) fn capture_baselines(root: &Path, manifest: &Manifest) -> state::Baselines {
    state::Baselines {
        composer_lock: composer_lock::read_lock_snapshot(root).ok().flatten(),
        config_inputs: recurring_runtime::recurring_config_inputs(root, manifest).ok(),
        config_files: config_files::read_config_files_snapshot(root).ok(),
    }
}

/// Enables metadata-only new modules, runs dirty recurring handlers through the bridge and
/// replays synthesized output. An error before the side effects completed falls back to native.
pub(crate) fn run_selective_metadata_path(
    context: &RunContext<'_>,
    cached_output: &NativeOutput,
    changed_plan: &ChangedPlan,
    report: &mut RunReport,
) -> Result<()> {
    let root = context.root;
    let (execution, recurring_plan, runtime_state) =
        enable_modules_and_plan(context, changed_plan, report)?;

    if has_handlers_to_execute(&recurring_plan) {
        let recurring_execute_start = Instant::now();
        let result = execute_recurring_handlers(root, &recurring_plan)?;
        report.metrics.recurring_execute_ms = Some(elapsed_ms(recurring_execute_start));
        report.recurring_executor_result = Some(result);
    }

    let output_start = Instant::now();
    let native_output =
        synthesize_native_output(cached_output, &execution.module_order, &recurring_plan)?;
    report.metrics.selective_output_ms = Some(elapsed_ms(output_start));

    let side_effect_start = Instant::now();
    let cleanup_output = run_skip_side_effects(root, context.config.keep_generated)?;
    report.metrics.skip_side_effect_ms = Some(elapsed_ms(side_effect_start));
    report.skip_side_effect_strategy = cleanup_output.cache_strategy.clone();

    // Point of no return: modules are enabled and side effects completed. Everything below is
    // bookkeeping; failures are warnings and the selective outcome stands.
    report.outcome.kind = OutcomeKind::Selective;

    let (successful_manifest, successful_db_state) =
        capture_after_success(root, report, "selective setup");
    let state = successful_manifest.map(|successful_manifest| {
        let baselines = capture_baselines(root, &successful_manifest);
        State::new_after_selective(
            successful_manifest,
            successful_db_state,
            native_output.clone(),
            recurring_plan,
            runtime_state,
            context.gathered.state.as_ref(),
        )
        .with_baselines(baselines)
    });
    complete_fast_path(context, report, state, &native_output, &cleanup_output);
    Ok(())
}

/// Enables the modules, then plans the recurring handlers afresh for the new module set.
fn enable_modules_and_plan(
    context: &RunContext<'_>,
    changed_plan: &ChangedPlan,
    report: &mut RunReport,
) -> Result<(
    crate::selective_executor::SelectiveMetadataExecution,
    RecurringPlan,
    RecurringRuntimeState,
)> {
    let root = context.root;
    let selective_execute_start = Instant::now();
    let execution = execute_metadata_only_modules(root, changed_plan)?;
    report.metrics.selective_execute_ms = Some(elapsed_ms(selective_execute_start));
    report.selective_executor_result = Some(execution.result.clone());

    let recurring_gate =
        read_recurring(root, &context.gathered.manifest, None, "selective_executor");
    report.metrics.recurring_runtime_ms = recurring_gate.runtime_ms;
    report.metrics.recurring_plan_ms = recurring_gate.plan_ms;
    report.recurring_runtime_state = recurring_gate.runtime_state.clone();
    report.recurring_plan = recurring_gate.plan.clone();
    report.recurring_plan_source = recurring_gate.plan_source.clone();
    report.recurring_plan_error = recurring_gate.error.clone();
    if let Some(error) = recurring_gate.error {
        return Err(Error::SelectiveExecutorUnsupported(format!(
            "recurring plan failed after selective module enable: {error}"
        )));
    }

    let recurring_plan = recurring_gate.plan.ok_or_else(|| {
        Error::SelectiveExecutorUnsupported(
            "recurring plan was unavailable after selective module enable".to_string(),
        )
    })?;
    let runtime_state = recurring_gate.runtime_state.ok_or_else(|| {
        Error::SelectiveExecutorUnsupported(
            "recurring runtime state was unavailable after selective module enable".to_string(),
        )
    })?;
    if recurring_plan.has_blockers() && !can_execute_plan(&recurring_plan) {
        return Err(Error::SelectiveExecutorUnsupported(
            "recurring plan has blockers after selective module enable".to_string(),
        ));
    }
    Ok((execution, recurring_plan, runtime_state))
}

pub(crate) const DOCTOR_HINT: &str = "run `se-updater doctor` to check var/se-updater";

/// Records a warning for bookkeeping that failed after the upgrade work was done. The run
/// still succeeds: an unwritten state leaves the previous trusted state in place, so the next
/// run decides against older state (it either still matches or goes native).
pub(crate) fn warn(report: &mut RunReport, message: String) {
    eprintln!("warning: {message}");
    report.outcome.warnings.push(message);
}

/// Writes the trusted state after successful work; a failure is a warning.
pub(crate) fn record_state(root: &Path, report: &mut RunReport, state: State) {
    let state_write_start = Instant::now();
    match write_state(root, &state) {
        Ok(()) => report.state_updated = true,
        Err(error) => warn(
            report,
            format!("could not write state.json, the previous trusted state is kept: {error}; {DOCTOR_HINT}"),
        ),
    }
    report.metrics.state_write_ms = Some(elapsed_ms(state_write_start));
}

/// Writes last-decision.json and appends to history.jsonl. Never fails the run.
pub(crate) fn finish_report(root: &Path, report: &mut RunReport, total_start: Instant) {
    report.metrics.total_ms = Some(elapsed_ms(total_start));
    report.cap_error_text();
    if let Err(error) = write_last_decision(root, report) {
        warn(
            report,
            format!("could not write last-decision.json: {error}; {DOCTOR_HINT}"),
        );
    }
    if let Err(error) = append_history(root, report) {
        eprintln!("warning: could not append to history.jsonl: {error}; {DOCTOR_HINT}");
    }
}

pub(crate) fn load_state_for_decision(root: &Path) -> (Option<State>, Option<String>) {
    match load_state(root) {
        Ok(state) => (state, None),
        Err(error) => (None, Some(error.to_string())),
    }
}

pub(crate) fn probe_db_state_for_decision(root: &Path) -> (Option<DbState>, Option<String>) {
    match db::read_db_state(root) {
        Ok(db_state) => (Some(db_state), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

pub(crate) fn elapsed_ms(start: Instant) -> u128 {
    start.elapsed().as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changed_plan::ChangedPlanRecommendation;
    use crate::decision::DecisionReason;
    use crate::decision::{Decision, DecisionAction};
    use crate::manifest::{Manifest, ManifestStats};
    use crate::recurring::{RecurringAction, RecurringKind, RecurringSummary};
    use crate::recurring::{RecurringHandler, RecurringPlan};
    use crate::recurring_runtime::RecurringRuntimeSection;
    use crate::recurring_runtime::RecurringRuntimeState;
    use crate::report::Operation;
    use crate::*;

    #[test]
    fn cached_recurring_plan_reuses_plan_when_runtime_matches() {
        let runtime = runtime_state("runtime-a", "profile-a", 1);
        let plan = recurring_plan("Magento_MessageQueue", RecurringAction::RequiresNative);
        let state = state_with_recurring(plan.clone(), runtime.clone());

        let cached = cached_recurring_plan(Some(&state), &runtime).expect("cached plan");

        assert_eq!(cached.handlers[0].module, plan.handlers[0].module);
    }

    #[test]
    fn cached_recurring_plan_rejects_runtime_mismatch() {
        let runtime = runtime_state("runtime-a", "profile-a", 1);
        let changed_runtime = runtime_state("runtime-b", "profile-a", 1);
        let plan = recurring_plan("Magento_MessageQueue", RecurringAction::RequiresNative);
        let state = state_with_recurring(plan, runtime);

        assert!(cached_recurring_plan(Some(&state), &changed_runtime).is_none());
    }

    #[test]
    fn cached_recurring_plan_rejects_profile_payload_mismatch() {
        let runtime = runtime_state("runtime-a", "profile-a", 1);
        let changed_runtime = runtime_state("runtime-a", "profile-b", 1);
        let plan = recurring_plan("Magento_MessageQueue", RecurringAction::RequiresNative);
        let state = state_with_recurring(plan, runtime);

        assert!(cached_recurring_plan(Some(&state), &changed_runtime).is_none());
    }

    #[test]
    fn cached_recurring_plan_rejects_contract_mismatch() {
        let runtime = runtime_state("runtime-a", "profile-a", 1);
        let changed_runtime = runtime_state("runtime-a", "profile-a", 2);
        let plan = recurring_plan("Magento_MessageQueue", RecurringAction::RequiresNative);
        let state = state_with_recurring(plan, runtime);

        assert!(cached_recurring_plan(Some(&state), &changed_runtime).is_none());
    }

    #[test]
    fn prime_config_forces_native_and_disables_selective() {
        let config = prime_run_config(
            PrimeCommand {
                keep_generated: true,
                lock_timeout: None,
                explain: false,
                dry_run: false,
                native_args: Vec::new(),
            },
            false,
        );

        assert_eq!(config.operation, Operation::Prime);
        assert!(config.force_native);
        assert!(!config.allow_selective);
        assert!(!config.monitor);
    }

    fn policy(config: &RunConfig) -> plan::Policy {
        run_policy(config, &native_upgrade_for(config))
    }

    fn no_gate() -> plan::GateView<'static> {
        plan::GateView {
            plan: None,
            error: None,
        }
    }

    /// One row per guard: every guard that fails turns the selective candidate into native.
    #[test]
    fn decide_table_for_selective_candidate() {
        let fixture = SelectiveFixture::new();
        let base = fixture.config();
        let mut no_baseline_db = fixture.state.clone();
        no_baseline_db.last_success_db_state = None;
        let mut no_cached_output = fixture.state.clone();
        no_cached_output.last_success_native_outputs.clear();
        let mut native_plan = fixture.plan.clone();
        native_plan.recommendation = ChangedPlanRecommendation::NativeFallback;
        let other_db = db_state("other-db");

        struct Row<'a> {
            name: &'a str,
            config: RunConfig,
            state: &'a State,
            db: Option<&'a DbState>,
            plan: &'a ChangedPlan,
            execute: plan::Execute,
            planned: PlannedPath,
            fallbacks: Vec<FallbackStage>,
        }
        let selective = plan::Execute::Selective {
            modules: vec!["Acme_Foo".to_string()],
        };
        let with = |change: &dyn Fn(&mut RunConfig)| {
            let mut config = base.clone();
            change(&mut config);
            config
        };
        let rows = vec![
            Row {
                name: "baseline qualifies",
                config: base.clone(),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: selective.clone(),
                planned: PlannedPath::Selective,
                fallbacks: vec![],
            },
            Row {
                name: "allow_selective=false",
                config: with(&|c| c.allow_selective = false),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "monitor",
                config: with(&|c| c.monitor = true),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "force_native",
                config: with(&|c| c.force_native = true),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "output-neutral native args (ece-tools)",
                config: with(&|c| {
                    c.native_args = vec![
                        "--no-interaction".to_string(),
                        "-vvv".to_string(),
                        "-q".to_string(),
                    ]
                }),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: selective.clone(),
                planned: PlannedPath::Selective,
                fallbacks: vec![],
            },
            Row {
                name: "neutral args plus one unsupported arg",
                config: with(&|c| {
                    c.native_args =
                        vec!["--no-interaction".to_string(), "--safe-mode=1".to_string()]
                }),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "extra native args",
                config: with(&|c| c.native_args = vec!["--safe-mode=1".to_string()]),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "DB mismatch",
                config: base.clone(),
                state: &fixture.state,
                db: Some(&other_db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "DB probe failed",
                config: base.clone(),
                state: &fixture.state,
                db: None,
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "no stored DB state",
                config: base.clone(),
                state: &no_baseline_db,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "native recommendation",
                config: base.clone(),
                state: &fixture.state,
                db: Some(&fixture.db),
                plan: &native_plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Native,
                fallbacks: vec![],
            },
            Row {
                name: "missing cached output",
                config: base.clone(),
                state: &no_cached_output,
                db: Some(&fixture.db),
                plan: &fixture.plan,
                execute: plan::Execute::Native,
                planned: PlannedPath::Selective,
                fallbacks: vec![FallbackStage::CachedOutputMissing],
            },
        ];

        for row in rows {
            let policy = policy(&row.config);
            let decided = plan::decide(
                &policy,
                fixture.decision.clone(),
                Some(row.state),
                row.db,
                Some(row.plan),
                no_gate(),
            );
            assert_eq!(decided.execute, row.execute, "{}", row.name);
            assert_eq!(decided.planned, row.planned, "{}", row.name);
            assert_eq!(
                decided
                    .fallbacks
                    .iter()
                    .map(|f| f.stage)
                    .collect::<Vec<_>>(),
                row.fallbacks,
                "{}",
                row.name
            );
            if row.config.monitor {
                assert_eq!(decided.decision.action, DecisionAction::MonitorOnly);
            }
        }
    }

    #[test]
    fn decide_table_for_skip_decisions() {
        let fixture = SelectiveFixture::new();
        let config = fixture.config();
        let policy = policy(&config);
        let skip = decision::evaluate(&manifest(), Some(&fixture.state), Some(&fixture.db), None);
        assert_eq!(skip.action, DecisionAction::Skip);
        let clean = recurring_plan("Magento_Indexer", RecurringAction::PredicateSkip);
        let dirty = recurring_plan("Magento_Indexer", RecurringAction::RequiresNative);
        let mut no_cached_output = fixture.state.clone();
        no_cached_output.last_success_native_outputs.clear();

        let decided = plan::decide(
            &policy,
            skip.clone(),
            Some(&fixture.state),
            Some(&fixture.db),
            None,
            plan::GateView {
                plan: Some(&clean),
                error: None,
            },
        );
        assert_eq!(
            decided.execute,
            plan::Execute::Skip {
                execute_recurring: false
            }
        );
        assert_eq!(decided.planned, PlannedPath::Skip);

        let decided = plan::decide(
            &policy,
            skip.clone(),
            Some(&fixture.state),
            Some(&fixture.db),
            None,
            plan::GateView {
                plan: Some(&dirty),
                error: None,
            },
        );
        assert_eq!(
            decided.execute,
            plan::Execute::Skip {
                execute_recurring: true
            }
        );

        let decided = plan::decide(
            &policy,
            skip.clone(),
            Some(&no_cached_output),
            Some(&fixture.db),
            None,
            plan::GateView {
                plan: Some(&clean),
                error: None,
            },
        );
        assert_eq!(decided.execute, plan::Execute::Native);
        assert_eq!(decided.planned, PlannedPath::Skip);
        assert_eq!(
            decided.fallbacks[0].stage,
            FallbackStage::CachedOutputMissing
        );

        let mut monitor = config.clone();
        monitor.monitor = true;
        let decided = plan::decide(
            &policy_for(&monitor),
            skip.clone(),
            Some(&fixture.state),
            Some(&fixture.db),
            None,
            plan::GateView {
                plan: Some(&clean),
                error: None,
            },
        );
        assert_eq!(decided.execute, plan::Execute::Native);
        assert_eq!(decided.decision.action, DecisionAction::MonitorOnly);

        // A failed recurring gate turns the skip into native before decide; decide records why.
        let gated = decision::recurring_setup_required(skip);
        let decided = plan::decide(
            &policy,
            gated,
            Some(&fixture.state),
            Some(&fixture.db),
            None,
            plan::GateView {
                plan: None,
                error: Some("planner failed"),
            },
        );
        assert_eq!(decided.execute, plan::Execute::Native);
        assert_eq!(decided.planned, PlannedPath::Native);
        assert_eq!(decided.fallbacks[0].stage, FallbackStage::RecurringGate);
    }

    fn policy_for(config: &RunConfig) -> plan::Policy {
        policy(config)
    }

    #[test]
    fn pre_gate_table_for_explained_skip() {
        let fixture = SelectiveFixture::new();
        let mut plan = fixture.plan.clone();
        plan.recommendation = ChangedPlanRecommendation::NoSetupChange;
        let explained = |config: &RunConfig, db: Option<&DbState>, plan: &ChangedPlan| {
            plan::pre_gate(
                &policy(config),
                fixture.decision.clone(),
                Some(&fixture.state),
                db,
                Some(plan),
            )
        };

        let gate = explained(&fixture.config(), Some(&fixture.db), &plan);
        assert_eq!(
            gate.decision.reason,
            DecisionReason::ManifestChangeExplained,
            "baseline qualifies"
        );
        assert_eq!(gate.decision.action, DecisionAction::Skip);
        assert_eq!(
            gate.decision.reason,
            DecisionReason::ManifestChangeExplained
        );
        assert!(!gate.force_replan, "no package code changed");

        let mut config = fixture.config();
        config.allow_selective = false;
        assert!(
            explained(&config, Some(&fixture.db), &plan).decision.reason
                != DecisionReason::ManifestChangeExplained,
            "allow_selective=false"
        );
        let mut config = fixture.config();
        config.monitor = true;
        assert!(
            explained(&config, Some(&fixture.db), &plan).decision.reason
                != DecisionReason::ManifestChangeExplained,
            "monitor"
        );
        let mut config = fixture.config();
        config.force_native = true;
        assert!(
            explained(&config, Some(&fixture.db), &plan).decision.reason
                != DecisionReason::ManifestChangeExplained,
            "force_native"
        );
        let mut config = fixture.config();
        config.native_args = vec!["--safe-mode=1".to_string()];
        assert!(
            explained(&config, Some(&fixture.db), &plan).decision.reason
                != DecisionReason::ManifestChangeExplained,
            "extra native args"
        );
        let mut config = fixture.config();
        config.native_args = vec!["-n".to_string(), "--verbose".to_string()];
        assert_eq!(
            explained(&config, Some(&fixture.db), &plan).decision.reason,
            DecisionReason::ManifestChangeExplained,
            "output-neutral native args keep the explained skip"
        );
        assert!(
            explained(&fixture.config(), Some(&db_state("other")), &plan)
                .decision
                .reason
                != DecisionReason::ManifestChangeExplained,
            "DB mismatch"
        );
        assert!(
            explained(&fixture.config(), None, &plan).decision.reason
                != DecisionReason::ManifestChangeExplained,
            "DB probe failed"
        );
        let not_explained = explained(&fixture.config(), Some(&fixture.db), &fixture.plan);
        assert!(
            not_explained.decision.reason != DecisionReason::ManifestChangeExplained,
            "selective candidate is not an explained skip"
        );
        assert_eq!(
            not_explained.decision.action,
            DecisionAction::NativeFallback
        );

        let mut lock_plan = plan.clone();
        lock_plan.composer_lock = Some(changed_plan::ComposerLockExplanation {
            explained: true,
            packages: Vec::new(),
            blockers: Vec::new(),
        });
        assert!(
            !plan::explained_change_touches_code(&lock_plan),
            "metadata-only keeps the plan cache"
        );
        lock_plan
            .composer_lock
            .as_mut()
            .expect("lock")
            .packages
            .push(changed_plan::ExplainedPackageChange {
                package: "acme/module".to_string(),
                change: "updated".to_string(),
                package_type: "magento2-module".to_string(),
                verdict: changed_plan::PackageVerdict::NoSetupChange,
                reason: "test".to_string(),
            });
        assert!(
            plan::explained_change_touches_code(&lock_plan),
            "updated module forces a replan"
        );
        assert!(
            explained(&fixture.config(), Some(&fixture.db), &lock_plan).force_replan,
            "the forced replan survives the move into decide"
        );
    }

    fn minimal_root() -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        write(
            root,
            "app/etc/config.php",
            "<?php return ['modules' => []];\n",
        );
        write(root, "app/etc/env.php", "<?php return [];\n");
        write(root, "composer.lock", "{}\n");
        write(root, "bin/magento", "<?php exit(0);\n");
        temp
    }

    fn upgrade_config(dry_run: bool, lock_timeout: Option<u64>) -> RunConfig {
        RunConfig {
            operation: Operation::Upgrade,
            color: false,
            keep_generated: true,
            monitor: false,
            force_native: false,
            explain: false,
            dry_run,
            allow_selective: true,
            lock_timeout,
            skip_notice: false,
            native_args: Vec::new(),
        }
    }

    #[test]
    fn dry_run_does_not_wait_for_a_held_lock() {
        let temp = minimal_root();
        let root = temp.path().canonicalize().expect("canonical root");
        let _held = SetupLock::acquire(&root).expect("hold lock");

        let start = std::time::Instant::now();
        run_upgrade(root.clone(), upgrade_config(true, None)).expect("dry-run");

        assert!(start.elapsed() < std::time::Duration::from_secs(30));
        assert!(
            !state::last_decision_path(&root).exists(),
            "a contended dry-run must not write a report"
        );
    }

    #[test]
    fn uncontended_dry_run_still_writes_its_report() {
        let temp = minimal_root();
        let root = temp.path().canonicalize().expect("canonical root");

        run_upgrade(root.clone(), upgrade_config(true, None)).expect("dry-run");

        let report: serde_json::Value = serde_json::from_slice(
            &std::fs::read(state::last_decision_path(&root)).expect("report"),
        )
        .expect("report json");
        assert_eq!(report["outcome"]["kind"], serde_json::json!("planned_only"));
        assert_eq!(report["outcome"]["planned"], serde_json::json!("native"));
        assert_eq!(report["native_executed"], serde_json::json!(false));
    }

    #[test]
    fn successful_native_run_records_native_outcome() {
        if std::process::Command::new("php")
            .arg("-v")
            .output()
            .is_err()
        {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = minimal_root();
        let root = temp.path().canonicalize().expect("canonical root");
        let mut config = upgrade_config(false, None);
        config.force_native = true;

        run_upgrade(root.clone(), config).expect("native run");

        let report: serde_json::Value = serde_json::from_slice(
            &std::fs::read(state::last_decision_path(&root)).expect("report"),
        )
        .expect("report json");
        assert_eq!(report["outcome"]["kind"], serde_json::json!("native"));
        assert_eq!(report["outcome"]["planned"], serde_json::json!("native"));
        assert_eq!(report["native_executed"], serde_json::json!(true));
        // No database in the temp root: the post-native DB capture is a recorded warning.
        assert_eq!(
            report["outcome"]["warnings"].as_array().map(Vec::len),
            Some(1),
            "{}",
            report["outcome"]
        );
    }

    #[test]
    fn real_run_gives_up_after_lock_timeout() {
        let temp = minimal_root();
        let root = temp.path().canonicalize().expect("canonical root");
        let _held = SetupLock::acquire(&root).expect("hold lock");

        let result = run_upgrade(root.clone(), upgrade_config(false, Some(1)));

        assert!(
            matches!(result, Err(Error::LockTimeout { seconds: 1, .. })),
            "{result:?}"
        );
        assert!(!state::last_decision_path(&root).exists());
    }

    #[test]
    fn native_success_survives_unwritable_state_and_report() {
        if std::process::Command::new("php")
            .arg("-v")
            .output()
            .is_err()
        {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = minimal_root();
        let root = temp.path().canonicalize().expect("canonical root");
        // Directories where the files should be make both writes fail.
        std::fs::create_dir_all(state::state_path(&root)).expect("state dir");
        std::fs::create_dir_all(state::last_decision_path(&root)).expect("report dir");
        let mut config = upgrade_config(false, None);
        config.force_native = true;

        run_upgrade(root.clone(), config).expect("native success must not fail the run");

        let history = state::read_history(&root, 1).expect("history");
        let entry = history.last().expect("history entry");
        assert_eq!(entry["outcome"]["kind"], serde_json::json!("native"));
        assert_eq!(entry["state_updated"], serde_json::json!(false));
        let warnings = entry["outcome"]["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .map(|warning| warning.as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("could not write state.json")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("could not write last-decision.json")),
            "{warnings:?}"
        );
    }

    #[test]
    fn record_state_failure_is_a_warning() {
        let temp = minimal_root();
        let root = temp.path().canonicalize().expect("canonical root");
        std::fs::create_dir_all(state::state_path(&root)).expect("state dir");
        let mut report = RunReport::new(
            Operation::Upgrade,
            false,
            false,
            false,
            true,
            true,
            None,
            Vec::new(),
            decision::evaluate(&manifest(), None, None, None),
            RunMetrics::default(),
        );

        record_state(
            &root,
            &mut report,
            State::new(manifest(), Some(db_state("db"))),
        );

        assert!(!report.state_updated);
        assert_eq!(report.outcome.warnings.len(), 1);
        assert!(report.metrics.state_write_ms.is_some());
    }

    /// Runs the executor exactly as run_upgrade does (fast path, then the single native edge)
    /// for a forced plan, against a temp root whose fast paths cannot succeed.
    fn execute_forced_plan(execute: plan::Execute, planned: PlannedPath) -> (RunReport, usize) {
        let fixture = SelectiveFixture::new();
        let root = fixture._temp.path().canonicalize().expect("canonical root");
        write(
            &root,
            "app/etc/config.php",
            "<?php return ['modules' => []];\n",
        );
        write(&root, "app/etc/env.php", "<?php return [];\n");
        write(&root, "composer.lock", "{}\n");
        write(
            &root,
            "bin/magento",
            "<?php file_put_contents(__DIR__ . '/../native-runs', 'x', FILE_APPEND); exit(0);\n",
        );
        let config = fixture.config();
        let gathered = Gathered {
            manifest: manifest(),
            state: Some(fixture.state.clone()),
            state_load_error: None,
            db_state: Some(fixture.db.clone()),
            changed_plan: Some(fixture.plan.clone()),
            recurring_gate: RecurringGateResult::from_read(
                fixture.decision.clone(),
                RecurringRead {
                    plan: Some(recurring_plan(
                        "Magento_Indexer",
                        RecurringAction::RequiresNative,
                    )),
                    ..Default::default()
                },
            ),
            run_plan: plan::RunPlan {
                decision: fixture.decision.clone(),
                planned,
                execute,
                fallbacks: Vec::new(),
            },
            metrics: RunMetrics::default(),
        };
        let mut report = RunReport::new(
            Operation::Upgrade,
            false,
            false,
            false,
            true,
            true,
            None,
            Vec::new(),
            fixture.decision.clone(),
            RunMetrics::default(),
        );
        report.outcome.planned = planned;
        let start = Instant::now();
        let context = RunContext {
            root: &root,
            config: &config,
            gathered: &gathered,
            total_start: start,
        };
        match try_fast_path(&context, &mut report) {
            FastPath::Completed => {}
            FastPath::FallBack => run_native_path(
                &root,
                &NativeUpgrade {
                    php: php::PhpBinary::default(),
                    keep_generated: true,
                    color: false,
                    extra_args: Vec::new(),
                },
                gathered.state.as_ref(),
                &mut report,
                start,
            )
            .expect("native run"),
        }
        let runs = std::fs::read_to_string(root.join("native-runs"))
            .map(|runs| runs.len())
            .unwrap_or(0);
        (report, runs)
    }

    fn assert_single_fallback(report: &RunReport, runs: usize, stage: FallbackStage) {
        assert_eq!(runs, 1, "exactly one native run");
        assert_eq!(report.outcome.kind, OutcomeKind::Native);
        assert_eq!(
            report
                .outcome
                .fallbacks
                .iter()
                .map(|f| f.stage)
                .collect::<Vec<_>>(),
            vec![stage]
        );
        assert!(report.native_executed);
        assert!(
            report.state_capture_error.is_none()
                || report
                    .state_capture_error
                    .as_deref()
                    .is_some_and(|error| error.contains("could not capture DB state")),
            "state_capture_error is only for state capture: {:?}",
            report.state_capture_error
        );
    }

    #[test]
    fn selective_failure_falls_back_to_one_native_run() {
        if std::process::Command::new("php")
            .arg("-v")
            .output()
            .is_err()
        {
            eprintln!("skipping: php is not available");
            return;
        }
        let (report, runs) = execute_forced_plan(
            plan::Execute::Selective {
                modules: vec!["Acme_Foo".to_string()],
            },
            PlannedPath::Selective,
        );
        assert_eq!(report.outcome.planned, PlannedPath::Selective);
        assert_single_fallback(&report, runs, FallbackStage::SelectiveExecutor);
    }

    #[test]
    fn recurring_executor_failure_falls_back_to_one_native_run() {
        if std::process::Command::new("php")
            .arg("-v")
            .output()
            .is_err()
        {
            eprintln!("skipping: php is not available");
            return;
        }
        let (report, runs) = execute_forced_plan(
            plan::Execute::Skip {
                execute_recurring: true,
            },
            PlannedPath::Skip,
        );
        assert_eq!(report.outcome.planned, PlannedPath::Skip);
        assert!(report.recurring_executor_error.is_some());
        assert_single_fallback(&report, runs, FallbackStage::RecurringExecutor);
    }

    #[test]
    fn skip_side_effect_failure_falls_back_to_one_native_run() {
        if std::process::Command::new("php")
            .arg("-v")
            .output()
            .is_err()
        {
            eprintln!("skipping: php is not available");
            return;
        }
        let (report, runs) = execute_forced_plan(
            plan::Execute::Skip {
                execute_recurring: false,
            },
            PlannedPath::Skip,
        );
        assert_eq!(report.outcome.planned, PlannedPath::Skip);
        assert_single_fallback(&report, runs, FallbackStage::SkipSideEffects);
    }

    #[test]
    fn skip_notice_mode_resolves_like_color() {
        assert!(SkipNoticeMode::Auto.resolve(true));
        assert!(!SkipNoticeMode::Auto.resolve(false));
        assert!(SkipNoticeMode::Always.resolve(false));
        assert!(!SkipNoticeMode::Never.resolve(true));
    }

    #[test]
    fn skip_notice_only_for_skip_and_selective_outcomes() {
        let mut report = RunReport::new(
            Operation::Upgrade,
            false,
            false,
            false,
            true,
            true,
            None,
            Vec::new(),
            decision::evaluate(&manifest(), None, None, None),
            RunMetrics::default(),
        );
        for (kind, expected) in [
            (OutcomeKind::Skipped, true),
            (OutcomeKind::Selective, true),
            (OutcomeKind::Native, false),
            (OutcomeKind::NativeFailed, false),
            (OutcomeKind::PlannedOnly, false),
        ] {
            report.outcome.kind = kind;
            assert_eq!(skip_notice(&report).is_some(), expected, "{kind:?}");
        }
        report.outcome.kind = OutcomeKind::Skipped;
        let notice = skip_notice(&report).expect("notice");
        assert!(notice.contains("was not run"), "{notice}");
        assert!(!notice.contains('\n'), "one line");
    }

    #[test]
    fn non_magento_root_gets_no_var_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical root");

        let result = run_upgrade(root.clone(), upgrade_config(true, None));
        assert!(
            matches!(result, Err(Error::NotMagentoRoot(_))),
            "{result:?}"
        );
        let report = crate::doctor::run_doctor(&root, false);
        assert!(!report.ok);

        assert!(
            !root.join("var").exists(),
            "nothing may be created outside a Magento root"
        );
    }

    #[test]
    fn exit_code_preserves_native_code() {
        assert_eq!(exit_code(&Error::NativeExit(3)), 3);
        assert_eq!(exit_code(&Error::NativeExit(255)), 255);
        assert_eq!(exit_code(&Error::NativeExit(0)), 1);
        assert_eq!(
            exit_code(&Error::Io {
                path: PathBuf::from("x"),
                source: std::io::Error::other("boom"),
            }),
            1
        );
    }

    #[test]
    fn native_failure_leaves_state_untouched() {
        if std::process::Command::new("php")
            .arg("-v")
            .output()
            .is_err()
        {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical root");
        write(
            &root,
            "bin/magento",
            "<?php fwrite(STDERR, \"native failed\\n\"); exit(3);\n",
        );
        write(
            &root,
            "app/etc/config.php",
            "<?php return ['modules' => []];\n",
        );
        write(&root, "app/etc/env.php", "<?php return [];\n");
        write(&root, "composer.lock", "{}\n");

        let mut previous = State::new(manifest(), Some(db_state("baseline")));
        previous.last_success_native_outputs = vec![NativeOutput {
            keep_generated: true,
            stdout: "cached".to_string(),
            stderr: String::new(),
            ..Default::default()
        }];
        state::write_state(&root, &previous).expect("seed state");
        let before = std::fs::read(state::state_path(&root)).expect("state before");

        let result = run_upgrade(
            root.clone(),
            RunConfig {
                operation: Operation::Upgrade,
                color: false,
                keep_generated: true,
                monitor: false,
                force_native: false,
                explain: false,
                dry_run: false,
                allow_selective: true,
                lock_timeout: None,
                skip_notice: false,
                native_args: Vec::new(),
            },
        );

        assert!(matches!(result, Err(Error::NativeExit(3))), "{result:?}");
        let after = std::fs::read(state::state_path(&root)).expect("state after");
        assert_eq!(
            before, after,
            "state.json must not change when native fails"
        );
        let report: serde_json::Value = serde_json::from_slice(
            &std::fs::read(state::last_decision_path(&root)).expect("report"),
        )
        .expect("report json");
        assert_eq!(report["native_exit_code"], serde_json::json!(3));
        assert_eq!(report["schema_version"], serde_json::json!(5));
        assert_eq!(report["native_executed"], serde_json::json!(true));
        assert_eq!(
            report["outcome"]["kind"],
            serde_json::json!("native_failed")
        );
        assert_eq!(report["state_updated"], serde_json::json!(false));
    }

    struct SelectiveFixture {
        _temp: tempfile::TempDir,
        state: State,
        db: DbState,
        decision: Decision,
        plan: ChangedPlan,
    }

    impl SelectiveFixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            write(
                temp.path(),
                "app/code/Acme/Foo/etc/module.xml",
                "<config><module name=\"Acme_Foo\"/></config>",
            );
            let db = db_state("baseline");
            let mut state = State::new(manifest(), Some(db.clone()));
            state.last_success_native_outputs = vec![NativeOutput {
                keep_generated: true,
                stdout: "cached".to_string(),
                ..Default::default()
            }];
            let mut current = manifest();
            current.manifest_hash = "changed".to_string();
            current.entries = vec![
                manifest::ManifestEntry {
                    path: "app/code/Acme/Foo/registration.php".to_string(),
                    kind: manifest::ManifestEntryKind::ModuleRegistration,
                    size: 1,
                    blake3: "a".to_string(),
                },
                manifest::ManifestEntry {
                    path: "app/code/Acme/Foo/etc/module.xml".to_string(),
                    kind: manifest::ManifestEntryKind::ModuleDeclaration,
                    size: 1,
                    blake3: "b".to_string(),
                },
            ];
            let decision = decision::evaluate(&current, Some(&state), Some(&db), None);
            assert_eq!(decision.reason, DecisionReason::ManifestChanged);
            let plan = build_changed_plan(temp.path(), &current, Some(&state));
            assert_eq!(
                plan.recommendation,
                ChangedPlanRecommendation::CandidateSelectiveFastPath
            );
            Self {
                _temp: temp,
                state,
                db,
                decision,
                plan,
            }
        }

        fn config(&self) -> RunConfig {
            RunConfig {
                operation: Operation::Upgrade,
                color: false,
                keep_generated: true,
                monitor: false,
                force_native: false,
                explain: false,
                dry_run: false,
                allow_selective: true,
                lock_timeout: None,
                skip_notice: false,
                native_args: Vec::new(),
            }
        }
    }

    fn db_state(hash: &str) -> DbState {
        let snapshot = |table: &str| db::DbTableSnapshot {
            table: table.to_string(),
            rows: 0,
            hash: hash.to_string(),
        };
        DbState {
            schema_version: 1,
            captured_at_unix: 1,
            hash: hash.to_string(),
            connection: db::DbConnectionFingerprint {
                resource: "default".to_string(),
                database: "magento".to_string(),
                table_prefix: String::new(),
            },
            setup_module: snapshot("setup_module"),
            patch_list: snapshot("patch_list"),
        }
    }

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, contents).expect("write");
    }

    fn state_with_recurring(plan: RecurringPlan, runtime: RecurringRuntimeState) -> State {
        State {
            schema_version: state::STATE_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            updated_at_unix: 1,
            last_success_manifest: manifest(),
            last_success_db_state: None,
            last_success_native_output: None,
            last_success_native_outputs: Vec::new(),
            last_success_recurring_plan: Some(plan),
            last_success_recurring_runtime_state: Some(runtime),
            last_success_composer_lock: None,
            last_success_config_inputs: None,
            last_success_config_files: None,
        }
    }

    fn manifest() -> Manifest {
        Manifest {
            schema_version: manifest::MANIFEST_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            generated_at_unix: 1,
            root: "/tmp/magento".to_string(),
            manifest_hash: "manifest".to_string(),
            entries: Vec::new(),
            missing_required: Vec::new(),
            stats: ManifestStats {
                entries: 0,
                missing_required: 0,
                bytes_hashed: 0,
            },
        }
    }

    fn recurring_plan(module: &str, action: RecurringAction) -> RecurringPlan {
        RecurringPlan {
            schema_version: recurring::RECURRING_PLAN_SCHEMA_VERSION,
            captured_at_unix: 1,
            enabled_modules: 1,
            handlers: vec![RecurringHandler {
                module: module.to_string(),
                kind: RecurringKind::Schema,
                class_name: format!("{}\\Setup\\Recurring", module.replace('_', "\\")),
                path: format!("vendor/{module}/Setup/Recurring.php"),
                action,
                predicate: None,
                reason: "test".to_string(),
                classification_elapsed_ms: None,
                profile: None,
            }],
            summary: RecurringSummary {
                handlers: 1,
                schema_handlers: 1,
                data_handlers: 0,
                predicate_skips: usize::from(action == RecurringAction::PredicateSkip),
                requires_native: usize::from(action == RecurringAction::RequiresNative),
                unknown: usize::from(action == RecurringAction::Unknown),
            },
        }
    }

    fn runtime_state(
        hash: &str,
        profile_hash: &str,
        contract_version: u32,
    ) -> RecurringRuntimeState {
        RecurringRuntimeState {
            schema_version: recurring_runtime::RECURRING_RUNTIME_SCHEMA_VERSION,
            predicate_contract_version: contract_version,
            captured_at_unix: 1,
            hash: hash.to_string(),
            profile_payload_hash: profile_hash.to_string(),
            config_inputs_hash: "config".to_string(),
            planner_contract_hash: "planner".to_string(),
            connection: db::DbConnectionFingerprint {
                resource: "default".to_string(),
                database: "magento".to_string(),
                table_prefix: "".to_string(),
            },
            sections: vec![RecurringRuntimeSection {
                name: "indexer_state".to_string(),
                missing: false,
                rows: 1,
                sha256: "section".to_string(),
            }],
        }
    }
}
