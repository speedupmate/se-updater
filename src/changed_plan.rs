use crate::decision::{diff_manifests, ManifestDiff};
use crate::manifest::{Manifest, ManifestEntry, ManifestEntryKind};
use crate::state::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const CHANGED_PLAN_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedPlan {
    pub schema_version: u32,
    pub status: ChangedPlanStatus,
    pub recommendation: ChangedPlanRecommendation,
    pub current_manifest_hash: String,
    pub state_manifest_hash: Option<String>,
    pub file_manifest_match: Option<bool>,
    pub diff: ManifestDiff,
    pub global_changes: Vec<ChangedInput>,
    pub modules: Vec<ChangedModule>,
    pub summary: ChangedPlanSummary,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChangedPlanSummary {
    pub modules: usize,
    pub global_changes: usize,
    pub candidate_metadata_only_modules: usize,
    pub native_fallback_modules: usize,
    pub classification_counts: BTreeMap<String, usize>,
    pub recommendation_counts: BTreeMap<String, usize>,
}

impl ChangedPlanSummary {
    fn from_changes(global_changes: &[ChangedInput], modules: &[ChangedModule]) -> Self {
        let mut summary = Self {
            modules: modules.len(),
            global_changes: global_changes.len(),
            ..Self::default()
        };

        for module in modules {
            *summary
                .classification_counts
                .entry(classification_key(module.classification).to_string())
                .or_insert(0) += 1;
            *summary
                .recommendation_counts
                .entry(module_recommendation_key(module.recommendation).to_string())
                .or_insert(0) += 1;
            match module.recommendation {
                ChangedModuleRecommendation::CandidateMetadataOnlyFastPath => {
                    summary.candidate_metadata_only_modules += 1;
                }
                ChangedModuleRecommendation::NativeFallback => {
                    summary.native_fallback_modules += 1;
                }
            }
        }

        summary
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedPlanStatus {
    NoBaseline,
    Clean,
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedPlanRecommendation {
    NoAction,
    NativeFallback,
    CandidateSelectiveFastPath,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedModule {
    pub module: String,
    pub root: String,
    pub classification: ChangedModuleClassification,
    pub recommendation: ChangedModuleRecommendation,
    pub changes: Vec<ChangedInput>,
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedModuleRecommendation {
    NativeFallback,
    CandidateMetadataOnlyFastPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedModuleClassification {
    MetadataOnlyNewModule,
    ModuleMoved,
    ModuleRemoved,
    SetupChanged,
    SetupVersionChanged,
    DeclarativeSchemaChanged,
    ModuleDeclarationChanged,
    RegistrationChanged,
    Mixed,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedInput {
    pub path: String,
    pub change: ChangedInputChange,
    pub kind: Option<ManifestEntryKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedInputChange {
    Added,
    Changed,
    Removed,
    MissingRequiredAdded,
    MissingRequiredRemoved,
}

#[derive(Debug, Clone)]
struct GroupedModuleChange {
    module: String,
    root: String,
    changes: Vec<ChangedInput>,
}

pub fn build_changed_plan(root: &Path, current: &Manifest, state: Option<&State>) -> ChangedPlan {
    let Some(state) = state else {
        return ChangedPlan {
            schema_version: CHANGED_PLAN_SCHEMA_VERSION,
            status: ChangedPlanStatus::NoBaseline,
            recommendation: ChangedPlanRecommendation::NativeFallback,
            current_manifest_hash: current.manifest_hash.clone(),
            state_manifest_hash: None,
            file_manifest_match: None,
            diff: ManifestDiff::default(),
            global_changes: Vec::new(),
            modules: Vec::new(),
            summary: ChangedPlanSummary::default(),
        };
    };

    let previous = &state.last_success_manifest;
    let diff = diff_manifests(previous, current);
    let file_manifest_match = previous.manifest_hash == current.manifest_hash;
    if file_manifest_match && diff.is_empty() {
        return ChangedPlan {
            schema_version: CHANGED_PLAN_SCHEMA_VERSION,
            status: ChangedPlanStatus::Clean,
            recommendation: ChangedPlanRecommendation::NoAction,
            current_manifest_hash: current.manifest_hash.clone(),
            state_manifest_hash: Some(previous.manifest_hash.clone()),
            file_manifest_match: Some(true),
            diff,
            global_changes: Vec::new(),
            modules: Vec::new(),
            summary: ChangedPlanSummary::default(),
        };
    }

    let previous_entries = entry_map(&previous.entries);
    let current_entries = entry_map(&current.entries);
    let mut modules = BTreeMap::<String, GroupedModuleChange>::new();
    let mut global_changes = Vec::new();

    collect_paths(
        &diff.added,
        ChangedInputChange::Added,
        root,
        &previous_entries,
        &current_entries,
        &mut modules,
        &mut global_changes,
    );
    collect_paths(
        &diff.changed,
        ChangedInputChange::Changed,
        root,
        &previous_entries,
        &current_entries,
        &mut modules,
        &mut global_changes,
    );
    collect_paths(
        &diff.removed,
        ChangedInputChange::Removed,
        root,
        &previous_entries,
        &current_entries,
        &mut modules,
        &mut global_changes,
    );

    global_changes.extend(diff.missing_required_added.iter().map(|path| ChangedInput {
        path: path.clone(),
        change: ChangedInputChange::MissingRequiredAdded,
        kind: None,
    }));
    global_changes.extend(
        diff.missing_required_removed
            .iter()
            .map(|path| ChangedInput {
                path: path.clone(),
                change: ChangedInputChange::MissingRequiredRemoved,
                kind: None,
            }),
    );

    let mut modules = modules
        .into_values()
        .map(|module| classify_module_change(root, module))
        .collect::<Vec<_>>();
    mark_moved_modules(&mut modules);
    // An empty module list must not count as "all modules are candidates": a changed manifest
    // hash with no attributable diff is unexplained and stays native.
    let recommendation = if !modules.is_empty()
        && modules.iter().all(|module| {
            module.recommendation == ChangedModuleRecommendation::CandidateMetadataOnlyFastPath
        })
        && global_changes.is_empty()
    {
        ChangedPlanRecommendation::CandidateSelectiveFastPath
    } else {
        ChangedPlanRecommendation::NativeFallback
    };
    let summary = ChangedPlanSummary::from_changes(&global_changes, &modules);

    ChangedPlan {
        schema_version: CHANGED_PLAN_SCHEMA_VERSION,
        status: ChangedPlanStatus::Changed,
        recommendation,
        current_manifest_hash: current.manifest_hash.clone(),
        state_manifest_hash: Some(previous.manifest_hash.clone()),
        file_manifest_match: Some(false),
        diff,
        global_changes,
        modules,
        summary,
    }
}

fn classification_key(classification: ChangedModuleClassification) -> &'static str {
    match classification {
        ChangedModuleClassification::MetadataOnlyNewModule => "metadata_only_new_module",
        ChangedModuleClassification::ModuleMoved => "module_moved",
        ChangedModuleClassification::ModuleRemoved => "module_removed",
        ChangedModuleClassification::SetupChanged => "setup_changed",
        ChangedModuleClassification::SetupVersionChanged => "setup_version_changed",
        ChangedModuleClassification::DeclarativeSchemaChanged => "declarative_schema_changed",
        ChangedModuleClassification::ModuleDeclarationChanged => "module_declaration_changed",
        ChangedModuleClassification::RegistrationChanged => "registration_changed",
        ChangedModuleClassification::Mixed => "mixed",
        ChangedModuleClassification::Unknown => "unknown",
    }
}

fn module_recommendation_key(recommendation: ChangedModuleRecommendation) -> &'static str {
    match recommendation {
        ChangedModuleRecommendation::NativeFallback => "native_fallback",
        ChangedModuleRecommendation::CandidateMetadataOnlyFastPath => {
            "candidate_metadata_only_fast_path"
        }
    }
}

fn collect_paths(
    paths: &[String],
    change: ChangedInputChange,
    root: &Path,
    previous_entries: &BTreeMap<String, &ManifestEntry>,
    current_entries: &BTreeMap<String, &ManifestEntry>,
    modules: &mut BTreeMap<String, GroupedModuleChange>,
    global_changes: &mut Vec<ChangedInput>,
) {
    for path in paths {
        let kind = current_entries
            .get(path)
            .or_else(|| previous_entries.get(path))
            .map(|entry| entry.kind);
        let input = ChangedInput {
            path: path.clone(),
            change,
            kind,
        };

        let Some(module_ref) = module_ref_for_path(root, path) else {
            global_changes.push(input);
            continue;
        };

        modules
            .entry(module_ref.root.clone())
            .or_insert_with(|| GroupedModuleChange {
                module: module_ref.module,
                root: module_ref.root,
                changes: Vec::new(),
            })
            .changes
            .push(input);
    }
}

fn classify_module_change(root: &Path, group: GroupedModuleChange) -> ChangedModule {
    let mut blockers = Vec::new();
    let changes = group.changes;
    let classification = classify_inputs(root, &group.root, &changes);
    let recommendation = match classification {
        ChangedModuleClassification::MetadataOnlyNewModule => {
            ChangedModuleRecommendation::CandidateMetadataOnlyFastPath
        }
        ChangedModuleClassification::SetupChanged => {
            blockers.push(
                "setup PHP changed or was added; arbitrary setup code requires native or a profile"
                    .to_string(),
            );
            ChangedModuleRecommendation::NativeFallback
        }
        ChangedModuleClassification::SetupVersionChanged => {
            blockers.push(
                "module declaration contains setup_version; selective executor does not write setup_module rows"
                    .to_string(),
            );
            ChangedModuleRecommendation::NativeFallback
        }
        ChangedModuleClassification::DeclarativeSchemaChanged => {
            blockers.push(
                "declarative schema changed; global schema diff execution is not implemented"
                    .to_string(),
            );
            ChangedModuleRecommendation::NativeFallback
        }
        ChangedModuleClassification::ModuleRemoved => {
            blockers.push("module removal requires native fallback".to_string());
            ChangedModuleRecommendation::NativeFallback
        }
        ChangedModuleClassification::ModuleMoved => {
            blockers.push(MODULE_MOVED_BLOCKER.to_string());
            ChangedModuleRecommendation::NativeFallback
        }
        ChangedModuleClassification::ModuleDeclarationChanged => {
            blockers.push("existing module declaration changed; metadata-only executor only supports new modules".to_string());
            ChangedModuleRecommendation::NativeFallback
        }
        ChangedModuleClassification::RegistrationChanged => {
            blockers.push("existing module registration changed; metadata-only executor only supports new modules".to_string());
            ChangedModuleRecommendation::NativeFallback
        }
        ChangedModuleClassification::Mixed | ChangedModuleClassification::Unknown => {
            blockers
                .push("mixed or unknown setup input changes require native fallback".to_string());
            ChangedModuleRecommendation::NativeFallback
        }
    };

    ChangedModule {
        module: group.module,
        root: group.root,
        classification,
        recommendation,
        changes,
        blockers,
    }
}

fn classify_inputs(
    root: &Path,
    module_root: &str,
    changes: &[ChangedInput],
) -> ChangedModuleClassification {
    if changes
        .iter()
        .any(|input| input.change == ChangedInputChange::Removed)
    {
        return ChangedModuleClassification::ModuleRemoved;
    }
    if changes
        .iter()
        .any(|input| input.kind == Some(ManifestEntryKind::SetupPhp))
    {
        return ChangedModuleClassification::SetupChanged;
    }
    if changes.iter().any(|input| {
        matches!(
            input.kind,
            Some(ManifestEntryKind::DeclarativeSchema)
                | Some(ManifestEntryKind::DeclarativeSchemaWhitelist)
        )
    }) {
        return ChangedModuleClassification::DeclarativeSchemaChanged;
    }

    let all_added = changes
        .iter()
        .all(|input| input.change == ChangedInputChange::Added);
    let kinds = changes
        .iter()
        .filter_map(|input| input.kind)
        .collect::<Vec<_>>();
    let metadata_only = kinds.iter().all(|kind| {
        matches!(
            kind,
            ManifestEntryKind::ModuleRegistration | ManifestEntryKind::ModuleDeclaration
        )
    });
    if all_added && metadata_only && kinds.contains(&ManifestEntryKind::ModuleRegistration) {
        if !kinds.contains(&ManifestEntryKind::ModuleDeclaration) {
            return ChangedModuleClassification::Unknown;
        }
        if module_declaration_has_setup_version(root, module_root) {
            return ChangedModuleClassification::SetupVersionChanged;
        }
        return ChangedModuleClassification::MetadataOnlyNewModule;
    }

    if changes
        .iter()
        .any(|input| input.kind == Some(ManifestEntryKind::ModuleDeclaration))
    {
        return ChangedModuleClassification::ModuleDeclarationChanged;
    }
    if changes
        .iter()
        .any(|input| input.kind == Some(ManifestEntryKind::ModuleRegistration))
    {
        return ChangedModuleClassification::RegistrationChanged;
    }

    ChangedModuleClassification::Unknown
}

const MODULE_MOVED_BLOCKER: &str =
    "module root moved; the same module name was removed from one root and added at another";

/// A module that moved between roots shows up as one removed root and one added root with the
/// same module name. Label both halves so reports say what happened; both stay native.
fn mark_moved_modules(modules: &mut [ChangedModule]) {
    let removed = modules
        .iter()
        .filter(|module| module.classification == ChangedModuleClassification::ModuleRemoved)
        .map(|module| module.module.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let added = modules
        .iter()
        .filter(|module| {
            module.classification != ChangedModuleClassification::ModuleRemoved
                && module
                    .changes
                    .iter()
                    .all(|input| input.change == ChangedInputChange::Added)
        })
        .map(|module| module.module.clone())
        .collect::<std::collections::BTreeSet<_>>();

    for module in modules.iter_mut() {
        let is_removed_half = module.classification == ChangedModuleClassification::ModuleRemoved
            && added.contains(&module.module);
        let is_added_half = module.classification != ChangedModuleClassification::ModuleRemoved
            && removed.contains(&module.module)
            && module
                .changes
                .iter()
                .all(|input| input.change == ChangedInputChange::Added);
        if is_removed_half || is_added_half {
            module.classification = ChangedModuleClassification::ModuleMoved;
            module.recommendation = ChangedModuleRecommendation::NativeFallback;
            module.blockers = vec![MODULE_MOVED_BLOCKER.to_string()];
        }
    }
}

/// Fails closed: an unreadable declaration is treated as declaring setup_version so the module
/// is never classified as metadata-only.
fn module_declaration_has_setup_version(root: &Path, module_root: &str) -> bool {
    std::fs::read_to_string(root.join(module_root).join("etc/module.xml"))
        .map(|contents| contents.contains("setup_version"))
        .unwrap_or(true)
}

#[derive(Debug, Clone)]
struct ModuleRef {
    module: String,
    root: String,
}

fn module_ref_for_path(root: &Path, path: &str) -> Option<ModuleRef> {
    let root_path = module_root_for_path(path)?;
    let module =
        module_name_for_root(root, &root_path).unwrap_or_else(|| fallback_module_name(&root_path));
    Some(ModuleRef {
        module,
        root: root_path,
    })
}

fn module_root_for_path(path: &str) -> Option<String> {
    for suffix in [
        "/registration.php",
        "/etc/module.xml",
        "/etc/db_schema.xml",
        "/etc/db_schema_whitelist.json",
    ] {
        if let Some(root) = path.strip_suffix(suffix) {
            return Some(root.to_string());
        }
    }

    path.find("/Setup/").map(|index| path[..index].to_string())
}

fn module_name_for_root(root: &Path, module_root: &str) -> Option<String> {
    let module_xml = root.join(module_root).join("etc/module.xml");
    let xml = std::fs::read_to_string(module_xml).ok()?;
    let marker = "<module name=\"";
    let start = xml.find(marker)? + marker.len();
    let end = xml[start..].find('"')? + start;
    Some(xml[start..end].to_string())
}

/// Name used when etc/module.xml cannot be read, usually because the module was removed.
fn fallback_module_name(module_root: &str) -> String {
    let parts = module_root.split('/').collect::<Vec<_>>();
    if parts.len() >= 4 && parts[0] == "app" && parts[1] == "code" {
        return format!("{}_{}", parts[2], parts[3]);
    }
    let last = parts.last().copied().unwrap_or("unknown");
    if looks_like_module_name(last) {
        return last.to_string();
    }
    if parts.len() >= 3 && parts[0] == "vendor" {
        return format!("{}/{}", parts[1], parts[2]);
    }
    last.replace('-', "_")
}

fn looks_like_module_name(value: &str) -> bool {
    let Some((vendor, module)) = value.split_once('_') else {
        return false;
    };
    let valid = |part: &str| {
        part.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && part.chars().all(|c| c.is_ascii_alphanumeric())
    };
    valid(vendor) && valid(module)
}

fn entry_map(entries: &[ManifestEntry]) -> BTreeMap<String, &ManifestEntry> {
    entries
        .iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ManifestStats, MANIFEST_SCHEMA_VERSION};

    #[test]
    fn classifies_metadata_only_new_module_as_selective_candidate() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_module_xml(temp.path(), "app/code/Acme/Foo", "Acme_Foo", false);
        let previous = manifest("old", vec![]);
        let current = manifest(
            "new",
            vec![
                entry(
                    "app/code/Acme/Foo/registration.php",
                    ManifestEntryKind::ModuleRegistration,
                ),
                entry(
                    "app/code/Acme/Foo/etc/module.xml",
                    ManifestEntryKind::ModuleDeclaration,
                ),
            ],
        );
        let state = State::new(previous, None);

        let plan = build_changed_plan(temp.path(), &current, Some(&state));

        assert_eq!(plan.status, ChangedPlanStatus::Changed);
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::CandidateSelectiveFastPath
        );
        assert_eq!(plan.modules.len(), 1);
        assert_eq!(plan.modules[0].module, "Acme_Foo");
        assert_eq!(
            plan.modules[0].classification,
            ChangedModuleClassification::MetadataOnlyNewModule
        );
    }

    #[test]
    fn setup_php_change_forces_native_recommendation() {
        let previous = manifest("old", vec![]);
        let current = manifest(
            "new",
            vec![entry(
                "app/code/Acme/Foo/Setup/Patch/Data/AddThing.php",
                ManifestEntryKind::SetupPhp,
            )],
        );
        let state = State::new(previous, None);

        let plan = build_changed_plan(Path::new("/tmp/magento"), &current, Some(&state));

        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
        assert_eq!(
            plan.modules[0].classification,
            ChangedModuleClassification::SetupChanged
        );
        assert!(!plan.modules[0].blockers.is_empty());
    }

    #[test]
    fn setup_version_on_new_module_forces_native_recommendation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        std::fs::create_dir_all(root.join("app/code/Acme/Foo/etc")).expect("module dir");
        std::fs::write(
            root.join("app/code/Acme/Foo/etc/module.xml"),
            r#"<config><module name=\"Acme_Foo\" setup_version=\"1.0.0\"/></config>"#,
        )
        .expect("module xml");

        let previous = manifest("old", vec![]);
        let current = manifest(
            "new",
            vec![
                entry(
                    "app/code/Acme/Foo/registration.php",
                    ManifestEntryKind::ModuleRegistration,
                ),
                entry(
                    "app/code/Acme/Foo/etc/module.xml",
                    ManifestEntryKind::ModuleDeclaration,
                ),
            ],
        );
        let state = State::new(previous, None);

        let plan = build_changed_plan(root, &current, Some(&state));

        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
        assert_eq!(
            plan.modules[0].classification,
            ChangedModuleClassification::SetupVersionChanged
        );
    }

    #[test]
    fn clean_manifest_reports_no_action() {
        let current = manifest(
            "same",
            vec![entry(
                "app/code/Acme/Foo/registration.php",
                ManifestEntryKind::ModuleRegistration,
            )],
        );
        let state = State::new(current.clone(), None);

        let plan = build_changed_plan(Path::new("/tmp/magento"), &current, Some(&state));

        assert_eq!(plan.status, ChangedPlanStatus::Clean);
        assert_eq!(plan.recommendation, ChangedPlanRecommendation::NoAction);
        assert!(plan.modules.is_empty());
    }

    #[test]
    fn unexplained_hash_change_with_empty_diff_stays_native() {
        let entries = vec![entry(
            "app/code/Acme/Foo/registration.php",
            ManifestEntryKind::ModuleRegistration,
        )];
        let previous = manifest("old", entries.clone());
        let current = manifest("new", entries);
        let state = State::new(previous, None);

        let plan = build_changed_plan(Path::new("/nonexistent"), &current, Some(&state));

        assert_eq!(plan.status, ChangedPlanStatus::Changed);
        assert!(plan.modules.is_empty());
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
    }

    #[test]
    fn unreadable_module_declaration_fails_closed() {
        let previous = manifest("old", vec![]);
        let current = manifest("new", new_module_entries("app/code/Acme/Foo"));
        let state = State::new(previous, None);

        let plan = build_changed_plan(Path::new("/nonexistent"), &current, Some(&state));

        assert_eq!(
            plan.modules[0].classification,
            ChangedModuleClassification::SetupVersionChanged
        );
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
    }

    #[test]
    fn module_moving_between_roots_is_classified_as_moved() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_module_xml(temp.path(), "vendor/spmt/foo/src", "Spmt_Foo", false);
        let previous = manifest("old", new_module_entries("app/code/Spmt/Foo"));
        let current = manifest("new", new_module_entries("vendor/spmt/foo/src"));
        let state = State::new(previous, None);

        let plan = build_changed_plan(temp.path(), &current, Some(&state));

        assert_eq!(plan.modules.len(), 2);
        for module in &plan.modules {
            assert_eq!(module.module, "Spmt_Foo");
            assert_eq!(
                module.classification,
                ChangedModuleClassification::ModuleMoved
            );
            assert_eq!(
                module.recommendation,
                ChangedModuleRecommendation::NativeFallback
            );
        }
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
        assert_eq!(
            plan.summary.classification_counts.get("module_moved"),
            Some(&2)
        );
    }

    #[test]
    fn removed_vendor_module_is_labelled_by_package_path() {
        let previous = manifest("old", new_module_entries("vendor/acme/some-package/src"));
        let current = manifest("new", vec![]);
        let state = State::new(previous, None);

        let plan = build_changed_plan(Path::new("/nonexistent"), &current, Some(&state));

        assert_eq!(plan.modules[0].module, "acme/some-package");
        assert_eq!(
            plan.modules[0].classification,
            ChangedModuleClassification::ModuleRemoved
        );
    }

    #[test]
    fn removed_module_root_named_like_a_module_keeps_that_name() {
        assert_eq!(
            fallback_module_name("vendor/mollie/hyva/src/Mollie_HyvaCompatibility"),
            "Mollie_HyvaCompatibility"
        );
        assert_eq!(fallback_module_name("app/code/Acme/Foo"), "Acme_Foo");
        assert_eq!(fallback_module_name("vendor/acme/pkg/src"), "acme/pkg");
    }

    #[test]
    fn global_change_blocks_metadata_only_candidate() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_module_xml(temp.path(), "app/code/Acme/Foo", "Acme_Foo", false);
        let previous = manifest(
            "old",
            vec![entry("composer.lock", ManifestEntryKind::ComposerLock)],
        );
        let mut entries = new_module_entries("app/code/Acme/Foo");
        let mut lock = entry("composer.lock", ManifestEntryKind::ComposerLock);
        lock.blake3 = "changed".to_string();
        entries.push(lock);
        let current = manifest("new", entries);
        let state = State::new(previous, None);

        let plan = build_changed_plan(temp.path(), &current, Some(&state));

        assert_eq!(
            plan.modules[0].classification,
            ChangedModuleClassification::MetadataOnlyNewModule
        );
        assert_eq!(plan.global_changes.len(), 1);
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
    }

    #[test]
    fn existing_module_changes_are_classified_by_input_kind() {
        let base = vec![
            entry(
                "app/code/Acme/Foo/registration.php",
                ManifestEntryKind::ModuleRegistration,
            ),
            entry(
                "app/code/Acme/Foo/etc/module.xml",
                ManifestEntryKind::ModuleDeclaration,
            ),
            entry(
                "app/code/Acme/Foo/etc/db_schema.xml",
                ManifestEntryKind::DeclarativeSchema,
            ),
        ];
        let cases = [
            (
                "app/code/Acme/Foo/etc/db_schema.xml",
                ChangedModuleClassification::DeclarativeSchemaChanged,
            ),
            (
                "app/code/Acme/Foo/etc/module.xml",
                ChangedModuleClassification::ModuleDeclarationChanged,
            ),
            (
                "app/code/Acme/Foo/registration.php",
                ChangedModuleClassification::RegistrationChanged,
            ),
        ];

        for (changed_path, expected) in cases {
            let current_entries = base
                .iter()
                .cloned()
                .map(|mut entry| {
                    if entry.path == changed_path {
                        entry.blake3 = "changed".to_string();
                    }
                    entry
                })
                .collect();
            let state = State::new(manifest("old", base.clone()), None);

            let plan = build_changed_plan(
                Path::new("/nonexistent"),
                &manifest("new", current_entries),
                Some(&state),
            );

            assert_eq!(plan.modules.len(), 1, "{changed_path}");
            assert_eq!(plan.modules[0].classification, expected, "{changed_path}");
            assert_eq!(
                plan.modules[0].recommendation,
                ChangedModuleRecommendation::NativeFallback
            );
            assert!(!plan.modules[0].blockers.is_empty());
        }
    }

    #[test]
    fn registration_without_declaration_is_unknown() {
        let previous = manifest("old", vec![]);
        let current = manifest(
            "new",
            vec![entry(
                "app/design/frontend/Acme/theme/registration.php",
                ManifestEntryKind::ModuleRegistration,
            )],
        );
        let state = State::new(previous, None);

        let plan = build_changed_plan(Path::new("/nonexistent"), &current, Some(&state));

        assert_eq!(
            plan.modules[0].classification,
            ChangedModuleClassification::Unknown
        );
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
    }

    #[test]
    fn summary_counts_candidates_blockers_and_globals() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_module_xml(temp.path(), "app/code/Acme/Foo", "Acme_Foo", false);
        let previous = manifest("old", vec![]);
        let mut entries = new_module_entries("app/code/Acme/Foo");
        entries.push(entry(
            "app/code/Acme/Bar/Setup/Patch/Data/AddThing.php",
            ManifestEntryKind::SetupPhp,
        ));
        let current = manifest("new", entries);
        let state = State::new(previous, None);

        let plan = build_changed_plan(temp.path(), &current, Some(&state));

        assert_eq!(plan.schema_version, 2);
        assert_eq!(plan.summary.modules, 2);
        assert_eq!(plan.summary.global_changes, 0);
        assert_eq!(plan.summary.candidate_metadata_only_modules, 1);
        assert_eq!(plan.summary.native_fallback_modules, 1);
        assert_eq!(
            plan.summary
                .classification_counts
                .get("metadata_only_new_module"),
            Some(&1)
        );
        assert_eq!(
            plan.summary.classification_counts.get("setup_changed"),
            Some(&1)
        );
        assert_eq!(
            plan.summary.recommendation_counts.get("native_fallback"),
            Some(&1)
        );
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
    }

    fn new_module_entries(module_root: &str) -> Vec<ManifestEntry> {
        vec![
            entry(
                &format!("{module_root}/registration.php"),
                ManifestEntryKind::ModuleRegistration,
            ),
            entry(
                &format!("{module_root}/etc/module.xml"),
                ManifestEntryKind::ModuleDeclaration,
            ),
        ]
    }

    fn write_module_xml(root: &Path, module_root: &str, name: &str, setup_version: bool) {
        let dir = root.join(module_root).join("etc");
        std::fs::create_dir_all(&dir).expect("module dir");
        let version = if setup_version {
            " setup_version=\"1.0.0\""
        } else {
            ""
        };
        std::fs::write(
            dir.join("module.xml"),
            format!("<config><module name=\"{name}\"{version}/></config>"),
        )
        .expect("module xml");
    }

    fn manifest(hash: &str, entries: Vec<ManifestEntry>) -> Manifest {
        Manifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            generated_at_unix: 0,
            root: "/tmp/magento".to_string(),
            manifest_hash: hash.to_string(),
            entries,
            missing_required: Vec::new(),
            stats: ManifestStats {
                entries: 0,
                missing_required: 0,
                bytes_hashed: 0,
            },
        }
    }

    fn entry(path: &str, kind: ManifestEntryKind) -> ManifestEntry {
        ManifestEntry {
            path: path.to_string(),
            kind,
            size: 1,
            blake3: format!("hash-{path}"),
        }
    }
}
