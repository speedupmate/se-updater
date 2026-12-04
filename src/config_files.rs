//! Per-key snapshot of `app/etc/config.php` and `app/etc/env.php`.
//!
//! The manifest hashes both files whole, so any edit is a global change. The snapshot, recorded
//! with every trusted state, lets a later run see which top-level keys changed. Values never
//! leave PHP: the snapshot holds keyed digests only (env.php contains secrets).

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const CONFIG_SNAPSHOT_PHP: &str = include_str!("../php/config_snapshot.php");
const CONFIG_IMPORT_CHECK_PHP: &str = include_str!("../php/config_import_check.php");

/// The type whose `importers` argument lists config-import sections.
const IMPORTER_POOL: &str = "Magento\\Deploy\\Model\\DeploymentConfig\\ImporterPool";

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

/// Config-import sections registered by the given (enabled) module roots: the array items of
/// the `importers` argument of `ImporterPool` in each `etc/di.xml`. An ImporterPool block this
/// cannot read is an error, so callers fail closed.
pub fn importer_sections(
    module_roots: &[PathBuf],
) -> std::result::Result<BTreeSet<String>, String> {
    let mut sections = BTreeSet::new();
    for module_root in module_roots {
        let path = module_root.join("etc/di.xml");
        let Ok(xml) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !xml.contains(IMPORTER_POOL) {
            continue;
        }
        let mut found = false;
        let mut rest = xml.as_str();
        while let Some(start) = rest.find(&format!("<type name=\"{IMPORTER_POOL}\"")) {
            let block = &rest[start..];
            let end = block
                .find("</type>")
                .ok_or_else(|| format!("{}: unterminated ImporterPool type", path.display()))?;
            let block = &block[..end];
            if let Some(argument) = block.find("<argument name=\"importers\"") {
                found = true;
                let argument = &block[argument..];
                let argument_end = argument.find("</argument>").unwrap_or(argument.len());
                let mut items = &argument[..argument_end];
                while let Some(item) = items.find("<item name=\"") {
                    let after = &items[item + "<item name=\"".len()..];
                    let name_end = after.find('"').ok_or("malformed item")?;
                    let name = &after[..name_end];
                    let tag_end = after.find('>').ok_or("malformed item")?;
                    if after[..tag_end].contains("xsi:type=\"array\"") {
                        sections.insert(name.to_string());
                    }
                    items = &after[tag_end..];
                }
            }
            rest = &rest[start + end..];
        }
        if !found {
            return Err(format!(
                "{} mentions ImporterPool but no importers argument could be read",
                path.display()
            ));
        }
    }
    Ok(sections)
}

/// Whether `app:config:import`, which setup:upgrade runs, would change anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCheck {
    /// Set when the check cannot judge (for example MAGENTO_DC__OVERRIDE is set).
    pub blocker: Option<String>,
    /// Section -> changed since the last import (Magento's ChangeDetector).
    pub sections: BTreeMap<String, bool>,
}

impl ImportCheck {
    pub fn is_noop(&self) -> bool {
        self.blocker.is_none() && self.sections.values().all(|changed| !changed)
    }
}

