//! Package-level view of `composer.lock`.
//!
//! The setup manifest only hashes module setup inputs, so `composer.lock` is the signal that
//! code elsewhere in `vendor/` changed. Hashing the whole file treats every lock change alike;
//! this module records which packages changed so the changed-run planner can decide whether any
//! of them can affect `setup:upgrade`.

use crate::error::{IoContext, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const COMPOSER_LOCK_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Top-level lock fields that describe resolution, not installed code.
const NEUTRAL_TOP_LEVEL_KEYS: &[&str] = &[
    "_readme",
    "content-hash",
    "packages",
    "packages-dev",
    "aliases",
    "minimum-stability",
    "stability-flags",
    "prefer-stable",
    "prefer-lowest",
    "platform",
    "platform-dev",
    "plugin-api-version",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    /// Composer package type; Composer's default is `library`.
    pub package_type: String,
    /// Source or dist reference (commit, or content hash for path repositories).
    pub reference: Option<String>,
    pub dev: bool,
    /// `autoload.files`: code Composer runs on every bootstrap, including setup:upgrade.
    pub autoload_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposerLockSnapshot {
    pub schema_version: u32,
    pub packages: BTreeMap<String, LockedPackage>,
    /// Top-level fields this tool does not know; any present means the lock cannot be explained.
    pub unknown_top_level_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum PackageChange {
    Added {
        package: LockedPackage,
    },
    Removed {
        package: LockedPackage,
    },
    Updated {
        before: LockedPackage,
        after: LockedPackage,
    },
}

impl PackageChange {
    pub fn name(&self) -> &str {
        match self {
            PackageChange::Added { package } | PackageChange::Removed { package } => &package.name,
            PackageChange::Updated { after, .. } => &after.name,
        }
    }
}

/// Reads `composer.lock` under `root`. `Ok(None)` when there is no lock file.
pub fn read_lock_snapshot(root: &Path) -> Result<Option<ComposerLockSnapshot>> {
    let path = root.join("composer.lock");
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).with_path(&path)?;
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Some(snapshot_from_value(&value)))
}

pub fn snapshot_from_value(value: &Value) -> ComposerLockSnapshot {
    let mut packages = BTreeMap::new();
    for (key, dev) in [("packages", false), ("packages-dev", true)] {
        for entry in value
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(package) = locked_package(entry, dev) {
                packages.insert(package.name.clone(), package);
            }
        }
    }
    let unknown_top_level_keys = value
        .as_object()
        .map(|object| {
            object
                .keys()
                .filter(|key| !NEUTRAL_TOP_LEVEL_KEYS.contains(&key.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    ComposerLockSnapshot {
        schema_version: COMPOSER_LOCK_SNAPSHOT_SCHEMA_VERSION,
        packages,
        unknown_top_level_keys,
    }
}

fn locked_package(entry: &Value, dev: bool) -> Option<LockedPackage> {
    let name = entry.get("name")?.as_str()?.to_string();
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
    let reference = text(entry.pointer("/source/reference"))
        .or_else(|| text(entry.pointer("/dist/reference")))
        .or_else(|| text(entry.pointer("/dist/shasum")).filter(|sum| !sum.is_empty()));
    let mut autoload_files = entry
        .pointer("/autoload/files")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    autoload_files.sort();

    Some(LockedPackage {
        name,
        version: text(entry.get("version")).unwrap_or_default(),
        package_type: text(entry.get("type")).unwrap_or_else(|| "library".to_string()),
        reference,
        dev,
        autoload_files,
    })
}

/// Package-level changes from `previous` to `current`, sorted by package name.
pub fn diff_snapshots(
    previous: &ComposerLockSnapshot,
    current: &ComposerLockSnapshot,
) -> Vec<PackageChange> {
    let mut changes = Vec::new();
    for (name, after) in &current.packages {
        match previous.packages.get(name) {
            None => changes.push(PackageChange::Added {
                package: after.clone(),
            }),
            Some(before) if before != after => changes.push(PackageChange::Updated {
                before: before.clone(),
                after: after.clone(),
            }),
            Some(_) => {}
        }
    }
    for (name, before) in &previous.packages {
        if !current.packages.contains_key(name) {
            changes.push(PackageChange::Removed {
                package: before.clone(),
            });
        }
    }
    changes.sort_by(|left, right| left.name().cmp(right.name()));
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lock(packages: Value, dev: Value) -> Value {
        json!({
            "_readme": ["generated"],
            "content-hash": "abc",
            "packages": packages,
            "packages-dev": dev,
            "aliases": [],
            "minimum-stability": "dev",
            "stability-flags": {},
            "prefer-stable": true,
            "prefer-lowest": false,
            "platform": {"php": ">=8.1"},
            "platform-dev": {},
            "plugin-api-version": "2.6.0"
        })
    }

    #[test]
    fn parses_packages_types_references_and_autoload_files() {
        let snapshot = snapshot_from_value(&lock(
            json!([
                {"name": "acme/module", "version": "1.2.0", "type": "magento2-module",
                 "source": {"reference": "src-ref"}, "dist": {"reference": "dist-ref"},
                 "autoload": {"files": ["src/registration.php"], "psr-4": {"Acme\\": "src/"}}},
                {"name": "acme/lib", "version": "2.0.0",
                 "dist": {"type": "zip", "reference": "", "shasum": "sum"}},
                {"name": "spmt/path-module", "version": "dev-develop", "type": "magento2-module",
                 "dist": {"type": "path", "reference": "path-ref"}}
            ]),
            json!([{"name": "acme/dev-tool", "version": "1.0.0"}]),
        ));

        let module = &snapshot.packages["acme/module"];
        assert_eq!(module.package_type, "magento2-module");
        assert_eq!(module.reference.as_deref(), Some("src-ref"));
        assert_eq!(module.autoload_files, ["src/registration.php"]);
        assert!(!module.dev);

        let library = &snapshot.packages["acme/lib"];
        assert_eq!(library.package_type, "library", "Composer's default type");
        assert_eq!(library.reference.as_deref(), Some(""));

        assert_eq!(
            snapshot.packages["spmt/path-module"].reference.as_deref(),
            Some("path-ref")
        );
        assert!(snapshot.packages["acme/dev-tool"].dev);
        assert!(snapshot.unknown_top_level_keys.is_empty());
    }

    #[test]
    fn unknown_top_level_keys_are_reported() {
        let mut value = lock(json!([]), json!([]));
        value["something-new"] = json!(true);

        let snapshot = snapshot_from_value(&value);

        assert_eq!(snapshot.unknown_top_level_keys, ["something-new"]);
    }

    #[test]
    fn diff_reports_added_removed_and_updated_packages() {
        let previous = snapshot_from_value(&lock(
            json!([
                {"name": "a/same", "version": "1.0.0", "dist": {"reference": "r1"}},
                {"name": "b/updated", "version": "1.0.0", "dist": {"reference": "r1"}},
                {"name": "c/removed", "version": "1.0.0"}
            ]),
            json!([]),
        ));
        let mut current_value = lock(
            json!([
                {"name": "a/same", "version": "1.0.0", "dist": {"reference": "r1"}},
                {"name": "b/updated", "version": "1.0.0", "dist": {"reference": "r2"}},
                {"name": "d/added", "version": "1.0.0", "type": "metapackage"}
            ]),
            json!([]),
        );
        current_value["content-hash"] = json!("changed");
        current_value["stability-flags"] = json!({"d/added": 20});
        let current = snapshot_from_value(&current_value);

        let changes = diff_snapshots(&previous, &current);

        let summary = changes
            .iter()
            .map(|change| match change {
                PackageChange::Added { package } => format!("+{}", package.name),
                PackageChange::Removed { package } => format!("-{}", package.name),
                PackageChange::Updated { after, .. } => format!("~{}", after.name),
            })
            .collect::<Vec<_>>();
        assert_eq!(summary, ["~b/updated", "-c/removed", "+d/added"]);
    }

    #[test]
    fn metadata_only_lock_change_has_no_package_changes() {
        let previous = snapshot_from_value(&lock(
            json!([{"name": "a/same", "version": "1.0.0"}]),
            json!([]),
        ));
        let mut current_value = lock(json!([{"name": "a/same", "version": "1.0.0"}]), json!([]));
        current_value["content-hash"] = json!("other");
        current_value["platform"] = json!({"php": ">=8.2"});

        assert!(diff_snapshots(&previous, &snapshot_from_value(&current_value)).is_empty());
    }

    #[test]
    fn reads_missing_lock_as_none() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(read_lock_snapshot(temp.path()).expect("read").is_none());
    }
}
