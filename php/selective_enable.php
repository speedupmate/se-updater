<?php
function se_updater_fail(string $message, int $code): void {
    fwrite(STDERR, $message . PHP_EOL);
    exit($code);
}

$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$root = rtrim($root, DIRECTORY_SEPARATOR);
$payload = (string)@file_get_contents((string)getenv('SE_UPDATER_SELECTIVE_MODULES_FILE'));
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
    // Class, message and location; the trace only with SE_UPDATER_DEBUG=1, after a marker that
    // se-updater splits off and prints to its stderr without storing it.
    $message = get_class($e) . ': ' . $e->getMessage() . ' (' . $e->getFile() . ':' . $e->getLine() . ')';
    if (getenv('SE_UPDATER_DEBUG') === '1') {
        $message .= "\n--- se-updater trace ---\n" . $e->getTraceAsString();
    }
    se_updater_fail($message, 30);
}
