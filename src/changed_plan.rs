use crate::composer_lock::{diff_snapshots, read_lock_snapshot, LockedPackage, PackageChange};
use crate::decision::{diff_manifests, ManifestDiff};
use crate::manifest::{Manifest, ManifestEntry, ManifestEntryKind};
use crate::state::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Version 3 adds the composer.lock explanation and the no_setup_change recommendation.
pub const CHANGED_PLAN_SCHEMA_VERSION: u32 = 4;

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
    /// Present when composer.lock changed: which packages changed and whether that can be
    /// explained without native setup. An explained lock change is not listed in global_changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer_lock: Option<ComposerLockExplanation>,
    /// Present when config.php or env.php changed: which top-level keys changed and whether
    /// that can be explained. Explained config files are not listed in global_changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_files: Option<crate::config_files::ConfigFilesExplanation>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComposerLockExplanation {
    pub explained: bool,
    pub packages: Vec<ExplainedPackageChange>,
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainedPackageChange {
    pub package: String,
    pub change: String,
    pub package_type: String,
    pub verdict: PackageVerdict,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageVerdict {
    /// No code that setup:upgrade could run (metapackage, or a new library nothing references).
    Neutral,
    /// New module package whose modules are all metadata-only: handled by the selective path.
    SelectiveModule,
    /// Updated module package with no setup-relevant change (stage 2).
    NoSetupChange,
    /// Needs native setup:upgrade.
    Blocked,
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
    /// Only explained composer.lock changes: native setup would do nothing beyond a no-op run.
    NoSetupChange,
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
            composer_lock: None,
            config_files: None,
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
            composer_lock: None,
            config_files: None,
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

    let lock_changed = global_changes
        .iter()
        .any(|input| input.kind == Some(ManifestEntryKind::ComposerLock));
    let composer_lock = lock_changed.then(|| explain_lock_change(root, current, state, &modules));
    let lock_explained = composer_lock.as_ref().is_some_and(|lock| lock.explained);
    if lock_explained {
        global_changes.retain(|input| input.kind != Some(ManifestEntryKind::ComposerLock));
    }

    let is_config_file = |input: &ChangedInput| {
        matches!(
            input.kind,
            Some(ManifestEntryKind::AppConfig | ManifestEntryKind::EnvConfig)
        )
    };
    let config_changed = global_changes.iter().any(is_config_file);
    let config_files = config_changed.then(|| explain_config_files(root, current, state, &modules));
    let config_explained = config_files.as_ref().is_some_and(|config| config.explained);
    if config_explained {
        global_changes.retain(|input| !is_config_file(input));
    }

    // An empty module list must not count as "all modules are candidates": a changed manifest
    // hash with no attributable diff is unexplained and stays native. The one exception is a
    // composer.lock change that was explained package by package.
    let recommendation = if !global_changes.is_empty() {
        ChangedPlanRecommendation::NativeFallback
    } else if modules.is_empty() && (lock_explained || config_explained) {
        ChangedPlanRecommendation::NoSetupChange
    } else if !modules.is_empty()
        && modules.iter().all(|module| {
            module.recommendation == ChangedModuleRecommendation::CandidateMetadataOnlyFastPath
        })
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
        composer_lock,
        config_files,
    }
}

/// Explains a config.php/env.php change key by key (see config_files::explain_config_change).
fn explain_config_files(
    root: &Path,
    current_manifest: &Manifest,
    state: &State,
    modules: &[ChangedModule],
) -> crate::config_files::ConfigFilesExplanation {
    let metadata_only_new_modules = modules
        .iter()
        .filter(|module| {
            module.classification == ChangedModuleClassification::MetadataOnlyNewModule
        })
        .map(|module| module.module.clone())
        .collect();
    let current =
        crate::config_files::read_config_files_snapshot(root).map_err(|error| error.to_string());
    let import_sections = current.as_ref().map_err(Clone::clone).and_then(|snapshot| {
        let roots = crate::recurring_profiles::module_roots_by_name(root, current_manifest);
        let enabled_roots = snapshot
            .config_php
            .modules
            .iter()
            .filter(|module| module.enabled == 1)
            .filter_map(|module| roots.get(&module.name).cloned())
            .collect::<Vec<_>>();
        crate::config_files::importer_sections(&enabled_roots)
    });
    crate::config_files::explain_config_change(
        state.last_success_config_files.as_ref(),
        current.as_ref().map_err(Clone::clone),
        &metadata_only_new_modules,
        import_sections,
        |sections| {
            crate::config_files::check_config_import(root, sections)
                .map_err(|error| error.to_string())
        },
    )
}