pub fn check_config_import(root: &Path, sections: &BTreeSet<String>) -> Result<ImportCheck> {
    let payload = serde_json::to_string(sections)?;
    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script: CONFIG_IMPORT_CHECK_PHP,
            with_connect: true,
            display_errors_stderr: true,
            env: &[("SE_UPDATER_ROOT", &root.to_string_lossy())],
            payloads: &[("SE_UPDATER_IMPORT_SECTIONS", &payload)],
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

/// env.php keys proven not to change what setup:upgrade or se-updater's skip path does
/// (.plans/knowledge/2026-12-04-config-key-classification.md). Every other key blocks.
pub const NEUTRAL_ENV_KEYS: &[&str] = &[
    "http",
    "x-frame-options",
    "directories",
    "config",
    "downloadable_domains",
    "cron",
    "cron_consumers_runner",
];

/// Why config.php/env.php differ from the last trusted state, key by key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFilesExplanation {
    /// True when every difference is covered by a rule: the files are then not a global change.
    pub explained: bool,
    pub keys: Vec<ExplainedKeyChange>,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_check: Option<ImportCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplainedKeyChange {
    pub file: String,
    pub key: String,
    pub change: String,
    pub verdict: KeyVerdict,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyVerdict {
    /// Proven not to reach setup:upgrade.
    Neutral,
    /// config.php `modules`: only metadata-only new modules were enabled (selective path).
    ModulesEnabled,
    /// A config-import section whose content Magento has already imported.
    ImportNoop,
    Blocked,
}

impl ConfigFilesExplanation {
    /// Whether the change can reach code that recurring handlers read, so a cached recurring
    /// plan must not be reused.
    pub fn touches_setup_inputs(&self) -> bool {
        self.keys
            .iter()
            .any(|key| key.verdict != KeyVerdict::Neutral)
    }
}

/// Applies the config-file rules. `import_check` is only called when an import section
/// changed. Pure apart from that callback.
pub fn explain_config_change(
    previous: Option<&ConfigFilesSnapshot>,
    current: std::result::Result<&ConfigFilesSnapshot, String>,
    metadata_only_new_modules: &BTreeSet<String>,
    import_sections: std::result::Result<BTreeSet<String>, String>,
    import_check: impl FnOnce(&BTreeSet<String>) -> std::result::Result<ImportCheck, String>,
) -> ConfigFilesExplanation {
    let mut explanation = ConfigFilesExplanation::default();
    let Some(previous) = previous else {
        explanation.blockers.push(
            "no per-key baseline for config.php/env.php (state recorded before se-updater state schema 5)"
                .to_string(),
        );
        return explanation;
    };
    let current = match current {
        Ok(current) => current,
        Err(error) => {
            explanation
                .blockers
                .push(format!("config file snapshot failed: {error}"));
            return explanation;
        }
    };
    let sections = import_sections.as_ref().ok();
    let is_section = |key: &str| sections.is_some_and(|sections| sections.contains(key));
    let mut needs_import_check = false;

    for (key, change) in key_changes(&previous.config_php.keys, &current.config_php.keys) {
        let (verdict, reason) = if key == "modules" {
            match enabled_modules_change(
                &previous.config_php.modules,
                &current.config_php.modules,
                metadata_only_new_modules,
            ) {
                Ok(enabled) => (
                    KeyVerdict::ModulesEnabled,
                    format!("enables new metadata-only module(s) {}", enabled.join(", ")),
                ),
                Err(reason) => (KeyVerdict::Blocked, reason),
            }
        } else if is_section(&key) {
            needs_import_check = true;
            (KeyVerdict::ImportNoop, "config-import section".to_string())
        } else {
            (
                KeyVerdict::Blocked,
                "config.php key not proven setup-neutral".to_string(),
            )
        };
        explanation.keys.push(ExplainedKeyChange {
            file: "config.php".to_string(),
            key,
            change,
            verdict,
            reason,
        });
    }

    match (&previous.env_php, &current.env_php) {
        (Some(previous_env), Some(current_env)) => {
            for (key, change) in key_changes(&previous_env.keys, &current_env.keys) {
                let (verdict, reason) = if NEUTRAL_ENV_KEYS.contains(&key.as_str()) {
                    (KeyVerdict::Neutral, "not read by setup:upgrade".to_string())
                } else if is_section(&key) {
                    needs_import_check = true;
                    (KeyVerdict::ImportNoop, "config-import section".to_string())
                } else {
                    (
                        KeyVerdict::Blocked,
                        "env.php key not proven setup-neutral".to_string(),
                    )
                };
                explanation.keys.push(ExplainedKeyChange {
                    file: "env.php".to_string(),
                    key,
                    change,
                    verdict,
                    reason,
                });
            }
        }
        (None, None) => {}
        _ => explanation
            .blockers
            .push("env.php was added or removed".to_string()),
    }

    if needs_import_check {
        let result = match &import_sections {
            Ok(sections) => import_check(sections),
            Err(error) => Err(format!("config-import sections unknown: {error}")),
        };
        let noop = match &result {
            Ok(check) => check.is_noop(),
            Err(_) => false,
        };
        let reason = match &result {
            Ok(check) if !check.is_noop() => match &check.blocker {
                Some(blocker) => blocker.clone(),
                None => format!(
                    "app:config:import would import: {}",
                    check
                        .sections
                        .iter()
                        .filter(|(_, changed)| **changed)
                        .map(|(section, _)| section.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            },
            Ok(_) => "already imported (config_hash matches)".to_string(),
            Err(error) => format!("config import check failed: {error}"),
        };
        for key in explanation
            .keys
            .iter_mut()
            .filter(|key| key.verdict == KeyVerdict::ImportNoop)
        {
            if !noop {
                key.verdict = KeyVerdict::Blocked;
            }
            key.reason = reason.clone();
        }
        explanation.import_check = result.ok();
    }

    explanation.explained = explanation.blockers.is_empty()
        && explanation
            .keys
            .iter()
            .all(|key| key.verdict != KeyVerdict::Blocked);
    explanation
}

/// Keys whose digest was added, removed or changed, in key order.
fn key_changes(
    previous: &BTreeMap<String, String>,
    current: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut keys = previous
        .keys()
        .chain(current.keys())
        .collect::<BTreeSet<_>>();
    keys.retain(|key| previous.get(*key) != current.get(*key));
    keys.into_iter()
        .map(|key| {
            let change = match (previous.contains_key(key), current.contains_key(key)) {
                (false, true) => "added",
                (true, false) => "removed",
                _ => "changed",
            };
            (key.clone(), change.to_string())
        })
        .collect()
}

/// The only accepted `modules` difference: modules that were absent or 0 are now 1, and each
/// is a metadata-only new module of the same changed plan. Returns the enabled names.
fn enabled_modules_change(
    previous: &[ModuleFlag],
    current: &[ModuleFlag],
    metadata_only_new_modules: &BTreeSet<String>,
) -> std::result::Result<Vec<String>, String> {
    let previous = previous
        .iter()
        .map(|module| (module.name.as_str(), module.enabled))
        .collect::<BTreeMap<_, _>>();
    let current = current
        .iter()
        .map(|module| (module.name.as_str(), module.enabled))
        .collect::<BTreeMap<_, _>>();
    let mut enabled = Vec::new();
    for (name, flag) in &previous {
        match current.get(name) {
            None => return Err(format!("module {name} removed from config.php")),
            Some(current_flag) if current_flag == flag => {}
            Some(1) if *flag == 0 => enabled.push(name.to_string()),
            Some(_) => return Err(format!("module {name} disabled or changed in config.php")),
        }
    }
    for (name, flag) in &current {
        if !previous.contains_key(name) {
            if *flag != 1 {
                return Err(format!("module {name} added to config.php as disabled"));
            }
            enabled.push(name.to_string());
        }
    }
    if enabled.is_empty() {
        return Err("module order in config.php changed".to_string());
    }
    enabled.sort();
    if let Some(name) = enabled
        .iter()
        .find(|name| !metadata_only_new_modules.contains(*name))
    {
        return Err(format!(
            "module {name} enabled in config.php is not a metadata-only new module"
        ));
    }
    Ok(enabled)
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

    #[test]
    fn importer_sections_come_from_importer_pool_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = temp.path().join("Store");
        let media = temp.path().join("Media");
        let plain = temp.path().join("Plain");
        for (dir, xml) in [
            (
                &store,
                r#"<config><type name="Magento\Deploy\Model\DeploymentConfig\ImporterPool"><arguments><argument name="importers" xsi:type="array"><item name="scopes" xsi:type="array"><item name="importer_class" xsi:type="string">X</item></item></argument></arguments></type></config>"#,
            ),
            (
                &media,
                r#"<config><type name="Magento\MediaGallery\ImportFilesComposite"><arguments><argument name="importers" xsi:type="array"><item name="10" xsi:type="object">Y</item></argument></arguments></type></config>"#,
            ),
            (&plain, "<config/>"),
        ] {
            fs::create_dir_all(dir.join("etc")).expect("etc");
            fs::write(dir.join("etc/di.xml"), xml).expect("di.xml");
        }

        let sections = importer_sections(&[store, media, plain]).expect("sections");
        assert_eq!(sections.into_iter().collect::<Vec<_>>(), vec!["scopes"]);
    }

    #[test]
    fn unreadable_importer_pool_fails_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(temp.path().join("etc")).expect("etc");
        fs::write(
            temp.path().join("etc/di.xml"),
            r#"<config><virtualType name="X" type="Magento\Deploy\Model\DeploymentConfig\ImporterPool"/></config>"#,
        )
        .expect("di.xml");

        assert!(importer_sections(&[temp.path().to_path_buf()]).is_err());
    }

    /// Against a real MySQL (skipped without SE_UPDATER_TEST_DB_HOST): Magento's hash rule.
    #[test]
    #[ignore = "MySQL-backed: run `make test-db`"]
    fn import_check_matches_magento_change_detector() {
        let db = crate::test_db::test_db();
        let mut fixture = db.fixture(false);
        fixture.create_table(
            "flag",
            "flag_id INT AUTO_INCREMENT PRIMARY KEY, flag_code VARCHAR(255), flag_data MEDIUMTEXT",
        );
        // env.php from the fixture plus config.php with a system section.
        let system = r#"{"default":{"web":{"secure":{"base_url":"https:\/\/example.test\/"}}}}"#;
        fs::write(
            fixture.root().join("app/etc/config.php"),
            "<?php return ['modules' => ['Magento_Store' => 1], 'system' => ['default' => ['web' => ['secure' => ['base_url' => 'https://example.test/']]]]];\n",
        )
        .expect("config.php");
        let sha1 = |json: &str| {
            // Double the backslashes: MySQL unescapes \/ in string literals.
            let literal = json.replace('\\', "\\\\");
            let rows = fixture.query_json(&[], Some(&format!("SELECT SHA1('{literal}') AS h")));
            rows[0]["h"].as_str().expect("sha1").to_string()
        };
        let sections: BTreeSet<String> = ["scopes", "system", "themes"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        // No flag row: system has data and no stored hash -> import needed.
        let check = check_config_import(&fixture.root(), &sections).expect("check");
        assert_eq!(check.sections.get("system"), Some(&true));
        assert_eq!(check.sections.get("scopes"), Some(&false), "absent section");
        assert!(!check.is_noop());

        let stored = format!(r#"{{"system":"{}"}}"#, sha1(system));
        fixture.exec(&[&format!(
            "INSERT INTO {{p}}flag (flag_code, flag_data) VALUES ('config_hash', '{stored}')"
        )]);
        let check = check_config_import(&fixture.root(), &sections).expect("check");
        assert!(check.is_noop(), "{check:?}");

        fs::write(
            fixture.root().join("app/etc/config.php"),
            "<?php return ['modules' => ['Magento_Store' => 1], 'system' => ['default' => ['web' => ['secure' => ['base_url' => 'https://changed.test/']]]]];\n",
        )
        .expect("config.php");
        let check = check_config_import(&fixture.root(), &sections).expect("check");
        assert_eq!(check.sections.get("system"), Some(&true));
    }

    fn snapshot(
        modules: &[(&str, i64)],
        config: &[(&str, &str)],
        env: &[(&str, &str)],
    ) -> ConfigFilesSnapshot {
        let map = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(key, digest)| (key.to_string(), digest.to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        ConfigFilesSnapshot {
            schema_version: 1,
            config_php: ConfigPhpSnapshot {
                modules: modules
                    .iter()
                    .map(|(name, enabled)| ModuleFlag {
                        name: name.to_string(),
                        enabled: *enabled,
                    })
                    .collect(),
                keys: map(config),
            },
            env_php: Some(KeyDigests { keys: map(env) }),
        }
    }

    fn noop_import(_: &BTreeSet<String>) -> std::result::Result<ImportCheck, String> {
        Ok(ImportCheck {
            blocker: None,
            sections: [("system".to_string(), false)].into_iter().collect(),
        })
    }

    fn pending_import(_: &BTreeSet<String>) -> std::result::Result<ImportCheck, String> {
        Ok(ImportCheck {
            blocker: None,
            sections: [("system".to_string(), true)].into_iter().collect(),
        })
    }

    fn sections() -> std::result::Result<BTreeSet<String>, String> {
        Ok(["scopes", "system", "themes"]
            .iter()
            .map(|s| s.to_string())
            .collect())
    }

    /// One row per rule and blocker of the config-file diff.
    #[test]
    fn config_change_rules_table() {
        let base = snapshot(
            &[("Magento_Store", 1), ("Acme_Off", 0)],
            &[("modules", "m1")],
            &[("db", "d1"), ("http", "h1"), ("session", "s1")],
        );
        let new_modules: BTreeSet<String> = ["Acme_New".to_string()].into_iter().collect();
        let explain =
            |current: &ConfigFilesSnapshot,
             check: fn(&BTreeSet<String>) -> std::result::Result<ImportCheck, String>| {
                explain_config_change(Some(&base), Ok(current), &new_modules, sections(), check)
            };
        let verdicts = |explanation: &ConfigFilesExplanation| {
            explanation
                .keys
                .iter()
                .map(|key| (key.key.clone(), key.verdict))
                .collect::<Vec<_>>()
        };

        // Hand-enabled metadata-only new module.
        let enabled = snapshot(
            &[("Magento_Store", 1), ("Acme_Off", 0), ("Acme_New", 1)],
            &[("modules", "m2")],
            &[("db", "d1"), ("http", "h1"), ("session", "s1")],
        );
        let result = explain(&enabled, noop_import);
        assert!(result.explained, "{result:?}");
        assert_eq!(
            verdicts(&result),
            vec![("modules".to_string(), KeyVerdict::ModulesEnabled)]
        );
        assert!(result.touches_setup_inputs());

        // Neutral env key.
        let neutral = snapshot(
            &[("Magento_Store", 1), ("Acme_Off", 0)],
            &[("modules", "m1")],
            &[("db", "d1"), ("http", "h2"), ("session", "s1")],
        );
        let result = explain(&neutral, noop_import);
        assert!(result.explained);
        assert!(
            !result.touches_setup_inputs(),
            "neutral keys keep the plan cache"
        );

        // Blocking env key.
        let blocking = snapshot(
            &[("Magento_Store", 1), ("Acme_Off", 0)],
            &[("modules", "m1")],
            &[("db", "d1"), ("http", "h1"), ("session", "s2")],
        );
        assert!(!explain(&blocking, noop_import).explained);

        // Unknown env key added.
        let added = snapshot(
            &[("Magento_Store", 1), ("Acme_Off", 0)],
            &[("modules", "m1")],
            &[
                ("db", "d1"),
                ("http", "h1"),
                ("session", "s1"),
                ("new_key", "n"),
            ],
        );
        assert!(!explain(&added, noop_import).explained);

        // Import section changed: explained only when Magento already imported it.
        let system = snapshot(
            &[("Magento_Store", 1), ("Acme_Off", 0)],
            &[("modules", "m1")],
            &[
                ("db", "d1"),
                ("http", "h1"),
                ("session", "s1"),
                ("system", "y"),
            ],
        );
        let result = explain(&system, noop_import);
        assert!(result.explained);
        assert_eq!(
            verdicts(&result),
            vec![("system".to_string(), KeyVerdict::ImportNoop)]
        );
        assert!(
            result.touches_setup_inputs(),
            "system is read by recurring handlers"
        );
        let result = explain(&system, pending_import);
        assert!(!result.explained);
        assert!(result.keys[0].reason.contains("system"), "{result:?}");

        // Module disabled, removed, added disabled, order only, not metadata-only.
        for (name, modules) in [
            ("disabled", vec![("Magento_Store", 0), ("Acme_Off", 0)]),
            ("removed", vec![("Magento_Store", 1)]),
            (
                "added disabled",
                vec![("Magento_Store", 1), ("Acme_Off", 0), ("Acme_New", 0)],
            ),
            ("order only", vec![("Acme_Off", 0), ("Magento_Store", 1)]),
            (
                "existing module enabled",
                vec![("Magento_Store", 1), ("Acme_Off", 1)],
            ),
        ] {
            let current = snapshot(
                &modules,
                &[("modules", "m2")],
                &[("db", "d1"), ("http", "h1"), ("session", "s1")],
            );
            let result = explain(&current, noop_import);
            assert!(!result.explained, "{name}: {result:?}");
        }

        // Unknown config.php key.
        let config_key = snapshot(
            &[("Magento_Store", 1), ("Acme_Off", 0)],
            &[("modules", "m1"), ("dev", "x")],
            &[("db", "d1"), ("http", "h1"), ("session", "s1")],
        );
        assert!(!explain(&config_key, noop_import).explained);

        // Formatting only: digests unchanged, nothing to explain.
        let result = explain(&base.clone(), noop_import);
        assert!(result.explained && result.keys.is_empty());

        // env.php removed.
        let mut no_env = base.clone();
        no_env.env_php = None;
        assert!(!explain(&no_env, noop_import).explained);

        // No baseline (state from before schema 5), failed snapshot, unknown sections.
        assert!(
            !explain_config_change(None, Ok(&neutral), &new_modules, sections(), noop_import)
                .explained
        );
        assert!(
            !explain_config_change(
                Some(&base),
                Err("boom".to_string()),
                &new_modules,
                sections(),
                noop_import
            )
            .explained
        );
        assert!(
            !explain_config_change(
                Some(&base),
                Ok(&system),
                &new_modules,
                Err("bad di.xml".to_string()),
                noop_import
            )
            .explained
        );
    }
}
