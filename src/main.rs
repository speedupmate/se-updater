mod changed_plan;
mod cleanup;
mod cli;
mod composer_lock;
mod config_files;
mod db;
mod decision;
mod doctor;
mod error;
mod lock;
mod manifest;
mod native;
mod orchestrator;
mod php;
mod plan;
#[cfg(test)]
mod predicate_tests;
mod print;
mod recurring;
mod recurring_executor;
mod recurring_gate;
mod recurring_profiles;
mod recurring_runtime;
mod report;
mod rollout;
mod selective_executor;
mod state;
#[cfg(test)]
mod test_db;
mod util;

use crate::cli::*;
use crate::orchestrator::*;
use crate::print::*;
use changed_plan::build_changed_plan;
use clap::Parser;
use error::{Error, Result};
use manifest::build_manifest;
use recurring_profiles::{
    build_recurring_plan_with_profiles, certify_profiles, recurring_profile_payload,
    ProfileCertificationStatus,
};
use recurring_runtime::{profile_payload_hash, read_recurring_runtime_state, RuntimeKeyInputs};
use std::path::{Path, PathBuf};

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
        Commands::Manifest(command) => print_json(&build_manifest(&root)?, command.compact)?,
        Commands::DbState(command) => print_json(&db::read_db_state(&root)?, command.compact)?,
        Commands::ChangedPlan(command) => changed_plan_command(&root, command)?,
        Commands::Status(command) => decision_command(&root, command.json, false)?,
        Commands::Explain(command) => decision_command(&root, command.json, true)?,
        Commands::Upgrade(command) => run_upgrade(root, upgrade_run_config(command, color))?,
        Commands::Prime(command) => run_upgrade(root, prime_run_config(command, color))?,
        Commands::History(command) => print_history(&root, command)?,
        Commands::Doctor(command) => doctor_command(&root, command)?,
        Commands::Rollout(command) => print_rollout(&root, command)?,
        Commands::Profiles(command) => profiles_command(&root, command)?,
        Commands::RecurringPlan(command) if command.runtime => {
            recurring_runtime_command(&root, command)?
        }
        Commands::RecurringPlan(command) => recurring_plan_command(&root, command)?,
    }

    Ok(())
}

fn changed_plan_command(root: &Path, command: ChangedPlanCommand) -> Result<()> {
    let manifest = build_manifest(root)?;
    let (state, state_error) = load_state_for_decision(root);
    let plan = build_changed_plan(root, &manifest, state.as_ref());
    if command.json {
        print_json(&plan, false)?;
    } else {
        print_changed_plan(&plan);
        print_state_error(state_error.as_deref());
    }
    Ok(())
}

/// `status` and `explain`: what a plain `upgrade` would decide.
fn decision_command(root: &Path, json: bool, explain: bool) -> Result<()> {
    let gathered = gather_and_decide(root, &default_upgrade_policy())?;
    if json {
        print_json(&gathered.run_plan.decision, false)?;
    } else {
        print_gathered(&gathered, explain);
    }
    Ok(())
}

fn doctor_command(root: &Path, command: DoctorCommand) -> Result<()> {
    let report = doctor::run_doctor(root, command.require_state);
    if command.json {
        print_json(&report, false)?;
    } else {
        print_doctor(&report);
    }
    Ok(())
}

/// Exits 2 when a profiled handler is not certified for the installed code.
fn profiles_command(root: &Path, command: StatusCommand) -> Result<()> {
    let manifest = build_manifest(root)?;
    let certifications = certify_profiles(root, profiles_dir().as_deref(), &manifest)?;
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
    Ok(())
}

fn recurring_runtime_command(root: &Path, command: RecurringPlanCommand) -> Result<()> {
    let manifest = build_manifest(root)?;
    let profile_payload = recurring_profile_payload(root, profiles_dir().as_deref())?;
    let key_inputs = RuntimeKeyInputs::collect(
        root,
        &manifest,
        profile_payload_hash(profile_payload.as_deref()),
    )?;
    let runtime_state = read_recurring_runtime_state(root, &key_inputs)?;
    if command.json {
        print_json(&runtime_state, false)?;
    } else {
        print_runtime_state(&runtime_state);
    }
    Ok(())
}

fn recurring_plan_command(root: &Path, command: RecurringPlanCommand) -> Result<()> {
    let plan = build_recurring_plan_with_profiles(root, profiles_dir().as_deref())?;
    if command.json {
        print_json(&plan, false)?;
    } else {
        print_recurring_plan(&plan);
    }
    Ok(())
}

/// Development override for the embedded recurring profiles (`SE_UPDATER_PROFILES_DIR`).
/// The only place the variable is read.
fn profiles_dir() -> Option<PathBuf> {
    std::env::var_os(recurring_profiles::PROFILES_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}
