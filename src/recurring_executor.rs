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

$allowlistPayload = getenv('SE_UPDATER_BRIDGE_ALLOWLIST') ?: '';
if ($allowlistPayload === '') {
    se_updater_fail('missing bridge allowlist payload', 13);
}
$allowed = json_decode($allowlistPayload, true, 512, JSON_THROW_ON_ERROR);
if (!is_array($allowed)) {
    se_updater_fail('bridge allowlist payload must decode to an object', 14);
}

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

    // Validate and instantiate every handler before any install() runs. DDL commits implicitly,
    // so a transaction cannot undo a partial run; failing before the first side effect can.
    $prepared = [];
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
        $instance = null;
        if (!$dryRun) {
            $instance = $objectManager->create($className);
            if ($kind === 'schema' && !$instance instanceof \Magento\Framework\Setup\InstallSchemaInterface) {
                se_updater_fail('schema recurring handler does not implement InstallSchemaInterface: ' . $className, 23);
            }
            if ($kind === 'data' && !$instance instanceof \Magento\Framework\Setup\InstallDataInterface) {
                se_updater_fail('data recurring handler does not implement InstallDataInterface: ' . $className, 24);
            }
        }
        $prepared[] = [$module, $kind, $className, $instance];
    }

    $executed = [];
    foreach ($prepared as [$module, $kind, $className, $instance]) {
        $setup = $kind === 'schema' ? $schemaSetup : $dataSetup;
        $version = $kind === 'schema'
            ? ($moduleResource->getDbVersion($module) ?: '')
            : ($moduleResource->getDataVersion($module) ?: '');
        $context = new \Magento\Setup\Model\ModuleContext($version);

        $handlerStart = microtime(true);
        if ($instance !== null) {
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

const MESSAGE_QUEUE_EXECUTOR_PHP: &str = r#"
function se_updater_fail(string $message, int $code): void {
    fwrite(STDERR, $message . PHP_EOL);
    exit($code);
}

function se_updater_quote_identifier(string $identifier): string {
    if (!preg_match('/^[A-Za-z0-9_]+$/', $identifier)) {
        se_updater_fail('unsafe table identifier: ' . $identifier, 20);
    }
    return '`' . str_replace('`', '``', $identifier) . '`';
}

function se_updater_table(string $prefix, string $name): string {
    return se_updater_quote_identifier($prefix . $name);
}

$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$envPath = rtrim($root, DIRECTORY_SEPARATOR) . DIRECTORY_SEPARATOR . 'app/etc/env.php';
$payload = getenv('SE_UPDATER_RECURRING_HANDLERS') ?: '';
if (!is_file($envPath)) {
    se_updater_fail('missing env.php: ' . $envPath, 10);
}
if ($payload === '') {
    se_updater_fail('missing recurring handler payload', 11);
}
$handlers = json_decode($payload, true, 512, JSON_THROW_ON_ERROR);
if (!is_array($handlers)) {
    se_updater_fail('recurring handler payload must decode to an array', 12);
}

$env = require $envPath;
$db = $env['db'] ?? [];
$connections = $db['connection'] ?? [];
$connectionName = $env['resource']['default_setup']['connection'] ?? 'default';
$connection = $connections[$connectionName] ?? $connections['default'] ?? null;
if (!is_array($connection)) {
    se_updater_fail('missing default DB connection in env.php', 13);
}
$prefix = (string)($db['table_prefix'] ?? '');
if ($prefix !== '' && !preg_match('/^[A-Za-z0-9_]+$/', $prefix)) {
    se_updater_fail('unsafe table prefix: ' . $prefix, 14);
}

$host = (string)($connection['host'] ?? 'localhost');
$dbname = (string)($connection['dbname'] ?? '');
$username = (string)($connection['username'] ?? '');
$password = (string)($connection['password'] ?? '');
$port = isset($connection['port']) ? (string)$connection['port'] : '';
if ($dbname === '') {
    se_updater_fail('missing DB name in env.php', 15);
}
if ($port === '' && preg_match('/^([^:]+):(\d+)$/', $host, $matches)) {
    $host = $matches[1];
    $port = $matches[2];
}
if ($host !== '' && $host[0] === '/') {
    $dsn = 'mysql:unix_socket=' . $host . ';dbname=' . $dbname . ';charset=utf8mb4';
} else {
    $dsn = 'mysql:host=' . $host . ';dbname=' . $dbname . ';charset=utf8mb4';
    if ($port !== '') {
        $dsn .= ';port=' . $port;
    }
}
$pdo = new PDO($dsn, $username, $password, [
    PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
    PDO::ATTR_DEFAULT_FETCH_MODE => PDO::FETCH_ASSOC,
]);
$init = (string)($connection['initStatements'] ?? '');
if ($init !== '') {
    $pdo->exec($init);
}

$table = se_updater_table($prefix, 'queue_poison_pill');
$version = uniqid('version-');
$start = microtime(true);
$count = (int)$pdo->query('SELECT COUNT(*) FROM ' . $table)->fetchColumn();
if ($count > 0) {
    $stmt = $pdo->prepare('UPDATE ' . $table . ' SET version = ?');
    $stmt->execute([$version]);
} else {
    $stmt = $pdo->prepare('INSERT INTO ' . $table . ' (version) VALUES (?)');
    $stmt->execute([$version]);
}
$elapsedMs = (int)round((microtime(true) - $start) * 1000);

$executed = [];
foreach ($handlers as $handler) {
    $executed[] = [
        'module' => (string)($handler['module'] ?? 'Magento_MessageQueue'),
        'kind' => (string)($handler['kind'] ?? 'schema'),
        'class_name' => (string)($handler['class_name'] ?? 'Magento\\MessageQueue\\Setup\\Recurring'),
        'dry_run' => false,
        'elapsed_ms' => $elapsedMs,
    ];
}

echo json_encode([
    'schema_version' => 1,
    'dry_run' => false,
    'executed' => $executed,
], JSON_THROW_ON_ERROR);
"#;

/// Magento-owned handlers the PHP bridge may execute when their predicate cannot prove clean.
/// This is the only allowlist: the bridge script receives it as JSON.
const BRIDGE_ALLOWLIST: &[(&str, RecurringKind, &str)] = &[
    (
        "Magento_Theme",
        RecurringKind::Data,
        "Magento\\Theme\\Setup\\RecurringData",
    ),
    (
        "Magento_Indexer",
        RecurringKind::Schema,
        "Magento\\Indexer\\Setup\\Recurring",
    ),
    (
        "Magento_ConfigurableSampleData",
        RecurringKind::Data,
        "Magento\\ConfigurableSampleData\\Setup\\RecurringData",
    ),
    (
        "Magento_MessageQueue",
        RecurringKind::Schema,
        "Magento\\MessageQueue\\Setup\\Recurring",
    ),
];

fn bridge_allowlist_payload() -> Result<String> {
    let map = BRIDGE_ALLOWLIST
        .iter()
        .map(|(_, kind, class_name)| {
            let kind = match kind {
                RecurringKind::Schema => "schema",
                RecurringKind::Data => "data",
            };
            ((*class_name).to_string(), serde_json::Value::from(kind))
        })
        .collect::<serde_json::Map<_, _>>();
    Ok(serde_json::to_string(&map)?)
}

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
    let script = executor_script_for_handlers(&handlers);
    let output = Command::new("php")
        .arg("-d")
        .arg("display_errors=stderr")
        .arg("-r")
        .arg(script)
        .current_dir(root)
        .env("SE_UPDATER_ROOT", root)
        .env("SE_UPDATER_RECURRING_HANDLERS", payload)
        .env("SE_UPDATER_BRIDGE_ALLOWLIST", bridge_allowlist_payload()?)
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

fn executor_script_for_handlers(handlers: &[&RecurringHandler]) -> &'static str {
    if handlers
        .iter()
        .all(|handler| is_message_queue_handler(handler))
    {
        MESSAGE_QUEUE_EXECUTOR_PHP
    } else {
        RECURRING_EXECUTOR_PHP
    }
}

fn is_message_queue_handler(handler: &RecurringHandler) -> bool {
    handler.module == "Magento_MessageQueue"
        && handler.kind == RecurringKind::Schema
        && handler
            .profile
            .as_ref()
            .is_some_and(|profile| profile.mode == RecurringProfileMode::MessageQueuePoisonPillSql)
}

fn is_supported(handler: &RecurringHandler) -> bool {
    BRIDGE_ALLOWLIST.iter().any(|(module, kind, class_name)| {
        handler.module == *module && handler.kind == *kind && handler.class_name == *class_name
    }) || handler.profile.as_ref().is_some_and(|profile| {
        matches!(
            profile.mode,
            RecurringProfileMode::BridgeExecute | RecurringProfileMode::MessageQueuePoisonPillSql
        )
    })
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
            handlers: vec![message_queue_handler(RecurringAction::RequiresNative)],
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

    #[test]
    fn bridge_allowlist_payload_matches_rust_allowlist() {
        let payload: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&bridge_allowlist_payload().expect("payload")).expect("json");

        assert_eq!(payload.len(), BRIDGE_ALLOWLIST.len());
        for (_, kind, class_name) in BRIDGE_ALLOWLIST {
            let expected = match kind {
                RecurringKind::Schema => "schema",
                RecurringKind::Data => "data",
            };
            assert_eq!(
                payload.get(*class_name).and_then(|v| v.as_str()),
                Some(expected)
            );
        }
        assert!(payload.contains_key("Magento\\Indexer\\Setup\\Recurring"));
    }

    #[test]
    fn allowlisted_module_with_unexpected_class_is_not_supported() {
        let mut indexer = handler(
            "Magento_Indexer",
            RecurringKind::Schema,
            RecurringAction::RequiresNative,
        );
        assert!(is_supported(&indexer));

        indexer.class_name = "Vendor\\Override\\Recurring".to_string();
        assert!(!is_supported(&indexer));
    }

    #[test]
    fn unsupported_handler_is_rejected_before_php_runs() {
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 2,
            handlers: vec![
                handler(
                    "Magento_Indexer",
                    RecurringKind::Schema,
                    RecurringAction::RequiresNative,
                ),
                handler(
                    "Vendor_Module",
                    RecurringKind::Data,
                    RecurringAction::RequiresNative,
                ),
            ],
            summary: Default::default(),
        };

        // A nonexistent root proves no PHP process is needed to reject the plan.
        let error = execute_recurring_handlers(Path::new("/nonexistent"), &plan)
            .expect_err("unsupported handler");
        assert!(matches!(error, Error::RecurringExecutorUnsupported(_)));
        assert!(error.to_string().contains("Vendor_Module"));
    }

    #[test]
    fn message_queue_only_plan_uses_direct_executor_script() {
        let message_queue = message_queue_handler(RecurringAction::RequiresNative);
        let handlers = vec![&message_queue];

        assert!(is_message_queue_handler(&message_queue));
        assert_eq!(
            executor_script_for_handlers(&handlers),
            MESSAGE_QUEUE_EXECUTOR_PHP
        );
    }

    #[test]
    fn mixed_plan_uses_magento_bridge_executor_script() {
        let message_queue = message_queue_handler(RecurringAction::RequiresNative);
        let theme = handler(
            "Magento_Theme",
            RecurringKind::Data,
            RecurringAction::RequiresNative,
        );
        let handlers = vec![&message_queue, &theme];

        assert_eq!(
            executor_script_for_handlers(&handlers),
            RECURRING_EXECUTOR_PHP
        );
    }

    fn handler(module: &str, kind: RecurringKind, action: RecurringAction) -> RecurringHandler {
        RecurringHandler {
            module: module.to_string(),
            kind,
            class_name: format!(
                "{}\\Setup\\{}",
                module.replace('_', "\\"),
                match kind {
                    RecurringKind::Schema => "Recurring",
                    RecurringKind::Data => "RecurringData",
                }
            ),
            path: format!("vendor/{module}/Setup/Recurring.php"),
            action,
            predicate: None,
            reason: "test".to_string(),
            classification_elapsed_ms: None,
            profile: None,
        }
    }

    fn message_queue_handler(action: RecurringAction) -> RecurringHandler {
        let mut handler = handler("Magento_MessageQueue", RecurringKind::Schema, action);
        handler.profile = Some(crate::recurring::RecurringHandlerProfile {
            name: "magento-message-queue-recurring".to_string(),
            path: "rust/se-updater/profiles/builtin/recurring/magento-message-queue.json"
                .to_string(),
            mode: RecurringProfileMode::MessageQueuePoisonPillSql,
            package: None,
        });
        handler
    }
}
