<?php
// Per-top-level-key digests of app/etc/config.php and app/etc/env.php. Values never leave this
// script: env.php holds the DB password and the crypt key.
$root = getenv('SE_UPDATER_ROOT') ?: getcwd();

function se_updater_load_array(string $path, bool $required): ?array {
    if (!is_file($path)) {
        if ($required) {
            fwrite(STDERR, 'missing ' . $path . PHP_EOL);
            exit(10);
        }
        return null;
    }
    $data = require $path;
    if (!is_array($data)) {
        fwrite(STDERR, $path . ' did not return an array' . PHP_EOL);
        exit(11);
    }
    return $data;
}

$config = se_updater_load_array($root . '/app/etc/config.php', true);
$env = se_updater_load_array($root . '/app/etc/env.php', false);

// Keyed with a value derived from env.php's crypt key, so a leaked state.json does not allow
// guessing secret values offline; whoever can read env.php has them anyway.
$secret = hash('sha256', 'se-updater-config-snapshot:' . json_encode($env['crypt'] ?? null));
$digest = static function ($value) use ($secret): string {
    $json = json_encode(
        $value,
        JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_PRESERVE_ZERO_FRACTION | JSON_THROW_ON_ERROR
    );
    return hash_hmac('sha256', $json, $secret);
};
$keyDigests = static function (array $data) use ($digest): array {
    $digests = [];
    foreach ($data as $key => $value) {
        $digests[(string)$key] = $digest($value);
    }
    ksort($digests, SORT_STRING);
    return $digests;
};

$modules = [];
foreach (($config['modules'] ?? []) as $name => $enabled) {
    $modules[] = ['name' => (string)$name, 'enabled' => (int)$enabled];
}

echo json_encode([
    'schema_version' => 1,
    'config_php' => [
        // In file order: Magento writes modules in sequence order.
        'modules' => $modules,
        'keys' => $keyDigests($config),
    ],
    'env_php' => $env === null ? null : ['keys' => $keyDigests($env)],
], JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR);
