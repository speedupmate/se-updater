use crate::db::DbConnectionFingerprint;
use crate::error::{Error, IoContext, Result};
use crate::manifest::{Manifest, ManifestEntryKind};
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Version 2 adds config_inputs_hash, planner_contract_hash and the mview changelog section.
pub const RECURRING_RUNTIME_SCHEMA_VERSION: u32 = 2;
const RECURRING_PREDICATE_CONTRACT_VERSION: u32 = 2;

/// Module config files read by recurring predicates through Magento's merged config. They are not
/// setup-manifest inputs, so they key the cached recurring plan instead.
pub const RECURRING_CONFIG_INPUT_FILES: &[&str] = &[
    "etc/indexer.xml",
    "etc/mview.xml",
    "etc/queue.xml",
    "etc/queue_topology.xml",
    "etc/queue_consumer.xml",
    "etc/queue_publisher.xml",
    "etc/communication.xml",
    "etc/integration.xml",
    "etc/integration/api.xml",
    "etc/integration/config.xml",
    "etc/di.xml",
    // Observers and frontend DI feed hyva_config_generate_before (Hyvä modules config check).
    "etc/events.xml",
    "etc/frontend/events.xml",
    "etc/frontend/di.xml",
    // Default config feeds predicates that list payment methods and services settings.
    "etc/config.xml",
];
const GLOBAL_CONFIG_INPUT_FILES: &[&str] = &["app/etc/di.xml", "app/etc/hyva-themes.json"];

const RECURRING_RUNTIME_PHP: &str = include_str!("../php/recurring_runtime.php");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringRuntimeState {
    pub schema_version: u32,
    pub predicate_contract_version: u32,
    pub captured_at_unix: u64,
    pub hash: String,
    pub profile_payload_hash: String,
    #[serde(default)]
    pub config_inputs_hash: String,
    #[serde(default)]
    pub planner_contract_hash: String,
    pub connection: DbConnectionFingerprint,
    pub sections: Vec<RecurringRuntimeSection>,
}