/// Explains a composer.lock change package by package. Anything not clearly unable to affect
/// setup:upgrade is a blocker, and any blocker keeps composer.lock a global change.
fn explain_lock_change(
    root: &Path,
    current_manifest: &Manifest,
    state: &State,
    modules: &[ChangedModule],
) -> ComposerLockExplanation {
    let mut explanation = ComposerLockExplanation::default();
    let Some(previous) = state.last_success_composer_lock.as_ref() else {
        explanation.blockers.push(
            "no composer.lock package baseline in state; the next successful run records it"
                .to_string(),
        );
        return explanation;
    };
    let current = match read_lock_snapshot(root) {
        Ok(Some(current)) => current,
        Ok(None) => {
            explanation
                .blockers
                .push("composer.lock is missing".to_string());
            return explanation;
        }
        Err(error) => {
            explanation
                .blockers
                .push(format!("composer.lock could not be read: {error}"));
            return explanation;
        }
    };
    if !current.unknown_top_level_keys.is_empty() {
        explanation.blockers.push(format!(
            "composer.lock has unknown top-level fields: {}",
            current.unknown_top_level_keys.join(", ")
        ));
    }

    let mut current_config_inputs: Option<Option<BTreeMap<String, String>>> = None;
    for change in diff_snapshots(previous, &current) {
        let (kind, package_type) = match &change {
            PackageChange::Added { package } => ("added", package.package_type.clone()),
            PackageChange::Removed { package } => ("removed", package.package_type.clone()),
            PackageChange::Updated { after, .. } => ("updated", after.package_type.clone()),
        };
        let (verdict, reason) = match &change {
            PackageChange::Added { package } => explain_added(package, modules),
            PackageChange::Removed { .. } => (
                PackageVerdict::Blocked,
                "package removal requires native setup".to_string(),
            ),
            PackageChange::Updated { before, after } => {
                if before.package_type == "metapackage" && after.package_type == "metapackage" {
                    (
                        PackageVerdict::Neutral,
                        "metapackage has no code".to_string(),
                    )
                } else if before.package_type == "magento2-module"
                    && after.package_type == "magento2-module"
                {
                    let inputs = current_config_inputs.get_or_insert_with(|| {
                        crate::recurring_runtime::recurring_config_inputs(root, current_manifest)
                            .ok()
                    });
                    explain_updated_module(
                        root,
                        current_manifest,
                        state,
                        inputs.as_ref(),
                        modules,
                        before,
                        after,
                    )
                } else {
                    (
                        PackageVerdict::Blocked,
                        format!(
                            "updated {} package may change setup behaviour",
                            after.package_type
                        ),
                    )
                }
            }
        };
        if verdict == PackageVerdict::Blocked {
            explanation
                .blockers
                .push(format!("{} ({kind}): {reason}", change.name()));
        }
        explanation.packages.push(ExplainedPackageChange {
            package: change.name().to_string(),
            change: kind.to_string(),
            package_type,
            verdict,
            reason,
        });
    }

    explanation.explained = explanation.blockers.is_empty();
    explanation
}

/// Composer installs packages under `vendor/<vendor>/<name>/` (default vendor-dir). A module
/// registered anywhere else is not attributed to the package, which keeps the change blocked.
fn package_prefix(name: &str) -> String {
    format!("vendor/{name}/")
}

