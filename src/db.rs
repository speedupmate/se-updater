use crate::error::{Error, Result};
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

pub const DB_STATE_SCHEMA_VERSION: u32 = 1;

const DB_PROBE_PHP: &str = r#"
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
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbState {
    pub schema_version: u32,
    pub captured_at_unix: u64,
    pub hash: String,
    pub connection: DbConnectionFingerprint,
    pub setup_module: DbTableSnapshot,
    pub patch_list: DbTableSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbConnectionFingerprint {
    pub resource: String,
    pub database: String,
    pub table_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbTableSnapshot {
    pub table: String,
    pub rows: usize,
    pub hash: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawDbState {
    schema_version: u32,
    connection: DbConnectionFingerprint,
    setup_module: RawTable<SetupModuleRow>,
    patch_list: RawTable<PatchListRow>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawTable<T> {
    table: String,
    rows: Vec<T>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SetupModuleRow {
    module: String,
    schema_version: Option<String>,
    data_version: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PatchListRow {
    patch_name: String,
}

#[derive(Debug, Serialize)]
struct DbHashInput<'a> {
    schema_version: u32,
    connection: &'a DbConnectionFingerprint,
    setup_module: &'a [SetupModuleRow],
    patch_list: &'a [PatchListRow],
}

#[derive(Debug, Serialize)]
struct TableHashInput<'a, T> {
    schema_version: u32,
    table: &'a str,
    rows: &'a [T],
}

pub fn read_db_state(root: &Path) -> Result<DbState> {
    let output = Command::new("php")
        .arg("-d")
        .arg("display_errors=stderr")
        .arg("-r")
        .arg(DB_PROBE_PHP)
        .current_dir(root)
        .env("SE_UPDATER_ROOT", root)
        .output()
        .map_err(Error::DbProbeStart)?;

    if !output.status.success() {
        return Err(Error::DbProbeExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let raw = serde_json::from_slice::<RawDbState>(&output.stdout)?;
    build_db_state(raw)
}

fn build_db_state(raw: RawDbState) -> Result<DbState> {
    let setup_module = DbTableSnapshot {
        table: raw.setup_module.table.clone(),
        rows: raw.setup_module.rows.len(),
        hash: hash_table(&raw.setup_module.table, &raw.setup_module.rows)?,
    };
    let patch_list = DbTableSnapshot {
        table: raw.patch_list.table.clone(),
        rows: raw.patch_list.rows.len(),
        hash: hash_table(&raw.patch_list.table, &raw.patch_list.rows)?,
    };
    let hash = hash_db_state(&raw)?;

    Ok(DbState {
        schema_version: raw.schema_version,
        captured_at_unix: unix_now(),
        hash,
        connection: raw.connection,
        setup_module,
        patch_list,
    })
}

fn hash_db_state(raw: &RawDbState) -> Result<String> {
    let input = DbHashInput {
        schema_version: DB_STATE_SCHEMA_VERSION,
        connection: &raw.connection,
        setup_module: &raw.setup_module.rows,
        patch_list: &raw.patch_list.rows,
    };
    let encoded = serde_json::to_vec(&input)?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

fn hash_table<T: Serialize>(table: &str, rows: &[T]) -> Result<String> {
    let input = TableHashInput {
        schema_version: DB_STATE_SCHEMA_VERSION,
        table,
        rows,
    };
    let encoded = serde_json::to_vec(&input)?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_state_hash_is_stable_for_same_rows() {
        let raw = RawDbState {
            schema_version: 1,
            connection: DbConnectionFingerprint {
                resource: "default".to_string(),
                database: "magento".to_string(),
                table_prefix: "".to_string(),
            },
            setup_module: RawTable {
                table: "setup_module".to_string(),
                rows: vec![SetupModuleRow {
                    module: "Magento_Store".to_string(),
                    schema_version: Some("2.0.0".to_string()),
                    data_version: Some("2.0.0".to_string()),
                }],
            },
            patch_list: RawTable {
                table: "patch_list".to_string(),
                rows: vec![PatchListRow {
                    patch_name: "Magento\\Store\\Setup\\Patch\\Data\\Init".to_string(),
                }],
            },
        };

        let first = build_db_state(raw).expect("state builds");
        let second_hash = first.hash.clone();
        assert_eq!(first.hash, second_hash);
        assert_eq!(first.setup_module.rows, 1);
        assert_eq!(first.patch_list.rows, 1);
    }

    #[test]
    fn setup_module_rows_are_part_of_db_state() {
        let first = build_db_state(raw_state("")).expect("first state builds");
        let mut changed = raw_state("");
        changed.setup_module.rows[0].schema_version = Some("2.0.1".to_string());
        let second = build_db_state(changed).expect("second state builds");

        assert_ne!(first.setup_module.hash, second.setup_module.hash);
        assert_ne!(first.hash, second.hash);
    }

    #[test]
    fn patch_list_rows_are_part_of_db_state() {
        let first = build_db_state(raw_state("")).expect("first state builds");
        let mut changed = raw_state("");
        changed.patch_list.rows.push(PatchListRow {
            patch_name: "Acme\\Foo\\Setup\\Patch\\Data\\AddThing".to_string(),
        });
        let second = build_db_state(changed).expect("second state builds");

        assert_ne!(first.patch_list.hash, second.patch_list.hash);
        assert_ne!(first.hash, second.hash);
    }

    #[test]
    fn table_prefix_is_part_of_db_state() {
        let prefixed = build_db_state(raw_state("m2_")).expect("prefixed state builds");
        let unprefixed = build_db_state(raw_state("")).expect("unprefixed state builds");

        assert_eq!(prefixed.connection.table_prefix, "m2_");
        assert_eq!(prefixed.setup_module.table, "m2_setup_module");
        assert_eq!(prefixed.patch_list.table, "m2_patch_list");
        assert_ne!(prefixed.hash, unprefixed.hash);
    }

    fn raw_state(prefix: &str) -> RawDbState {
        RawDbState {
            schema_version: 1,
            connection: DbConnectionFingerprint {
                resource: "default".to_string(),
                database: "magento".to_string(),
                table_prefix: prefix.to_string(),
            },
            setup_module: RawTable {
                table: format!("{prefix}setup_module"),
                rows: vec![SetupModuleRow {
                    module: "Magento_Store".to_string(),
                    schema_version: Some("2.0.0".to_string()),
                    data_version: Some("2.0.0".to_string()),
                }],
            },
            patch_list: RawTable {
                table: format!("{prefix}patch_list"),
                rows: vec![PatchListRow {
                    patch_name: "Magento\\Store\\Setup\\Patch\\Data\\Init".to_string(),
                }],
            },
        }
    }
}
