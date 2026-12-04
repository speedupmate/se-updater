//! MySQL fixtures for tests of the PHP scripts that need no Magento bootstrap (DB probe,
//! recurring runtime probe, message-queue executor, config import check).
//!
//! Those tests are `#[ignore]`d, so a plain `cargo test` lists them as ignored instead of
//! passing them without a database. `make test-db` (and CI) run them with `--include-ignored`
//! against a throwaway server, setting `SE_UPDATER_TEST_DB_HOST` (host or unix socket path),
//! `_PORT`, `_NAME` (default `se_updater_test`), `_USER` (default `root`) and `_PASSWORD`.
//! Every fixture uses its own table prefix and drops its tables on drop.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

pub struct TestDb {
    host: String,
    port: String,
    name: String,
    user: String,
    password: String,
}

/// Connection settings for the test database. Panics when `SE_UPDATER_TEST_DB_HOST` is unset:
/// the DB-backed tests only run on purpose (`make test-db`, CI) and must not pass silently.
pub fn test_db() -> TestDb {
    let var = |name: &str| std::env::var(format!("SE_UPDATER_TEST_DB_{name}")).ok();
    let host = var("HOST")
        .filter(|host| !host.is_empty())
        .expect("SE_UPDATER_TEST_DB_HOST is not set: run MySQL-backed tests with `make test-db`");
    TestDb {
        host,
        port: var("PORT").unwrap_or_default(),
        name: var("NAME").unwrap_or_else(|| "se_updater_test".to_string()),
        user: var("USER").unwrap_or_else(|| "root".to_string()),
        password: var("PASSWORD").unwrap_or_default(),
    }
}

/// A temp Magento root whose `app/etc/env.php` points at the test database with a unique
/// table prefix. Tables created through [`Fixture::exec`] are dropped on drop.
pub struct Fixture {
    temp: tempfile::TempDir,
    pub prefix: String,
    created: Vec<String>,
}

impl TestDb {
    pub fn fixture(&self, driver_options: bool) -> Fixture {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let prefix = format!(
            "t{}_{}_",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let temp = tempfile::tempdir().expect("tempdir");
        // A harmless option that proves driver_options reach PDO.
        let options = if driver_options { DRIVER_OPTION } else { "" };
        let env = format!(
            "<?php return ['db' => ['table_prefix' => '{prefix}', 'connection' => ['default' => [\
             'host' => {host:?}, 'port' => {port:?}, 'dbname' => {name:?}, \
             'username' => {user:?}, 'password' => {password:?}, {options}]]]];\n",
            host = self.host,
            port = self.port,
            name = self.name,
            user = self.user,
            password = self.password,
        );
        let etc = temp.path().join("app/etc");
        std::fs::create_dir_all(&etc).expect("app/etc");
        std::fs::write(etc.join("env.php"), env).expect("env.php");
        Fixture {
            temp,
            prefix,
            created: Vec::new(),
        }
    }
}

impl Fixture {
    pub fn root(&self) -> PathBuf {
        self.temp.path().to_path_buf()
    }

    /// Rewrites env.php so the same connection also carries driver_options.
    pub fn enable_driver_options(&self) {
        let path = self.temp.path().join("app/etc/env.php");
        let env = std::fs::read_to_string(&path).expect("env.php");
        let env = env.replacen("]]]];", &format!("{DRIVER_OPTION}]]]];"), 1);
        assert!(env.contains("driver_options"), "env.php layout changed");
        std::fs::write(path, env).expect("env.php");
    }

    /// Creates a table; `{p}` in `columns_sql` is not needed, the name is prefixed here.
    pub fn create_table(&mut self, name: &str, columns_sql: &str) {
        self.created.push(name.to_string());
        self.exec(&[&format!("CREATE TABLE {{p}}{name} ({columns_sql})")]);
    }

    /// Runs statements with `{p}` replaced by the table prefix.
    pub fn exec(&self, statements: &[&str]) {
        self.query_json(statements, None);
    }

    /// Runs statements, then `select` (if any); returns the rows of `select` as JSON.
    pub fn query_json(&self, statements: &[&str], select: Option<&str>) -> serde_json::Value {
        let payload = serde_json::json!({ "statements": statements, "select": select });
        let output = crate::php::run(
            &self.root(),
            crate::php::PhpRun {
                script: FIXTURE_PHP,
                with_connect: true,
                display_errors_stderr: true,
                env: &[("SE_UPDATER_ROOT", &self.root().to_string_lossy())],
                payloads: &[("SE_UPDATER_TEST_SQL", &payload.to_string())],
            },
        )
        .expect("php runs");
        assert!(
            output.status.success(),
            "fixture SQL failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("fixture JSON")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Reverse creation order, so a table is dropped before the tables it references.
        let drops = self
            .created
            .iter()
            .rev()
            .map(|name| format!("DROP TABLE IF EXISTS {{p}}{name}"))
            .collect::<Vec<_>>();
        let drops = drops.iter().map(String::as_str).collect::<Vec<_>>();
        if !drops.is_empty() && !std::thread::panicking() {
            self.exec(&drops);
        }
    }
}

const DRIVER_OPTION: &str =
    "'driver_options' => [PDO::MYSQL_ATTR_INIT_COMMAND => 'SET @se_updater_driver_option = 42'],";

const FIXTURE_PHP: &str = r#"<?php
$env = require getenv('SE_UPDATER_ROOT') . '/app/etc/env.php';
[$pdo, $prefix] = se_updater_connect($env);
$sql = json_decode((string)file_get_contents((string)getenv('SE_UPDATER_TEST_SQL_FILE')), true);
foreach ($sql['statements'] as $statement) {
    $pdo->exec(str_replace('{p}', $prefix, $statement));
}
$rows = [];
if ($sql['select'] !== null) {
    $rows = $pdo->query(str_replace('{p}', $prefix, $sql['select']))->fetchAll();
}
echo json_encode($rows);
"#;
