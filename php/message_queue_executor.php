<?php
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
