//! Human-readable output of the CLI commands.

use crate::changed_plan::ChangedPlan;
use crate::cli::*;
use crate::decision::Decision;
use crate::error::Result;
use crate::orchestrator::*;
use crate::recurring::{RecurringAction, RecurringHandler, RecurringPlan};
use crate::recurring_executor::{can_execute_plan, has_handlers_to_execute};
use crate::recurring_profiles::{ProfileCertification, ProfileCertificationStatus};
use crate::recurring_runtime::RecurringRuntimeState;
use crate::state::read_history;
use crate::{doctor, rollout};
use std::path::Path;

/// Decision, state error, recurring gate and changes, as `status`, `explain` and
/// `upgrade --explain` print them.
pub(crate) fn print_gathered(gathered: &Gathered, explain: bool) {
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

pub(crate) fn print_rollout(root: &Path, command: RolloutCommand) -> Result<()> {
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

pub(crate) fn print_profile_certifications(certifications: &[ProfileCertification]) {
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

pub(crate) fn print_counts(label: &str, counts: &std::collections::BTreeMap<String, usize>) {
    if counts.is_empty() {
        println!("{label}: none");
        return;
    }

    println!("{label}:");
    for (key, count) in counts {
        println!("  - {key}: {count}");
    }
}

pub(crate) fn print_recurring_plan(plan: &RecurringPlan) {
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

pub(crate) fn print_recurring_gate(
    plan: Option<&RecurringPlan>,
    error: Option<&str>,
    verbose: bool,
) {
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

pub(crate) fn handler_suffix(handler: &RecurringHandler) -> String {
    let mut suffix = String::new();
    if let Some(profile) = &handler.profile {
        suffix.push_str(&format!(" [profile: {}]", profile.name));
    }
    if let Some(ms) = handler.classification_elapsed_ms {
        suffix.push_str(&format!(" [classify: {ms}ms]"));
    }
    suffix
}

pub(crate) fn print_doctor(report: &doctor::DoctorReport) {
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

pub(crate) fn print_doctor_check(label: &str, check: &doctor::DoctorCheck) {
    println!("{label}: {} ({})", check.ok, check.detail);
}

pub(crate) fn print_history(root: &Path, command: HistoryCommand) -> Result<()> {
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

pub(crate) fn print_json<T: serde::Serialize>(value: &T, compact: bool) -> Result<()> {
    if compact {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}

pub(crate) fn print_changed_plan(plan: &ChangedPlan) {
    print_changed_plan_summary(plan);
    print_changed_plan_explanations(plan);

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
    print_changed_plan_modules(plan);
}

fn print_changed_plan_summary(plan: &ChangedPlan) {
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
}

/// The composer.lock and config file explanations, when those inputs changed.
fn print_changed_plan_explanations(plan: &ChangedPlan) {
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
}

fn print_changed_plan_modules(plan: &ChangedPlan) {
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

pub(crate) fn print_decision(decision: &Decision) {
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

pub(crate) fn print_state_error(error: Option<&str>) {
    if let Some(error) = error {
        println!("state_error: {error}");
    }
}

pub(crate) fn print_changes(decision: &Decision) {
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

pub(crate) fn print_list(label: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }

    println!("{label}:");
    for value in values {
        println!("  - {value}");
    }
}

pub(crate) fn print_runtime_state(runtime_state: &RecurringRuntimeState) {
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
