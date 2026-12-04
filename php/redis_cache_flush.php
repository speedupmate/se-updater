<?php
const SE_UPDATER_UNSUPPORTED = 20;
const SE_UPDATER_FAILED = 21;

function se_updater_redis_unsupported(string $message): void {
    se_updater_fail('unsupported redis cache maintenance: ' . $message, SE_UPDATER_UNSUPPORTED);
}

function se_updater_redis_fail(string $message): void {
    se_updater_fail('redis cache maintenance failed: ' . $message, SE_UPDATER_FAILED);
}

function se_updater_is_redis_frontend($frontend): bool {
    if (!is_array($frontend)) {
        return false;
    }
    $backend = (string)($frontend['backend'] ?? '');
    return $backend === 'Magento\Framework\Cache\Backend\Redis'
        || $backend === 'Cm_Cache_Backend_Redis';
}

function se_updater_options(array $frontend): array {
    $options = $frontend['backend_options'] ?? [];
    if (!is_array($options)) {
        se_updater_redis_unsupported('backend_options is not an array');
    }
    $server = (string)($options['server'] ?? '');
    if ($server === '') {
        se_updater_redis_unsupported('missing redis server');
    }
    $database = (int)($options['database'] ?? 0);
    $port = (int)($options['port'] ?? 6379);
    $password = (string)($options['password'] ?? '');
    return [
        'server' => $server,
        'port' => $port,
        'database' => $database,
        'password' => $password,
    ];
}

function se_updater_id_prefix(array $frontend): string {
    $prefix = (string)($frontend['id_prefix'] ?? '');
    if ($prefix === '' || !preg_match('/^[A-Za-z0-9_]+$/', $prefix)) {
        se_updater_redis_unsupported('missing or unsafe id_prefix');
    }
    return $prefix;
}

function se_updater_redis_connect(array $options): Redis {
    $redis = new Redis();
    $server = $options['server'];
    $port = $options['port'];
    $ok = false;
    if (str_starts_with($server, '/')) {
        $ok = @$redis->connect($server);
    } else {
        $ok = @$redis->connect($server, $port);
    }
    if (!$ok) {
        se_updater_redis_fail('unable to connect to redis ' . $server);
    }
    if ($options['password'] !== '' && !@$redis->auth($options['password'])) {
        se_updater_redis_fail('redis authentication failed');
    }
    if (!@$redis->select($options['database'])) {
        se_updater_redis_fail('unable to select redis database ' . $options['database']);
    }
    return $redis;
}

function se_updater_same_redis_target(array $a, array $b): bool {
    return $a['server'] === $b['server']
        && $a['port'] === $b['port']
        && $a['database'] === $b['database']
        && $a['password'] === $b['password'];
}

function se_updater_unlink_keys(Redis $redis, array $keys): void {
    if (empty($keys)) {
        return;
    }
    foreach (array_chunk($keys, 500) as $chunk) {
        // Returns the number of keys removed (0 for keys already gone) or false on error.
        $removed = method_exists($redis, 'unlink') ? @$redis->unlink($chunk) : @$redis->del($chunk);
        if ($removed === false) {
            // Any failure exit makes se-updater complete the clean through Magento's cache manager.
            se_updater_redis_fail('page cache key delete failed: ' . (string)$redis->getLastError());
        }
    }
}

// --- main (everything above is helpers; tests load only the helpers) ---
if (!extension_loaded('redis') || !class_exists('Redis')) {
    se_updater_redis_unsupported('php redis extension is unavailable');
}

$envPath = 'app/etc/env.php';
if (!is_file($envPath)) {
    se_updater_redis_unsupported('missing env.php');
}
$env = require $envPath;
$frontends = $env['cache']['frontend'] ?? [];
if (!is_array($frontends)) {
    se_updater_redis_unsupported('cache frontend config is not an array');
}
$unsupportedFrontends = array_diff(array_keys($frontends), ['default', 'page_cache']);
if (!empty($unsupportedFrontends)) {
    se_updater_redis_unsupported('unsupported cache frontends: ' . implode(', ', $unsupportedFrontends));
}
$default = $frontends['default'] ?? null;
$page = $frontends['page_cache'] ?? null;
if (!se_updater_is_redis_frontend($default)) {
    se_updater_redis_unsupported('default frontend is not redis');
}
if ($page !== null && !se_updater_is_redis_frontend($page)) {
    se_updater_redis_unsupported('page_cache frontend is not redis');
}

$defaultOptions = se_updater_options($default);
$defaultRedis = se_updater_redis_connect($defaultOptions);
if (!@$defaultRedis->flushDB()) {
    se_updater_redis_fail('default redis flushDB failed');
}

if ($page !== null) {
    $pageOptions = se_updater_options($page);
    if (!se_updater_same_redis_target($defaultOptions, $pageOptions)) {
        $pageRedis = se_updater_redis_connect($pageOptions);
        $tag = se_updater_id_prefix($page) . 'FPC';
        $ids = @$pageRedis->sMembers('zc:ti:' . $tag);
        if ($ids === false) {
            se_updater_redis_fail('unable to read page cache FPC tag set');
        }
        $keys = array_map(static fn($id) => 'zc:k:' . $id, $ids);
        se_updater_unlink_keys($pageRedis, $keys);
    }
}