impl RecurringRuntimeState {
    /// True when a plan cached under `self` may be reused for a run observing `current`.
    pub fn cache_key_matches(&self, current: &RecurringRuntimeState) -> bool {
        self.schema_version == RECURRING_RUNTIME_SCHEMA_VERSION
            && self.schema_version == current.schema_version
            && self.predicate_contract_version == current.predicate_contract_version
            && self.profile_payload_hash == current.profile_payload_hash
            && !self.config_inputs_hash.is_empty()
            && self.config_inputs_hash == current.config_inputs_hash
            && !self.planner_contract_hash.is_empty()
            && self.planner_contract_hash == current.planner_contract_hash
            && self.hash == current.hash
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringRuntimeSection {
    pub name: String,
    pub missing: bool,
    pub rows: usize,
    pub sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawRecurringRuntimeState {
    schema_version: u32,
    predicate_contract_version: u32,
    profile_payload_hash: String,
    connection: DbConnectionFingerprint,
    sections: Vec<RecurringRuntimeSection>,
}

#[derive(Debug, Serialize)]
struct RuntimeHashInput<'a> {
    schema_version: u32,
    predicate_contract_version: u32,
    profile_payload_hash: &'a str,
    config_inputs_hash: &'a str,
    planner_contract_hash: &'a str,
    connection: &'a DbConnectionFingerprint,
    sections: &'a [RecurringRuntimeSection],
}

/// Inputs computed in Rust that key the cached recurring plan alongside the DB probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeKeyInputs {
    pub profile_payload_hash: String,
    pub config_inputs_hash: String,
    pub planner_contract_hash: String,
}

impl RuntimeKeyInputs {
    pub fn collect(root: &Path, manifest: &Manifest, profile_payload_hash: String) -> Result<Self> {
        Ok(Self {
            profile_payload_hash,
            config_inputs_hash: recurring_config_inputs_hash(root, manifest)?,
            planner_contract_hash: planner_contract_hash(),
        })
    }
}

/// Hash of the code that produces and interprets recurring plans. Any change to the planner or
/// probe scripts, or a new crate version, invalidates cached plans.
pub fn planner_contract_hash() -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\0");
    hasher.update(crate::recurring::RECURRING_PLAN_PHP.as_bytes());
    hasher.update(b"\0");
    hasher.update(RECURRING_RUNTIME_PHP.as_bytes());
    hasher.update(b"\0");
    hasher.update(crate::php::CONNECT_PHP.as_bytes());
    hasher.update(b"\0");
    hasher.update(crate::php::COMMON_PHP.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Hash of every recurring config input file in every registered module root, keyed by path.
/// Absent files contribute nothing, so adding or removing one changes the hash.
pub fn recurring_config_inputs_hash(root: &Path, manifest: &Manifest) -> Result<String> {
    Ok(hash_config_inputs(&recurring_config_inputs(
        root, manifest,
    )?))
}

/// Each existing recurring config input file (root-relative path) with its blake3 content hash.
pub fn recurring_config_inputs(
    root: &Path,
    manifest: &Manifest,
) -> Result<BTreeMap<String, String>> {
    let module_roots = manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == ManifestEntryKind::ModuleRegistration)
        .filter_map(|entry| {
            Path::new(&entry.path)
                .parent()
                .map(|parent| parent.to_path_buf())
        })
        .collect::<BTreeSet<_>>();

    let mut paths = BTreeSet::new();
    for module_root in &module_roots {
        for relative in RECURRING_CONFIG_INPUT_FILES {
            paths.insert(module_root.join(relative));
        }
    }
    for relative in GLOBAL_CONFIG_INPUT_FILES {
        paths.insert(Path::new(relative).to_path_buf());
    }

    let mut inputs = BTreeMap::new();
    for relative in paths {
        let absolute = root.join(&relative);
        if !absolute.is_file() {
            continue;
        }
        let contents = std::fs::read(&absolute).with_path(&absolute)?;
        inputs.insert(
            relative.to_string_lossy().into_owned(),
            blake3::hash(&contents).to_hex().to_string(),
        );
    }
    Ok(inputs)
}

fn hash_config_inputs(inputs: &BTreeMap<String, String>) -> String {
    let mut hasher = blake3::Hasher::new();
    for (path, content_hash) in inputs {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(content_hash.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

pub fn profile_payload_hash(profile_payload: Option<&str>) -> String {
    match profile_payload {
        Some(payload) => blake3::hash(payload.as_bytes()).to_hex().to_string(),
        None => blake3::hash(b"").to_hex().to_string(),
    }
}

pub fn read_recurring_runtime_state(
    root: &Path,
    key_inputs: &RuntimeKeyInputs,
) -> Result<RecurringRuntimeState> {
    let contract_version = RECURRING_PREDICATE_CONTRACT_VERSION.to_string();
    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script: RECURRING_RUNTIME_PHP,
            with_connect: true,
            display_errors_stderr: true,
            env: &[
                ("SE_UPDATER_ROOT", &root.to_string_lossy()),
                (
                    "SE_UPDATER_RECURRING_PREDICATE_CONTRACT_VERSION",
                    &contract_version,
                ),
                (
                    "SE_UPDATER_RECURRING_PROFILE_HASH",
                    &key_inputs.profile_payload_hash,
                ),
            ],
            payloads: &[],
        },
    )
    .map_err(Error::RecurringRuntimeProbeStart)?;

    if !output.status.success() {
        return Err(Error::RecurringRuntimeProbeExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let raw = serde_json::from_slice::<RawRecurringRuntimeState>(&output.stdout)?;
    build_runtime_state(raw, key_inputs)
}

fn build_runtime_state(
    raw: RawRecurringRuntimeState,
    key_inputs: &RuntimeKeyInputs,
) -> Result<RecurringRuntimeState> {
    let hash = hash_runtime_state(&raw, key_inputs)?;
    Ok(RecurringRuntimeState {
        schema_version: raw.schema_version,
        predicate_contract_version: raw.predicate_contract_version,
        captured_at_unix: unix_now(),
        hash,
        profile_payload_hash: raw.profile_payload_hash,
        config_inputs_hash: key_inputs.config_inputs_hash.clone(),
        planner_contract_hash: key_inputs.planner_contract_hash.clone(),
        connection: raw.connection,
        sections: raw.sections,
    })
}

fn hash_runtime_state(
    raw: &RawRecurringRuntimeState,
    key_inputs: &RuntimeKeyInputs,
) -> Result<String> {
    let input = RuntimeHashInput {
        schema_version: RECURRING_RUNTIME_SCHEMA_VERSION,
        predicate_contract_version: RECURRING_PREDICATE_CONTRACT_VERSION,
        profile_payload_hash: &raw.profile_payload_hash,
        config_inputs_hash: &key_inputs.config_inputs_hash,
        planner_contract_hash: &key_inputs.planner_contract_hash,
        connection: &raw.connection,
        sections: &raw.sections,
    };
    let encoded = serde_json::to_vec(&input)?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_payload_hash_is_stable_and_distinguishes_payloads() {
        let first = profile_payload_hash(Some("{}"));
        let second = profile_payload_hash(Some("{}"));
        let different = profile_payload_hash(Some("[]"));

        assert_eq!(first, second);
        assert_ne!(first, different);
        assert_ne!(first, profile_payload_hash(None));
    }

    #[test]
    fn runtime_hash_changes_when_section_hash_changes() {
        let mut raw = raw_state("a");
        let first = build_runtime_state(raw_state("a"), &keys("c", "p")).expect("first");
        raw.sections[0].sha256 = "b".to_string();
        let second = build_runtime_state(raw, &keys("c", "p")).expect("second");

        assert_ne!(first.hash, second.hash);
    }

    #[test]
    fn runtime_hash_changes_with_config_inputs_and_planner_contract() {
        let base = build_runtime_state(raw_state("a"), &keys("c", "p")).expect("base");
        let config = build_runtime_state(raw_state("a"), &keys("c2", "p")).expect("config");
        let planner = build_runtime_state(raw_state("a"), &keys("c", "p2")).expect("planner");

        assert_ne!(base.hash, config.hash);
        assert_ne!(base.hash, planner.hash);
        assert!(!base.cache_key_matches(&config));
        assert!(!base.cache_key_matches(&planner));
        assert!(base.cache_key_matches(&base.clone()));
    }

    #[test]
    fn cache_key_rejects_previous_schema_and_missing_key_inputs() {
        let current = build_runtime_state(raw_state("a"), &keys("c", "p")).expect("current");

        let mut old_schema = current.clone();
        old_schema.schema_version = 1;
        assert!(!old_schema.cache_key_matches(&current));

        let mut no_config = current.clone();
        no_config.config_inputs_hash.clear();
        assert!(!no_config.cache_key_matches(&current));

        let mut no_planner = current.clone();
        no_planner.planner_contract_hash.clear();
        assert!(!no_planner.cache_key_matches(&current));
    }

    #[test]
    fn schema_one_state_deserializes_without_key_inputs_and_never_matches() {
        let current = build_runtime_state(raw_state("a"), &keys("c", "p")).expect("current");
        let mut legacy = serde_json::to_value(&current).expect("json");
        legacy["schema_version"] = serde_json::json!(1);
        legacy
            .as_object_mut()
            .expect("object")
            .remove("config_inputs_hash");
        legacy
            .as_object_mut()
            .expect("object")
            .remove("planner_contract_hash");

        let legacy: RecurringRuntimeState = serde_json::from_value(legacy).expect("legacy");
        assert!(!legacy.cache_key_matches(&current));
    }

    #[test]
    fn config_inputs_hash_tracks_listed_files_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        write(root, "app/code/Acme/Foo/registration.php", "<?php\n");
        write(root, "app/code/Acme/Foo/etc/module.xml", "<config/>\n");
        let manifest = manifest_with_registration("app/code/Acme/Foo/registration.php");
        let base = recurring_config_inputs_hash(root, &manifest).expect("base");

        for relative in RECURRING_CONFIG_INPUT_FILES {
            let before = recurring_config_inputs_hash(root, &manifest).expect("before");
            write(
                root,
                &format!("app/code/Acme/Foo/{relative}"),
                "<config/>\n",
            );
            let added = recurring_config_inputs_hash(root, &manifest).expect("added");
            assert_ne!(before, added, "adding {relative} should change the hash");
            write(
                root,
                &format!("app/code/Acme/Foo/{relative}"),
                "<config a=\"1\"/>\n",
            );
            let changed = recurring_config_inputs_hash(root, &manifest).expect("changed");
            assert_ne!(added, changed, "changing {relative} should change the hash");
        }
        for global in GLOBAL_CONFIG_INPUT_FILES {
            let before_global = recurring_config_inputs_hash(root, &manifest).expect("before");
            write(root, global, "{}\n");
            assert_ne!(
                before_global,
                recurring_config_inputs_hash(root, &manifest).expect("global"),
                "adding {global} should change the hash"
            );
        }

        let before_unlisted = recurring_config_inputs_hash(root, &manifest).expect("before");
        write(
            root,
            "app/code/Acme/Foo/etc/adminhtml/system.xml",
            "<config/>\n",
        );
        write(
            root,
            "app/code/Acme/Foo/etc/adminhtml/di.xml",
            "<config/>\n",
        );
        write(
            root,
            "app/code/Acme/Unregistered/etc/mview.xml",
            "<config/>\n",
        );
        assert_eq!(
            before_unlisted,
            recurring_config_inputs_hash(root, &manifest).expect("unlisted")
        );
        assert_ne!(base, before_unlisted);
    }

    #[test]
    fn planner_contract_hash_is_stable() {
        assert_eq!(planner_contract_hash(), planner_contract_hash());
        assert_eq!(planner_contract_hash().len(), 64);
    }

    fn keys(config: &str, planner: &str) -> RuntimeKeyInputs {
        RuntimeKeyInputs {
            profile_payload_hash: profile_payload_hash(Some("profile")),
            config_inputs_hash: config.to_string(),
            planner_contract_hash: planner.to_string(),
        }
    }

    fn manifest_with_registration(path: &str) -> Manifest {
        Manifest {
            schema_version: crate::manifest::MANIFEST_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            generated_at_unix: 0,
            root: "/tmp".to_string(),
            manifest_hash: "m".to_string(),
            entries: vec![crate::manifest::ManifestEntry {
                path: path.to_string(),
                kind: ManifestEntryKind::ModuleRegistration,
                size: 1,
                blake3: "x".to_string(),
            }],
            missing_required: Vec::new(),
            stats: crate::manifest::ManifestStats {
                entries: 1,
                missing_required: 0,
                bytes_hashed: 1,
            },
        }
    }

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, contents).expect("write");
    }

    fn raw_state(section_hash: &str) -> RawRecurringRuntimeState {
        RawRecurringRuntimeState {
            schema_version: RECURRING_RUNTIME_SCHEMA_VERSION,
            predicate_contract_version: RECURRING_PREDICATE_CONTRACT_VERSION,
            profile_payload_hash: profile_payload_hash(Some("profile")),
            connection: DbConnectionFingerprint {
                resource: "default".to_string(),
                database: "magento".to_string(),
                table_prefix: "".to_string(),
            },
            sections: vec![RecurringRuntimeSection {
                name: "indexer_state".to_string(),
                missing: false,
                rows: 1,
                sha256: section_hash.to_string(),
            }],
        }
    }

    /// Runtime probe against a real MySQL (skipped without SE_UPDATER_TEST_DB_HOST).
    #[test]
    #[ignore = "MySQL-backed: run `make test-db`"]
    fn runtime_probe_reports_present_and_missing_tables() {
        let db = crate::test_db::test_db();
        let mut fixture = db.fixture(false);
        fixture.create_table(
            "core_config_data",
            "config_id INT AUTO_INCREMENT PRIMARY KEY, scope VARCHAR(8), scope_id INT, path VARCHAR(255), value TEXT",
        );
        fixture.exec(&["INSERT INTO {p}core_config_data (scope, scope_id, path, value) VALUES ('default', 0, 'web/secure/use_in_frontend', '1')"]);
        let inputs = RuntimeKeyInputs {
            profile_payload_hash: "profiles".to_string(),
            config_inputs_hash: "config".to_string(),
            planner_contract_hash: "contract".to_string(),
        };

        let state = read_recurring_runtime_state(&fixture.root(), &inputs).expect("runtime probe");

        let section = |state: &RecurringRuntimeState, name: &str| {
            state
                .sections
                .iter()
                .find(|section| section.name == name)
                .cloned()
                .unwrap_or_else(|| panic!("section {name}"))
        };
        let config = section(&state, "core_config_data");
        assert!(!config.missing);
        assert_eq!(config.rows, 1);
        assert!(
            section(&state, "theme").missing,
            "absent tables are reported missing"
        );
        // TKT-063 inputs: present even on a bare database.
        assert!(section(&state, "store").missing);
        assert!(!section(&state, "environment").missing);
        assert!(!section(&state, "trigger_table_columns").missing);
        // Compare sections, not the whole key: information_schema sections cover the whole
        // database, which other tests change in parallel.
        let again = read_recurring_runtime_state(&fixture.root(), &inputs).expect("runtime probe");
        assert_eq!(section(&again, "core_config_data").sha256, config.sha256);
        fixture.exec(&["UPDATE {p}core_config_data SET value = '0'"]);
        let changed =
            read_recurring_runtime_state(&fixture.root(), &inputs).expect("runtime probe");
        assert_ne!(section(&changed, "core_config_data").sha256, config.sha256);
        assert_ne!(changed.hash, state.hash, "a config change changes the key");
    }
}
