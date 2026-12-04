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

function se_updater_table_exists(PDO $pdo, string $prefix, string $name): bool {
    $stmt = $pdo->prepare('SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?');
    $stmt->execute([$prefix . $name]);
    return (bool)$stmt->fetchColumn();
}


function se_updater_theme_registration_rows(string $root): array {
    $autoloadPath = $root . DIRECTORY_SEPARATOR . 'app' . DIRECTORY_SEPARATOR . 'autoload.php';
    if (!is_file($autoloadPath)) {
        return [];
    }
    require_once $autoloadPath;
    $nonComposerPath = $root . DIRECTORY_SEPARATOR . 'app' . DIRECTORY_SEPARATOR . 'etc' . DIRECTORY_SEPARATOR . 'NonComposerComponentRegistration.php';
    if (is_file($nonComposerPath)) {
        require_once $nonComposerPath;
    }
    if (!class_exists(\Magento\Framework\Component\ComponentRegistrar::class)) {
        return [];
    }

    $registrar = new \Magento\Framework\Component\ComponentRegistrar();
    $paths = $registrar->getPaths(\Magento\Framework\Component\ComponentRegistrar::THEME);
    $rows = [];
    foreach ($paths as $code => $path) {
        $registrationPath = rtrim((string)$path, DIRECTORY_SEPARATOR) . DIRECTORY_SEPARATOR . 'registration.php';
        $themePath = rtrim((string)$path, DIRECTORY_SEPARATOR) . DIRECTORY_SEPARATOR . 'theme.xml';
        $rows[] = [
            'code' => (string)$code,
            'path' => (string)$path,
            'registration_sha256' => is_file($registrationPath) ? hash_file('sha256', $registrationPath) : '',
            'theme_xml_sha256' => is_file($themePath) ? hash_file('sha256', $themePath) : '',
        ];
    }
    usort($rows, static fn(array $a, array $b): int => strcmp($a['code'], $b['code']));
    return $rows;
}

function se_updater_section(string $name, array $rows): array {
    return [
        'name' => $name,
        'missing' => false,
        'rows' => count($rows),
        'sha256' => hash('sha256', json_encode($rows, JSON_THROW_ON_ERROR)),
    ];
}

function se_updater_missing_section(string $name): array {
    return [
        'name' => $name,
        'missing' => true,
        'rows' => 0,
        'sha256' => hash('sha256', 'missing'),
    ];
}

function se_updater_query_section(PDO $pdo, string $name, string $sql): array {
    return se_updater_section($name, $pdo->query($sql)->fetchAll(PDO::FETCH_ASSOC));
}

