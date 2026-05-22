use crate::changed_plan::{ChangedModuleClassification, ChangedPlan, ChangedPlanRecommendation};
use crate::error::{Error, Result};
use crate::native::NativeOutput;
use crate::recurring::{RecurringKind, RecurringPlan};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

const METADATA_ONLY_ENABLE_PHP: &str = r#"
function se_updater_fail(string $message, int $code): void {
    fwrite(STDERR, $message . PHP_EOL);
    exit($code);
}

$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$root = rtrim($root, DIRECTORY_SEPARATOR);
$payload = getenv('SE_UPDATER_SELECTIVE_MODULES') ?: '';
if ($payload === '') {
    se_updater_fail('missing selective module payload', 10);
}
$modules = json_decode($payload, true, 512, JSON_THROW_ON_ERROR);
if (!is_array($modules) || !$modules) {
    se_updater_fail('selective module payload must be a non-empty array', 11);
}
foreach ($modules as $module) {
    if (!is_string($module) || !preg_match('/^[A-Za-z0-9]+_[A-Za-z0-9_]+$/', $module)) {
        se_updater_fail('unsafe module name: ' . (string)$module, 12);
    }
}

$bootstrapPath = $root . DIRECTORY_SEPARATOR . 'app/bootstrap.php';
if (!is_file($bootstrapPath)) {
    se_updater_fail('missing bootstrap.php: ' . $bootstrapPath, 13);
}
require $bootstrapPath;

try {
    $bootstrap = \Magento\Framework\App\Bootstrap::create(BP, $_SERVER);
    $objectManager = $bootstrap->getObjectManager();

    /** @var \Magento\Framework\App\DeploymentConfig $deploymentConfig */
    $deploymentConfig = $objectManager->get(\Magento\Framework\App\DeploymentConfig::class);
    $currentModules = $deploymentConfig->get('modules') ?: [];
    foreach ($modules as $module) {
        if (array_key_exists($module, $currentModules) && !(int)$currentModules[$module]) {
            se_updater_fail('module is explicitly disabled in app/etc/config.php: ' . $module, 21);
        }
    }

    /** @var \Magento\Framework\Module\Status $status */
    $status = $objectManager->get(\Magento\Framework\Module\Status::class);
    $constraintErrors = $status->checkConstraints(true, $modules, null, false);
    if (!empty($constraintErrors)) {
        se_updater_fail('module constraints failed: ' . implode("\n", $constraintErrors), 20);
    }

    $changed = $status->getModulesToChange(true, $modules);
    $status->setIsEnabled(true, $modules);

    /** @var \Magento\Framework\Module\ModuleList\Loader $loader */
    $loader = $objectManager->get(\Magento\Framework\Module\ModuleList\Loader::class);
    $moduleOrder = array_keys($loader->load());

    echo json_encode([
        'schema_version' => 1,
        'enabled' => array_values($modules),
        'changed' => array_values($changed),
        'module_order' => array_values($moduleOrder),
    ], JSON_THROW_ON_ERROR);
} catch (Throwable $e) {
    se_updater_fail($e->getMessage() . "\n" . $e->getTraceAsString(), 30);
}
"#;

