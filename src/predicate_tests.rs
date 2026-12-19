//! MySQL-fixture tests for the planner predicates that need only PDO and the filesystem
//! (php/recurring_predicates.php). One clean and one dirty case each, asserting action and
//! reason. Tables copy the reference schema, trimmed to the columns the predicates read.

use crate::recurring::RECURRING_PREDICATES_PHP;
use crate::test_db::{test_db, Fixture};
use serde_json::{json, Value};
use std::fs;

const DRIVER_PHP: &str = include_str!("../tests/fixtures/predicate_driver.php");

const THEME_COLUMNS: &str = "theme_id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY, \
     parent_id INT DEFAULT NULL, theme_path VARCHAR(255) DEFAULT NULL, \
     theme_title VARCHAR(255) NOT NULL, area VARCHAR(255) NOT NULL, type SMALLINT NOT NULL, \
     code TEXT DEFAULT NULL";
const INDEXER_STATE_COLUMNS: &str = "state_id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY, \
     indexer_id VARCHAR(255) DEFAULT NULL, status VARCHAR(16) DEFAULT 'invalid', \
     updated DATETIME DEFAULT NULL, hash_config VARCHAR(32) NOT NULL";

/// Runs `function(pdo, prefix, ...args)` from the predicates file; `stub` is PHP (no opening
/// tag) defined before the call, for static registries the predicates use.
fn call(fixture: &Fixture, stub: &str, function: &str, args: Value) -> Value {
    let body = |source: &'static str| source.strip_prefix("<?php").unwrap_or(source);
    let script = format!("{RECURRING_PREDICATES_PHP}\n{stub}\n{}", body(DRIVER_PHP));
    let payload = json!({ "function": function, "args": args }).to_string();
    let output = crate::php::run(
        &fixture.root(),
        crate::php::PhpRun {
            script: &script,
            with_connect: true,
            display_errors_stderr: true,
            env: &[("SE_UPDATER_ROOT", &fixture.root().to_string_lossy())],
            payloads: &[("SE_UPDATER_TEST_CALL", &payload)],
        },
    )
    .expect("php runs");
    assert!(
        output.status.success(),
        "{function}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("predicate JSON")
}

fn assert_result(result: &Value, action: &str, reason: &str) {
    assert_eq!(result["action"], json!(action), "{result}");
    assert_eq!(result["reason"], json!(reason), "{result}");
}

#[test]
#[ignore = "MySQL-backed: run `make test-db`"]
fn customer_grid_predicate() {
    let db = test_db();
    let mut fixture = db.fixture(false);
    fixture.create_table(
        "customer_grid_flat",
        "entity_id INT UNSIGNED NOT NULL PRIMARY KEY",
    );
    fixture.create_table("indexer_state", INDEXER_STATE_COLUMNS);
    fixture.exec(&["INSERT INTO {p}indexer_state (indexer_id, status, hash_config) VALUES ('customer_grid', 'valid', 'h')"]);

    let clean = call(
        &fixture,
        "",
        "se_updater_customer_grid_predicate",
        json!([]),
    );
    assert_result(
        &clean,
        "predicate_skip",
        "customer_grid_flat exists and customer_grid indexer is not invalid",
    );

    fixture.exec(&["UPDATE {p}indexer_state SET status = 'invalid'"]);
    let dirty = call(
        &fixture,
        "",
        "se_updater_customer_grid_predicate",
        json!([]),
    );
    assert_result(
        &dirty,
        "requires_native",
        "customer_grid indexer is invalid",
    );
}

#[test]
#[ignore = "MySQL-backed: run `make test-db`"]
fn no_running_cron_rows_predicate() {
    let db = test_db();
    let mut fixture = db.fixture(false);
    fixture.create_table(
        "cron_schedule",
        "schedule_id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY, \
         job_code VARCHAR(255) NOT NULL DEFAULT '0', status VARCHAR(7) NOT NULL DEFAULT 'pending'",
    );
    fixture.exec(&[
        "INSERT INTO {p}cron_schedule (job_code, status) VALUES ('a', 'success'), ('b', 'pending')",
    ]);

    let clean = call(
        &fixture,
        "",
        "se_updater_no_running_cron_rows_predicate",
        json!([]),
    );
    assert_result(
        &clean,
        "predicate_skip",
        "no running cron rows require upgrade termination cleanup",
    );

    fixture.exec(&["INSERT INTO {p}cron_schedule (job_code, status) VALUES ('c', 'running')"]);
    let dirty = call(
        &fixture,
        "",
        "se_updater_no_running_cron_rows_predicate",
        json!([]),
    );
    assert_result(
        &dirty,
        "requires_native",
        "1 running cron rows would be marked error by native recurring setup",
    );
}

#[test]
#[ignore = "MySQL-backed: run `make test-db`"]
fn hyva_default_theme_parent_predicate() {
    let db = test_db();
    let mut fixture = db.fixture(false);
    fixture.create_table("theme", THEME_COLUMNS);
    fixture.exec(&[
        "INSERT INTO {p}theme (theme_id, parent_id, theme_path, theme_title, area, type, code) VALUES (3, NULL, 'Hyva/reset', 'Reset', 'frontend', 0, 'Hyva/reset')",
        "INSERT INTO {p}theme (theme_id, parent_id, theme_path, theme_title, area, type, code) VALUES (4, NULL, 'Hyva/default', 'Default', 'frontend', 0, 'Hyva/default')",
    ]);
    // Only the default theme is installed, at a version where the handler resets parent_id.
    let stub = r#"eval('namespace Composer; class InstalledVersions {
        public static function isInstalled(string $name): bool { return $name === "hyva-themes/magento2-default-theme"; }
        public static function getVersion(string $name): ?string { return "1.3.22.0"; }
    }');"#;
    let clean = call(
        &fixture,
        stub,
        "se_updater_hyva_default_theme_parent_predicate",
        json!([]),
    );
    assert_result(
        &clean,
        "predicate_skip",
        "1 Hyvä default theme(s) at >= 1.3.21 already have no parent",
    );

    fixture.exec(&["UPDATE {p}theme SET parent_id = 3 WHERE code = 'Hyva/default'"]);
    let dirty = call(
        &fixture,
        stub,
        "se_updater_hyva_default_theme_parent_predicate",
        json!([]),
    );
    assert_result(
        &dirty,
        "requires_native",
        "Hyva/default parent_id is 3 and would be reset to NULL",
    );
}

