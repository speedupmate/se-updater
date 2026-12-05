use crate::error::{IoContext, Result};
use crate::util::{normalize_path, relative_path, unix_now};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const MANIFEST_SCHEMA_VERSION: u32 = 2;

const REQUIRED_FILES: &[(&str, ManifestEntryKind)] = &[
    ("app/etc/config.php", ManifestEntryKind::AppConfig),
    ("app/etc/env.php", ManifestEntryKind::EnvConfig),
    ("composer.lock", ManifestEntryKind::ComposerLock),
];

const MODULE_RELATIVE_FILES: &[(&str, ManifestEntryKind)] = &[
    ("etc/module.xml", ManifestEntryKind::ModuleDeclaration),
    ("etc/db_schema.xml", ManifestEntryKind::DeclarativeSchema),
    (
        "etc/db_schema_whitelist.json",
        ManifestEntryKind::DeclarativeSchemaWhitelist,
    ),
];

const VENDOR_REGISTRATION_MAX_DEPTH: usize = 5;
const DISCOVERY_SKIP_DIRS: &[&str] = &[
    ".git",
    "dev",
    "node_modules",
    "test",
    "Test",
    "tests",
    "Tests",
    "TestFramework",
    "magento2-functional-testing-framework",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub tool_version: String,
    pub generated_at_unix: u64,
    pub root: String,
    pub manifest_hash: String,
    pub entries: Vec<ManifestEntry>,
    pub missing_required: Vec<String>,
    pub stats: ManifestStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestStats {
    pub entries: usize,
    pub missing_required: usize,
    pub bytes_hashed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub path: String,
    pub kind: ManifestEntryKind,
    pub size: u64,
    pub blake3: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestEntryKind {
    AppConfig,
    EnvConfig,
    ComposerLock,
    ModuleRegistration,
    ModuleDeclaration,
    DeclarativeSchema,
    DeclarativeSchemaWhitelist,
    SetupPhp,
}

#[derive(Debug, Serialize)]
struct HashInput<'a> {
    schema_version: u32,
    entries: &'a [ManifestEntry],
    missing_required: &'a [String],
}

pub fn build_manifest(root: &Path) -> Result<Manifest> {
    let root = root.canonicalize().with_path(root)?;
    validate_magento_root(&root)?;

    let mut entries = BTreeMap::<String, ManifestEntry>::new();
    let mut missing_required = Vec::new();
    let mut bytes_hashed = 0u64;

    add_required_files(
        &root,
        &mut entries,
        &mut missing_required,
        &mut bytes_hashed,
    )?;
    scan_module_roots(&root, &mut entries, &mut bytes_hashed)?;

    finalize_manifest(root, entries, missing_required, bytes_hashed)
}

fn add_required_files(
    root: &Path,
    entries: &mut BTreeMap<String, ManifestEntry>,
    missing_required: &mut Vec<String>,
    bytes_hashed: &mut u64,
) -> Result<()> {
    for (relative, kind) in REQUIRED_FILES {
        let path = root.join(relative);
        if path.is_file() {
            insert_hashed_entry(root, &path, *kind, entries, bytes_hashed)?;
        } else {
            missing_required.push((*relative).to_string());
        }
    }

    Ok(())
}

fn scan_module_roots(
    root: &Path,
    entries: &mut BTreeMap<String, ManifestEntry>,
    bytes_hashed: &mut u64,
) -> Result<()> {
    for registration_file in discover_registration_files(root) {
        insert_hashed_entry(
            root,
            &registration_file,
            ManifestEntryKind::ModuleRegistration,
            entries,
            bytes_hashed,
        )?;

        if let Some(module_root) = registration_file.parent() {
            add_module_root_inputs(root, module_root, entries, bytes_hashed)?;
        }
    }

    Ok(())
}

fn add_module_root_inputs(
    root: &Path,
    module_root: &Path,
    entries: &mut BTreeMap<String, ManifestEntry>,
    bytes_hashed: &mut u64,
) -> Result<()> {
    for (relative, kind) in MODULE_RELATIVE_FILES {
        let path = module_root.join(relative);
        if path.is_file() {
            insert_hashed_entry(root, &path, *kind, entries, bytes_hashed)?;
        }
    }

    let setup_dir = module_root.join("Setup");
    if !setup_dir.is_dir() {
        return Ok(());
    }

    let walker = WalkBuilder::new(&setup_dir)
        .hidden(false)
        .parents(false)
        .git_ignore(false)
        .git_exclude(false)
        .build();

    for result in walker {
        let dir_entry = match result {
            Ok(dir_entry) => dir_entry,
            Err(_) => continue,
        };
        if !dir_entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }

        let path = dir_entry.path();
        if path.extension().is_some_and(|extension| extension == "php") {
            insert_hashed_entry(
                root,
                path,
                ManifestEntryKind::SetupPhp,
                entries,
                bytes_hashed,
            )?;
        }
    }

    Ok(())
}