#[derive(Debug, Clone)]
pub struct SelectiveMetadataExecution {
    pub result: SelectiveExecutorResult,
    pub module_order: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectiveExecutorResult {
    pub schema_version: u32,
    pub strategy: SelectiveStrategy,
    pub modules: Vec<String>,
    pub changed_modules: Vec<String>,
    pub module_order_count: usize,
    pub output_strategy: SelectiveOutputStrategy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectiveStrategy {
    MetadataOnlyModuleEnable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectiveOutputStrategy {
    SynthesizedFromCachedNativeOutput,
}

#[derive(Debug, Deserialize)]
struct MetadataBridgeOutput {
    enabled: Vec<String>,
    changed: Vec<String>,
    module_order: Vec<String>,
}

pub fn metadata_only_module_names(plan: &ChangedPlan) -> Option<Vec<String>> {
    if plan.recommendation != ChangedPlanRecommendation::CandidateSelectiveFastPath {
        return None;
    }
    if plan.modules.is_empty() || !plan.global_changes.is_empty() {
        return None;
    }

    let mut modules = Vec::new();
    for module in &plan.modules {
        if module.classification != ChangedModuleClassification::MetadataOnlyNewModule {
            return None;
        }
        modules.push(module.module.clone());
    }
    Some(modules)
}

pub fn execute_metadata_only_modules(
    root: &Path,
    plan: &ChangedPlan,
) -> Result<SelectiveMetadataExecution> {
    let modules = metadata_only_module_names(plan).ok_or_else(|| {
        Error::SelectiveExecutorUnsupported(
            "changed plan is not a metadata-only selective candidate".to_string(),
        )
    })?;

    let payload = serde_json::to_string(&modules)?;
    let output = Command::new("php")
        .arg("-d")
        .arg("display_errors=stderr")
        .arg("-r")
        .arg(METADATA_ONLY_ENABLE_PHP)
        .current_dir(root)
        .env("SE_UPDATER_ROOT", root)
        .env("SE_UPDATER_SELECTIVE_MODULES", payload)
        .output()
        .map_err(Error::SelectiveExecutorStart)?;

    if !output.status.success() {
        return Err(Error::SelectiveExecutorExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let bridge = serde_json::from_slice::<MetadataBridgeOutput>(&output.stdout)?;
    for module in &modules {
        if !bridge
            .module_order
            .iter()
            .any(|candidate| candidate == module)
        {
            return Err(Error::SelectiveExecutorUnsupported(format!(
                "enabled module is missing from Magento module order: {module}"
            )));
        }
    }

    Ok(SelectiveMetadataExecution {
        result: SelectiveExecutorResult {
            schema_version: 1,
            strategy: SelectiveStrategy::MetadataOnlyModuleEnable,
            modules: bridge.enabled,
            changed_modules: bridge.changed,
            module_order_count: bridge.module_order.len(),
            output_strategy: SelectiveOutputStrategy::SynthesizedFromCachedNativeOutput,
        },
        module_order: bridge.module_order,
    })
}

pub fn synthesize_native_output(
    cached: &NativeOutput,
    module_order: &[String],
    recurring_plan: &RecurringPlan,
) -> Result<NativeOutput> {
    let (prefix, tail) = split_cached_native_output(&cached.stdout)?;
    let schema_recurring = recurring_modules(recurring_plan, RecurringKind::Schema);
    let data_recurring = recurring_modules(recurring_plan, RecurringKind::Data);

    let mut stdout = String::new();
    stdout.push_str(prefix);
    stdout.push_str("Updating modules:\n");
    stdout.push_str("Schema creation/updates:\n");
    push_module_lines(&mut stdout, module_order, None, "");
    stdout.push_str("Schema post-updates:\n");
    push_module_lines(
        &mut stdout,
        module_order,
        Some(&schema_recurring),
        "Running schema recurring...",
    );
    stdout.push_str("Data install/update:\n");
    push_module_lines(&mut stdout, module_order, None, "");
    stdout.push_str("Data post-updates:\n");
    push_module_lines(
        &mut stdout,
        module_order,
        Some(&data_recurring),
        "Running data recurring...",
    );
    stdout.push_str(tail);

    Ok(NativeOutput {
        keep_generated: cached.keep_generated,
        stdout,
        stderr: cached.stderr.clone(),
    })
}

fn split_cached_native_output(stdout: &str) -> Result<(&str, &str)> {
    let update_marker = "Updating modules:\n";
    let tail_marker = "Nothing to import.\n";
    let update_start = stdout.find(update_marker).ok_or_else(|| {
        Error::SelectiveOutputTemplate(
            "cached native output is missing Updating modules section".to_string(),
        )
    })?;
    let tail_start = stdout[update_start..]
        .find(tail_marker)
        .map(|index| update_start + index)
        .ok_or_else(|| {
            Error::SelectiveOutputTemplate(
                "cached native output is missing data-post tail marker".to_string(),
            )
        })?;

    Ok((&stdout[..update_start], &stdout[tail_start..]))
}

fn push_module_lines(
    output: &mut String,
    module_order: &[String],
    recurring_modules: Option<&BTreeSet<String>>,
    recurring_line: &str,
) {
    for module in module_order {
        output.push_str("Module '");
        output.push_str(module);
        output.push_str("':\n");
        if recurring_modules.is_some_and(|modules| modules.contains(module)) {
            output.push_str(recurring_line);
            output.push('\n');
        }
    }
}

fn recurring_modules(plan: &RecurringPlan, kind: RecurringKind) -> BTreeSet<String> {
    plan.handlers
        .iter()
        .filter(|handler| handler.kind == kind)
        .map(|handler| handler.module.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changed_plan::{
        ChangedInput, ChangedInputChange, ChangedModule, ChangedModuleRecommendation,
        ChangedPlanStatus, ChangedPlanSummary,
    };
    use crate::decision::ManifestDiff;
    use crate::manifest::ManifestEntryKind;
    use crate::recurring::{RecurringAction, RecurringHandler, RecurringSummary};

    #[test]
    fn metadata_only_module_names_requires_selective_candidate() {
        let plan = changed_plan(ChangedPlanRecommendation::CandidateSelectiveFastPath);

        assert_eq!(
            metadata_only_module_names(&plan),
            Some(vec!["Acme_Foo".to_string()])
        );
    }

    #[test]
    fn metadata_only_module_names_rejects_native_recommendation() {
        let plan = changed_plan(ChangedPlanRecommendation::NativeFallback);

        assert!(metadata_only_module_names(&plan).is_none());
    }

    #[test]
    fn synthesize_output_rebuilds_module_sections_and_recurring_lines() {
        let cached = NativeOutput {
            keep_generated: true,
            stdout: "[SUCCESS]: Cache cleared successfully\nUpdating modules:\nold sections\nNothing to import.\nTail\n".to_string(),
            stderr: "".to_string(),
        };
        let module_order = vec!["Acme_Foo".to_string(), "Acme_Bar".to_string()];
        let plan = recurring_plan(vec![
            handler("Acme_Foo", RecurringKind::Schema),
            handler("Acme_Bar", RecurringKind::Data),
        ]);

        let output = synthesize_native_output(&cached, &module_order, &plan).expect("output");

        assert!(output.stdout.contains("Schema creation/updates:\nModule 'Acme_Foo':\nModule 'Acme_Bar':\nSchema post-updates:"));
        assert!(output
            .stdout
            .contains("Module 'Acme_Foo':\nRunning schema recurring...\nModule 'Acme_Bar':"));
        assert!(output
            .stdout
            .contains("Module 'Acme_Bar':\nRunning data recurring...\nNothing to import."));
    }

    fn changed_plan(recommendation: ChangedPlanRecommendation) -> ChangedPlan {
        ChangedPlan {
            schema_version: 1,
            status: ChangedPlanStatus::Changed,
            recommendation,
            current_manifest_hash: "current".to_string(),
            state_manifest_hash: Some("state".to_string()),
            file_manifest_match: Some(false),
            diff: ManifestDiff::default(),
            global_changes: Vec::new(),
            modules: vec![ChangedModule {
                module: "Acme_Foo".to_string(),
                root: "app/code/Acme/Foo".to_string(),
                classification: ChangedModuleClassification::MetadataOnlyNewModule,
                recommendation: ChangedModuleRecommendation::CandidateMetadataOnlyFastPath,
                changes: vec![ChangedInput {
                    path: "app/code/Acme/Foo/registration.php".to_string(),
                    change: ChangedInputChange::Added,
                    kind: Some(ManifestEntryKind::ModuleRegistration),
                }],
                blockers: Vec::new(),
            }],
            summary: ChangedPlanSummary::default(),
        }
    }

    fn recurring_plan(handlers: Vec<RecurringHandler>) -> RecurringPlan {
        RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 2,
            handlers,
            summary: RecurringSummary::default(),
        }
    }

    fn handler(module: &str, kind: RecurringKind) -> RecurringHandler {
        RecurringHandler {
            module: module.to_string(),
            kind,
            class_name: format!("{}\\Setup\\Recurring", module.replace('_', "\\")),
            path: format!("app/code/{}/Setup/Recurring.php", module.replace('_', "/")),
            action: RecurringAction::PredicateSkip,
            predicate: None,
            reason: "test".to_string(),
            classification_elapsed_ms: None,
            profile: None,
        }
    }
}
