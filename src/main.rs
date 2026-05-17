mod db;
mod decision;
mod doctor;
mod error;
mod lock;
mod manifest;
mod native;
mod report;
mod rollout;
mod state;
mod util;

use clap::{Args, Parser, Subcommand};
use db::DbState;
use decision::{Decision, DecisionAction};
use error::{Error, Result};
use lock::SetupLock;
use manifest::build_manifest;
use native::{run_native_upgrade, NativeUpgrade};
use report::{Operation, RunMetrics, RunReport};
use state::{append_history, load_state, read_history, write_last_decision, write_state, State};
use std::path::{Path, PathBuf};
use std::time::Instant;
use util::normalize_path;

#[derive(Debug, Parser)]
#[command(name = "se-updater")]
#[command(about = "Magento setup:upgrade accelerator")]
struct Cli {
    #[arg(long, default_value = ".")]
    root: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Manifest(OutputCommand),
    DbState(OutputCommand),
    Status(StatusCommand),
    Explain(StatusCommand),
    Upgrade(UpgradeCommand),
    Prime(PrimeCommand),
    History(HistoryCommand),
    Doctor(DoctorCommand),
    Rollout(RolloutCommand),
}

#[derive(Debug, Args)]
struct OutputCommand {
    #[arg(long)]
    compact: bool,
}

#[derive(Debug, Args)]
struct StatusCommand {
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

    #[arg(last = true)]
    native_args: Vec<String>,
}

#[derive(Debug, Args)]
struct PrimeCommand {
    #[arg(long)]
    keep_generated: bool,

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

struct RunConfig {
    operation: Operation,
    keep_generated: bool,
    monitor: bool,
    force_native: bool,
    explain: bool,
    dry_run: bool,
    native_args: Vec<String>,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let root = cli.root.canonicalize().unwrap_or(cli.root);

    match cli.command {
        Commands::Manifest(command) => {
            let manifest = build_manifest(&root)?;
            print_json(&manifest, command.compact)?;
        }
        Commands::DbState(command) => {
            let db_state = db::read_db_state(&root)?;
            print_json(&db_state, command.compact)?;
        }
        Commands::Status(command) => {
            let manifest = build_manifest(&root)?;
            let (state, state_error) = load_state_for_decision(&root);
            let (db_state, db_error) = probe_db_state_for_decision(&root);
            let decision = if state_error.is_some() {
                decision::state_invalid(&manifest, db_state.as_ref(), db_error)
            } else {
                decision::evaluate(&manifest, state.as_ref(), db_state.as_ref(), db_error)
            };
            if command.json {
                print_json(&decision, false)?;
            } else {
                print_decision(&decision);
                print_state_error(state_error.as_deref());
            }
        }
        Commands::Explain(command) => {
            let manifest = build_manifest(&root)?;
            let (state, state_error) = load_state_for_decision(&root);
            let (db_state, db_error) = probe_db_state_for_decision(&root);
            let decision = if state_error.is_some() {
                decision::state_invalid(&manifest, db_state.as_ref(), db_error)
            } else {
                decision::evaluate(&manifest, state.as_ref(), db_state.as_ref(), db_error)
            };
            if command.json {
                print_json(&decision, false)?;
            } else {
                print_decision(&decision);
                print_state_error(state_error.as_deref());
                print_changes(&decision);
            }
        }
        Commands::Upgrade(command) => run_upgrade(
            root,
            RunConfig {
                operation: Operation::Upgrade,
                keep_generated: command.keep_generated,
                monitor: command.monitor,
                force_native: command.force_native,
                explain: command.explain,
                dry_run: command.dry_run,
                native_args: command.native_args,
            },
        )?,
        Commands::Prime(command) => run_upgrade(
            root,
            RunConfig {
                operation: Operation::Prime,
                keep_generated: command.keep_generated,
                monitor: false,
                force_native: true,
                explain: command.explain,
                dry_run: command.dry_run,
                native_args: command.native_args,
            },
        )?,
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
    }