fn module_belongs_to(module: &ChangedModule, prefix: &str) -> bool {
    format!("{}/", module.root).starts_with(prefix)
}

fn explain_added(package: &LockedPackage, modules: &[ChangedModule]) -> (PackageVerdict, String) {
    match package.package_type.as_str() {
        "metapackage" => (
            PackageVerdict::Neutral,
            "metapackage has no code".to_string(),
        ),
        "magento2-module" => {
            let prefix = package_prefix(&package.name);
            let package_modules = modules
                .iter()
                .filter(|module| module_belongs_to(module, &prefix))
                .collect::<Vec<_>>();
            if package_modules.is_empty() {
                return (
                    PackageVerdict::Blocked,
                    "no registered module found under the package".to_string(),
                );
            }
            match package_modules.iter().find(|module| {
                module.recommendation != ChangedModuleRecommendation::CandidateMetadataOnlyFastPath
            }) {
                Some(module) => (
                    PackageVerdict::Blocked,
                    format!(
                        "module {} is {}",
                        module.module,
                        classification_key(module.classification)
                    ),
                ),
                None => (
                    PackageVerdict::SelectiveModule,
                    format!(
                        "new metadata-only module(s): {}",
                        package_modules
                            .iter()
                            .map(|module| module.module.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ),
            }
        }
        "library" if package.autoload_files.is_empty() => (
            PackageVerdict::Neutral,
            "new library without autoload files; existing code cannot reference it".to_string(),
        ),
        "library" => (
            PackageVerdict::Blocked,
            "new library runs autoload files on every bootstrap".to_string(),
        ),
        other => (
            PackageVerdict::Blocked,
            format!("added {other} package may change setup behaviour"),
        ),
    }
}

/// Stage 2: an updated module package needs no native setup when nothing setup:upgrade reads
/// from it changed: no setup inputs, no recurring config inputs, no recurring handlers whose
/// behaviour could depend on its changed code, and the same bootstrap autoload files.
fn explain_updated_module(
    root: &Path,
    current_manifest: &Manifest,
    state: &State,
    current_config_inputs: Option<&BTreeMap<String, String>>,
    modules: &[ChangedModule],
    before: &LockedPackage,
    after: &LockedPackage,
) -> (PackageVerdict, String) {
    if before.autoload_files != after.autoload_files {
        return (
            PackageVerdict::Blocked,
            "autoload files changed".to_string(),
        );
    }
    let prefix = package_prefix(&after.name);
    if let Some(module) = modules
        .iter()
        .find(|module| module_belongs_to(module, &prefix))
    {
        return (
            PackageVerdict::Blocked,
            format!("setup inputs changed in module {}", module.module),
        );
    }

    let module_roots = current_manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == ManifestEntryKind::ModuleRegistration)
        .filter(|entry| entry.path.starts_with(&prefix))
        .filter_map(|entry| Path::new(&entry.path).parent().map(Path::to_path_buf))
        .collect::<Vec<_>>();
    if module_roots.is_empty() {
        return (
            PackageVerdict::Blocked,
            "no registered module found under the package".to_string(),
        );
    }
    for module_root in &module_roots {
        for handler in ["Setup/Recurring.php", "Setup/RecurringData.php"] {
            if root.join(module_root).join(handler).is_file() {
                return (
                    PackageVerdict::Blocked,
                    format!(
                        "{} is a recurring setup handler whose behaviour may depend on the changed code",
                        module_root.join(handler).display()
                    ),
                );
            }
        }
    }

    let Some(previous_inputs) = state.last_success_config_inputs.as_ref() else {
        return (
            PackageVerdict::Blocked,
            "no recurring config input baseline in state".to_string(),
        );
    };
    let Some(current_inputs) = current_config_inputs else {
        return (
            PackageVerdict::Blocked,
            "recurring config inputs could not be read".to_string(),
        );
    };
    let under_prefix = |inputs: &BTreeMap<String, String>| {
        inputs
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix))
            .map(|(path, hash)| (path.clone(), hash.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let (previous_package, current_package) =
        (under_prefix(previous_inputs), under_prefix(current_inputs));
    if let Some(changed) = current_package
        .keys()
        .chain(previous_package.keys())
        .find(|path| previous_package.get(*path) != current_package.get(*path))
    {
        return (
            PackageVerdict::Blocked,
            format!("recurring config input changed: {changed}"),
        );
    }

    (
        PackageVerdict::NoSetupChange,
        format!(
            "{} -> {}: no setup inputs, recurring config or recurring handlers involved",
            before.version, after.version
        ),
    )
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

        assert_eq!(plan.schema_version, CHANGED_PLAN_SCHEMA_VERSION);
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

    // ---- composer.lock explanation (phase 009) ----

    fn lock_json(packages: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "_readme": ["x"],
            "content-hash": "base",
            "packages": packages,
            "packages-dev": [],
            "aliases": [],
            "minimum-stability": "dev",
            "stability-flags": {},
            "prefer-stable": true,
            "prefer-lowest": false,
            "platform": {},
            "platform-dev": {},
            "plugin-api-version": "2.6.0"
        })
    }

    fn module_package(name: &str, reference: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name, "version": "dev-main", "type": "magento2-module",
            "dist": {"type": "path", "reference": reference},
            "autoload": {"files": ["src/registration.php"]}
        })
    }

    struct LockCase {
        temp: tempfile::TempDir,
        previous_entries: Vec<ManifestEntry>,
        current_entries: Vec<ManifestEntry>,
        baseline_lock: Option<serde_json::Value>,
        baseline_config_inputs: Option<BTreeMap<String, String>>,
    }

    impl LockCase {
        /// Baseline: `packages` installed; one existing module package `acme/existing` with a
        /// registered module at vendor/acme/existing/src.
        fn new(packages: serde_json::Value) -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            write_module_xml(
                temp.path(),
                "vendor/acme/existing/src",
                "Acme_Existing",
                false,
            );
            std::fs::write(
                temp.path()
                    .join("vendor/acme/existing/src/registration.php"),
                "<?php\n",
            )
            .expect("registration");
            let mut entries = new_module_entries("vendor/acme/existing/src");
            entries.push(lock_entry("base"));
            let mut case = Self {
                temp,
                previous_entries: entries.clone(),
                current_entries: entries,
                baseline_lock: Some(lock_json(packages)),
                baseline_config_inputs: None,
            };
            case.baseline_config_inputs = Some(case.config_inputs());
            case
        }

        fn root(&self) -> &Path {
            self.temp.path()
        }

        fn write_current_lock(&mut self, lock: serde_json::Value) {
            std::fs::write(self.root().join("composer.lock"), lock.to_string()).expect("lock");
            for entry in &mut self.current_entries {
                if entry.kind == ManifestEntryKind::ComposerLock {
                    entry.blake3 = blake3::hash(lock.to_string().as_bytes())
                        .to_hex()
                        .to_string();
                }
            }
        }

        fn config_inputs(&self) -> BTreeMap<String, String> {
            crate::recurring_runtime::recurring_config_inputs(
                self.root(),
                &manifest("any", self.current_entries.clone()),
            )
            .expect("config inputs")
        }

        fn plan(&self) -> ChangedPlan {
            let mut state = State::new(manifest("old", self.previous_entries.clone()), None);
            state.last_success_composer_lock = self
                .baseline_lock
                .as_ref()
                .map(crate::composer_lock::snapshot_from_value);
            state.last_success_config_inputs = self.baseline_config_inputs.clone();
            build_changed_plan(
                self.root(),
                &manifest("new", self.current_entries.clone()),
                Some(&state),
            )
        }
    }

    fn lock_entry(hash: &str) -> ManifestEntry {
        ManifestEntry {
            path: "composer.lock".to_string(),
            kind: ManifestEntryKind::ComposerLock,
            size: 1,
            blake3: hash.to_string(),
        }
    }

    fn existing() -> serde_json::Value {
        module_package("acme/existing", "r1")
    }

    fn assert_blocked(plan: &ChangedPlan, needle: &str) {
        let lock = plan.composer_lock.as_ref().expect("lock explanation");
        assert!(!lock.explained, "{:?}", lock);
        assert!(
            lock.blockers.iter().any(|blocker| blocker.contains(needle)),
            "expected a blocker containing {needle:?}, got {:?}",
            lock.blockers
        );
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NativeFallback
        );
        assert!(plan
            .global_changes
            .iter()
            .any(|input| input.kind == Some(ManifestEntryKind::ComposerLock)));
    }

    #[test]
    fn lock_metadata_only_change_needs_no_setup() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        let mut lock = lock_json(serde_json::json!([existing()]));
        lock["content-hash"] = serde_json::json!("other");
        lock["stability-flags"] = serde_json::json!({"acme/existing": 20});
        case.write_current_lock(lock);

        let plan = case.plan();

        assert_eq!(plan.schema_version, CHANGED_PLAN_SCHEMA_VERSION);
        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NoSetupChange
        );
        assert!(plan.global_changes.is_empty());
        assert!(plan.composer_lock.expect("lock").explained);
    }

    #[test]
    fn added_metapackage_and_plain_library_are_neutral() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        case.write_current_lock(lock_json(serde_json::json!([
            existing(),
            {"name": "acme/meta", "version": "1.0.0", "type": "metapackage"},
            {"name": "acme/sdk", "version": "1.0.0", "autoload": {"psr-4": {"Sdk\\": "src/"}}}
        ])));

        let plan = case.plan();

        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NoSetupChange
        );
        let verdicts = plan
            .composer_lock
            .expect("lock")
            .packages
            .iter()
            .map(|p| p.verdict)
            .collect::<Vec<_>>();
        assert_eq!(verdicts, [PackageVerdict::Neutral, PackageVerdict::Neutral]);
    }

    #[test]
    fn added_metadata_only_module_package_goes_selective() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        write_module_xml(
            case.root(),
            "vendor/acme/new-module/src",
            "Acme_NewModule",
            false,
        );
        case.current_entries
            .extend(new_module_entries("vendor/acme/new-module/src"));
        case.write_current_lock(lock_json(serde_json::json!([
            existing(),
            module_package("acme/new-module", "n1")
        ])));

        let plan = case.plan();

        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::CandidateSelectiveFastPath
        );
        let lock = plan.composer_lock.expect("lock");
        assert!(lock.explained);
        assert_eq!(lock.packages[0].verdict, PackageVerdict::SelectiveModule);
        assert!(plan.global_changes.is_empty());
    }

    #[test]
    fn added_module_package_with_setup_code_stays_native() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        write_module_xml(
            case.root(),
            "vendor/acme/new-module/src",
            "Acme_NewModule",
            false,
        );
        case.current_entries
            .extend(new_module_entries("vendor/acme/new-module/src"));
        case.current_entries.push(entry(
            "vendor/acme/new-module/src/Setup/Patch/Data/Init.php",
            ManifestEntryKind::SetupPhp,
        ));
        case.write_current_lock(lock_json(serde_json::json!([
            existing(),
            module_package("acme/new-module", "n1")
        ])));

        assert_blocked(&case.plan(), "setup_changed");
    }

    #[test]
    fn other_added_package_kinds_and_removals_stay_native() {
        let cases = [
            (
                serde_json::json!([existing(), {"name": "acme/plugin", "version": "1.0.0", "type": "composer-plugin"}]),
                "added composer-plugin package",
            ),
            (
                serde_json::json!([existing(), {"name": "acme/helpers", "version": "1.0.0", "autoload": {"files": ["functions.php"]}}]),
                "runs autoload files",
            ),
            (
                serde_json::json!([existing(), module_package("acme/no-module", "x")]),
                "no registered module found",
            ),
            (serde_json::json!([]), "package removal"),
        ];
        for (packages, needle) in cases {
            let mut case = LockCase::new(serde_json::json!([existing()]));
            case.write_current_lock(lock_json(packages));
            assert_blocked(&case.plan(), needle);
        }
    }

    #[test]
    fn missing_baseline_or_unknown_lock_fields_stay_native() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        case.baseline_lock = None;
        case.write_current_lock(lock_json(serde_json::json!([existing()])));
        assert_blocked(&case.plan(), "no composer.lock package baseline");

        let mut case = LockCase::new(serde_json::json!([existing()]));
        let mut lock = lock_json(serde_json::json!([existing()]));
        lock["new-field"] = serde_json::json!(1);
        case.write_current_lock(lock);
        assert_blocked(&case.plan(), "unknown top-level fields: new-field");
    }

    #[test]
    fn stage2_updated_module_without_setup_changes_needs_no_setup() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        case.write_current_lock(lock_json(serde_json::json!([module_package(
            "acme/existing",
            "r2"
        )])));

        let plan = case.plan();

        assert_eq!(
            plan.recommendation,
            ChangedPlanRecommendation::NoSetupChange
        );
        let lock = plan.composer_lock.expect("lock");
        assert_eq!(lock.packages[0].change, "updated");
        assert_eq!(lock.packages[0].verdict, PackageVerdict::NoSetupChange);
    }

    #[test]
    fn stage2_blocks_updated_module_with_recurring_handler() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        std::fs::create_dir_all(case.root().join("vendor/acme/existing/src/Setup")).expect("dir");
        std::fs::write(
            case.root()
                .join("vendor/acme/existing/src/Setup/RecurringData.php"),
            "<?php\n",
        )
        .expect("handler");
        case.write_current_lock(lock_json(serde_json::json!([module_package(
            "acme/existing",
            "r2"
        )])));

        assert_blocked(&case.plan(), "recurring setup handler");
    }

    #[test]
    fn stage2_blocks_updated_module_with_changed_recurring_config() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        std::fs::write(
            case.root().join("vendor/acme/existing/src/etc/di.xml"),
            "<config/>\n",
        )
        .expect("di");
        case.write_current_lock(lock_json(serde_json::json!([module_package(
            "acme/existing",
            "r2"
        )])));

        assert_blocked(
            &case.plan(),
            "recurring config input changed: vendor/acme/existing/src/etc/di.xml",
        );
    }

    #[test]
    fn stage2_blocks_changed_autoload_files_setup_inputs_and_missing_baseline() {
        let mut case = LockCase::new(serde_json::json!([existing()]));
        let mut updated = module_package("acme/existing", "r2");
        updated["autoload"]["files"] =
            serde_json::json!(["src/registration.php", "src/functions.php"]);
        case.write_current_lock(lock_json(serde_json::json!([updated])));
        assert_blocked(&case.plan(), "autoload files changed");

        let mut case = LockCase::new(serde_json::json!([existing()]));
        case.current_entries.push(entry(
            "vendor/acme/existing/src/Setup/Patch/Data/New.php",
            ManifestEntryKind::SetupPhp,
        ));
        case.write_current_lock(lock_json(serde_json::json!([module_package(
            "acme/existing",
            "r2"
        )])));
        assert_blocked(&case.plan(), "setup inputs changed in module Acme_Existing");

        let mut case = LockCase::new(serde_json::json!([existing()]));
        case.baseline_config_inputs = None;
        case.write_current_lock(lock_json(serde_json::json!([module_package(
            "acme/existing",
            "r2"
        )])));
        assert_blocked(&case.plan(), "no recurring config input baseline");
    }

    #[test]
    fn stage2_blocks_updated_non_module_packages() {
        let mut case = LockCase::new(
            serde_json::json!([existing(), {"name": "acme/lib", "version": "1.0.0"}]),
        );
        case.write_current_lock(lock_json(
            serde_json::json!([existing(), {"name": "acme/lib", "version": "1.1.0"}]),
        ));

        assert_blocked(&case.plan(), "updated library package");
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
