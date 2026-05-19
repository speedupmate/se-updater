use crate::error::{Error, Result};
use crate::recurring::{
    RecurringAction, RecurringHandler, RecurringKind, RecurringPlan, RecurringProfileMode,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

const RECURRING_EXECUTOR_PHP: &str = r#"
function se_updater_fail(string $message, int $code): void {
    fwrite(STDERR, $message . PHP_EOL);
    exit($code);
}

function se_updater_kind(array $handler): string {
    $kind = $handler['kind'] ?? '';
    if ($kind !== 'schema' && $kind !== 'data') {
        se_updater_fail('unsupported recurring handler kind: ' . $kind, 21);
    }
    return $kind;
}

$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$root = rtrim($root, DIRECTORY_SEPARATOR);
$payload = getenv('SE_UPDATER_RECURRING_HANDLERS') ?: '';
$dryRun = getenv('SE_UPDATER_RECURRING_DRY_RUN') === '1';
if ($payload === '') {
    se_updater_fail('missing recurring handler payload', 10);
}
$handlers = json_decode($payload, true, 512, JSON_THROW_ON_ERROR);
if (!is_array($handlers)) {
    se_updater_fail('recurring handler payload must decode to an array', 11);
}

$bootstrapPath = $root . DIRECTORY_SEPARATOR . 'app/bootstrap.php';
if (!is_file($bootstrapPath)) {
    se_updater_fail('missing bootstrap.php: ' . $bootstrapPath, 12);
}
require $bootstrapPath;

$allowed = [
    'Magento\\Theme\\Setup\\RecurringData' => 'data',
    'Magento\\Indexer\\Setup\\Recurring' => 'schema',
    'Magento\\MessageQueue\\Setup\\Recurring' => 'schema',
    'Magento\\ConfigurableSampleData\\Setup\\RecurringData' => 'data',
];

function se_updater_profile_bridge_allowed(array $handler): bool {
    $profile = $handler['profile'] ?? null;
    return is_array($profile) && ($profile['mode'] ?? '') === 'bridge_execute';
}

try {
    $bootstrap = \Magento\Framework\App\Bootstrap::create(BP, $_SERVER);
    $objectManager = $bootstrap->getObjectManager();
    $moduleResource = $objectManager->get(\Magento\Framework\Module\ModuleResource::class);
    $schemaSetup = new \Magento\Setup\Module\Setup(
        $objectManager->get(\Magento\Framework\App\ResourceConnection::class)
    );
    $dataSetup = new \Magento\Setup\Module\DataSetup(
        $objectManager->get(\Magento\Framework\Module\Setup\Context::class)
    );

    $executed = [];
    foreach ($handlers as $handler) {
        if (($handler['action'] ?? '') !== 'requires_native') {
            continue;
        }
        $className = (string)($handler['class_name'] ?? '');
        $module = (string)($handler['module'] ?? '');
        $kind = se_updater_kind($handler);
        if ((!isset($allowed[$className]) || $allowed[$className] !== $kind) && !se_updater_profile_bridge_allowed($handler)) {
            se_updater_fail('recurring handler is not allowlisted for bridge execution: ' . $className . ' ' . $kind, 20);
        }
        if (!class_exists($className)) {
            se_updater_fail('recurring handler class does not exist: ' . $className, 22);
        }

        $setup = $kind === 'schema' ? $schemaSetup : $dataSetup;
        $version = $kind === 'schema'
            ? ($moduleResource->getDbVersion($module) ?: '')
            : ($moduleResource->getDataVersion($module) ?: '');
        $context = new \Magento\Setup\Model\ModuleContext($version);

        $handlerStart = microtime(true);
        if (!$dryRun) {
            $instance = $objectManager->create($className);
            if ($kind === 'schema' && !$instance instanceof \Magento\Framework\Setup\InstallSchemaInterface) {
                se_updater_fail('schema recurring handler does not implement InstallSchemaInterface: ' . $className, 23);
            }
            if ($kind === 'data' && !$instance instanceof \Magento\Framework\Setup\InstallDataInterface) {
                se_updater_fail('data recurring handler does not implement InstallDataInterface: ' . $className, 24);
            }
            $instance->install($setup, $context);
        }
        $elapsedMs = (int)round((microtime(true) - $handlerStart) * 1000);

        $executed[] = [
            'module' => $module,
            'kind' => $kind,
            'class_name' => $className,
            'dry_run' => $dryRun,
            'elapsed_ms' => $elapsedMs,
        ];
    }

    echo json_encode([
        'schema_version' => 1,
        'dry_run' => $dryRun,
        'executed' => $executed,
    ], JSON_THROW_ON_ERROR);
} catch (Throwable $e) {
    se_updater_fail($e->getMessage() . "\n" . $e->getTraceAsString(), 30);
}
"#;

const SUPPORTED_REQUIRES_NATIVE: &[(&str, RecurringKind)] = &[
    ("Magento_Theme", RecurringKind::Data),
    ("Magento_Indexer", RecurringKind::Schema),
    ("Magento_MessageQueue", RecurringKind::Schema),
    ("Magento_ConfigurableSampleData", RecurringKind::Data),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringExecutorResult {
    pub schema_version: u32,
    pub dry_run: bool,
    pub executed: Vec<RecurringExecutedHandler>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringExecutedHandler {
    pub module: String,
    pub kind: RecurringKind,
    pub class_name: String,
    pub dry_run: bool,
    pub elapsed_ms: u128,
}

pub fn has_handlers_to_execute(plan: &RecurringPlan) -> bool {
    plan.handlers
        .iter()
        .any(|handler| handler.action == RecurringAction::RequiresNative)
}

pub fn can_execute_plan(plan: &RecurringPlan) -> bool {
    plan.handlers.iter().all(|handler| match handler.action {
        RecurringAction::PredicateSkip => true,
        RecurringAction::RequiresNative => is_supported(handler),
        RecurringAction::Unknown => false,
    })
}

pub fn execute_recurring_handlers(
    root: &Path,
    plan: &RecurringPlan,
) -> Result<RecurringExecutorResult> {
    let handlers: Vec<&RecurringHandler> = plan
        .handlers
        .iter()
        .filter(|handler| handler.action == RecurringAction::RequiresNative)
        .collect();
    if handlers.is_empty() {
        return Ok(RecurringExecutorResult {
            schema_version: 1,
            dry_run: false,
            executed: Vec::new(),
        });
    }
    if handlers.iter().any(|handler| !is_supported(handler)) {
        let unsupported = handlers
            .iter()
            .find(|handler| !is_supported(handler))
            .expect("unsupported handler exists");
        return Err(Error::RecurringExecutorUnsupported(format!(
            "{} {:?}",
            unsupported.module, unsupported.kind
        )));
    }

    let payload = serde_json::to_string(&handlers)?;
    let output = Command::new("php")
        .arg("-d")
        .arg("display_errors=stderr")
        .arg("-r")
        .arg(RECURRING_EXECUTOR_PHP)
        .current_dir(root)
        .env("SE_UPDATER_ROOT", root)
        .env("SE_UPDATER_RECURRING_HANDLERS", payload)
        .output()
        .map_err(Error::RecurringExecutorStart)?;

    if !output.status.success() {
        return Err(Error::RecurringExecutorExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    Ok(serde_json::from_slice::<RecurringExecutorResult>(
        &output.stdout,
    )?)
}

fn is_supported(handler: &RecurringHandler) -> bool {
    SUPPORTED_REQUIRES_NATIVE
        .iter()
        .any(|(module, kind)| handler.module == *module && handler.kind == *kind)
        || handler
            .profile
            .as_ref()
            .is_some_and(|profile| profile.mode == RecurringProfileMode::BridgeExecute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_is_executable_when_all_required_handlers_are_supported() {
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 1,
            handlers: vec![handler(
                "Magento_MessageQueue",
                RecurringKind::Schema,
                RecurringAction::RequiresNative,
            )],
            summary: Default::default(),
        };

        assert!(can_execute_plan(&plan));
        assert!(has_handlers_to_execute(&plan));
    }

    #[test]
    fn plan_is_not_executable_when_unknown_handler_remains() {
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 1,
            handlers: vec![handler(
                "Vendor_Module",
                RecurringKind::Data,
                RecurringAction::Unknown,
            )],
            summary: Default::default(),
        };

        assert!(!can_execute_plan(&plan));
    }

    #[test]
    fn plan_is_executable_when_third_party_profile_allows_bridge() {
        let mut handler = handler(
            "Vendor_Module",
            RecurringKind::Data,
            RecurringAction::RequiresNative,
        );
        handler.profile = Some(crate::recurring::RecurringHandlerProfile {
            name: "vendor-module".to_string(),
            path: "rust/se-updater/profiles/recurring/vendor-module.json".to_string(),
            mode: RecurringProfileMode::BridgeExecute,
            package: None,
        });
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 1,
            handlers: vec![handler],
            summary: Default::default(),
        };

        assert!(can_execute_plan(&plan));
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