fn discover_registration_files(root: &Path) -> BTreeSet<PathBuf> {
    let mut registrations = BTreeSet::new();

    let composer_count = discover_composer_registration_files(root, &mut registrations);
    let non_composer_count = discover_non_composer_registration_files(root, &mut registrations);

    if composer_count == 0 {
        discover_vendor_registrations(&root.join("vendor"), &mut registrations);
    }
    if non_composer_count == 0 {
        discover_app_code_registrations(&root.join("app/code"), &mut registrations);
    }

    registrations
}

fn discover_composer_registration_files(
    root: &Path,
    registrations: &mut BTreeSet<PathBuf>,
) -> usize {
    let autoload_files = root.join("vendor/composer/autoload_files.php");
    let Ok(contents) = std::fs::read_to_string(&autoload_files) else {
        return 0;
    };

    let vendor_dir = root.join("vendor");
    let base_dir = root.to_path_buf();
    let composer_dir = root.join("vendor/composer");
    let mut count = 0;

    for line in contents.lines() {
        let Some((_, expression)) = line.split_once("=>") else {
            continue;
        };
        if !expression.contains("registration.php") {
            continue;
        }

        let expression = expression.trim().trim_end_matches(',');
        let Some(path) =
            resolve_php_path_expression(expression, &base_dir, &vendor_dir, &composer_dir)
        else {
            continue;
        };
        if path.is_file()
            && path
                .file_name()
                .is_some_and(|name| name == "registration.php")
        {
            registrations.insert(path);
            count += 1;
        }
    }

    count
}

fn discover_non_composer_registration_files(
    root: &Path,
    registrations: &mut BTreeSet<PathBuf>,
) -> usize {
    let globlist = root.join("app/etc/registration_globlist.php");
    let Ok(contents) = std::fs::read_to_string(&globlist) else {
        return 0;
    };

    let mut count = 0;
    for pattern in php_single_quoted_strings(&contents) {
        if !pattern.ends_with("registration.php") {
            continue;
        }

        for path in expand_simple_glob(root, &pattern) {
            if path.is_file() {
                registrations.insert(path);
                count += 1;
            }
        }
    }

    count
}

fn resolve_php_path_expression(
    expression: &str,
    base_dir: &Path,
    vendor_dir: &Path,
    composer_dir: &Path,
) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();

    for term in split_php_concat_expression(expression) {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }

        match term {
            "$baseDir" => resolved.push(base_dir),
            "$vendorDir" => resolved.push(vendor_dir),
            "__DIR__" => resolved.push(composer_dir),
            _ => {
                let value = parse_php_quoted_string(term)?;
                let trimmed = value.trim_start_matches('/');
                if !trimmed.is_empty() {
                    resolved.push(trimmed);
                }
            }
        }
    }

    Some(resolved)
}

fn split_php_concat_expression(expression: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;

    for character in expression.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }

        if character == '\\' {
            current.push(character);
            escaped = true;
            continue;
        }

        if let Some(active_quote) = quote {
            current.push(character);
            if character == active_quote {
                quote = None;
            }
            continue;
        }

        if character == '\'' || character == '"' {
            quote = Some(character);
            current.push(character);
            continue;
        }

        if character == '.' {
            terms.push(current.trim().to_string());
            current.clear();
            continue;
        }

        current.push(character);
    }

    if !current.trim().is_empty() {
        terms.push(current.trim().to_string());
    }

    terms
}

