//! Per-key snapshot of `app/etc/config.php` and `app/etc/env.php`.
//!
//! The manifest hashes both files whole, so any edit is a global change. The snapshot, recorded
//! with every trusted state, lets a later run see which top-level keys changed. Values never
//! leave PHP: the snapshot holds keyed digests only (env.php contains secrets).

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const CONFIG_SNAPSHOT_PHP: &str = include_str!("../php/config_snapshot.php");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFilesSnapshot {
    pub schema_version: u32,
    pub config_php: ConfigPhpSnapshot,
    /// `None` when the install has no env.php.
    pub env_php: Option<KeyDigests>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigPhpSnapshot {
    /// `modules` in file order.
    pub modules: Vec<ModuleFlag>,
    pub keys: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleFlag {
    pub name: String,
    pub enabled: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyDigests {
    pub keys: BTreeMap<String, String>,
}

pub fn read_config_files_snapshot(root: &Path) -> Result<ConfigFilesSnapshot> {
    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script: CONFIG_SNAPSHOT_PHP,
            with_connect: false,
            display_errors_stderr: true,
            env: &[("SE_UPDATER_ROOT", &root.to_string_lossy())],
            payloads: &[],
        },
    )
    .map_err(Error::ConfigSnapshotStart)?;
    if !output.status.success() {
        return Err(Error::ConfigSnapshotExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn php_available() -> bool {
        std::process::Command::new("php").arg("-v").output().is_ok()
    }

    fn root_with(env: &str) -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("tempdir");
        let etc = temp.path().join("app/etc");
        fs::create_dir_all(&etc).expect("etc");
        fs::write(
            etc.join("config.php"),
            "<?php return ['modules' => ['Magento_Store' => 1, 'Acme_Foo' => 0], 'system' => ['default' => ['web' => ['x' => 1]]]];\n",
        )
        .expect("config.php");
        fs::write(etc.join("env.php"), env).expect("env.php");
        temp
    }

    const ENV: &str = "<?php return ['db' => ['connection' => ['default' => ['password' => 'SENTINEL-PASSWORD-123']]], 'crypt' => ['key' => 'SENTINEL-CRYPT-456'], 'session' => ['save' => 'files']];\n";

    #[test]
    fn snapshot_holds_digests_not_values() {
        if !php_available() {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = root_with(ENV);

        let snapshot = read_config_files_snapshot(temp.path()).expect("snapshot");
        let json = serde_json::to_string(&snapshot).expect("json");

        assert!(
            !json.contains("SENTINEL"),
            "no env.php value may reach the snapshot"
        );
        assert_eq!(
            snapshot.config_php.modules,
            vec![
                ModuleFlag {
                    name: "Magento_Store".to_string(),
                    enabled: 1
                },
                ModuleFlag {
                    name: "Acme_Foo".to_string(),
                    enabled: 0
                },
            ]
        );
        assert_eq!(
            snapshot.config_php.keys.keys().collect::<Vec<_>>(),
            vec!["modules", "system"]
        );
        let env_keys = snapshot.env_php.as_ref().expect("env").keys.clone();
        assert_eq!(
            env_keys.keys().collect::<Vec<_>>(),
            vec!["crypt", "db", "session"]
        );
    }

    #[test]
    fn only_the_changed_key_changes_its_digest() {
        if !php_available() {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = root_with(ENV);
        let before = read_config_files_snapshot(temp.path()).expect("snapshot");
        assert_eq!(
            read_config_files_snapshot(temp.path()).expect("snapshot"),
            before,
            "stable across runs"
        );

        // Same values, different formatting: no change.
        fs::write(
            temp.path().join("app/etc/env.php"),
            ENV.replace("=> 'files'", "=>   'files'"),
        )
        .expect("env.php");
        assert_eq!(
            read_config_files_snapshot(temp.path()).expect("snapshot"),
            before
        );

        fs::write(
            temp.path().join("app/etc/env.php"),
            ENV.replace("'files'", "'redis'"),
        )
        .expect("env.php");
        let after = read_config_files_snapshot(temp.path()).expect("snapshot");
        let before_env = &before.env_php.as_ref().expect("env").keys;
        let after_env = &after.env_php.as_ref().expect("env").keys;
        let changed = before_env
            .iter()
            .filter(|(key, digest)| after_env.get(*key) != Some(digest))
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(changed, vec!["session"]);
        assert_eq!(after.config_php, before.config_php);
    }

    #[test]
    fn missing_env_php_is_recorded_as_none() {
        if !php_available() {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = root_with(ENV);
        fs::remove_file(temp.path().join("app/etc/env.php")).expect("remove env.php");

        let snapshot = read_config_files_snapshot(temp.path()).expect("snapshot");
        assert!(snapshot.env_php.is_none());
    }
}
