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
if (!is_file($envPath)) {
    se_updater_fail('missing env.php: ' . $envPath, 10);
}

$env = require $envPath;
if (!is_array($env)) {
    se_updater_fail('env.php did not return an array', 11);
}

$db = $env['db'] ?? [];
$connections = $db['connection'] ?? [];
$connectionName = $env['resource']['default_setup']['connection'] ?? 'default';
$connection = $connections[$connectionName] ?? $connections['default'] ?? null;
if (!is_array($connection)) {
    se_updater_fail('missing default DB connection in env.php', 12);
}

$prefix = (string)($db['table_prefix'] ?? '');
if ($prefix !== '' && !preg_match('/^[A-Za-z0-9_]+$/', $prefix)) {
    se_updater_fail('unsafe table prefix: ' . $prefix, 13);
}

$host = (string)($connection['host'] ?? 'localhost');
$dbname = (string)($connection['dbname'] ?? '');
$username = (string)($connection['username'] ?? '');
$password = (string)($connection['password'] ?? '');
$port = isset($connection['port']) ? (string)$connection['port'] : '';
if ($dbname === '') {
    se_updater_fail('missing DB name in env.php', 14);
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

$setupModuleTable = se_updater_table($prefix, 'setup_module');
$patchListTable = se_updater_table($prefix, 'patch_list');

$setupModuleRows = $pdo
    ->query('SELECT module, schema_version, data_version FROM ' . $setupModuleTable . ' ORDER BY module')
    ->fetchAll();
$patchListRows = $pdo
    ->query('SELECT patch_name FROM ' . $patchListTable . ' ORDER BY patch_name')
    ->fetchAll();

$data = [
    'schema_version' => 1,
    'connection' => [
        'resource' => (string)$connectionName,
        'database' => $dbname,
        'table_prefix' => $prefix,
    ],
    'setup_module' => [
        'table' => $prefix . 'setup_module',
        'rows' => $setupModuleRows,
    ],
    'patch_list' => [
        'table' => $prefix . 'patch_list',
        'rows' => $patchListRows,
    ],
];

echo json_encode($data, JSON_THROW_ON_ERROR);
