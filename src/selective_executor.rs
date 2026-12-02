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
    let template = parse_output_template(&cached.stdout)?;
    let schema_recurring = recurring_modules(recurring_plan, RecurringKind::Schema);
    let data_recurring = recurring_modules(recurring_plan, RecurringKind::Data);

    let mut stdout = String::new();
    stdout.push_str(template.prefix);
    stdout.push_str("Updating modules:\n");
    for (index, section) in OUTPUT_SECTIONS.iter().enumerate() {
        stdout.push_str(section.header);
        stdout.push('\n');
        let recurring = match section.recurring_line {
            Some("Running schema recurring...") => Some(&schema_recurring),
            Some(_) => Some(&data_recurring),
            None => None,
        };
        push_module_lines(
            &mut stdout,
            module_order,
            recurring,
            section.recurring_line.unwrap_or(""),
        );
        // Lines native prints after a section's module list (for example the cache clean between
        // schema and data setup) are kept from the cached native output.
        stdout.push_str(template.trailers[index]);
    }
    stdout.push_str(template.tail);

    // Colours come from the recorded native output, so synthesized lines look like native's.
    let stdout_ansi = cached
        .stdout_ansi
        .as_deref()
        .map(|template| crate::native::restyle(&stdout, template));
    Ok(NativeOutput {
        keep_generated: cached.keep_generated,
        stdout,
        stderr: cached.stderr.clone(),
        stdout_ansi,
        stderr_ansi: cached.stderr_ansi.clone(),
    })
}

struct OutputSection {
    header: &'static str,
    recurring_line: Option<&'static str>,
}

const OUTPUT_SECTIONS: [OutputSection; 4] = [
    OutputSection {
        header: "Schema creation/updates:",
        recurring_line: None,
    },
    OutputSection {
        header: "Schema post-updates:",
        recurring_line: Some("Running schema recurring..."),
    },
    OutputSection {
        header: "Data install/update:",
        recurring_line: None,
    },
    OutputSection {
        header: "Data post-updates:",
        recurring_line: Some("Running data recurring..."),
    },
];

struct OutputTemplate<'a> {
    prefix: &'a str,
    trailers: [&'a str; 4],
    tail: &'a str,
}

