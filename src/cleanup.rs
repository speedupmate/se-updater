use crate::error::{Error, Result};
use crate::util::normalize_path;
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const CACHE_ENV_PHP: &str = include_str!("../php/cache_env.php");
const REDIS_CACHE_FLUSH_PHP: &str = include_str!("../php/redis_cache_flush.php");
const CACHE_MANAGER_CLEAN_PHP: &str = include_str!("../php/cache_manager_clean.php");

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
    /// env.php has `http_cache_hosts` (Varnish).
    #[serde(default)]
    http_cache_hosts: bool,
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
    let script = CACHE_ENV_PHP;

    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script,
            with_connect: false,
            display_errors_stderr: false,
            env: &[],
            payloads: &[],
        },
    )
    .ok()?;

    if !output.status.success() {
        return None;
    }

    serde_json::from_slice(&output.stdout).ok()
}

fn redis_cache_maintenance_eligibility(
    inspection: &CacheEnvInspection,
) -> RedisCacheMaintenanceEligibility {
    if inspection.http_cache_hosts {
        // Native's full_page clean purges Varnish through http_cache_hosts; a direct Redis
        // flush cannot, so use Magento's cache manager (same observer as native).
        return RedisCacheMaintenanceEligibility::Unsupported(
            "http_cache_hosts is configured: Varnish must be purged by Magento's cache clean"
                .to_string(),
        );
    }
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

    let script = REDIS_CACHE_FLUSH_PHP;

    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script,
            with_connect: false,
            display_errors_stderr: true,
            env: &[],
            payloads: &[],
        },
    )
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
    let script = CACHE_MANAGER_CLEAN_PHP;

    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script,
            with_connect: false,
            display_errors_stderr: false,
            env: &[],
            payloads: &[],
        },
    )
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
    fn redis_cache_eligibility_rejects_varnish_installs() {
        let mut inspection = cache_inspection(json!({
            "default": redis_frontend("0", "b31_"),
            "page_cache": redis_frontend("1", "b31_")
        }));
        inspection.http_cache_hosts = true;

        assert_unsupported_contains(&inspection, "http_cache_hosts");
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
            http_cache_hosts: false,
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

    #[test]
    fn redis_fast_path_fails_when_a_page_cache_delete_fails() {
        let redis_loaded = std::process::Command::new("php")
            .args(["-r", "exit(extension_loaded('redis') ? 0 : 1);"])
            .status()
            .is_ok_and(|status| status.success());
        if !redis_loaded {
            eprintln!("skipping: php redis extension is not available");
            return;
        }
        let helpers = REDIS_CACHE_FLUSH_PHP
            .split("// --- main")
            .next()
            .expect("helpers");
        let script = format!(
            "{helpers}\n\
             class FailingRedis extends Redis {{\n\
                 public function __construct() {{}}\n\
                 public function unlink(array|string $key, string ...$other_keys): Redis|int|false {{ return false; }}\n\
                 public function getLastError(): ?string {{ return 'READONLY'; }}\n\
             }}\n\
             se_updater_unlink_keys(new FailingRedis(), ['zc:k:a']);\n\
             echo 'not reached';\n"
        );
        let temp = tempfile::tempdir().expect("tempdir");

        let output = crate::php::run(
            temp.path(),
            crate::php::PhpRun {
                script: &script,
                with_connect: false,
                display_errors_stderr: true,
                env: &[],
                payloads: &[],
            },
        )
        .expect("php runs");

        assert_eq!(
            output.status.code(),
            Some(21),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("page cache key delete failed: READONLY"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("not reached"));
    }
}