fn php_single_quoted_strings(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || !trimmed.contains("'") {
                return None;
            }
            parse_php_quoted_string(trimmed.trim_end_matches(','))
        })
        .collect()
}

fn parse_php_quoted_string(value: &str) -> Option<String> {
    let value = value.trim();
    let quote = value.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }

    let mut escaped = false;
    let mut output = String::new();
    for character in value[quote.len_utf8()..].chars() {
        if escaped {
            output.push(character);
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == quote {
            return Some(output);
        }
        output.push(character);
    }

    None
}

fn expand_simple_glob(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    expand_simple_glob_parts(root, &pattern.split('/').collect::<Vec<_>>(), &mut paths);
    paths.sort();
    paths
}

fn expand_simple_glob_parts(current: &Path, parts: &[&str], paths: &mut Vec<PathBuf>) {
    let Some((part, rest)) = parts.split_first() else {
        paths.push(current.to_path_buf());
        return;
    };

    if *part == "*" {
        let Some(children) = read_dir_paths(current) else {
            return;
        };
        for child in children.into_iter().filter(|path| path.is_dir()) {
            expand_simple_glob_parts(&child, rest, paths);
        }
        return;
    }

    expand_simple_glob_parts(&current.join(part), rest, paths);
}

fn discover_app_code_registrations(app_code: &Path, registrations: &mut BTreeSet<PathBuf>) {
    let Some(vendors) = read_dir_paths(app_code) else {
        return;
    };

    for vendor in vendors.into_iter().filter(|path| path.is_dir()) {
        let Some(modules) = read_dir_paths(&vendor) else {
            continue;
        };

        for module in modules.into_iter().filter(|path| path.is_dir()) {
            let registration = module.join("registration.php");
            if registration.is_file() {
                registrations.insert(registration);
            }
        }
    }
}

fn discover_vendor_registrations(vendor_root: &Path, registrations: &mut BTreeSet<PathBuf>) {
    let Some(vendors) = read_dir_paths(vendor_root) else {
        return;
    };

    for vendor in vendors.into_iter().filter(|path| path.is_dir()) {
        if should_skip_discovery_dir(&vendor) {
            continue;
        }

        let Some(packages) = read_dir_paths(&vendor) else {
            continue;
        };

        for package in packages.into_iter().filter(|path| path.is_dir()) {
            if should_skip_discovery_dir(&package) {
                continue;
            }

            let registration = package.join("registration.php");
            if registration.is_file() {
                registrations.insert(registration);
            }

            discover_nested_vendor_registrations(
                &package,
                0,
                VENDOR_REGISTRATION_MAX_DEPTH,
                registrations,
            );
        }
    }
}

fn discover_nested_vendor_registrations(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    registrations: &mut BTreeSet<PathBuf>,
) {
    if depth >= max_depth {
        return;
    }

    let Some(paths) = read_dir_paths(dir) else {
        return;
    };

    for path in paths {
        if path.is_file() {
            if path
                .file_name()
                .is_some_and(|file_name| file_name == "registration.php")
            {
                registrations.insert(path);
            }
            continue;
        }

        if !path.is_dir() || should_skip_discovery_dir(&path) {
            continue;
        }

        discover_nested_vendor_registrations(&path, depth + 1, max_depth, registrations);
    }
}

fn read_dir_paths(dir: &Path) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        paths.push(entry.path());
    }
    paths.sort();
    Some(paths)
}

fn should_skip_discovery_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| DISCOVERY_SKIP_DIRS.contains(&name))
}

fn insert_hashed_entry(
    root: &Path,
    path: &Path,
    kind: ManifestEntryKind,
    entries: &mut BTreeMap<String, ManifestEntry>,
    bytes_hashed: &mut u64,
) -> Result<()> {
    let entry = hash_file(root, path, kind)?;
    let size = entry.size;
    if entries.insert(entry.path.clone(), entry).is_none() {
        *bytes_hashed += size;
    }

    Ok(())
}

