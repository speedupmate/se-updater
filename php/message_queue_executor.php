<?php
$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$envPath = rtrim($root, DIRECTORY_SEPARATOR) . DIRECTORY_SEPARATOR . 'app/etc/env.php';
$payload = (string)@file_get_contents((string)getenv('SE_UPDATER_RECURRING_HANDLERS_FILE'));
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
[$pdo, $prefix, $connectionName, $dbname] = se_updater_connect($env);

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
