mod changed_plan;
mod cleanup;
mod composer_lock;
mod config_files;
mod db;
mod decision;
mod doctor;
mod error;
mod lock;
mod manifest;
mod native;
mod php;
mod plan;
#[cfg(test)]
mod predicate_tests;
mod recurring;
mod recurring_executor;
mod recurring_profiles;
mod recurring_runtime;
mod report;
mod rollout;
mod selective_executor;
mod state;
#[cfg(test)]
mod test_db;
mod util;

use changed_plan::{build_changed_plan, ChangedPlan};
use clap::{Args, Parser, Subcommand, ValueEnum};
use cleanup::run_skip_side_effects;
use db::DbState;
use decision::{Decision, DecisionAction};
use error::{Error, Result};
use lock::SetupLock;
use manifest::{build_manifest, Manifest};
use native::{
    replay_native_output, replay_native_output_with_cleanup, run_native_upgrade, NativeOutput,
    NativeUpgrade,
};
use recurring::{RecurringAction, RecurringHandler, RecurringPlan};
use recurring_executor::{can_execute_plan, execute_recurring_handlers, has_handlers_to_execute};
use recurring_profiles::{
    build_recurring_plan_with_profile_payload, build_recurring_plan_with_profiles,
    certify_profiles, recurring_profile_payload, ProfileCertification, ProfileCertificationStatus,
};
use recurring_runtime::{
    profile_payload_hash, read_recurring_runtime_state, RecurringRuntimeState, RuntimeKeyInputs,
};
use report::{FallbackStage, Operation, OutcomeKind, PlannedPath, RunMetrics, RunReport};
use selective_executor::{execute_metadata_only_modules, synthesize_native_output};
use state::{append_history, load_state, read_history, write_last_decision, write_state, State};
use std::path::{Path, PathBuf};
use std::time::Instant;
use util::normalize_path;

#[derive(Debug, Parser)]
#[command(name = "se-updater", version)]
#[command(about = "Magento setup:upgrade accelerator")]
struct Cli {
    #[arg(long, default_value = ".")]
    root: PathBuf,

    /// Colour Magento output like a terminal run of bin/magento. `auto` colours when stdout is a
    /// terminal and NO_COLOR is unset; wrappers that pipe our output pass always/never.
    #[arg(long, value_enum, default_value_t = ColorMode::Auto, global = true)]
    color: ColorMode,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Manifest(OutputCommand),
    DbState(OutputCommand),
    ChangedPlan(ChangedPlanCommand),
    Status(StatusCommand),
    Explain(StatusCommand),
    Upgrade(UpgradeCommand),
    Prime(PrimeCommand),
    History(HistoryCommand),
    Doctor(DoctorCommand),
    Rollout(RolloutCommand),
    RecurringPlan(RecurringPlanCommand),
    /// Validate recurring profiles and check each handler's certification against installed code.
    Profiles(StatusCommand),
}

#[derive(Debug, Args)]
struct OutputCommand {
    #[arg(long)]
    compact: bool,
}

#[derive(Debug, Args)]
struct RecurringPlanCommand {
    #[arg(long)]
    json: bool,
    /// Print the recurring runtime state (cache key) instead of the plan. Read-only.
    #[arg(long)]
    runtime: bool,
}

#[derive(Debug, Args)]
struct StatusCommand {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ChangedPlanCommand {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DoctorCommand {
    #[arg(long)]
    json: bool,

    #[arg(long)]
    require_state: bool,
}

#[derive(Debug, Args)]
struct UpgradeCommand {
    #[arg(long)]
    keep_generated: bool,

    #[arg(long)]
    monitor: bool,

    #[arg(long)]
    force_native: bool,

    #[arg(long)]
    explain: bool,

    #[arg(long)]
    dry_run: bool,

    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    allow_selective: bool,

    /// After a skip or selective run, say on stderr that native setup:upgrade did not run.
    /// Stdout is unchanged either way.
    #[arg(long, value_enum, default_value_t = SkipNoticeMode::Auto)]
    skip_notice: SkipNoticeMode,

    /// Give up (exit 1, no work done) after waiting this many seconds for another
    /// se-updater run to release the lock. Default: wait until it is released.
    #[arg(long, value_name = "SECONDS")]
    lock_timeout: Option<u64>,

    #[arg(last = true)]
    native_args: Vec<String>,
}

#[derive(Debug, Args)]
struct PrimeCommand {
    #[arg(long)]
    keep_generated: bool,

    /// Give up (exit 1, no work done) after waiting this many seconds for another
    /// se-updater run to release the lock. Default: wait until it is released.
    #[arg(long, value_name = "SECONDS")]
    lock_timeout: Option<u64>,

    #[arg(long)]
    explain: bool,

    #[arg(long)]
    dry_run: bool,