#[test]
#[ignore = "MySQL-backed: run `make test-db`"]
fn theme_predicate() {
    let db = test_db();
    let mut fixture = db.fixture(false);
    fixture.create_table("theme", THEME_COLUMNS);
    fixture.create_table(
        "design_config_grid_flat",
        "entity_id INT UNSIGNED NOT NULL PRIMARY KEY, theme_theme_id VARCHAR(255) DEFAULT NULL",
    );
    fixture.create_table("indexer_state", INDEXER_STATE_COLUMNS);
    fixture.exec(&[
        "INSERT INTO {p}indexer_state (indexer_id, status, hash_config) VALUES ('design_config_grid', 'valid', 'h')",
        "INSERT INTO {p}theme (theme_id, parent_id, theme_path, theme_title, area, type, code) VALUES (1, NULL, 'Acme/base', 'Acme Base', 'frontend', 0, 'Acme/base')",
        "INSERT INTO {p}theme (theme_id, parent_id, theme_path, theme_title, area, type, code) VALUES (2, 1, 'Acme/child', 'Acme Child', 'frontend', 0, 'Acme/child')",
    ]);
    // Filesystem themes, registered through a stand-in ComponentRegistrar loaded by
    // app/autoload.php, as the predicate loads Magento's.
    let root = fixture.root();
    for (dir, title, parent) in [
        ("base", "Acme Base", ""),
        ("child", "Acme Child", "<parent>Acme/base</parent>"),
    ] {
        let theme_dir = root.join(format!("themes/{dir}"));
        fs::create_dir_all(&theme_dir).expect("theme dir");
        fs::write(
            theme_dir.join("theme.xml"),
            format!("<theme><title>{title}</title>{parent}</theme>"),
        )
        .expect("theme.xml");
    }
    fs::write(
        root.join("app/autoload.php"),
        format!(
            "<?php\nnamespace Magento\\Framework\\Component;\nclass ComponentRegistrar {{\n    const THEME = 'theme';\n    public function getPaths($type) {{ return ['frontend/Acme/base' => '{0}/themes/base', 'frontend/Acme/child' => '{0}/themes/child']; }}\n}}\n",
            root.display()
        ),
    )
    .expect("autoload.php");

    let clean = call(
        &fixture,
        "",
        "se_updater_theme_predicate",
        json!(["__root__"]),
    );
    assert_result(
        &clean,
        "predicate_skip",
        "2 filesystem themes already match DB and design_config_grid is not invalid",
    );

    fixture.exec(&["UPDATE {p}theme SET theme_title = 'Renamed' WHERE code = 'Acme/child'"]);
    let dirty = call(
        &fixture,
        "",
        "se_updater_theme_predicate",
        json!(["__root__"]),
    );
    assert_result(
        &dirty,
        "requires_native",
        "theme DB title differs for frontend/Acme/child",
    );
}

#[test]
#[ignore = "MySQL-backed: run `make test-db`"]
fn table_helpers() {
    let db = test_db();
    let mut fixture = db.fixture(false);
    fixture.create_table(
        "parent_entity",
        "entity_id INT UNSIGNED NOT NULL PRIMARY KEY",
    );
    let exists = |name: &str| call(&fixture, "", "se_updater_table_exists", json!([name]));
    assert_eq!(exists("parent_entity"), json!(true));
    assert_eq!(exists("missing_table"), json!(false));
}

