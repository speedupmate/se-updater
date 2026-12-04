use crate::error::{Error, Result};
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const RECURRING_PLAN_SCHEMA_VERSION: u32 = 1;

pub(crate) const RECURRING_PLAN_PHP: &str = include_str!("../php/recurring_plan.php");
/// PDO-only predicates, tested against MySQL fixtures; assembled in front of the planner.
pub(crate) const RECURRING_PREDICATES_PHP: &str = include_str!("../php/recurring_predicates.php");

/// The planner as PHP runs it: the predicates file, then the planner body.
pub(crate) fn planner_script() -> String {
    let body = RECURRING_PLAN_PHP
        .strip_prefix("<?php")
        .unwrap_or(RECURRING_PLAN_PHP);
    format!("{RECURRING_PREDICATES_PHP}\n{body}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringPlan {
    pub schema_version: u32,
    pub captured_at_unix: u64,
    pub enabled_modules: usize,
    pub handlers: Vec<RecurringHandler>,
    pub summary: RecurringSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringHandler {
    pub module: String,
    pub kind: RecurringKind,
    pub class_name: String,
    pub path: String,
    pub action: RecurringAction,
    pub predicate: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<RecurringHandlerProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringHandlerProfile {
    pub name: String,
    pub path: String,
    pub mode: RecurringProfileMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<RecurringProfilePackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringProfilePackage {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringProfileMode {
    BridgeExecute,
    ConfigFanoutEquals,
    ConfigurableSampleDataIndexersCurrent,
    ConfiguredQueuesExist,
    CustomerGridFlatCurrent,
    DataExporterFeedIndexersScheduled,
    ExternalFkConstraintsExist,
    IndexerStateHashesAndMviewTriggersMatch,
    NoAmqpTopologyResources,
    NoConfigBasedIntegrations,
    NoRunningCronRows,
    SalesSequenceDefaultsMatch,
    ServicesIdCloudConfigEmpty,
    ThemeRegisteredAndDesignGridCurrent,
    MessageQueuePoisonPillSql,
    HyvaDefaultThemeParentNull,
    HyvaModulesConfigFileCurrent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringKind {
    Schema,
    Data,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringAction {
    PredicateSkip,
    RequiresNative,
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecurringSummary {
    pub handlers: usize,
    pub schema_handlers: usize,
    pub data_handlers: usize,
    pub predicate_skips: usize,
    pub requires_native: usize,
    pub unknown: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawRecurringPlan {
    schema_version: u32,
    enabled_modules: usize,
    handlers: Vec<RecurringHandler>,
}

impl RecurringPlan {
    pub fn has_blockers(&self) -> bool {
        self.handlers
            .iter()
            .any(|handler| handler.action != RecurringAction::PredicateSkip)
    }

    pub fn blockers(&self) -> impl Iterator<Item = &RecurringHandler> {
        self.handlers
            .iter()
            .filter(|handler| handler.action != RecurringAction::PredicateSkip)
    }
}

pub fn build_recurring_plan_with_profile_payload(
    root: &Path,
    profile_payload: Option<&str>,
) -> Result<RecurringPlan> {
    let profile_payloads = match profile_payload {
        Some(profile_payload) => vec![("SE_UPDATER_RECURRING_PROFILE_HANDLERS", profile_payload)],
        None => Vec::new(),
    };
    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script: &planner_script(),
            with_connect: true,
            display_errors_stderr: true,
            env: &[("SE_UPDATER_ROOT", &root.to_string_lossy())],
            payloads: &profile_payloads,
        },
    )
    .map_err(Error::RecurringProbeStart)?;

    if !output.status.success() {
        return Err(Error::RecurringProbeExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let raw = serde_json::from_slice::<RawRecurringPlan>(&output.stdout)?;
    Ok(build_plan(raw))
}

fn build_plan(raw: RawRecurringPlan) -> RecurringPlan {
    let summary = summarize_handlers(&raw.handlers);

    RecurringPlan {
        schema_version: RECURRING_PLAN_SCHEMA_VERSION.max(raw.schema_version),
        captured_at_unix: unix_now(),
        enabled_modules: raw.enabled_modules,
        handlers: raw.handlers,
        summary,
    }
}

fn summarize_handlers(handlers: &[RecurringHandler]) -> RecurringSummary {
    let mut summary = RecurringSummary {
        handlers: handlers.len(),
        ..RecurringSummary::default()
    };

    for handler in handlers {
        match handler.kind {
            RecurringKind::Schema => summary.schema_handlers += 1,
            RecurringKind::Data => summary.data_handlers += 1,
        }
        match handler.action {
            RecurringAction::PredicateSkip => summary.predicate_skips += 1,
            RecurringAction::RequiresNative => summary.requires_native += 1,
            RecurringAction::Unknown => summary.unknown += 1,
        }
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_counts_actions_and_kinds() {
        let plan = build_plan(RawRecurringPlan {
            schema_version: 1,
            enabled_modules: 2,
            handlers: vec![
                handler(
                    "Magento_Cron",
                    RecurringKind::Schema,
                    RecurringAction::PredicateSkip,
                ),
                handler(
                    "Magento_Theme",
                    RecurringKind::Data,
                    RecurringAction::Unknown,
                ),
                handler(
                    "Magento_Customer",
                    RecurringKind::Data,
                    RecurringAction::RequiresNative,
                ),
            ],
        });

        assert_eq!(plan.summary.handlers, 3);
        assert_eq!(plan.summary.schema_handlers, 1);
        assert_eq!(plan.summary.data_handlers, 2);
        assert_eq!(plan.summary.predicate_skips, 1);
        assert_eq!(plan.summary.unknown, 1);
        assert_eq!(plan.summary.requires_native, 1);
        assert!(plan.has_blockers());
    }

    fn handler(module: &str, kind: RecurringKind, action: RecurringAction) -> RecurringHandler {
        RecurringHandler {
            module: module.to_string(),
            kind,
            class_name: format!("{}\\Setup\\Recurring", module.replace('_', "\\")),
            path: format!("vendor/{module}/Setup/Recurring.php"),
            action,
            predicate: None,
            reason: "test".to_string(),
            classification_elapsed_ms: None,
            profile: None,
        }
    }
}