fn finalize_manifest(
    root: PathBuf,
    entries: BTreeMap<String, ManifestEntry>,
    missing_required: Vec<String>,
    bytes_hashed: u64,
) -> Result<Manifest> {
    let entries = entries.into_values().collect::<Vec<_>>();
    let manifest_hash = hash_manifest(&entries, &missing_required)?;
    let stats = ManifestStats {
        entries: entries.len(),
        missing_required: missing_required.len(),
        bytes_hashed,
    };

    Ok(Manifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        generated_at_unix: unix_now(),
        root: normalize_path(&root),
        manifest_hash,
        entries,
        missing_required,
        stats,
    })
}

/// A Magento root has `bin/magento`. Checked before se-updater writes anything under the root.
pub(crate) fn validate_magento_root(root: &Path) -> Result<()> {
    let marker = root.join("bin/magento");
    if marker.is_file() {
        return Ok(());
    }

    Err(crate::error::Error::NotMagentoRoot(marker))
}

fn hash_file(root: &Path, path: &Path, kind: ManifestEntryKind) -> Result<ManifestEntry> {
    let mut file = File::open(path).with_path(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut size = 0u64;

    loop {
        let read = file.read(&mut buffer).with_path(path)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }

    Ok(ManifestEntry {
        path: normalize_path(&relative_path(root, path)),
        kind,
        size,
        blake3: hasher.finalize().to_hex().to_string(),
    })
}

fn hash_manifest(entries: &[ManifestEntry], missing_required: &[String]) -> Result<String> {
    let input = HashInput {
        schema_version: MANIFEST_SCHEMA_VERSION,
        entries,
        missing_required,
    };
    let encoded = serde_json::to_vec(&input)?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    #[test]
    fn change_detection_matrix_covers_setup_relevant_inputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        write_base_project(root);

        assert_hash_changes(root, "app/etc/config.php", || {
            write_file(
                root.join("app/etc/config.php"),
                "<?php return ['modules' => ['Acme_Foo' => 1]];\n",
            );
        });
        assert_hash_changes(root, "app/etc/env.php", || {
            write_file(
                root.join("app/etc/env.php"),
                "<?php return ['db' => ['table_prefix' => 'm2_']];\n",
            );
        });
        assert_hash_changes(root, "composer.lock", || {
            write_file(
                root.join("composer.lock"),
                "{\"packages\":[{\"name\":\"acme/pkg\"}]}\n",
            );
        });
        assert_hash_changes(root, "new app/code registration.php", || {
            write_file(
                root.join("app/code/Acme/NewModule/registration.php"),
                "<?php // new module\n",
            );
            write_file(
                root.join("app/code/Acme/NewModule/etc/module.xml"),
                "<config><module name=\"Acme_NewModule\"/></config>\n",
            );
        });
        assert_hash_changes(root, "existing app/code registration.php", || {
            write_file(
                root.join("app/code/Acme/Foo/registration.php"),
                "<?php // changed registration\n",
            );
        });
        assert_hash_changes(root, "etc/module.xml", || {
            write_file(
                root.join("app/code/Acme/Foo/etc/module.xml"),
                "<config><module name=\"Acme_Foo\" setup_version=\"1.0.1\"/></config>\n",
            );
        });
        assert_hash_changes(root, "etc/db_schema.xml", || {
            write_file(
                root.join("app/code/Acme/Foo/etc/db_schema.xml"),
                "<schema><table name=\"acme_foo\"/></schema>\n",
            );
        });
        assert_hash_changes(root, "etc/db_schema_whitelist.json", || {
            write_file(
                root.join("app/code/Acme/Foo/etc/db_schema_whitelist.json"),
                "{\"acme_foo\":{}}\n",
            );
        });
        assert_hash_changes(root, "Setup/**/*.php", || {
            write_file(
                root.join("app/code/Acme/Foo/Setup/Patch/Data/AddThing.php"),
                "<?php // changed patch\n",
            );
        });
        assert_hash_changes(root, "Composer autoload registration path", || {
            write_file(
                root.join("vendor/acme/extra/src/registration.php"),
                "<?php // composer extra\n",
            );
            write_file(
                root.join("vendor/acme/extra/src/etc/module.xml"),
                "<config><module name=\"Acme_Extra\"/></config>\n",
            );
            write_composer_autoload(
                root,
                &[
                    "/acme/bar/src/registration.php",
                    "/acme/extra/src/registration.php",
                ],
            );
        });
        assert_hash_unchanged(root, "non-setup PHP outside top-level Setup", || {
            write_file(
                root.join("app/code/Acme/Foo/Model/Service.php"),
                "<?php // arbitrary PHP change\n",
            );
            write_file(
                root.join("app/code/Acme/Foo/Model/Setup/Helper.php"),
                "<?php // setup-named helper, not setup input\n",
            );
        });
    }

    #[test]
    fn composer_autoload_files_are_primary_for_vendor_registration_discovery() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        write_file(root.join("bin/magento"), "#!/usr/bin/env php\n");
        write_file(root.join("app/etc/config.php"), "<?php return [];\n");
        write_file(root.join("app/etc/env.php"), "<?php return [];\n");
        write_file(root.join("composer.lock"), "{}\n");
        write_file(
            root.join("vendor/composer/autoload_files.php"),
            "<?php\n$vendorDir = dirname(__DIR__);\n$baseDir = dirname($vendorDir);\nreturn array(\n    'abc' => $vendorDir . '/acme/pkg/src/registration.php',\n);\n",
        );
        write_file(root.join("vendor/acme/pkg/registration.php"), "<?php\n");
        write_file(root.join("vendor/acme/pkg/src/registration.php"), "<?php\n");
        write_file(
            root.join("vendor/acme/pkg/src/etc/module.xml"),
            "<config/>\n",
        );
        write_file(
            root.join("vendor/acme/pkg/src/Setup/Patch/Data/AddThing.php"),
            "<?php\n",
        );

        let manifest = build_manifest(root).expect("manifest");
        let entries = manifest
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect::<BTreeMap<_, _>>();

        assert_eq!(
            entries.get("vendor/acme/pkg/src/registration.php"),
            Some(&ManifestEntryKind::ModuleRegistration)
        );
        assert_eq!(
            entries.get("vendor/acme/pkg/src/Setup/Patch/Data/AddThing.php"),
            Some(&ManifestEntryKind::SetupPhp)
        );
        assert!(!entries.contains_key("vendor/acme/pkg/registration.php"));
    }

    #[test]
    fn policy_scanner_hashes_registered_module_setup_inputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        write_file(root.join("bin/magento"), "#!/usr/bin/env php\n");
        write_file(root.join("app/etc/config.php"), "<?php return [];\n");
        write_file(root.join("app/etc/env.php"), "<?php return [];\n");
        write_file(root.join("composer.lock"), "{}\n");

        write_file(root.join("app/code/Acme/Foo/registration.php"), "<?php\n");
        write_file(root.join("app/code/Acme/Foo/etc/module.xml"), "<config/>\n");
        write_file(
            root.join("app/code/Acme/Foo/etc/db_schema.xml"),
            "<schema/>\n",
        );
        write_file(
            root.join("app/code/Acme/Foo/etc/db_schema_whitelist.json"),
            "{}\n",
        );
        write_file(
            root.join("app/code/Acme/Foo/Setup/Patch/Data/AddThing.php"),
            "<?php\n",
        );
        write_file(
            root.join("app/code/Acme/Foo/Model/Setup/Helper.php"),
            "<?php\n",
        );

        write_file(root.join("vendor/acme/bar/registration.php"), "<?php\n");
        write_file(root.join("vendor/acme/bar/etc/module.xml"), "<config/>\n");
        write_file(
            root.join("vendor/acme/nested/src/Module/registration.php"),
            "<?php\n",
        );
        write_file(
            root.join("vendor/acme/nested/src/Module/Setup/Patch/Schema/AddTable.php"),
            "<?php\n",
        );
        write_file(
            root.join("vendor/acme/nested/src/Module/tests/Fixture/registration.php"),
            "<?php\n",
        );

        let manifest = build_manifest(root).expect("manifest");
        let entries = manifest
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect::<BTreeMap<_, _>>();

        assert_eq!(manifest.schema_version, 2);
        assert_eq!(
            entries.get("app/code/Acme/Foo/registration.php"),
            Some(&ManifestEntryKind::ModuleRegistration)
        );
        assert_eq!(
            entries.get("app/code/Acme/Foo/etc/db_schema.xml"),
            Some(&ManifestEntryKind::DeclarativeSchema)
        );
        assert_eq!(
            entries.get("app/code/Acme/Foo/Setup/Patch/Data/AddThing.php"),
            Some(&ManifestEntryKind::SetupPhp)
        );
        assert_eq!(
            entries.get("vendor/acme/nested/src/Module/Setup/Patch/Schema/AddTable.php"),
            Some(&ManifestEntryKind::SetupPhp)
        );
        assert!(!entries.contains_key("app/code/Acme/Foo/Model/Setup/Helper.php"));
        assert!(
            !entries.contains_key("vendor/acme/nested/src/Module/tests/Fixture/registration.php")
        );
    }

    fn write_base_project(root: &Path) {
        write_file(root.join("bin/magento"), "#!/usr/bin/env php\n");
        write_file(root.join("app/etc/config.php"), "<?php return [];\n");
        write_file(root.join("app/etc/env.php"), "<?php return [];\n");
        write_file(root.join("composer.lock"), "{}\n");
        write_file(
            root.join("app/etc/registration_globlist.php"),
            "<?php\nreturn [\n    'app/code/*/*/registration.php',\n];\n",
        );
        write_composer_autoload(root, &["/acme/bar/src/registration.php"]);

        write_file(root.join("app/code/Acme/Foo/registration.php"), "<?php\n");
        write_file(
            root.join("app/code/Acme/Foo/etc/module.xml"),
            "<config><module name=\"Acme_Foo\"/></config>\n",
        );
        write_file(
            root.join("app/code/Acme/Foo/etc/db_schema.xml"),
            "<schema/>\n",
        );
        write_file(
            root.join("app/code/Acme/Foo/etc/db_schema_whitelist.json"),
            "{}\n",
        );
        write_file(
            root.join("app/code/Acme/Foo/Setup/Patch/Data/AddThing.php"),
            "<?php\n",
        );
        write_file(root.join("app/code/Acme/Foo/Model/Service.php"), "<?php\n");

        write_file(root.join("vendor/acme/bar/src/registration.php"), "<?php\n");
        write_file(
            root.join("vendor/acme/bar/src/etc/module.xml"),
            "<config><module name=\"Acme_Bar\"/></config>\n",
        );
        write_file(
            root.join("vendor/acme/bar/src/Setup/Patch/Schema/AddTable.php"),
            "<?php\n",
        );
    }

    fn write_composer_autoload(root: &Path, registrations: &[&str]) {
        let mut contents = String::from("<?php\n$vendorDir = dirname(__DIR__);\n$baseDir = dirname($vendorDir);\nreturn array(\n");
        for (index, registration) in registrations.iter().enumerate() {
            contents.push_str(&format!(
                "    'reg{index}' => $vendorDir . '{registration}',\n"
            ));
        }
        contents.push_str(");\n");
        write_file(root.join("vendor/composer/autoload_files.php"), &contents);
    }

    fn manifest_hash(root: &Path) -> String {
        build_manifest(root).expect("manifest").manifest_hash
    }

    fn assert_hash_changes(root: &Path, label: &str, mutate: impl FnOnce()) {
        let before = manifest_hash(root);
        mutate();
        let after = manifest_hash(root);
        assert_ne!(before, after, "{label} should change manifest hash");
    }

    fn assert_hash_unchanged(root: &Path, label: &str, mutate: impl FnOnce()) {
        let before = manifest_hash(root);
        mutate();
        let after = manifest_hash(root);
        assert_eq!(before, after, "{label} should not change manifest hash");
    }

    fn write_file(path: PathBuf, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, contents).expect("write file");
    }
}
