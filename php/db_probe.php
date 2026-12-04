<?php
$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$envPath = rtrim($root, DIRECTORY_SEPARATOR) . DIRECTORY_SEPARATOR . 'app/etc/env.php';
if (!is_file($envPath)) {
    se_updater_fail('missing env.php: ' . $envPath, 10);
}

$env = require $envPath;
if (!is_array($env)) {
    se_updater_fail('env.php did not return an array', 11);
}

[$pdo, $prefix, $connectionName, $dbname] = se_updater_connect($env);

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