function se_updater_table_section(PDO $pdo, string $prefix, string $name, string $sql): array {
    if (!se_updater_table_exists($pdo, $prefix, $name)) {
        return se_updater_missing_section($name);
    }
    return se_updater_query_section($pdo, $name, $sql);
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

$sections = [];

$sections[] = se_updater_section('theme_registrations', se_updater_theme_registration_rows($root));
$sections[] = se_updater_table_section(
    $pdo,
    $prefix,
    'theme',
    'SELECT theme_id, parent_id, theme_path, theme_title, area, type, code FROM ' . se_updater_table($prefix, 'theme') . ' ORDER BY area, theme_path, theme_id'
);
$sections[] = se_updater_table_section(
    $pdo,
    $prefix,
    'design_config_grid_flat',
    'SELECT entity_id, store_website_id, store_group_id, store_id, theme_theme_id FROM ' . se_updater_table($prefix, 'design_config_grid_flat') . ' ORDER BY entity_id'
);
$sections[] = se_updater_query_section(
    $pdo,
    'information_schema_tables',
    'SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME'
);
$sections[] = se_updater_query_section(
    $pdo,
    'information_schema_primary_columns',
    "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND COLUMN_KEY = 'PRI' ORDER BY TABLE_NAME, COLUMN_NAME"
);
$sections[] = se_updater_query_section(
    $pdo,
    'information_schema_foreign_keys',
    'SELECT TABLE_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME IS NOT NULL ORDER BY TABLE_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME'
);
$sections[] = se_updater_query_section(
    $pdo,
    'information_schema_triggers',
    'SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() ORDER BY TRIGGER_NAME'
);
$sections[] = se_updater_table_section(
    $pdo,
    $prefix,
    'indexer_state',
    "SELECT indexer_id, status, hash_config, CASE WHEN status = 'working' AND TIMESTAMPDIFF(SECOND, updated, UTC_TIMESTAMP()) < 300 THEN 'recent_working' WHEN status = 'working' THEN 'stale_working' ELSE 'not_working' END AS working_age_bucket FROM " . se_updater_table($prefix, 'indexer_state') . " ORDER BY indexer_id"
);
$sections[] = se_updater_table_section(
    $pdo,
    $prefix,
    'mview_state',
    "SELECT view_id, mode, status, version_id FROM " . se_updater_table($prefix, 'mview_state') . " ORDER BY view_id"
);
if (se_updater_table_exists($pdo, $prefix, 'mview_state')) {
    $viewIds = $pdo->query('SELECT view_id FROM ' . se_updater_table($prefix, 'mview_state') . ' ORDER BY view_id')->fetchAll(PDO::FETCH_COLUMN);
    $changelogStmt = $pdo->prepare('SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?');
    $changelogRows = [];
    foreach ($viewIds as $viewId) {
        $changelogTable = $prefix . (string)$viewId . '_cl';
        $changelogStmt->execute([$changelogTable]);
        if (!(bool)$changelogStmt->fetchColumn()) {
            $changelogRows[] = ['view_id' => (string)$viewId, 'max_version_id' => 'missing'];
            continue;
        }
        $maxVersion = $pdo->query('SELECT MAX(version_id) FROM ' . se_updater_quote_identifier($changelogTable))->fetchColumn();
        $changelogRows[] = [
            'view_id' => (string)$viewId,
            'max_version_id' => $maxVersion === null || $maxVersion === false ? 'empty' : (string)$maxVersion,
        ];
    }
    $sections[] = se_updater_section('mview_changelog_versions', $changelogRows);
} else {
    $sections[] = se_updater_missing_section('mview_changelog_versions');
}
$sections[] = se_updater_table_section(
    $pdo,
    $prefix,
    'queue',
    'SELECT name FROM ' . se_updater_table($prefix, 'queue') . ' ORDER BY name'
);
$sections[] = se_updater_table_section(
    $pdo,
    $prefix,
    'core_config_data',
    'SELECT scope, scope_id, path, value FROM ' . se_updater_table($prefix, 'core_config_data') . ' ORDER BY scope, scope_id, path'
);
if (se_updater_table_exists($pdo, $prefix, 'cron_schedule')) {
    $sections[] = se_updater_query_section(
        $pdo,
        'cron_schedule_running',
        "SELECT schedule_id, job_code, status, created_at, scheduled_at, executed_at FROM " . se_updater_table($prefix, 'cron_schedule') . " WHERE status = 'running' ORDER BY schedule_id"
    );
} else {
    $sections[] = se_updater_missing_section('cron_schedule_running');
}
$sections[] = se_updater_table_section(
    $pdo,
    $prefix,
    'sales_sequence_meta',
    'SELECT entity_type, store_id, sequence_table FROM ' . se_updater_table($prefix, 'sales_sequence_meta') . ' ORDER BY entity_type, store_id'
);

$data = [
    'schema_version' => 2,
    'predicate_contract_version' => (int)(getenv('SE_UPDATER_RECURRING_PREDICATE_CONTRACT_VERSION') ?: 1),
    'profile_payload_hash' => (string)(getenv('SE_UPDATER_RECURRING_PROFILE_HASH') ?: ''),
    'connection' => [
        'resource' => (string)$connectionName,
        'database' => $dbname,
        'table_prefix' => $prefix,
    ],
    'sections' => $sections,
];

echo json_encode($data, JSON_THROW_ON_ERROR);