    #[arg(last = true)]
    native_args: Vec<String>,
}

#[derive(Debug, Args)]
struct HistoryCommand {
    #[arg(long, default_value_t = 20)]
    limit: usize,

    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct RolloutCommand {
    #[arg(long, default_value_t = 50)]
    limit: usize,

    #[arg(long, default_value_t = 3)]
    min_monitor_samples: usize,

    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SkipNoticeMode {
    Auto,
    Always,
    Never,
}

impl SkipNoticeMode {
    /// `auto` prints the notice only when stderr is a terminal, so logs and pipes stay
    /// unchanged. Wrappers that pipe our stderr (the companion module) pass always/never.
    fn resolve(self, stderr_is_terminal: bool) -> bool {
        match self {
            SkipNoticeMode::Always => true,
            SkipNoticeMode::Never => false,
            SkipNoticeMode::Auto => stderr_is_terminal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ColorMode {
    Auto,
    Always,
    Never,
}

impl ColorMode {
    fn resolve(self) -> bool {
        match self {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => {
                use std::io::IsTerminal;
                std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
                    && std::io::stdout().is_terminal()
            }
        }
    }
}

#[derive(Debug, Clone)]
struct RunConfig {
    operation: Operation,
    color: bool,
    keep_generated: bool,
    monitor: bool,
    force_native: bool,
    explain: bool,
    dry_run: bool,
    allow_selective: bool,
    lock_timeout: Option<u64>,
    skip_notice: bool,
    native_args: Vec<String>,
}

/// Prime always runs native Magento and never takes the selective path, so the state it
/// records is a trusted native baseline.
fn prime_run_config(command: PrimeCommand, color: bool) -> RunConfig {
    RunConfig {
        operation: Operation::Prime,
        color,
        keep_generated: command.keep_generated,
        monitor: false,
        force_native: true,
        explain: command.explain,
        dry_run: command.dry_run,
        allow_selective: false,
        lock_timeout: command.lock_timeout,
        skip_notice: false,
        native_args: command.native_args,
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(exit_code(&error));
    }
}

/// Process exit code for an error: Magento's own code when native
/// `setup:upgrade` failed, 1 for everything else (including a native child
/// killed by a signal, which `run_native_upgrade` reports as 1).
fn exit_code(error: &Error) -> i32 {
    match error {
        Error::NativeExit(code) if *code != 0 => *code,
        _ => 1,
    }
}

/// `SE_UPDATER_PHP`, when set and not empty, is the PHP binary for every embedded script and
/// for native setup:upgrade. The only place the variable is read.
fn php_binary_from_env() -> php::PhpBinary {
    match std::env::var(php::PHP_ENV) {
        Ok(path) if !path.is_empty() => php::PhpBinary {
            path,
            from_env: true,
        },
        _ => php::PhpBinary::default(),
    }
}

fn run() -> Result<()> {
    php::set_binary(php_binary_from_env());
    let cli = Cli::parse();
    let root = cli.root.canonicalize().unwrap_or(cli.root);
    let color = cli.color.resolve();

    match cli.command {
        Commands::Manifest(command) => {
            let manifest = build_manifest(&root)?;
            print_json(&manifest, command.compact)?;
        }
        Commands::DbState(command) => {
            let db_state = db::read_db_state(&root)?;
            print_json(&db_state, command.compact)?;
        }
        Commands::ChangedPlan(command) => {
            let manifest = build_manifest(&root)?;
            let (state, state_error) = load_state_for_decision(&root);
            let plan = build_changed_plan(&root, &manifest, state.as_ref());
            if command.json {
                print_json(&plan, false)?;
            } else {
                print_changed_plan(&plan);
                print_state_error(state_error.as_deref());
            }
        }
        Commands::Status(command) => {
            let gathered = gather_and_decide(&root, &default_upgrade_policy())?;
            if command.json {
                print_json(&gathered.run_plan.decision, false)?;
            } else {
                print_gathered(&gathered, false);
            }
        }
        Commands::Explain(command) => {
            let gathered = gather_and_decide(&root, &default_upgrade_policy())?;
            if command.json {
                print_json(&gathered.run_plan.decision, false)?;
            } else {
                print_gathered(&gathered, true);
            }
        }
        Commands::Upgrade(command) => run_upgrade(
            root,
            RunConfig {
                operation: Operation::Upgrade,
                color,
                keep_generated: command.keep_generated,
                monitor: command.monitor,
                force_native: command.force_native,
                explain: command.explain,
                dry_run: command.dry_run,
                allow_selective: command.allow_selective,
                lock_timeout: command.lock_timeout,
                skip_notice: command.skip_notice.resolve({
                    use std::io::IsTerminal;
                    std::io::stderr().is_terminal()
                }),
                native_args: command.native_args,
            },
        )?,
        Commands::Prime(command) => run_upgrade(root, prime_run_config(command, color))?,
        Commands::History(command) => print_history(&root, command)?,
        Commands::Doctor(command) => {
            let report = doctor::run_doctor(&root, command.require_state);
            if command.json {
                print_json(&report, false)?;
            } else {
                print_doctor(&report);
            }
        }
        Commands::Rollout(command) => print_rollout(&root, command)?,
        Commands::Profiles(command) => {
            let manifest = build_manifest(&root)?;
            let certifications = certify_profiles(&root, profiles_dir().as_deref(), &manifest)?;
            if command.json {
                print_json(&certifications, false)?;
            } else {
                print_profile_certifications(&certifications);
            }
            let uncertified = certifications
                .iter()
                .filter(|item| {
                    matches!(
                        item.status,
                        ProfileCertificationStatus::SourceMismatch
                            | ProfileCertificationStatus::PackageMismatch
                    )
                })
                .count();
            if uncertified > 0 {
                eprintln!("se-updater: {uncertified} profiled handler(s) are not certified for the installed code");
                std::process::exit(2);
            }
        }
        Commands::RecurringPlan(command) if command.runtime => {
            let manifest = build_manifest(&root)?;
            let profile_payload = recurring_profile_payload(&root, profiles_dir().as_deref())?;
            let key_inputs = RuntimeKeyInputs::collect(
                &root,
                &manifest,
                profile_payload_hash(profile_payload.as_deref()),
            )?;
            let runtime_state = read_recurring_runtime_state(&root, &key_inputs)?;
            if command.json {
                print_json(&runtime_state, false)?;
            } else {
                println!("schema_version: {}", runtime_state.schema_version);
                println!("hash: {}", runtime_state.hash);
                println!(
                    "profile_payload_hash: {}",
                    runtime_state.profile_payload_hash
                );
                println!("config_inputs_hash: {}", runtime_state.config_inputs_hash);
                println!(
                    "planner_contract_hash: {}",
                    runtime_state.planner_contract_hash
                );
                println!("sections:");
                for section in &runtime_state.sections {
                    println!(
                        "  - {}: rows={} missing={}",
                        section.name, section.rows, section.missing
                    );
                }
            }
        }
        Commands::RecurringPlan(command) => {
            let plan = build_recurring_plan_with_profiles(&root, profiles_dir().as_deref())?;
            if command.json {
                print_json(&plan, false)?;
            } else {
                print_recurring_plan(&plan);
            }
        }
    }

    Ok(())
}

/// Everything gathered and decided before execution. Gathering is read-only: nothing here
/// changes Magento, `state.json` or the run report.
struct Gathered {
    manifest: Manifest,
    state: Option<State>,
    state_load_error: Option<String>,
    db_state: Option<DbState>,
    changed_plan: Option<ChangedPlan>,
    recurring_gate: RecurringGateResult,
    run_plan: plan::RunPlan,
    metrics: RunMetrics,
}

/// Gathers inputs in two reads (base inputs, then the recurring gate, which needs the pure
/// pre-decision) and decides. Shared by `upgrade`, `prime`, `status` and `explain`.
fn gather_and_decide(root: &Path, policy: &plan::Policy) -> Result<Gathered> {
    let mut metrics = RunMetrics::default();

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
fn default_upgrade_policy() -> plan::Policy {
    plan::Policy {
        allow_selective: true,
        monitor: false,
        force_native: false,
        has_extra_args: false,
        keep_generated: false,
    }
}

fn run_upgrade(root: PathBuf, config: RunConfig) -> Result<()> {
    let total_start = Instant::now();

    let lock_start = Instant::now();
    // A dry run only reads, so it never waits: when another run holds the lock it still
    // computes and prints the decision, but writes no report.
    let setup_lock = if config.dry_run {
        SetupLock::try_acquire(&root)?
    } else {
        Some(SetupLock::acquire_with(
            &root,
            config.lock_timeout.map(std::time::Duration::from_secs),
            |path| eprintln!("se-updater: waiting for lock {}", normalize_path(path)),
        )?)
    };
    let lock_wait_ms = elapsed_ms(lock_start);
    if setup_lock.is_none() {
        eprintln!(
            "se-updater: another se-updater run is in progress ({}); dry-run decision computed without the lock and not recorded",
            normalize_path(&lock::lock_path(&root))
        );
    }

    let native_upgrade = NativeUpgrade {
        php: php::binary(),
        keep_generated: config.keep_generated,
        color: config.color,
        extra_args: config.native_args.clone(),
    };
    let policy = plan::Policy {
        allow_selective: config.allow_selective,
        monitor: config.monitor,
        force_native: config.force_native,
        has_extra_args: native_upgrade.has_extra_args(),
        keep_generated: config.keep_generated,
    };

    let mut gathered = gather_and_decide(&root, &policy)?;
    gathered.metrics.lock_wait_ms = Some(lock_wait_ms);

    let mut report = RunReport::new(
        config.operation,
        config.dry_run,
        config.monitor,
        config.force_native,
        config.keep_generated,
        config.allow_selective,
        setup_lock.as_ref().map(|lock| normalize_path(lock.path())),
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

    if config.explain || config.dry_run {
        print_gathered(&gathered, config.explain || config.dry_run);
    }

    if config.dry_run {
        let message = match &gathered.run_plan.execute {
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
        };
        report.outcome.kind = OutcomeKind::PlannedOnly;
        if setup_lock.is_some() {
            finish_report(&root, &mut report, total_start);
        }
        println!("{message}");
        return Ok(());
    }

    match try_fast_path(&root, &config, &gathered, &mut report, total_start) {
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

/// One stderr line after a skip or selective run, so a replay is not mistaken for a real
/// native run. `None` when native ran.
fn skip_notice(report: &RunReport) -> Option<String> {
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

enum FastPath {
    Completed,
    FallBack,
}

/// Runs a planned skip or selective path. Any failure before the point of no return records a
/// fallback and returns `FallBack`; the caller then runs native.
fn try_fast_path(
    root: &Path,
    config: &RunConfig,
    gathered: &Gathered,
    report: &mut RunReport,
    total_start: Instant,
) -> FastPath {
    let Some(cached_output) = gathered
        .state
        .as_ref()
        .and_then(|state| state.native_output_for(config.keep_generated))
    else {
        // decide() only plans a fast path with cached output; anything else is native.
        return FastPath::FallBack;
    };

    match &gathered.run_plan.execute {
        plan::Execute::Native => FastPath::FallBack,
        plan::Execute::Selective { .. } => {
            let Some(plan) = gathered.changed_plan.as_ref() else {
                return FastPath::FallBack;
            };
            let selective_execute_start = Instant::now();
            match run_selective_metadata_path(
                root,
                &gathered.manifest,
                config,
                cached_output,
                gathered.state.as_ref(),
                plan,
                report,
                total_start,
            ) {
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
        plan::Execute::Skip { execute_recurring } => {
            if *execute_recurring {
                let Some(plan) = gathered.recurring_gate.plan.as_ref() else {
                    return FastPath::FallBack;
                };
                let recurring_execute_start = Instant::now();
                let result = execute_recurring_handlers(root, plan);
                report.metrics.recurring_execute_ms = Some(elapsed_ms(recurring_execute_start));
                match result {
                    Ok(result) => report.recurring_executor_result = Some(result),
                    Err(error) => {
                        // Some handlers may have run; native Magento is the fail-closed
                        // completion path for partial bridge failures.
                        report.recurring_executor_error = Some(format!(
                            "recurring executor failed; executing native setup:upgrade: {error}"
                        ));
                        report
                            .outcome
                            .fallback(FallbackStage::RecurringExecutor, error.to_string());
                        return FastPath::FallBack;
                    }
                }
            }

            let side_effect_start = Instant::now();
            let cleanup_output = match run_skip_side_effects(root, config.keep_generated) {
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
            if let (Some(current_db_state), Some(recurring_plan), Some(runtime_state)) = (
                gathered.db_state.clone(),
                gathered.recurring_gate.plan.clone(),
                gathered.recurring_gate.runtime_state.clone(),
            ) {
                let baselines = capture_baselines(root, &gathered.manifest);
                record_state(
                    root,
                    report,
                    State::new_after_skip(
                        gathered.manifest.clone(),
                        Some(current_db_state),
                        recurring_plan,
                        runtime_state,
                        gathered.state.as_ref(),
                    )
                    .with_baselines(baselines),
                );
            }
            report.outcome.kind = OutcomeKind::Skipped;
            finish_report(root, report, total_start);
            if config.keep_generated {
                replay_native_output(cached_output, config.color);
            } else {
                replay_native_output_with_cleanup(
                    cached_output,
                    &cleanup_output.messages,
                    config.color,
                );
            }
            FastPath::Completed
        }
    }
}

/// Runs native `setup:upgrade` and records the trusted state after success.
fn run_native_path(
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
    let post_manifest_start = Instant::now();
    let successful_manifest = match build_manifest(root) {
        Ok(manifest) => Some(manifest),
        Err(error) => {
            warn(
                report,
                format!("native setup:upgrade succeeded, but se-updater could not rebuild the manifest, so state.json is not updated: {error}"),
            );
            None
        }
    };
    report.metrics.post_native_manifest_ms = Some(elapsed_ms(post_manifest_start));

    let post_db_start = Instant::now();
    let successful_db_state = match db::read_db_state(root) {
        Ok(db_state) => Some(db_state),
        Err(error) => {
            let message = format!(
                "native setup:upgrade succeeded, but se-updater could not capture DB state: {error}"
            );
            report.state_capture_error = Some(message.clone());
            warn(report, message);
            None
        }
    };
    report.metrics.post_native_db_probe_ms = Some(elapsed_ms(post_db_start));

    if let Some(successful_manifest) = successful_manifest {
        let baselines = capture_baselines(root, &successful_manifest);
        record_state(
            root,
            report,
            State::new_with_native_output(
                successful_manifest,
                successful_db_state,
                native_output,
                previous_state,
            )
            .with_baselines(baselines),
        );
    }

    finish_report(root, report, total_start);
    Ok(())
}

/// Decision, state error, recurring gate and changes, as `status`, `explain` and
/// `upgrade --explain` print them.
fn print_gathered(gathered: &Gathered, explain: bool) {
    let decision = &gathered.run_plan.decision;
    print_decision(decision);
    print_state_error(gathered.state_load_error.as_deref());
    print_recurring_gate(
        gathered.recurring_gate.plan.as_ref(),
        gathered.recurring_gate.error.as_deref(),
        explain,
    );
    if explain {
        print_changes(decision);
        if let Some(plan) = &gathered.changed_plan {
            print_changed_plan(plan);
        }
    }
}

/// Baselines recorded with every successful state. A failure to read one only means a later
/// change of that input cannot be explained and runs native.
fn capture_baselines(root: &Path, manifest: &Manifest) -> state::Baselines {
    state::Baselines {
        composer_lock: composer_lock::read_lock_snapshot(root).ok().flatten(),
        config_inputs: recurring_runtime::recurring_config_inputs(root, manifest).ok(),
        config_files: config_files::read_config_files_snapshot(root).ok(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_selective_metadata_path(
    root: &Path,
    manifest: &Manifest,
    config: &RunConfig,
    cached_output: &NativeOutput,
    previous_state: Option<&State>,
    changed_plan: &ChangedPlan,
    report: &mut RunReport,
    total_start: Instant,
) -> Result<()> {
    let selective_execute_start = Instant::now();
    let execution = execute_metadata_only_modules(root, changed_plan)?;
    report.metrics.selective_execute_ms = Some(elapsed_ms(selective_execute_start));
    report.selective_executor_result = Some(execution.result.clone());

    let recurring_gate = read_recurring(root, manifest, None, "selective_executor");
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
    let cleanup_output = run_skip_side_effects(root, config.keep_generated)?;
    report.metrics.skip_side_effect_ms = Some(elapsed_ms(side_effect_start));
    report.skip_side_effect_strategy = cleanup_output.cache_strategy.clone();

    // Point of no return: modules are enabled and side effects completed. Everything below is
    // bookkeeping; failures are warnings and the selective outcome stands.
    report.outcome.kind = OutcomeKind::Selective;

    let post_manifest_start = Instant::now();
    let successful_manifest = match build_manifest(root) {
        Ok(manifest) => Some(manifest),
        Err(error) => {
            warn(
                report,
                format!("selective setup succeeded, but se-updater could not rebuild the manifest, so state.json is not updated: {error}"),
            );
            None
        }
    };
    report.metrics.post_native_manifest_ms = Some(elapsed_ms(post_manifest_start));

    let post_db_start = Instant::now();
    let successful_db_state = match db::read_db_state(root) {
        Ok(db_state) => Some(db_state),
        Err(error) => {
            let message = format!(
                "selective setup succeeded, but se-updater could not capture DB state: {error}"
            );
            report.state_capture_error = Some(message.clone());
            warn(report, message);
            None
        }
    };
    report.metrics.post_native_db_probe_ms = Some(elapsed_ms(post_db_start));

    if let Some(successful_manifest) = successful_manifest {
        let baselines = capture_baselines(root, &successful_manifest);
        record_state(
            root,
            report,
            State::new_after_selective(
                successful_manifest,
                successful_db_state,
                native_output.clone(),
                recurring_plan,
                runtime_state,
                previous_state,
            )
            .with_baselines(baselines),
        );
    }

    finish_report(root, report, total_start);
    if config.keep_generated {
        replay_native_output(&native_output, config.color);
    } else {
        replay_native_output_with_cleanup(&native_output, &cleanup_output.messages, config.color);
    }

    Ok(())
}

/// Recurring plan, runtime state and timings. Shared by the recurring gate and the selective
/// executor; a failure is recorded in `error`, never returned.
#[derive(Debug, Default)]
struct RecurringRead {
    plan: Option<RecurringPlan>,
    runtime_state: Option<RecurringRuntimeState>,
    error: Option<String>,
    plan_ms: Option<u128>,
    runtime_ms: Option<u128>,
    plan_source: Option<String>,
}

/// Reads the recurring runtime state and builds the recurring plan, reusing the plan cached in
/// `cache_state` when its runtime key still matches.
fn read_recurring(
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
struct RecurringGateResult {
    decision: Decision,
    plan: Option<RecurringPlan>,
    runtime_state: Option<RecurringRuntimeState>,
    error: Option<String>,
    plan_ms: Option<u128>,
    runtime_ms: Option<u128>,
    plan_source: Option<String>,
}

impl RecurringGateResult {
    fn skipped(decision: Decision) -> Self {
        Self::from_read(decision, RecurringRead::default())
    }

    fn from_read(decision: Decision, read: RecurringRead) -> Self {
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
fn apply_recurring_gate(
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

fn cached_recurring_plan(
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

fn recurring_decision_for_plan(decision: Decision, plan: &RecurringPlan) -> Decision {
    if plan.has_blockers() && !can_execute_plan(plan) {
        decision::recurring_setup_required(decision)
    } else {
        decision
    }
}

const DOCTOR_HINT: &str = "run `se-updater doctor` to check var/se-updater";

/// Development override for the embedded recurring profiles (`SE_UPDATER_PROFILES_DIR`).
/// The only place the variable is read.
fn profiles_dir() -> Option<PathBuf> {
    std::env::var_os(recurring_profiles::PROFILES_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Records a warning for bookkeeping that failed after the upgrade work was done. The run
/// still succeeds: an unwritten state leaves the previous trusted state in place, so the next
/// run decides against older state (it either still matches or goes native).
fn warn(report: &mut RunReport, message: String) {
    eprintln!("warning: {message}");
    report.outcome.warnings.push(message);
}

/// Writes the trusted state after successful work; a failure is a warning.
fn record_state(root: &Path, report: &mut RunReport, state: State) {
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
fn finish_report(root: &Path, report: &mut RunReport, total_start: Instant) {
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

fn load_state_for_decision(root: &Path) -> (Option<State>, Option<String>) {
    match load_state(root) {
        Ok(state) => (state, None),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn probe_db_state_for_decision(root: &Path) -> (Option<DbState>, Option<String>) {
    match db::read_db_state(root) {
        Ok(db_state) => (Some(db_state), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn elapsed_ms(start: Instant) -> u128 {
    start.elapsed().as_millis()
}

fn print_rollout(root: &Path, command: RolloutCommand) -> Result<()> {
    let entries = read_history(root, command.limit)?;
    let summary = rollout::summarize(&entries, command.min_monitor_samples);
    if command.json {
        print_json(&summary, false)?;
        return Ok(());
    }

    println!("ready_for_enforce: {}", summary.ready_for_enforce);
    println!("recommendation: {:?}", summary.recommendation);
    println!("samples: {}", summary.samples);
    println!("monitor_samples: {}", summary.monitor_samples);
    println!("monitor_would_skip: {}", summary.monitor_would_skip);
    println!(
        "monitor_would_native_fallback: {}",
        summary.monitor_would_native_fallback
    );
    println!("monitor_with_errors: {}", summary.monitor_with_errors);
    println!("enforced_skips: {}", summary.enforced_skips);
    println!("selective_executions: {}", summary.selective_executions);
    println!("native_fallbacks: {}", summary.native_fallbacks);
    println!("dry_runs: {}", summary.dry_runs);
    println!("state_updates: {}", summary.state_updates);
    print_counts("reason_counts", &summary.reason_counts);
    print_counts("would_reason_counts", &summary.would_reason_counts);
    Ok(())
}

fn print_profile_certifications(certifications: &[ProfileCertification]) {
    println!("profiled_handlers: {}", certifications.len());
    for item in certifications {
        let status = match item.status {
            ProfileCertificationStatus::Certified => "certified",
            ProfileCertificationStatus::SourceMismatch => "source_mismatch",
            ProfileCertificationStatus::PackageMismatch => "package_mismatch",
            ProfileCertificationStatus::NotInstalled => "not_installed",
        };
        println!(
            "  - {status}: {} {:?} ({:?}) profile={}",
            item.module, item.kind, item.mode, item.profile
        );
        if let Some(package) = &item.package {
            println!(
                "      package: {} pinned={} installed={}",
                package.name,
                package.version,
                item.installed_version.as_deref().unwrap_or("none")
            );
        }
        if item.status != ProfileCertificationStatus::Certified {
            if let Some(path) = &item.handler_path {
                println!("      handler: {path}");
            }
            if let Some(digest) = &item.current_sha256 {
                println!("      current_sha256: {digest}");
            }
        }
    }
}

fn print_counts(label: &str, counts: &std::collections::BTreeMap<String, usize>) {
    if counts.is_empty() {
        println!("{label}: none");
        return;
    }

    println!("{label}:");
    for (key, count) in counts {
        println!("  - {key}: {count}");
    }
}

fn print_recurring_plan(plan: &RecurringPlan) {
    println!("enabled_modules: {}", plan.enabled_modules);
    println!("recurring_handlers: {}", plan.summary.handlers);
    println!("schema_handlers: {}", plan.summary.schema_handlers);
    println!("data_handlers: {}", plan.summary.data_handlers);
    println!("predicate_skips: {}", plan.summary.predicate_skips);
    println!("requires_native: {}", plan.summary.requires_native);
    println!("unknown: {}", plan.summary.unknown);
    if plan.handlers.is_empty() {
        println!("handlers: none");
        return;
    }

    println!("handlers:");
    for handler in &plan.handlers {
        println!(
            "  - {} {:?} {:?}: {}{}",
            handler.module,
            handler.kind,
            handler.action,
            handler.reason,
            handler_suffix(handler)
        );
    }
}

fn print_recurring_gate(plan: Option<&RecurringPlan>, error: Option<&str>, verbose: bool) {
    if let Some(error) = error {
        println!("recurring_plan_error: {error}");
        return;
    }

    let Some(plan) = plan else {
        return;
    };

    println!("recurring_handlers: {}", plan.summary.handlers);
    println!(
        "recurring_predicate_skips: {}",
        plan.summary.predicate_skips
    );
    println!(
        "recurring_requires_native: {}",
        plan.summary.requires_native
    );
    println!("recurring_unknown: {}", plan.summary.unknown);

    if !plan.has_blockers() {
        println!("recurring_blockers: none");
        return;
    }

    if can_execute_plan(plan) && has_handlers_to_execute(plan) {
        println!("recurring_bridge_executable: true");
    }

    println!("recurring_blockers:");
    for handler in plan.blockers() {
        println!(
            "  - {} {:?} {:?}: {}{}",
            handler.module,
            handler.kind,
            handler.action,
            handler.reason,
            handler_suffix(handler)
        );
    }

    if verbose {
        println!("recurring_predicate_skips:");
        for handler in plan
            .handlers
            .iter()
            .filter(|handler| handler.action == RecurringAction::PredicateSkip)
        {
            println!(
                "  - {} {:?}: {}{}",
                handler.module,
                handler.kind,
                handler.reason,
                handler_suffix(handler)
            );
        }
    }
}

fn handler_suffix(handler: &RecurringHandler) -> String {
    let mut suffix = String::new();
    if let Some(profile) = &handler.profile {
        suffix.push_str(&format!(" [profile: {}]", profile.name));
    }
    if let Some(ms) = handler.classification_elapsed_ms {
        suffix.push_str(&format!(" [classify: {ms}ms]"));
    }
    suffix
}

fn print_doctor(report: &doctor::DoctorReport) {
    println!("ok: {}", report.ok);
    println!("root: {}", report.root);
    print_doctor_check("manifest", &report.manifest);
    print_doctor_check("db_state", &report.db_state);
    print_doctor_check("state", &report.state);
    print_doctor_check("lock", &report.lock);
    print_doctor_check("runtime_writable", &report.runtime_writable);
    print_doctor_check("php_payloads", &report.php_payloads);
    print_doctor_check("file_modes", &report.file_modes);
    print_doctor_check("php", &report.php);
    if let Some(hash) = &report.manifest_hash {
        println!("manifest_hash: {hash}");
    }
    if let Some(hash) = &report.db_hash {
        println!("db_hash: {hash}");
    }
    if let Some(hash) = &report.state_manifest_hash {
        println!("state_manifest_hash: {hash}");
    }
    if let Some(hash) = &report.state_db_hash {
        println!("state_db_hash: {hash}");
    }
    if report.issues.is_empty() {
        println!("issues: none");
    } else {
        println!("issues:");
        for issue in &report.issues {
            println!("  - {issue}");
        }
    }
}

fn print_doctor_check(label: &str, check: &doctor::DoctorCheck) {
    println!("{label}: {} ({})", check.ok, check.detail);
}

fn print_history(root: &Path, command: HistoryCommand) -> Result<()> {
    let entries = read_history(root, command.limit)?;
    if command.json {
        print_json(&entries, false)?;
        return Ok(());
    }

    if entries.is_empty() {
        println!("history: none");
        return Ok(());
    }

    for entry in entries {
        let operation = entry
            .get("operation")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown");
        let action = entry
            .get("decision")
            .and_then(|decision| decision.get("action"))
            .and_then(|value| value.as_str())
            .unwrap_or("unknown");
        let reason = entry
            .get("decision")
            .and_then(|decision| decision.get("reason"))
            .and_then(|value| value.as_str())
            .unwrap_or("unknown");
        let would_action = entry
            .get("decision")
            .and_then(|decision| decision.get("would_action"))
            .and_then(|value| value.as_str());
        let would_reason = entry
            .get("decision")
            .and_then(|decision| decision.get("would_reason"))
            .and_then(|value| value.as_str());
        let total_ms = entry
            .get("metrics")
            .and_then(|metrics| metrics.get("total_ms"))
            .and_then(|value| value.as_u64())
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let outcome = entry
            .get("outcome")
            .and_then(|outcome| outcome.get("kind"))
            .and_then(|value| value.as_str())
            .map(|kind| format!(" outcome={kind}"))
            .unwrap_or_default();
        let generated_at = entry
            .get("generated_at_unix")
            .and_then(|value| value.as_u64())
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_string());

        match (would_action, would_reason) {
            (Some(would_action), Some(would_reason)) => println!(
                "{generated_at} operation={operation} action={action} reason={reason} would_action={would_action} would_reason={would_reason}{outcome} total_ms={total_ms}"
            ),
            _ => println!(
                "{generated_at} operation={operation} action={action} reason={reason}{outcome} total_ms={total_ms}"
            ),
        }
    }

    Ok(())
}

fn print_json<T: serde::Serialize>(value: &T, compact: bool) -> Result<()> {
    if compact {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}

fn print_changed_plan(plan: &ChangedPlan) {
    println!("status: {:?}", plan.status);
    println!("recommendation: {:?}", plan.recommendation);
    println!("current_manifest_hash: {}", plan.current_manifest_hash);
    if let Some(hash) = &plan.state_manifest_hash {
        println!("state_manifest_hash: {hash}");
    }
    if let Some(match_value) = plan.file_manifest_match {
        println!("file_manifest_match: {match_value}");
    }
    println!("summary_modules: {}", plan.summary.modules);
    println!("summary_global_changes: {}", plan.summary.global_changes);
    println!(
        "summary_candidate_metadata_only_modules: {}",
        plan.summary.candidate_metadata_only_modules
    );
    println!(
        "summary_native_fallback_modules: {}",
        plan.summary.native_fallback_modules
    );
    print_counts(
        "summary_classification_counts",
        &plan.summary.classification_counts,
    );
    print_counts(
        "summary_recommendation_counts",
        &plan.summary.recommendation_counts,
    );

    if let Some(lock) = &plan.composer_lock {
        println!("composer_lock_explained: {}", lock.explained);
        for package in &lock.packages {
            println!(
                "  - {} {} ({}): {:?} - {}",
                package.change,
                package.package,
                package.package_type,
                package.verdict,
                package.reason
            );
        }
        for blocker in &lock.blockers {
            println!("  blocker: {blocker}");
        }
    }

    if let Some(config) = &plan.config_files {
        println!("config_files_explained: {}", config.explained);
        for key in &config.keys {
            println!(
                "  - {} {} {}: {:?} - {}",
                key.file, key.change, key.key, key.verdict, key.reason
            );
        }
        for blocker in &config.blockers {
            println!("  blocker: {blocker}");
        }
    }

    if plan.global_changes.is_empty() {
        println!("global_changes: none");
    } else {
        println!("global_changes:");
        for input in &plan.global_changes {
            println!("  - {:?} {:?}: {}", input.change, input.kind, input.path);
        }
    }

    if plan.modules.is_empty() {
        println!("modules: none");
        return;
    }

    println!("modules:");
    for module in &plan.modules {
        println!("  - module: {}", module.module);
        println!("    root: {}", module.root);
        println!("    classification: {:?}", module.classification);
        println!("    recommendation: {:?}", module.recommendation);
        if module.blockers.is_empty() {
            println!("    blockers: none");
        } else {
            println!("    blockers:");
            for blocker in &module.blockers {
                println!("      - {blocker}");
            }
        }
        println!("    changes:");
        for input in &module.changes {
            println!(
                "      - {:?} {:?}: {}",
                input.change, input.kind, input.path
            );
        }
    }
}

fn print_decision(decision: &Decision) {
    println!("action: {:?}", decision.action);
    println!("reason: {:?}", decision.reason);
    println!("manifest_hash: {}", decision.manifest_hash);
    if let Some(state_hash) = &decision.state_manifest_hash {
        println!("state_manifest_hash: {state_hash}");
    }
    if let Some(would_action) = decision.would_action {
        println!("would_action: {:?}", would_action);
    }
    if let Some(would_reason) = decision.would_reason {
        println!("would_reason: {:?}", would_reason);
    }
    println!("file_manifest_match: {}", decision.file_manifest_match);
    if let Some(db_hash) = &decision.db_hash {
        println!("db_hash: {db_hash}");
    }
    if let Some(state_db_hash) = &decision.state_db_hash {
        println!("state_db_hash: {state_db_hash}");
    }
    match decision.db_state_match {
        Some(value) => println!("db_state_match: {value}"),
        None => println!("db_state_match: unknown"),
    }
    if let Some(error) = &decision.db_error {
        println!("db_error: {error}");
    }
}

fn print_state_error(error: Option<&str>) {
    if let Some(error) = error {
        println!("state_error: {error}");
    }
}

fn print_changes(decision: &Decision) {
    if decision.changes.is_empty() {
        println!("changes: none");
        return;
    }

    print_list("added", &decision.changes.added);
    print_list("removed", &decision.changes.removed);
    print_list("changed", &decision.changes.changed);
    print_list(
        "missing_required_added",
        &decision.changes.missing_required_added,
    );
    print_list(
        "missing_required_removed",
        &decision.changes.missing_required_removed,
    );
}

fn print_list(label: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }

    println!("{label}:");
    for value in values {
        println!("  - {value}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changed_plan::ChangedPlanRecommendation;
    use crate::decision::DecisionReason;
    use crate::manifest::{Manifest, ManifestStats};
    use crate::recurring::{RecurringAction, RecurringKind, RecurringSummary};
    use crate::recurring_runtime::RecurringRuntimeSection;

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
        plan::Policy {
            allow_selective: config.allow_selective,
            monitor: config.monitor,
            force_native: config.force_native,
            has_extra_args: !config.native_args.is_empty(),
            keep_generated: config.keep_generated,
        }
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
        match try_fast_path(&root, &config, &gathered, &mut report, start) {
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