/// Splits cached native output into the text before the module sections, the lines each section
/// prints after its module list, and the tail. Any other line inside a module list means native
/// printed something this synthesis cannot reproduce, so the template is rejected (native runs).
fn parse_output_template(stdout: &str) -> Result<OutputTemplate<'_>> {
    let template_error = |message: String| Error::SelectiveOutputTemplate(message);
    let update_marker = "Updating modules:\n";
    let tail_marker = "Nothing to import.\n";
    let update_start = stdout.find(update_marker).ok_or_else(|| {
        template_error("cached native output is missing Updating modules section".to_string())
    })?;
    let body_start = update_start + update_marker.len();
    let tail_start = stdout[body_start..]
        .find(tail_marker)
        .map(|index| body_start + index)
        .ok_or_else(|| {
            template_error("cached native output is missing data-post tail marker".to_string())
        })?;
    let body = &stdout[body_start..tail_start];

    let mut header_offsets = Vec::with_capacity(OUTPUT_SECTIONS.len());
    let mut search_from = 0;
    for section in &OUTPUT_SECTIONS {
        let header = format!("{}\n", section.header);
        let offset = body[search_from..]
            .find(&header)
            .map(|index| search_from + index)
            .ok_or_else(|| {
                template_error(format!(
                    "cached native output is missing section {}",
                    section.header
                ))
            })?;
        if header_offsets.is_empty() && offset != 0 {
            return Err(template_error(
                "unexpected output before Schema creation/updates".to_string(),
            ));
        }
        header_offsets.push((offset, offset + header.len()));
        search_from = offset + header.len();
    }

    let mut trailers = [""; 4];
    for (index, section) in OUTPUT_SECTIONS.iter().enumerate() {
        let content_start = header_offsets[index].1;
        let content_end = header_offsets
            .get(index + 1)
            .map(|(start, _)| *start)
            .unwrap_or(body.len());
        let content = &body[content_start..content_end];
        let mut trailer_start = None;
        let mut position = 0;
        for line in content.split_inclusive('\n') {
            let text = line.trim_end_matches('\n');
            let is_module_line = text.starts_with("Module '") && text.ends_with("':");
            let is_recurring_line = section.recurring_line == Some(text);
            if is_module_line || is_recurring_line {
                if trailer_start.is_some() {
                    return Err(template_error(format!(
                        "unexpected output inside {} module list",
                        section.header
                    )));
                }
            } else if trailer_start.is_none() {
                trailer_start = Some(position);
            }
            position += line.len();
        }
        trailers[index] = trailer_start.map_or("", |start| &content[start..]);
    }

    Ok(OutputTemplate {
        prefix: &stdout[..update_start],
        trailers,
        tail: &stdout[tail_start..],
    })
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
            stdout: concat!(
                "[SUCCESS]: Cache cleared successfully\n",
                "Updating modules:\n",
                "Schema creation/updates:\nModule 'Acme_Bar':\n",
                "Schema post-updates:\nModule 'Acme_Bar':\nCache cleared\n",
                "Data install/update:\nModule 'Acme_Bar':\n",
                "Data post-updates:\nModule 'Acme_Bar':\nRunning data recurring...\n",
                "Nothing to import.\nTail\n"
            )
            .to_string(),
            stderr: "".to_string(),
            ..Default::default()
        };
        let module_order = vec!["Acme_Foo".to_string(), "Acme_Bar".to_string()];
        let plan = recurring_plan(vec![
            handler("Acme_Foo", RecurringKind::Schema),
            handler("Acme_Bar", RecurringKind::Data),
        ]);

        let output = synthesize_native_output(&cached, &module_order, &plan).expect("output");

        assert!(output.stdout.contains("Schema creation/updates:\nModule 'Acme_Foo':\nModule 'Acme_Bar':\nSchema post-updates:"));
        assert!(output.stdout.contains(
            "Module 'Acme_Foo':\nRunning schema recurring...\nModule 'Acme_Bar':\nCache cleared\nData install/update:"
        ));
        assert!(output
            .stdout
            .contains("Module 'Acme_Bar':\nRunning data recurring...\nNothing to import.\nTail\n"));
    }

    #[test]
    fn synthesis_rejects_unexpected_lines_inside_module_list() {
        let cached = NativeOutput {
            keep_generated: true,
            stdout: concat!(
                "Updating modules:\n",
                "Schema creation/updates:\nModule 'Acme_Bar':\nsome module output\nModule 'Acme_Baz':\n",
                "Schema post-updates:\n",
                "Data install/update:\n",
                "Data post-updates:\n",
                "Nothing to import.\n"
            )
            .to_string(),
            stderr: String::new(),
            ..Default::default()
        };
        let error = synthesize_native_output(&cached, &[], &recurring_plan(Vec::new()))
            .expect_err("interleaved output");
        assert!(error.to_string().contains("unexpected output inside"));
    }

    /// Real native `setup:upgrade` stdout captured on 2026-05-20 after adding a test module.
    const NATIVE_FIXTURE: &str =
        include_str!("../tests/fixtures/native-setup-upgrade-with-test-module.stdout");
    const FIXTURE_MODULE: &str = "Spmt_RustSetupUpgradeTest";

    #[test]
    fn synthesized_output_matches_real_native_output_byte_for_byte() {
        let module_line = format!("Module '{FIXTURE_MODULE}':\n");
        // The cached template is what native printed before the module existed.
        let cached = NativeOutput {
            keep_generated: true,
            stdout: NATIVE_FIXTURE.replace(&module_line, ""),
            stderr: String::new(),
            ..Default::default()
        };
        let (module_order, schema_recurring, data_recurring) =
            parse_native_sections(NATIVE_FIXTURE);
        assert!(module_order.contains(&FIXTURE_MODULE.to_string()));
        assert!(
            module_order.len() > 400,
            "fixture should hold the full module list"
        );

        let mut handlers = Vec::new();
        handlers.extend(
            schema_recurring
                .iter()
                .map(|m| handler(m, RecurringKind::Schema)),
        );
        handlers.extend(
            data_recurring
                .iter()
                .map(|m| handler(m, RecurringKind::Data)),
        );
        let plan = recurring_plan(handlers);

        let output = synthesize_native_output(&cached, &module_order, &plan).expect("output");

        assert_eq!(output.stdout, NATIVE_FIXTURE);
    }

    /// Coloured native `setup:upgrade --keep-generated --ansi` stdout recorded on 2026-12-02.
    const NATIVE_ANSI_FIXTURE: &str =
        include_str!("../tests/fixtures/native-setup-upgrade-keep-generated.ansi.stdout");

    #[test]
    fn restyle_reproduces_real_coloured_native_output() {
        let plain = crate::native::strip_ansi(NATIVE_ANSI_FIXTURE);
        assert_eq!(
            crate::native::restyle(&plain, NATIVE_ANSI_FIXTURE),
            NATIVE_ANSI_FIXTURE
        );
    }

    #[test]
    fn synthesized_coloured_output_matches_real_native_output() {
        let plain_native = crate::native::strip_ansi(NATIVE_ANSI_FIXTURE);
        let (module_order, schema_recurring, data_recurring) = parse_native_sections(&plain_native);
        // Pretend a module without recurring handlers was just added.
        let added = module_order
            .iter()
            .find(|module| !schema_recurring.contains(module) && !data_recurring.contains(module))
            .expect("a module without recurring handlers")
            .clone();
        let ansi_line = format!("\u{1b}[34mModule '{added}':\u{1b}[39m\n");
        assert!(
            NATIVE_ANSI_FIXTURE.contains(&ansi_line),
            "fixture uses Magento's blue module lines"
        );
        let before = NATIVE_ANSI_FIXTURE.replace(&ansi_line, "");
        let cached = NativeOutput::from_captured(true, before.as_bytes(), b"");

        let mut handlers = Vec::new();
        handlers.extend(
            schema_recurring
                .iter()
                .map(|m| handler(m, RecurringKind::Schema)),
        );
        handlers.extend(
            data_recurring
                .iter()
                .map(|m| handler(m, RecurringKind::Data)),
        );
        let output = synthesize_native_output(&cached, &module_order, &recurring_plan(handlers))
            .expect("output");

        assert_eq!(output.stdout, plain_native);
        assert_eq!(output.stdout_ansi.as_deref(), Some(NATIVE_ANSI_FIXTURE));
    }

    #[test]
    fn synthesis_rejects_template_without_section_markers() {
        let cached = NativeOutput {
            keep_generated: false,
            stdout: "[SUCCESS]: Cache cleared successfully\n".to_string(),
            stderr: String::new(),
            ..Default::default()
        };
        let error = synthesize_native_output(&cached, &[], &recurring_plan(Vec::new()))
            .expect_err("missing markers");
        assert!(matches!(error, Error::SelectiveOutputTemplate(_)));
    }

    /// Returns module order (from the first section) and the modules followed by a recurring
    /// line in the schema and data post-update sections.
    fn parse_native_sections(stdout: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
        let mut section = "";
        let mut order = Vec::new();
        let mut schema = Vec::new();
        let mut data = Vec::new();
        let mut last_module = String::new();
        for line in stdout.lines() {
            match line {
                "Schema creation/updates:"
                | "Schema post-updates:"
                | "Data install/update:"
                | "Data post-updates:" => {
                    section = match line {
                        "Schema creation/updates:" => "schema",
                        "Schema post-updates:" => "schema_post",
                        "Data install/update:" => "data",
                        _ => "data_post",
                    };
                    continue;
                }
                "Running schema recurring..." if section == "schema_post" => {
                    schema.push(last_module.clone())
                }
                "Running data recurring..." if section == "data_post" => {
                    data.push(last_module.clone())
                }
                _ => {}
            }
            if let Some(module) = line
                .strip_prefix("Module '")
                .and_then(|rest| rest.strip_suffix("':"))
            {
                last_module = module.to_string();
                if section == "schema" {
                    order.push(last_module.clone());
                }
            }
        }
        (order, schema, data)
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
            composer_lock: None,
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