/// A MetadataPool stub: `entity` resolves to the fixture's prefixed `table` and `identifier`.
fn metadata_stub(fixture: &Fixture, table: &str, identifier: &str) -> String {
    format!(
        r#"
final class SeUpdaterTestMetadata {{
    public function getEntityTable() {{ return '{prefix}{table}'; }}
    public function getIdentifierField() {{ return '{identifier}'; }}
}}
final class SeUpdaterTestPool {{
    public function getMetadata($entity) {{ return new SeUpdaterTestMetadata(); }}
}}
final class SeUpdaterTestObjectManager {{
    public function get($type) {{ return new SeUpdaterTestPool(); }}
}}
function se_updater_test_external_fk(PDO $pdo, string $prefix, array $groups): array {{
    return se_updater_external_fk_predicate($pdo, $prefix, new SeUpdaterTestObjectManager(), $groups);
}}
"#,
        prefix = fixture.prefix
    )
}

fn external_fk(fixture: &Fixture, stub: &str) -> Value {
    call(
        fixture,
        stub,
        "se_updater_test_external_fk",
        json!([[{
            "entity": "Magento\\Catalog\\Api\\Data\\ProductInterface",
            "relations": [["link", "product_id"]]
        }]]),
    )
}

/// Open Source: `entity_id` is the primary key; native adds `link -> entity` when missing.
#[test]
#[ignore = "MySQL-backed: run `make test-db`"]
fn external_fk_predicate_primary_identifier() {
    let db = test_db();
    let mut fixture = db.fixture(false);
    fixture.create_table("entity", "entity_id INT UNSIGNED NOT NULL PRIMARY KEY");
    fixture.create_table(
        "link",
        "link_id INT UNSIGNED NOT NULL PRIMARY KEY, product_id INT UNSIGNED NOT NULL",
    );
    let p = fixture.prefix.clone();
    let stub = metadata_stub(&fixture, "entity", "entity_id");

    assert_result(
        &external_fk(&fixture, &stub),
        "requires_native",
        &format!("missing FK {p}link.product_id -> {p}entity"),
    );
    fixture.exec(&[&format!(
        "ALTER TABLE {{p}}link ADD CONSTRAINT {p}fk_link FOREIGN KEY (product_id) REFERENCES {{p}}entity (entity_id)"
    )]);
    assert_result(
        &external_fk(&fixture, &stub),
        "predicate_skip",
        "1 external FK constraints already exist",
    );
}

/// Commerce Content Staging: `row_id` is the primary key, `entity_id` references the sequence
/// table, and native keeps external columns pointed at the sequence table instead.
#[test]
#[ignore = "MySQL-backed: run `make test-db`"]
fn external_fk_predicate_staging_identifier() {
    let db = test_db();
    let mut fixture = db.fixture(false);
    fixture.create_table(
        "sequence",
        "sequence_value INT UNSIGNED NOT NULL PRIMARY KEY",
    );
    fixture.create_table(
        "entity",
        "row_id INT UNSIGNED NOT NULL PRIMARY KEY, entity_id INT UNSIGNED NOT NULL, KEY (entity_id)",
    );
    fixture.create_table(
        "link",
        "link_id INT UNSIGNED NOT NULL PRIMARY KEY, product_id INT UNSIGNED NOT NULL",
    );
    let p = fixture.prefix.clone();
    let stub = metadata_stub(&fixture, "entity", "entity_id");

    assert_result(
        &external_fk(&fixture, &stub),
        "unknown",
        &format!("non-primary entity identifier without foreign keys is not certified: {p}entity.entity_id"),
    );

    fixture.exec(&[&format!(
        "ALTER TABLE {{p}}entity ADD CONSTRAINT {p}fk_seq FOREIGN KEY (entity_id) REFERENCES {{p}}sequence (sequence_value)"
    )]);
    assert_result(
        &external_fk(&fixture, &stub),
        "requires_native",
        &format!("missing FK {p}link.product_id -> {p}sequence"),
    );

    fixture.exec(&[&format!(
        "ALTER TABLE {{p}}link ADD CONSTRAINT {p}fk_link_seq FOREIGN KEY (product_id) REFERENCES {{p}}sequence (sequence_value)"
    )]);
    assert_result(
        &external_fk(&fixture, &stub),
        "predicate_skip",
        "1 external FK constraints already exist",
    );

    // An Open Source-style FK left on the entity table is dropped by native: not a no-op.
    fixture.exec(&[&format!(
        "ALTER TABLE {{p}}link ADD CONSTRAINT {p}fk_link_entity FOREIGN KEY (product_id) REFERENCES {{p}}entity (entity_id)"
    )]);
    assert_result(
        &external_fk(&fixture, &stub),
        "requires_native",
        &format!(
            "FK {p}link.product_id -> {p}entity is dropped by native setup for non-primary identifier entity_id"
        ),
    );
}
