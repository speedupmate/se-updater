<?php
$envPath = 'app/etc/env.php';
if (!is_file($envPath)) {
    echo json_encode(['redis_extension_loaded' => false, 'frontends' => null]);
    exit(0);
}
$env = require $envPath;
echo json_encode([
    'redis_extension_loaded' => extension_loaded('redis') && class_exists('Redis'),
    'frontends' => $env['cache']['frontend'] ?? [],
    // Varnish hosts: native's full_page clean purges them (FlushAllCacheObserver).
    'http_cache_hosts' => !empty($env['http_cache_hosts']),
], JSON_UNESCAPED_SLASHES);