    Ok(())
}

fn run_upgrade(root: PathBuf, config: RunConfig) -> Result<()> {
    let total_start = Instant::now();
    let mut metrics = RunMetrics::default();

    let lock_start = Instant::now();
    let setup_lock = SetupLock::acquire(&root)?;
    metrics.lock_wait_ms = Some(elapsed_ms(lock_start));
    let lock_path = Some(normalize_path(setup_lock.path()));

    let manifest_start = Instant::now();
    let manifest = build_manifest(&root)?;
    metrics.manifest_ms = Some(elapsed_ms(manifest_start));

    let state_start = Instant::now();
    let (state, state_load_error) = match load_state(&root) {
        Ok(state) => (state, None),
        Err(error) => (None, Some(error.to_string())),
    };
    metrics.state_load_ms = Some(elapsed_ms(state_start));

    let (db_state, db_error) = if config.force_native {
        (
            None,
            Some("not checked because native execution was forced".to_string()),
        )
    } else {
        let db_start = Instant::now();
        let result = probe_db_state_for_decision(&root);
        metrics.db_probe_ms = Some(elapsed_ms(db_start));
        result
    };

    let native_upgrade = NativeUpgrade {
        keep_generated: config.keep_generated,
        extra_args: config.native_args,
    };

    let decision_start = Instant::now();
    let decision = if config.force_native {
        decision::forced_native(&manifest, state.as_ref(), db_state.as_ref(), db_error)
    } else if native_upgrade.has_extra_args() {
        decision::unsupported_native_args(&manifest, state.as_ref(), db_state.as_ref(), db_error)
    } else if config.monitor {
        if state_load_error.is_some() {
            decision::monitor_decision(decision::state_invalid(
                &manifest,
                db_state.as_ref(),
                db_error,
            ))
        } else {
            decision::monitor_only(&manifest, state.as_ref(), db_state.as_ref(), db_error)
        }
    } else if state_load_error.is_some() {
        decision::state_invalid(&manifest, db_state.as_ref(), db_error)
    } else {
        decision::evaluate(&manifest, state.as_ref(), db_state.as_ref(), db_error)
    };
    metrics.decision_ms = Some(elapsed_ms(decision_start));
    let native_command = native_upgrade.command_preview();
    let mut report = RunReport::new(
        config.operation,
        config.dry_run,
        config.monitor,
        config.force_native,
        config.keep_generated,
        lock_path,
        native_command,
        decision.clone(),
        metrics,
    );
    report.state_load_error = state_load_error;

    if config.explain || config.dry_run {
        print_decision(&decision);
        print_changes(&decision);
    }

    if decision.action == DecisionAction::Skip {
        persist_report(&root, &mut report, total_start)?;
        println!(
            "se-updater: skipping native setup:upgrade, reason={:?}, manifest={}, db={}",
            decision.reason,
            decision.manifest_hash,
            decision.db_hash.as_deref().unwrap_or("unknown")
        );
        return Ok(());
    }

    if config.dry_run {
        persist_report(&root, &mut report, total_start)?;
        println!(
            "se-updater: dry-run would execute: {}",
            native_upgrade.command_preview().join(" ")
        );
        return Ok(());
    }

    report.native_executed = true;
    let native_start = Instant::now();
    let native_result = run_native_upgrade(&root, &native_upgrade);
    report.metrics.native_ms = Some(elapsed_ms(native_start));

    if let Err(error) = native_result {
        if let Error::NativeExit(code) = &error {
            report.native_exit_code = Some(*code);
        }
        report.native_error = Some(error.to_string());
        persist_report(&root, &mut report, total_start)?;
        return Err(error);
    }
    report.native_exit_code = Some(0);

    let post_manifest_start = Instant::now();
    let successful_manifest = build_manifest(&root)?;
    report.metrics.post_native_manifest_ms = Some(elapsed_ms(post_manifest_start));

    let post_db_start = Instant::now();
    let successful_db_state = match db::read_db_state(&root) {
        Ok(db_state) => Some(db_state),
        Err(error) => {
            let message = format!(
                "native setup:upgrade succeeded, but se-updater could not capture DB state: {error}"
            );
            eprintln!("warning: {message}");
            report.state_capture_error = Some(message);
            None
        }
    };
    report.metrics.post_native_db_probe_ms = Some(elapsed_ms(post_db_start));

    let state_write_start = Instant::now();
    write_state(&root, &State::new(successful_manifest, successful_db_state))?;
    report.metrics.state_write_ms = Some(elapsed_ms(state_write_start));
    report.state_updated = true;

    persist_report(&root, &mut report, total_start)?;
    Ok(())
}

fn persist_report(root: &Path, report: &mut RunReport, total_start: Instant) -> Result<()> {
    report.metrics.total_ms = Some(elapsed_ms(total_start));
    write_last_decision(root, report)?;
    append_history(root, report)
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
    println!("native_fallbacks: {}", summary.native_fallbacks);
    println!("dry_runs: {}", summary.dry_runs);
    println!("state_updates: {}", summary.state_updates);
    print_counts("reason_counts", &summary.reason_counts);
    print_counts("would_reason_counts", &summary.would_reason_counts);
    Ok(())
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

fn print_doctor(report: &doctor::DoctorReport) {
    println!("ok: {}", report.ok);
    println!("root: {}", report.root);
    print_doctor_check("manifest", &report.manifest);
    print_doctor_check("db_state", &report.db_state);
    print_doctor_check("state", &report.state);
    print_doctor_check("lock", &report.lock);
    print_doctor_check("runtime_writable", &report.runtime_writable);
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
        let generated_at = entry
            .get("generated_at_unix")
            .and_then(|value| value.as_u64())
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_string());

        match (would_action, would_reason) {
            (Some(would_action), Some(would_reason)) => println!(
                "{generated_at} operation={operation} action={action} reason={reason} would_action={would_action} would_reason={would_reason} total_ms={total_ms}"
            ),
            _ => println!(
                "{generated_at} operation={operation} action={action} reason={reason} total_ms={total_ms}"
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
