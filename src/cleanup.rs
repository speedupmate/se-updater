use crate::error::{Error, Result};
use crate::util::normalize_path;
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

const CLEANUP_TARGETS: &[&str] = &[
    "generated/code",
    "generated/metadata",
    "pub/static",
    "var/view_preprocessed/pub/static",
];

#[derive(Debug, Clone, Default)]
pub struct CleanupOutput {
    pub messages: Vec<String>,
    pub cache_strategy: Option<String>,
}

pub fn run_skip_side_effects(root: &Path, keep_generated: bool) -> Result<CleanupOutput> {
    let cache_strategy = flush_config_and_clean_caches(root)?;

    if keep_generated {
        return Ok(CleanupOutput {
            messages: Vec::new(),
            cache_strategy: Some(cache_strategy.as_str().to_string()),
        });
    }

    let mut output = clean_generated_files(root);
    output.cache_strategy = Some(cache_strategy.as_str().to_string());
    Ok(output)
}

fn flush_config_and_clean_caches(root: &Path) -> Result<CacheMaintenanceStrategy> {
    if let CacheMaintenanceAttempt::Applied = try_fast_redis_cache_maintenance(root)? {
        return Ok(CacheMaintenanceStrategy::RedisDirect);
    }

    flush_config_and_clean_caches_via_magento(root)?;
    Ok(CacheMaintenanceStrategy::MagentoCacheManager)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheMaintenanceStrategy {
    RedisDirect,
    MagentoCacheManager,
}

impl CacheMaintenanceStrategy {
    fn as_str(self) -> &'static str {
        match self {
            CacheMaintenanceStrategy::RedisDirect => "redis_direct",
            CacheMaintenanceStrategy::MagentoCacheManager => "magento_cache_manager",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheMaintenanceAttempt {
    Applied,
    Unsupported,
}

#[derive(Debug, Clone, Deserialize)]
struct CacheEnvInspection {
    redis_extension_loaded: bool,
    frontends: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RedisEndpoint {
    server: String,
    port: i64,
    database: i64,
    password: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RedisCacheMaintenanceEligibility {
    Eligible,
    Unsupported(String),
}

fn inspect_cache_env(root: &Path) -> Option<CacheEnvInspection> {
    let script = r#"
$envPath = 'app/etc/env.php';
if (!is_file($envPath)) {
    echo json_encode(['redis_extension_loaded' => false, 'frontends' => null]);
    exit(0);
}
$env = require $envPath;
echo json_encode([
    'redis_extension_loaded' => extension_loaded('redis') && class_exists('Redis'),
    'frontends' => $env['cache']['frontend'] ?? [],
], JSON_UNESCAPED_SLASHES);
"#;

    let output = Command::new("php")
        .arg("-r")
        .arg(script)
        .current_dir(root)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    serde_json::from_slice(&output.stdout).ok()
}

fn redis_cache_maintenance_eligibility(
    inspection: &CacheEnvInspection,
) -> RedisCacheMaintenanceEligibility {
    if !inspection.redis_extension_loaded {
        return RedisCacheMaintenanceEligibility::Unsupported(
            "php redis extension is unavailable".to_string(),
        );
    }

    let Some(frontends) = inspection.frontends.as_object() else {
        return RedisCacheMaintenanceEligibility::Unsupported(
            "cache frontend config is not an object".to_string(),
        );
    };

    let unsupported = frontends
        .keys()
        .filter(|name| name.as_str() != "default" && name.as_str() != "page_cache")
        .cloned()
        .collect::<Vec<_>>();
    if !unsupported.is_empty() {
        return RedisCacheMaintenanceEligibility::Unsupported(format!(
            "unsupported cache frontends: {}",
            unsupported.join(", ")
        ));
    }

    let Some(default_frontend) = frontends.get("default") else {
        return RedisCacheMaintenanceEligibility::Unsupported(
            "missing default cache frontend".to_string(),
        );
    };
    if !is_redis_frontend(default_frontend) {
        return RedisCacheMaintenanceEligibility::Unsupported(
            "default frontend is not redis".to_string(),
        );
    }
    let default_endpoint = match redis_endpoint(default_frontend) {
        Ok(endpoint) => endpoint,
        Err(message) => return RedisCacheMaintenanceEligibility::Unsupported(message),
    };

    // Without an explicit page_cache frontend Magento falls back to its file page cache in
    // var/page_cache, which the Redis fast path does not clean.
    let Some(page_frontend) = frontends.get("page_cache") else {
        return RedisCacheMaintenanceEligibility::Unsupported(
            "page_cache frontend is not configured; Magento would use the file page cache"
                .to_string(),
        );
    };
    if !is_redis_frontend(page_frontend) {
        return RedisCacheMaintenanceEligibility::Unsupported(
            "page_cache frontend is not redis".to_string(),
        );
    }
    let page_endpoint = match redis_endpoint(page_frontend) {
        Ok(endpoint) => endpoint,
        Err(message) => return RedisCacheMaintenanceEligibility::Unsupported(message),
    };
    if default_endpoint != page_endpoint && page_id_prefix(page_frontend).is_err() {
        return RedisCacheMaintenanceEligibility::Unsupported(
            "missing or unsafe page_cache id_prefix".to_string(),
        );
    }

    RedisCacheMaintenanceEligibility::Eligible
}

fn is_redis_frontend(frontend: &Value) -> bool {
    let backend = frontend
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or_default();
    backend == "Magento\\Framework\\Cache\\Backend\\Redis" || backend == "Cm_Cache_Backend_Redis"
}

fn redis_endpoint(frontend: &Value) -> std::result::Result<RedisEndpoint, String> {
    let Some(options) = frontend.get("backend_options").and_then(Value::as_object) else {
        return Err("backend_options is not an object".to_string());
    };
    let server = options
        .get("server")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if server.is_empty() {
        return Err("missing redis server".to_string());
    }
    let port = option_i64(options, "port", 6379);
    let database = option_i64(options, "database", 0);
    let password = options
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    Ok(RedisEndpoint {
        server,
        port,
        database,
        password,
    })
}

fn option_i64(options: &serde_json::Map<String, Value>, key: &str, default: i64) -> i64 {
    match options.get(key) {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(default),
        Some(Value::String(value)) => value.parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn page_id_prefix(frontend: &Value) -> std::result::Result<&str, String> {
    let prefix = frontend
        .get("id_prefix")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err("missing or unsafe id_prefix".to_string());
    }
    Ok(prefix)
}

fn try_fast_redis_cache_maintenance(root: &Path) -> Result<CacheMaintenanceAttempt> {
    let Some(inspection) = inspect_cache_env(root) else {
        return Ok(CacheMaintenanceAttempt::Unsupported);
    };
    if !matches!(
        redis_cache_maintenance_eligibility(&inspection),
        RedisCacheMaintenanceEligibility::Eligible
    ) {
        return Ok(CacheMaintenanceAttempt::Unsupported);
    }

    let script = r#"
const SE_UPDATER_UNSUPPORTED = 20;
const SE_UPDATER_FAILED = 21;

function se_updater_unsupported(string $message): void {
    fwrite(STDERR, 'unsupported redis cache maintenance: ' . $message . PHP_EOL);
    exit(SE_UPDATER_UNSUPPORTED);
}

function se_updater_fail(string $message): void {
    fwrite(STDERR, 'redis cache maintenance failed: ' . $message . PHP_EOL);
    exit(SE_UPDATER_FAILED);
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
        se_updater_unsupported('backend_options is not an array');
    }
    $server = (string)($options['server'] ?? '');
    if ($server === '') {
        se_updater_unsupported('missing redis server');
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
        se_updater_unsupported('missing or unsafe id_prefix');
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
        se_updater_fail('unable to connect to redis ' . $server);
    }
    if ($options['password'] !== '' && !@$redis->auth($options['password'])) {
        se_updater_fail('redis authentication failed');
    }
    if (!@$redis->select($options['database'])) {
        se_updater_fail('unable to select redis database ' . $options['database']);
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
        if (method_exists($redis, 'unlink')) {
            @$redis->unlink($chunk);
        } else {
            @$redis->del($chunk);
        }
    }
}

if (!extension_loaded('redis') || !class_exists('Redis')) {
    se_updater_unsupported('php redis extension is unavailable');
}

$envPath = 'app/etc/env.php';
if (!is_file($envPath)) {
    se_updater_unsupported('missing env.php');
}
$env = require $envPath;
$frontends = $env['cache']['frontend'] ?? [];
if (!is_array($frontends)) {
    se_updater_unsupported('cache frontend config is not an array');
}
$unsupportedFrontends = array_diff(array_keys($frontends), ['default', 'page_cache']);
if (!empty($unsupportedFrontends)) {
    se_updater_unsupported('unsupported cache frontends: ' . implode(', ', $unsupportedFrontends));
}
$default = $frontends['default'] ?? null;
$page = $frontends['page_cache'] ?? null;
if (!se_updater_is_redis_frontend($default)) {
    se_updater_unsupported('default frontend is not redis');
}
if ($page !== null && !se_updater_is_redis_frontend($page)) {
    se_updater_unsupported('page_cache frontend is not redis');
}

$defaultOptions = se_updater_options($default);
$defaultRedis = se_updater_redis_connect($defaultOptions);
if (!@$defaultRedis->flushDB()) {
    se_updater_fail('default redis flushDB failed');
}

if ($page !== null) {
    $pageOptions = se_updater_options($page);
    if (!se_updater_same_redis_target($defaultOptions, $pageOptions)) {
        $pageRedis = se_updater_redis_connect($pageOptions);
        $tag = se_updater_id_prefix($page) . 'FPC';
        $ids = @$pageRedis->sMembers('zc:ti:' . $tag);
        if ($ids === false) {
            se_updater_fail('unable to read page cache FPC tag set');
        }
        $keys = array_map(static fn($id) => 'zc:k:' . $id, $ids);
        se_updater_unlink_keys($pageRedis, $keys);
    }
}
"#;

    let output = Command::new("php")
        .arg("-d")
        .arg("display_errors=stderr")
        .arg("-r")
        .arg(script)
        .current_dir(root)
        .output()
        .map_err(Error::CacheMaintenanceStart)?;

    if output.status.success() {
        return Ok(CacheMaintenanceAttempt::Applied);
    }

    if output.status.code() == Some(20) {
        return Ok(CacheMaintenanceAttempt::Unsupported);
    }

    // A partial direct Redis attempt is still safe to complete through Magento's
    // cache manager: the native path is idempotent and will clean any remaining
    // frontend/tag state.
    Ok(CacheMaintenanceAttempt::Unsupported)
}

fn flush_config_and_clean_caches_via_magento(root: &Path) -> Result<()> {
    let script = r#"
require 'app/bootstrap.php';
$bootstrap = \Magento\Framework\App\Bootstrap::create(BP, $_SERVER);
$objectManager = $bootstrap->getObjectManager();
$cacheManager = $objectManager->get(\Magento\Framework\App\Cache\Manager::class);
// Native setup:upgrade flushes config and then cleans all available types. In the
// skip path, module/config inputs are already proven unchanged, so resolving the
// type list before flushing config avoids an unnecessary config rebuild while
// cleaning the same type set.
$types = $cacheManager->getAvailableTypes();
$cacheManager->flush([\Magento\Framework\App\Cache\Type\Config::TYPE_IDENTIFIER]);
$cacheManager->clean($types);
"#;

    let output = Command::new("php")
        .arg("-r")
        .arg(script)
        .current_dir(root)
        .output()
        .map_err(Error::CacheMaintenanceStart)?;

    if output.status.success() {
        return Ok(());
    }

    Err(Error::CacheMaintenanceExit {
        code: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn clean_generated_files(root: &Path) -> CleanupOutput {
    let mut output = CleanupOutput::default();
    for relative in CLEANUP_TARGETS {
        empty_dir(root.join(relative), &mut output.messages);
    }
    output
}

fn empty_dir(path: PathBuf, messages: &mut Vec<String>) {
    let entries = match fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            messages.push(format!(
                "The directory '{}' doesn't exist - skipping cleanup",
                ensure_trailing_slash(&normalize_path(&path))
            ));
            return;
        }
        Err(error) => {
            messages.push(format!(
                "Unable to inspect cleanup directory '{}': {}",
                normalize_path(&path),
                error
            ));
            return;
        }
    };

    let mut children = entries
        .filter_map(std::result::Result::ok)
        .collect::<Vec<_>>();
    children.sort_by_key(|entry| entry.file_name());

    for child in children {
        let name = child.file_name();
        let name = name.to_string_lossy();
        if name == "." || name == ".." || name.starts_with('.') {
            continue;
        }

        let child_path = child.path();
        messages.push(normalize_path(&child_path));
        let result = match child.file_type() {
            Ok(file_type) if file_type.is_dir() => fs::remove_dir_all(&child_path),
            Ok(_) => fs::remove_file(&child_path),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            messages.push(format!(
                "Unable to remove '{}': {}",
                normalize_path(&child_path),
                error
            ));
        }
    }
}

fn ensure_trailing_slash(path: &str) -> String {
    if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cleanup_removes_non_hidden_direct_children_and_reports_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("generated/code/Vendor/Module")).expect("generated code");
        fs::write(root.join("generated/code/File.php"), b"php").expect("file");
        fs::write(root.join("generated/code/.htaccess"), b"deny").expect("hidden file");
        fs::create_dir_all(root.join("generated/metadata")).expect("metadata");
        fs::create_dir_all(root.join("pub/static/frontend")).expect("static");
        fs::create_dir_all(root.join("var/view_preprocessed/pub/static/adminhtml"))
            .expect("view preprocessed");

        let output = clean_generated_files(root);

        assert!(!root.join("generated/code/Vendor").exists());
        assert!(!root.join("generated/code/File.php").exists());
        assert!(root.join("generated/code/.htaccess").exists());
        assert!(!root.join("pub/static/frontend").exists());
        assert!(!root
            .join("var/view_preprocessed/pub/static/adminhtml")
            .exists());
        assert!(output
            .messages
            .iter()
            .any(|message| message.ends_with("/generated/code/File.php")));
        assert!(output
            .messages
            .iter()
            .any(|message| message.ends_with("/generated/code/Vendor")));
    }

    #[test]
    fn redis_cache_eligibility_accepts_valid_default_and_page_cache() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_"),
            "page_cache": redis_frontend("1", "b31_")
        }));

        assert_eq!(
            redis_cache_maintenance_eligibility(&inspection),
            RedisCacheMaintenanceEligibility::Eligible
        );
    }

    #[test]
    fn redis_cache_eligibility_accepts_same_db_page_cache_without_prefix() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_"),
            "page_cache": redis_frontend("0", "")
        }));

        assert_eq!(
            redis_cache_maintenance_eligibility(&inspection),
            RedisCacheMaintenanceEligibility::Eligible
        );
    }

    #[test]
    fn redis_cache_eligibility_accepts_passworded_redis_topology() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend_with_password("0", "b31_", "secret"),
            "page_cache": redis_frontend_with_password("1", "b31_", "secret")
        }));

        assert_eq!(
            redis_cache_maintenance_eligibility(&inspection),
            RedisCacheMaintenanceEligibility::Eligible
        );
    }

    #[test]
    fn redis_cache_eligibility_rejects_missing_separate_page_cache_prefix() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_"),
            "page_cache": redis_frontend("1", "")
        }));

        assert_unsupported_contains(&inspection, "unsafe page_cache id_prefix");
    }

    #[test]
    fn redis_cache_eligibility_rejects_missing_redis_extension() {
        let mut inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_")
        }));
        inspection.redis_extension_loaded = false;

        assert_unsupported_contains(&inspection, "redis extension");
    }

    #[test]
    fn redis_cache_eligibility_rejects_non_redis_default() {
        let inspection = cache_inspection(json!({
            "default": {
                "backend": "Magento\\Framework\\Cache\\Backend\\File",
                "backend_options": {}
            }
        }));

        assert_unsupported_contains(&inspection, "default frontend is not redis");
    }

    #[test]
    fn redis_cache_eligibility_rejects_extra_frontends() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_"),
            "page_cache": redis_frontend("1", "b31_"),
            "custom": redis_frontend("2", "b31_")
        }));

        assert_unsupported_contains(&inspection, "unsupported cache frontends: custom");
    }

    #[test]
    fn redis_cache_eligibility_rejects_missing_page_cache() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_")
        }));

        assert_unsupported_contains(&inspection, "page_cache frontend is not configured");
    }

    #[test]
    fn redis_cache_eligibility_rejects_non_redis_page_cache() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_"),
            "page_cache": {
                "backend": "Magento\\Framework\\Cache\\Backend\\File",
                "backend_options": {}
            }
        }));

        assert_unsupported_contains(&inspection, "page_cache frontend is not redis");
    }

    #[test]
    fn redis_cache_eligibility_rejects_unsafe_separate_page_cache_prefix() {
        let inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_"),
            "page_cache": redis_frontend("1", "../bad")
        }));

        assert_unsupported_contains(&inspection, "unsafe page_cache id_prefix");
    }

    #[test]
    fn redis_endpoint_parses_php_string_numbers() {
        let endpoint = redis_endpoint(&redis_frontend("12", "b31_")).expect("endpoint");

        assert_eq!(endpoint.database, 12);
        assert_eq!(endpoint.port, 6379);
    }

    fn cache_inspection(frontends: Value) -> CacheEnvInspection {
        CacheEnvInspection {
            redis_extension_loaded: true,
            frontends,
        }
    }

    fn redis_frontend(database: &str, id_prefix: &str) -> Value {
        redis_frontend_with_password(database, id_prefix, "")
    }

    fn redis_frontend_with_password(database: &str, id_prefix: &str, password: &str) -> Value {
        json!({
            "backend": "Magento\\Framework\\Cache\\Backend\\Redis",
            "id_prefix": id_prefix,
            "backend_options": {
                "server": "/var/run/redis/redis.sock",
                "database": database,
                "port": "6379",
                "password": password
            }
        })
    }

    fn assert_unsupported_contains(inspection: &CacheEnvInspection, expected: &str) {
        match redis_cache_maintenance_eligibility(inspection) {
            RedisCacheMaintenanceEligibility::Unsupported(message) => {
                assert!(
                    message.contains(expected),
                    "expected unsupported reason containing {expected:?}, got {message:?}"
                );
            }
            RedisCacheMaintenanceEligibility::Eligible => {
                panic!("expected unsupported cache maintenance eligibility")
            }
        }
    }
}
