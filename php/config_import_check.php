<?php
// Would `app:config:import` (run by setup:upgrade) change anything? Reproduces Magento's
// ChangeDetector: per config-import section, sha1(json_encode(section)) of the merged
// deployment config, compared with the `config_hash` flag. Prints only changed flags.
$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$sections = json_decode((string)@file_get_contents((string)getenv('SE_UPDATER_IMPORT_SECTIONS_FILE')), true);
if (!is_array($sections)) {
    se_updater_fail('missing import section payload', 10);
}

// Overrides that DeploymentConfig applies but the files do not show: fail closed.
$override = getenv('MAGENTO_DC__OVERRIDE');
if ($override !== false && $override !== '') {
    echo json_encode(['blocker' => 'MAGENTO_DC__OVERRIDE is set', 'sections' => new stdClass()]);
    exit(0);
}

$load = static function (string $path): array {
    if (!is_file($path)) {
        return [];
    }
    $data = require $path;
    if (!is_array($data)) {
        se_updater_fail($path . ' did not return an array', 11);
    }
    return $data;
};
// Magento\Framework\App\DeploymentConfig\Reader::load(): config.php, then env.php wins.
$config = array_replace_recursive(
    $load($root . '/app/etc/config.php'),
    $load($root . '/app/etc/env.php')
);
$env = $load($root . '/app/etc/env.php');

[$pdo, $prefix] = se_updater_connect($env);
$stmt = $pdo->prepare('SELECT flag_data FROM ' . se_updater_table($prefix, 'flag') . ' WHERE flag_code = ?');
$stmt->execute(['config_hash']);
$raw = $stmt->fetchColumn();
$stored = [];
$blocker = null;
if ($raw !== false && $raw !== null && $raw !== '') {
    $decoded = json_decode((string)$raw, true);
    if (is_array($decoded)) {
        $stored = $decoded;
    } else {
        $blocker = 'config_hash flag is not JSON';
    }
}

$result = [];
foreach ($sections as $section) {
    $section = (string)$section;
    $data = $config[$section] ?? null;
    // Magento\Deploy\Model\DeploymentConfig\ChangeDetector::hasChanges
    if ($data === null) {
        $changed = false;
    } elseif (empty($data) && !isset($stored[$section])) {
        $changed = false;
    } else {
        $changed = !isset($stored[$section]) || $stored[$section] !== sha1(json_encode($data));
    }
    $result[$section] = $changed;
}

echo json_encode(['blocker' => $blocker, 'sections' => (object)$result], JSON_THROW_ON_ERROR);
