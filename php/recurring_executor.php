<?php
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
$payload = (string)@file_get_contents((string)getenv('SE_UPDATER_RECURRING_HANDLERS_FILE'));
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

$allowlistPayload = (string)@file_get_contents((string)getenv('SE_UPDATER_BRIDGE_ALLOWLIST_FILE'));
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
    // As bin/magento does: a PHP warning or notice in a handler aborts the run (and se-updater
    // falls back to native) instead of passing silently.
    set_error_handler([new \Magento\Framework\App\ErrorHandler(), 'handler']);
    $bootstrap = \Magento\Framework\App\Bootstrap::create(BP, $_SERVER);
    $objectManager = $bootstrap->getObjectManager();
    // As Installer::installSchema/installDataFixtures do: keeps reindexing in recurring handlers
    // serial (Magento\Indexer\Model\ProcessManager checks this flag).
    $objectManager->get(\Magento\Framework\Registry::class)->register('setup-mode-enabled', true);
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
    // Class, message and location; the trace only with SE_UPDATER_DEBUG=1, after a marker that
    // se-updater splits off and prints to its stderr without storing it.
    $message = get_class($e) . ': ' . $e->getMessage() . ' (' . $e->getFile() . ':' . $e->getLine() . ')';
    if (getenv('SE_UPDATER_DEBUG') === '1') {
        $message .= "\n--- se-updater trace ---\n" . $e->getTraceAsString();
    }
    se_updater_fail($message, 30);
}
