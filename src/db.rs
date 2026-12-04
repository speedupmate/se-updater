use crate::error::{Error, Result};
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const DB_STATE_SCHEMA_VERSION: u32 = 1;

const DB_PROBE_PHP: &str = include_str!("../php/db_probe.php");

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
    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script: DB_PROBE_PHP,
            with_connect: true,
            display_errors_stderr: true,
            env: &[("SE_UPDATER_ROOT", &root.to_string_lossy())],
            payloads: &[],
        },
    )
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

    /// DB probe against a real MySQL (skipped without SE_UPDATER_TEST_DB_HOST): the same rows
    /// read with and without driver_options give the same state; a new patch changes it.
    #[test]
    #[ignore = "MySQL-backed: run `make test-db`"]
    fn db_probe_reads_fixture_schema_with_and_without_driver_options() {
        let db = crate::test_db::test_db();
        let mut fixture = db.fixture(false);
        fixture.create_table(
            "setup_module",
            "module VARCHAR(50) PRIMARY KEY, schema_version VARCHAR(50), data_version VARCHAR(50)",
        );
        fixture.create_table(
            "patch_list",
            "patch_id INT AUTO_INCREMENT PRIMARY KEY, patch_name VARCHAR(1024)",
        );
        fixture.exec(&[
            "INSERT INTO {p}setup_module VALUES ('Acme_Foo', '1.0.0', '1.0.0')",
            "INSERT INTO {p}patch_list (patch_name) VALUES ('One')",
        ]);

        let plain = read_db_state(&fixture.root()).expect("db probe");
        assert_eq!(
            plain.setup_module.table,
            format!("{}setup_module", fixture.prefix)
        );
        assert_eq!(plain.setup_module.rows, 1);
        assert_eq!(plain.patch_list.rows, 1);
        assert_eq!(plain.connection.table_prefix, fixture.prefix);

        fixture.enable_driver_options();
        let applied = fixture.query_json(&[], Some("SELECT @se_updater_driver_option AS v"));
        assert_eq!(
            applied[0]["v"].to_string().trim_matches('"'),
            "42",
            "driver_options reach PDO"
        );
        let with_options = read_db_state(&fixture.root()).expect("db probe with driver_options");
        assert_eq!(
            with_options.hash, plain.hash,
            "driver_options do not change what is read"
        );

        fixture.exec(&["INSERT INTO {p}patch_list (patch_name) VALUES ('Two')"]);
        let changed = read_db_state(&fixture.root()).expect("db probe");
        assert_ne!(changed.hash, plain.hash, "a new patch changes the hash");
    }
}
