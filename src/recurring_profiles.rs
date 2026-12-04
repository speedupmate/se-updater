use crate::error::{Error, IoContext, Result};
use crate::manifest::{Manifest, ManifestEntryKind};
use crate::recurring::{
    RecurringKind, RecurringPlan, RecurringProfileMode, RecurringProfilePackage,
};
use crate::util::normalize_path;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const PROFILE_SCHEMA_VERSION: u32 = 1;
/// Environment variable naming a profiles directory (a se-updater source checkout's
/// `profiles/`) to read instead of the profiles embedded at build time. Read by main only.
pub const PROFILES_DIR_ENV: &str = "SE_UPDATER_PROFILES_DIR";
/// Subdirectories of a profiles directory, as embedded by build.rs.
const PROFILE_SUBDIRS: &[&str] = &["builtin/recurring", "recurring"];
/// Project-local profiles, always read from disk.
const LOCAL_PROFILES_DIR: &str = ".se-updater/recurring-profiles";
/// Path prefix reported for profiles embedded in the binary.
const EMBEDDED_PREFIX: &str = "embedded:";

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_profiles.rs"));
}

/// One profile file, from disk or embedded in the binary.
struct ProfileSource {
    path: PathBuf,
    embedded: Option<&'static str>,
}

pub fn build_recurring_plan_with_profiles(
    root: &Path,
    profiles_dir: Option<&Path>,
) -> Result<RecurringPlan> {
    let payload = recurring_profile_payload(root, profiles_dir)?;
    build_recurring_plan_with_profile_payload(root, payload.as_deref())
}

pub fn build_recurring_plan_with_profile_payload(
    root: &Path,
    profile_payload: Option<&str>,
) -> Result<RecurringPlan> {
    crate::recurring::build_recurring_plan_with_profile_payload(root, profile_payload)
}

/// `profiles_dir` replaces the embedded profiles (see `PROFILES_DIR_ENV`); `None` uses them.
pub fn recurring_profile_payload(
    root: &Path,
    profiles_dir: Option<&Path>,
) -> Result<Option<String>> {
    let profile_handlers = load_profile_payload_handlers(root, profiles_dir)?;
    if profile_handlers.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::to_string(&profile_handlers)?))
    }
}

fn load_profile_payload_handlers(
    root: &Path,
    profiles_dir: Option<&Path>,
) -> Result<Vec<PlannerProfileHandler>> {
    let profile_files = discover_profile_files(root, profiles_dir)?;
    if profile_files.is_empty() {
        return Ok(Vec::new());
    }

    let installed_packages = read_installed_packages(root)?;
    let profiles = profile_files
        .into_iter()
        .map(|source| read_profile(&source).map(|profile| (source.path, profile)))
        .collect::<Result<Vec<_>>>()?;
    let mut seen = BTreeSet::new();
    let mut handlers = Vec::new();

    for (path, profile) in profiles {
        if !profile.package_matches(&installed_packages) {
            continue;
        }
        for handler in &profile.handlers {
            let key = handler.match_key();
            if !seen.insert(key.clone()) {
                return Err(Error::RecurringProfileInvalid {
                    path: path.clone(),
                    message: format!("multiple recurring profiles match {key}"),
                });
            }
            handlers.push(handler.to_payload(&profile, &path));
        }
    }

    Ok(handlers)
}

/// Certification status of one profile handler against the installed code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileCertificationStatus {
    /// The profile applies and binds the installed handler.
    Certified,
    /// The handler file digest is not in the profile's source_sha256.
    SourceMismatch,
    /// The profile pins a package version that is not the installed one.
    PackageMismatch,
    /// No registered module root provides this handler; the profile is not applicable.
    NotInstalled,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileCertification {
    pub profile: String,
    pub profile_path: String,
    pub module: String,
    pub kind: RecurringKind,
    pub class_name: String,
    pub mode: RecurringProfileMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<RecurringProfilePackage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_sha256: Option<String>,
    pub certified_sha256: Vec<String>,
    pub status: ProfileCertificationStatus,
}

/// Checks every profile handler against the installed code without bootstrapping Magento.
/// Invalid profiles are returned as errors, exactly as the recurring gate would see them.
pub fn certify_profiles(
    root: &Path,
    profiles_dir: Option<&Path>,
    manifest: &Manifest,
) -> Result<Vec<ProfileCertification>> {
    let installed_packages = read_installed_packages(root)?;
    let module_roots = module_roots_by_name(root, manifest);
    let mut certifications = Vec::new();

    for source in discover_profile_files(root, profiles_dir)? {
        let path = source.path.clone();
        let profile = read_profile(&source)?;
        let installed_version = profile
            .package
            .as_ref()
            .and_then(|package| installed_packages.get(&package.name).cloned());
        for handler in &profile.handlers {
            let handler_path = module_roots.get(&handler.module).map(|module_root| {
                module_root.join(match handler.kind {
                    RecurringKind::Schema => "Setup/Recurring.php",
                    RecurringKind::Data => "Setup/RecurringData.php",
                })
            });
            let current_sha256 = handler_path
                .as_ref()
                .filter(|path| path.is_file())
                .map(|path| sha256_file(path))
                .transpose()?;
            let status = certification_status(
                &profile,
                handler,
                installed_version.as_deref(),
                current_sha256.as_deref(),
            );
            certifications.push(ProfileCertification {
                profile: profile.name.clone(),
                profile_path: normalize_path(&path),
                module: handler.module.clone(),
                kind: handler.kind,
                class_name: handler.class_name.clone(),
                mode: handler.mode,
                package: profile.package.clone(),
                installed_version: installed_version.clone(),
                handler_path: handler_path
                    .filter(|path| path.is_file())
                    .map(|path| normalize_path(&crate::util::relative_path(root, &path))),
                current_sha256,
                certified_sha256: handler.source_sha256.clone(),
                status,
            });
        }
    }

    Ok(certifications)
}

fn certification_status(
    profile: &RecurringProfileFile,
    handler: &RecurringProfileHandler,
    installed_version: Option<&str>,
    current_sha256: Option<&str>,
) -> ProfileCertificationStatus {
    let Some(current_sha256) = current_sha256 else {
        return ProfileCertificationStatus::NotInstalled;
    };
    if let Some(package) = &profile.package {
        if installed_version != Some(package.version.as_str()) {
            return ProfileCertificationStatus::PackageMismatch;
        }
    }
    if !handler.source_sha256.is_empty()
        && !handler
            .source_sha256
            .iter()
            .any(|digest| digest == current_sha256)
    {
        return ProfileCertificationStatus::SourceMismatch;
    }
    ProfileCertificationStatus::Certified
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_path(path)?;
    let digest = Sha256::digest(&bytes);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(crate) fn module_roots_by_name(root: &Path, manifest: &Manifest) -> BTreeMap<String, PathBuf> {
    manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == ManifestEntryKind::ModuleRegistration)
        .filter_map(|entry| {
            let module_root = root.join(&entry.path).parent()?.to_path_buf();
            let xml = fs::read_to_string(module_root.join("etc/module.xml")).ok()?;
            let marker = "<module name=\"";
            let start = xml.find(marker)? + marker.len();
            let end = xml[start..].find('"')? + start;
            Some((xml[start..end].to_string(), module_root))
        })
        .collect()
}

fn discover_profile_files(root: &Path, profiles_dir: Option<&Path>) -> Result<Vec<ProfileSource>> {
    let mut sources = Vec::new();
    if let Some(profiles_dir) = profiles_dir {
        if !profiles_dir.is_dir() {
            return Err(Error::RecurringProfileInvalid {
                path: profiles_dir.to_path_buf(),
                message: format!("{PROFILES_DIR_ENV} is not a directory"),
            });
        }
        for dir in PROFILE_SUBDIRS {
            push_json_files(&profiles_dir.join(dir), &mut sources)?;
        }
    } else {
        sources.extend(
            embedded::EMBEDDED_PROFILES
                .iter()
                .map(|(name, contents)| ProfileSource {
                    path: PathBuf::from(format!("{EMBEDDED_PREFIX}{name}")),
                    embedded: Some(contents),
                }),
        );
    }
    push_json_files(&root.join(LOCAL_PROFILES_DIR), &mut sources)?;
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(sources)
}

fn push_json_files(dir: &Path, sources: &mut Vec<ProfileSource>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir).with_path(dir)? {
        let path = entry.with_path(dir)?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            sources.push(ProfileSource {
                path,
                embedded: None,
            });
        }
    }
    Ok(())
}

fn read_profile(source: &ProfileSource) -> Result<RecurringProfileFile> {
    let path = source.path.as_path();
    let bytes = match source.embedded {
        Some(contents) => contents.as_bytes().to_vec(),
        None => fs::read(path).with_path(path)?,
    };
    let profile = serde_json::from_slice::<RecurringProfileFile>(&bytes).map_err(|source| {
        Error::RecurringProfileJson {
            path: path.to_path_buf(),
            source,
        }
    })?;
    profile.validate(path)?;
    Ok(profile)
}

fn read_installed_packages(root: &Path) -> Result<BTreeMap<String, String>> {
    let path = root.join("vendor/composer/installed.json");
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }

    let bytes = fs::read(&path).with_path(&path)?;
    let installed = serde_json::from_slice::<InstalledJson>(&bytes).map_err(|source| {
        Error::RecurringProfileJson {
            path: path.clone(),
            source,
        }
    })?;

    Ok(installed
        .packages()
        .into_iter()
        .map(|package| (package.name, package.version))
        .collect())
}

#[derive(Debug, Clone, Deserialize)]
struct RecurringProfileFile {
    schema_version: u32,
    name: String,
    #[serde(default)]
    package: Option<RecurringProfilePackage>,
    handlers: Vec<RecurringProfileHandler>,
}

impl RecurringProfileFile {
    fn validate(&self, path: &Path) -> Result<()> {
        if self.schema_version != PROFILE_SCHEMA_VERSION {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: format!(
                    "unsupported profile schema_version {}; expected {}",
                    self.schema_version, PROFILE_SCHEMA_VERSION
                ),
            });
        }
        if self.name.trim().is_empty() {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: "profile name must not be empty".to_string(),
            });
        }
        if self.handlers.is_empty() {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: "profile must declare at least one handler".to_string(),
            });
        }
        for handler in &self.handlers {
            handler.validate(path)?;
            self.validate_code_binding(handler, path)?;
        }
        Ok(())
    }

    /// A profile certifies specific code. Each handler must be bound either by source digests of
    /// its handler file or by an exact package version pin. Development versions do not identify
    /// code, so they also need digests.
    fn validate_code_binding(&self, handler: &RecurringProfileHandler, path: &Path) -> Result<()> {
        let has_digests = !handler.source_sha256.is_empty();
        let pin = self.package.as_ref().filter(|package| {
            !package.name.trim().is_empty() && !package.version.trim().is_empty()
        });
        if !has_digests && pin.is_none() {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: format!(
                    "handler {} must declare source_sha256 or the profile must pin a package version",
                    handler.class_name
                ),
            });
        }
        if let Some(package) = pin {
            if is_development_version(&package.version) && !has_digests {
                return Err(Error::RecurringProfileInvalid {
                    path: path.to_path_buf(),
                    message: format!(
                        "handler {} is pinned to development version {} and must also declare source_sha256",
                        handler.class_name, package.version
                    ),
                });
            }
        }
        Ok(())
    }

    fn package_matches(&self, installed_packages: &BTreeMap<String, String>) -> bool {
        let Some(package) = &self.package else {
            return true;
        };
        installed_packages
            .get(&package.name)
            .is_some_and(|installed| installed == &package.version)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RecurringProfileHandler {
    module: String,
    kind: RecurringKind,
    class_name: String,
    mode: RecurringProfileMode,
    #[serde(default)]
    fallback_mode: Option<RecurringProfileMode>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    config_fanout_equals: Option<ConfigFanoutPredicate>,
    #[serde(default)]
    external_fk_constraints_exist: Option<Vec<ExternalFkPredicateGroup>>,
    #[serde(default)]
    source_sha256: Vec<String>,
}

fn is_development_version(version: &str) -> bool {
    version.starts_with("dev-") || version.ends_with("-dev")
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// Module-specific predicate modes model one Magento handler's behaviour and must not be
/// attached to any other handler. Modes not listed here are generic.
pub(crate) fn mode_binding(
    mode: RecurringProfileMode,
) -> Option<&'static [(&'static str, RecurringKind)]> {
    use RecurringKind::{Data, Schema};
    use RecurringProfileMode as M;
    let binding: &'static [(&'static str, RecurringKind)] = match mode {
        M::BridgeExecute | M::ConfigFanoutEquals | M::ExternalFkConstraintsExist => return None,
        M::IndexerStateHashesAndMviewTriggersMatch => &[("Magento_Indexer", Schema)],
        M::ThemeRegisteredAndDesignGridCurrent => &[("Magento_Theme", Data)],
        M::CustomerGridFlatCurrent => &[("Magento_Customer", Data)],
        M::NoRunningCronRows => &[("Magento_Cron", Schema)],
        M::ServicesIdCloudConfigEmpty => &[("Magento_ServicesId", Data)],
        M::SalesSequenceDefaultsMatch => &[
            ("Magento_SalesSequence", Schema),
            ("Magento_SalesSequence", Data),
        ],
        M::DataExporterFeedIndexersScheduled => &[("Magento_DataExporter", Schema)],
        M::ConfiguredQueuesExist => &[("Magento_MysqlMq", Schema)],
        M::NoAmqpTopologyResources => &[("Magento_Amqp", Schema)],
        M::NoConfigBasedIntegrations => &[("Magento_Integration", Schema)],
        M::ConfigurableSampleDataIndexersCurrent => &[("Magento_ConfigurableSampleData", Data)],
        M::MessageQueuePoisonPillSql => &[("Magento_MessageQueue", Schema)],
        M::HyvaDefaultThemeParentNull => &[("Hyva_Theme", Data)],
        M::HyvaModulesConfigFileCurrent => &[("Hyva_Theme", Schema)],
    };
    Some(binding)
}

impl RecurringProfileHandler {
    fn validate(&self, path: &Path) -> Result<()> {
        for digest in &self.source_sha256 {
            if !is_sha256_hex(digest) {
                return Err(Error::RecurringProfileInvalid {
                    path: path.to_path_buf(),
                    message: format!(
                        "handler {} has invalid source_sha256 {:?}; expected 64 lowercase hex characters",
                        self.class_name, digest
                    ),
                });
            }
        }
        if let Some(allowed) = mode_binding(self.mode) {
            if !allowed
                .iter()
                .any(|(module, kind)| self.module == *module && self.kind == *kind)
            {
                return Err(Error::RecurringProfileInvalid {
                    path: path.to_path_buf(),
                    message: format!(
                        "mode {:?} is specific to {} and cannot be used for {} {:?}",
                        self.mode,
                        allowed
                            .iter()
                            .map(|(module, kind)| format!("{module} {kind:?}"))
                            .collect::<Vec<_>>()
                            .join(" / "),
                        self.module,
                        self.kind
                    ),
                });
            }
        }
        match self.mode {
            RecurringProfileMode::BridgeExecute => {}
            RecurringProfileMode::ConfigurableSampleDataIndexersCurrent => {}
            RecurringProfileMode::ConfiguredQueuesExist => {}
            RecurringProfileMode::CustomerGridFlatCurrent => {}
            RecurringProfileMode::DataExporterFeedIndexersScheduled => {}
            RecurringProfileMode::ExternalFkConstraintsExist => {
                let Some(groups) = &self.external_fk_constraints_exist else {
                    return Err(Error::RecurringProfileInvalid {
                        path: path.to_path_buf(),
                        message: format!(
                            "external_fk_constraints_exist handler {} must declare external_fk_constraints_exist",
                            self.class_name
                        ),
                    });
                };
                if groups.is_empty() {
                    return Err(Error::RecurringProfileInvalid {
                        path: path.to_path_buf(),
                        message: format!(
                            "external_fk_constraints_exist handler {} must declare at least one group",
                            self.class_name
                        ),
                    });
                }
                for group in groups {
                    group.validate(path)?;
                }
            }
            RecurringProfileMode::IndexerStateHashesAndMviewTriggersMatch => {}
            RecurringProfileMode::NoAmqpTopologyResources => {}
            RecurringProfileMode::NoConfigBasedIntegrations => {}
            RecurringProfileMode::NoRunningCronRows => {}
            RecurringProfileMode::SalesSequenceDefaultsMatch => {}
            RecurringProfileMode::ServicesIdCloudConfigEmpty => {}
            RecurringProfileMode::ThemeRegisteredAndDesignGridCurrent => {}
            RecurringProfileMode::MessageQueuePoisonPillSql => {}
            RecurringProfileMode::HyvaDefaultThemeParentNull => {}
            RecurringProfileMode::HyvaModulesConfigFileCurrent => {}
            RecurringProfileMode::ConfigFanoutEquals => {
                let Some(predicate) = &self.config_fanout_equals else {
                    return Err(Error::RecurringProfileInvalid {
                        path: path.to_path_buf(),
                        message: format!(
                            "config_fanout_equals handler {} must declare config_fanout_equals",
                            self.class_name
                        ),
                    });
                };
                predicate.validate(path)?;
            }
        }

        if let Some(fallback_mode) = self.fallback_mode {
            if fallback_mode != RecurringProfileMode::BridgeExecute {
                return Err(Error::RecurringProfileInvalid {
                    path: path.to_path_buf(),
                    message: format!(
                        "unsupported fallback_mode {:?} for {}",
                        fallback_mode, self.class_name
                    ),
                });
            }
        }
        Ok(())
    }

    fn match_key(&self) -> String {
        format!("{}|{:?}|{}", self.module, self.kind, self.class_name)
    }

    fn to_payload(&self, profile: &RecurringProfileFile, path: &Path) -> PlannerProfileHandler {
        PlannerProfileHandler {
            module: self.module.clone(),
            kind: self.kind,
            class_name: self.class_name.clone(),
            mode: self.mode,
            fallback_mode: self.fallback_mode,
            reason: self.reason.clone(),
            config_fanout_equals: self.config_fanout_equals.clone(),
            external_fk_constraints_exist: self.external_fk_constraints_exist.clone(),
            source_sha256: self.source_sha256.clone(),
            profile: PlannerProfileMetadata {
                name: profile.name.clone(),
                path: normalize_path(path),
                mode: self.mode,
                package: profile.package.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct ExternalFkPredicateGroup {
    entity: String,
    relations: Vec<[String; 2]>,
}

impl ExternalFkPredicateGroup {
    fn validate(&self, path: &Path) -> Result<()> {
        if self.entity.trim().is_empty() {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: "external_fk_constraints_exist entity must not be empty".to_string(),
            });
        }
        if self.relations.is_empty() {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: format!(
                    "external_fk_constraints_exist group {} must declare at least one relation",
                    self.entity
                ),
            });
        }
        for relation in &self.relations {
            if relation[0].trim().is_empty() || relation[1].trim().is_empty() {
                return Err(Error::RecurringProfileInvalid {
                    path: path.to_path_buf(),
                    message: format!(
                        "external_fk_constraints_exist group {} contains an empty relation table or column",
                        self.entity
                    ),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct ConfigFanoutPredicate {
    source_path: String,
    target_template: String,
    method_source: ConfigFanoutMethodSource,
    method_prefix: String,
    #[serde(default)]
    excluded_methods: Vec<String>,
    #[serde(default = "default_source_scope")]
    source_scope: String,
    #[serde(default)]
    source_scope_id: Option<i64>,
    #[serde(default = "default_target_scope")]
    target_scope: String,
    #[serde(default)]
    target_scope_id: i64,
}

impl ConfigFanoutPredicate {
    fn validate(&self, path: &Path) -> Result<()> {
        if self.source_path.trim().is_empty() {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: "config_fanout_equals source_path must not be empty".to_string(),
            });
        }
        if !self.target_template.contains("{method}") {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: "config_fanout_equals target_template must contain {method}".to_string(),
            });
        }
        if self.method_prefix.trim().is_empty() {
            return Err(Error::RecurringProfileInvalid {
                path: path.to_path_buf(),
                message: "config_fanout_equals method_prefix must not be empty".to_string(),
            });
        }
        for (label, scope) in [
            ("source_scope", &self.source_scope),
            ("target_scope", &self.target_scope),
        ] {
            if !CONFIG_SCOPES.contains(&scope.as_str()) {
                return Err(Error::RecurringProfileInvalid {
                    path: path.to_path_buf(),
                    message: format!(
                        "config_fanout_equals {label} {scope:?} is not one of {}",
                        CONFIG_SCOPES.join(", ")
                    ),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ConfigFanoutMethodSource {
    MagentoPaymentMethods,
}

const CONFIG_SCOPES: &[&str] = &["default", "websites", "website", "stores", "store"];

fn default_source_scope() -> String {
    "store".to_string()
}

fn default_target_scope() -> String {
    "default".to_string()
}

#[derive(Debug, Clone, Serialize)]
struct PlannerProfileHandler {
    module: String,
    kind: RecurringKind,
    class_name: String,
    mode: RecurringProfileMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_mode: Option<RecurringProfileMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_fanout_equals: Option<ConfigFanoutPredicate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    external_fk_constraints_exist: Option<Vec<ExternalFkPredicateGroup>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    source_sha256: Vec<String>,
    profile: PlannerProfileMetadata,
}

#[derive(Debug, Clone, Serialize)]
struct PlannerProfileMetadata {
    name: String,
    path: String,
    mode: RecurringProfileMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<RecurringProfilePackage>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum InstalledJson {
    Composer2 { packages: Vec<InstalledPackage> },
    Composer1(Vec<InstalledPackage>),
}

impl InstalledJson {
    fn packages(self) -> Vec<InstalledPackage> {
        match self {
            InstalledJson::Composer2 { packages } => packages,
            InstalledJson::Composer1(packages) => packages,
        }
    }
}

#[derive(Debug, Deserialize)]
struct InstalledPackage {
    name: String,
    version: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests keep writing profiles where a checkout used to live and pass that directory
    /// explicitly, as main does with SE_UPDATER_PROFILES_DIR.
    fn test_profiles_dir(root: &Path) -> Option<PathBuf> {
        let dir = root.join("rust/se-updater/profiles");
        dir.is_dir().then_some(dir)
    }

    #[test]
    fn profile_payload_includes_matching_package_handler() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_installed_json(temp.path(), "adyen/module-payment", "10.10.1");
        write_profile(temp.path(), config_fanout_profile());

        let handlers =
            load_profile_payload_handlers(temp.path(), test_profiles_dir(temp.path()).as_deref())
                .expect("profile payload");

        assert_eq!(handlers.len(), 1);
        assert_eq!(handlers[0].module, "Adyen_Payment");
        assert_eq!(handlers[0].mode, RecurringProfileMode::ConfigFanoutEquals);
        assert_eq!(
            handlers[0].fallback_mode,
            Some(RecurringProfileMode::BridgeExecute)
        );
        assert_eq!(handlers[0].profile.name, "adyen-payment-10.10.1");
    }

    #[test]
    fn version_mismatch_excludes_profile_handler() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_installed_json(temp.path(), "adyen/module-payment", "10.10.2");
        write_profile(temp.path(), config_fanout_profile());

        let handlers =
            load_profile_payload_handlers(temp.path(), test_profiles_dir(temp.path()).as_deref())
                .expect("profile payload");

        assert!(handlers.is_empty());
    }

    #[test]
    fn invalid_config_fanout_profile_is_rejected() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_installed_json(temp.path(), "adyen/module-payment", "10.10.1");
        write_profile(
            temp.path(),
            r#"{
              "schema_version": 1,
              "name": "bad-profile",
              "handlers": [{
                "module": "Adyen_Payment",
                "kind": "data",
                "class_name": "Adyen\\Payment\\Setup\\RecurringData",
                "mode": "config_fanout_equals"
              }]
            }"#,
        );

        let error =
            load_profile_payload_handlers(temp.path(), test_profiles_dir(temp.path()).as_deref())
                .expect_err("invalid profile");

        assert!(error
            .to_string()
            .contains("must declare config_fanout_equals"));
    }

    #[test]
    fn built_in_profile_payload_is_loaded() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_built_in_profile(
            temp.path(),
            r#"{
              "schema_version": 1,
              "name": "magento-message-queue-recurring",
              "handlers": [{
                "module": "Magento_MessageQueue",
                "kind": "schema",
                "class_name": "Magento\\MessageQueue\\Setup\\Recurring",
                "mode": "message_queue_poison_pill_sql",
                "source_sha256": ["0000000000000000000000000000000000000000000000000000000000000000"],
                "reason": "native handler writes a new queue poison pill version after each setup:upgrade"
              }]
            }"#,
        );

        let handlers =
            load_profile_payload_handlers(temp.path(), test_profiles_dir(temp.path()).as_deref())
                .expect("profile payload");

        assert_eq!(handlers.len(), 1);
        assert_eq!(handlers[0].module, "Magento_MessageQueue");
        assert_eq!(
            handlers[0].mode,
            RecurringProfileMode::MessageQueuePoisonPillSql
        );
        assert_eq!(handlers[0].profile.name, "magento-message-queue-recurring");
    }

    #[test]
    fn external_fk_profile_payload_includes_groups() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_built_in_profile(
            temp.path(),
            r#"{
              "schema_version": 1,
              "name": "magento-catalog-recurring",
              "handlers": [{
                "module": "Magento_Catalog",
                "kind": "schema",
                "class_name": "Magento\\Catalog\\Setup\\Recurring",
                "mode": "external_fk_constraints_exist",
                "source_sha256": ["0000000000000000000000000000000000000000000000000000000000000000"],
                "external_fk_constraints_exist": [{
                  "entity": "Magento\\Catalog\\Api\\Data\\CategoryInterface",
                  "relations": [["catalog_category_product", "category_id"]]
                }]
              }]
            }"#,
        );

        let handlers =
            load_profile_payload_handlers(temp.path(), test_profiles_dir(temp.path()).as_deref())
                .expect("profile payload");

        assert_eq!(handlers.len(), 1);
        assert_eq!(handlers[0].module, "Magento_Catalog");
        assert_eq!(
            handlers[0].mode,
            RecurringProfileMode::ExternalFkConstraintsExist
        );
        assert_eq!(
            handlers[0]
                .external_fk_constraints_exist
                .as_ref()
                .expect("external FK groups")[0]
                .relations[0],
            [
                "catalog_category_product".to_string(),
                "category_id".to_string()
            ]
        );
    }

    #[test]
    fn without_profiles_dir_embedded_profiles_are_used_even_with_a_checkout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let profiles_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles");
        let on_disk = ["builtin/recurring", "recurring"]
            .iter()
            .flat_map(|dir| fs::read_dir(profiles_root.join(dir)).expect("profile dir"))
            .filter(|entry| {
                entry
                    .as_ref()
                    .expect("entry")
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "json")
            })
            .count();

        // A checkout inside the Magento root no longer overrides the embedded profiles.
        let checkout = temp
            .path()
            .join("rust/se-updater/profiles/builtin/recurring");
        fs::create_dir_all(&checkout).expect("checkout dir");
        fs::write(checkout.join("ignored.json"), "{}").expect("checkout profile");

        let sources = discover_profile_files(temp.path(), None).expect("discover");
        assert_eq!(sources.len(), on_disk);
        for source in &sources {
            assert!(source.path.to_string_lossy().starts_with(EMBEDDED_PREFIX));
            let name = source.path.to_string_lossy()[EMBEDDED_PREFIX.len()..].to_string();
            assert_eq!(
                source.embedded,
                Some(
                    fs::read_to_string(profiles_root.join(&name))
                        .expect("disk copy")
                        .as_str()
                ),
                "{name} differs from the repository copy"
            );
            read_profile(source).unwrap_or_else(|error| panic!("{error}"));
        }
    }

    #[test]
    fn profiles_dir_overrides_embedded_set() {
        let temp = tempfile::tempdir().expect("tempdir");
        let profiles = temp.path().join("dev-profiles");
        let dir = profiles.join("builtin/recurring");
        fs::create_dir_all(&dir).expect("profiles dir");
        let local = temp.path().join(LOCAL_PROFILES_DIR);
        fs::create_dir_all(&local).expect("local dir");
        fs::write(dir.join("one.json"), "{}").expect("checkout profile");
        fs::write(local.join("two.json"), "{}").expect("local profile");

        let sources = discover_profile_files(temp.path(), Some(&profiles)).expect("discover");
        let paths = sources
            .iter()
            .map(|source| (source.path.clone(), source.embedded.is_some()))
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            vec![
                (local.join("two.json"), false),
                (dir.join("one.json"), false)
            ]
        );
    }

    #[test]
    fn profiles_dir_that_is_not_a_directory_is_an_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = discover_profile_files(temp.path(), Some(&temp.path().join("missing")))
            .err()
            .expect("missing dir is an error");
        assert!(error.to_string().contains(PROFILES_DIR_ENV), "{error}");
    }

    #[test]
    fn every_shipped_profile_loads_and_validates() {
        let profiles_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles");
        let mut checked = 0;
        for dir in ["builtin/recurring", "recurring"] {
            for entry in fs::read_dir(profiles_root.join(dir)).expect("profile dir") {
                let path = entry.expect("entry").path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    let profile = read_profile(&ProfileSource {
                        path: path.clone(),
                        embedded: None,
                    })
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
                    checked += profile.handlers.len();
                }
            }
        }
        assert!(
            checked >= 22,
            "expected all shipped handlers, got {checked}"
        );
    }

    #[test]
    fn built_in_profiles_bind_every_handler_to_source_digests() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/builtin/recurring");
        for entry in fs::read_dir(dir).expect("built-in dir") {
            let path = entry.expect("entry").path();
            let profile = read_profile(&ProfileSource {
                path: path.clone(),
                embedded: None,
            })
            .expect("profile");
            assert!(profile.package.is_none(), "{}", path.display());
            for handler in &profile.handlers {
                assert!(
                    !handler.source_sha256.is_empty(),
                    "{} {} has no source_sha256",
                    path.display(),
                    handler.class_name
                );
            }
        }
    }

    #[test]
    fn unbound_handler_is_rejected() {
        let error = load_single_profile(
            r#"{"schema_version":1,"name":"p","handlers":[{
              "module":"Magento_Cron","kind":"schema",
              "class_name":"Magento\\Cron\\Setup\\Recurring","mode":"no_running_cron_rows"}]}"#,
        );
        assert!(error.contains("must declare source_sha256"), "{error}");
    }

    #[test]
    fn development_pin_without_digest_is_rejected() {
        let error = load_single_profile(
            r#"{"schema_version":1,"name":"p",
              "package":{"name":"acme/module-foo","version":"dev-main"},
              "handlers":[{"module":"Acme_Foo","kind":"data",
              "class_name":"Acme\\Foo\\Setup\\RecurringData","mode":"bridge_execute"}]}"#,
        );
        assert!(error.contains("development version"), "{error}");
    }

    #[test]
    fn malformed_digest_is_rejected() {
        let error = load_single_profile(
            r#"{"schema_version":1,"name":"p","handlers":[{
              "module":"Magento_Cron","kind":"schema",
              "class_name":"Magento\\Cron\\Setup\\Recurring","mode":"no_running_cron_rows",
              "source_sha256":["ABC"]}]}"#,
        );
        assert!(error.contains("invalid source_sha256"), "{error}");
    }

    #[test]
    fn module_specific_mode_on_another_module_is_rejected() {
        let error = load_single_profile(
            r#"{"schema_version":1,"name":"p","handlers":[{
              "module":"Acme_Foo","kind":"schema",
              "class_name":"Acme\\Foo\\Setup\\Recurring","mode":"no_running_cron_rows",
              "source_sha256":["0000000000000000000000000000000000000000000000000000000000000000"]}]}"#,
        );
        assert!(error.contains("is specific to Magento_Cron"), "{error}");
    }

    #[test]
    fn every_module_specific_mode_accepts_its_own_module() {
        let modes = [
            RecurringProfileMode::IndexerStateHashesAndMviewTriggersMatch,
            RecurringProfileMode::ThemeRegisteredAndDesignGridCurrent,
            RecurringProfileMode::CustomerGridFlatCurrent,
            RecurringProfileMode::NoRunningCronRows,
            RecurringProfileMode::ServicesIdCloudConfigEmpty,
            RecurringProfileMode::SalesSequenceDefaultsMatch,
            RecurringProfileMode::DataExporterFeedIndexersScheduled,
            RecurringProfileMode::ConfiguredQueuesExist,
            RecurringProfileMode::NoAmqpTopologyResources,
            RecurringProfileMode::NoConfigBasedIntegrations,
            RecurringProfileMode::ConfigurableSampleDataIndexersCurrent,
            RecurringProfileMode::MessageQueuePoisonPillSql,
            RecurringProfileMode::HyvaDefaultThemeParentNull,
            RecurringProfileMode::HyvaModulesConfigFileCurrent,
        ];
        for mode in modes {
            let binding = mode_binding(mode).expect("module-specific");
            assert!(!binding.is_empty(), "{mode:?}");
        }
        for mode in [
            RecurringProfileMode::BridgeExecute,
            RecurringProfileMode::ConfigFanoutEquals,
            RecurringProfileMode::ExternalFkConstraintsExist,
        ] {
            assert!(mode_binding(mode).is_none(), "{mode:?} should be generic");
        }
    }

    #[test]
    fn invalid_config_fanout_scope_is_rejected() {
        let temp = tempfile::tempdir().expect("tempdir");
        write_installed_json(temp.path(), "adyen/module-payment", "10.10.1");
        write_profile(
            temp.path(),
            &config_fanout_profile().replace(
                r#""target_scope": "default""#,
                r#""target_scope": "global""#,
            ),
        );

        let error =
            load_profile_payload_handlers(temp.path(), test_profiles_dir(temp.path()).as_deref())
                .expect_err("invalid scope")
                .to_string();
        assert!(error.contains("target_scope"), "{error}");
    }

    #[test]
    fn payload_carries_source_digests_to_planner() {
        let temp = tempfile::tempdir().expect("tempdir");
        let digest = "1".repeat(64);
        write_built_in_profile(
            temp.path(),
            &format!(
                r#"{{"schema_version":1,"name":"p","handlers":[{{
                  "module":"Magento_Cron","kind":"schema",
                  "class_name":"Magento\\Cron\\Setup\\Recurring","mode":"no_running_cron_rows",
                  "source_sha256":["{digest}"]}}]}}"#
            ),
        );

        let payload =
            recurring_profile_payload(temp.path(), test_profiles_dir(temp.path()).as_deref())
                .expect("payload")
                .expect("some payload");
        assert!(payload.contains(&format!(r#""source_sha256":["{digest}"]"#)));
    }

    #[test]
    fn certification_reports_each_status() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let handler = "<?php class Recurring {}\n";
        write_module(root, "app/code/Magento/Cron", "Magento_Cron", Some(handler));
        write_module(
            root,
            "app/code/Magento/Indexer",
            "Magento_Indexer",
            Some(handler),
        );
        write_installed_json(root, "adyen/module-payment", "11.1.0");
        let good =
            sha256_file(&root.join("app/code/Magento/Cron/Setup/Recurring.php")).expect("digest");
        write_named_built_in_profile(
            root,
            "cron.json",
            &format!(
                r#"{{"schema_version":1,"name":"cron","handlers":[{{"module":"Magento_Cron","kind":"schema",
                "class_name":"Magento\\Cron\\Setup\\Recurring","mode":"no_running_cron_rows",
                "source_sha256":["{good}"]}}]}}"#
            ),
        );
        write_named_built_in_profile(
            root,
            "indexer.json",
            &format!(
                r#"{{"schema_version":1,"name":"indexer","handlers":[{{"module":"Magento_Indexer","kind":"schema",
                "class_name":"Magento\\Indexer\\Setup\\Recurring",
                "mode":"indexer_state_hashes_and_mview_triggers_match",
                "source_sha256":["{}"]}}]}}"#,
                "0".repeat(64)
            ),
        );
        write_named_built_in_profile(
            root,
            "theme.json",
            &format!(
                r#"{{"schema_version":1,"name":"theme","handlers":[{{"module":"Magento_Theme","kind":"data",
                "class_name":"Magento\\Theme\\Setup\\RecurringData",
                "mode":"theme_registered_and_design_grid_current",
                "source_sha256":["{}"]}}]}}"#,
                "0".repeat(64)
            ),
        );
        write_profile(root, config_fanout_profile());
        write_module(root, "vendor/adyen/module-payment", "Adyen_Payment", None);
        std::fs::write(
            root.join("vendor/adyen/module-payment/Setup/RecurringData.php"),
            handler,
        )
        .expect("adyen handler");

        let manifest = manifest_with_registrations(&[
            "app/code/Magento/Cron/registration.php",
            "app/code/Magento/Indexer/registration.php",
            "vendor/adyen/module-payment/registration.php",
        ]);
        let results = certify_profiles(root, test_profiles_dir(root).as_deref(), &manifest)
            .expect("certifications");
        let status = |module: &str| {
            results
                .iter()
                .find(|result| result.module == module)
                .map(|result| result.status.clone())
                .expect("module present")
        };

        assert_eq!(
            status("Magento_Cron"),
            ProfileCertificationStatus::Certified
        );
        assert_eq!(
            status("Magento_Indexer"),
            ProfileCertificationStatus::SourceMismatch
        );
        assert_eq!(
            status("Magento_Theme"),
            ProfileCertificationStatus::NotInstalled
        );
        assert_eq!(
            status("Adyen_Payment"),
            ProfileCertificationStatus::PackageMismatch
        );
    }

    #[test]
    fn sha256_matches_known_vector() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("abc.txt");
        fs::write(&path, "abc").expect("write");
        assert_eq!(
            sha256_file(&path).expect("digest"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    fn write_module(root: &Path, module_root: &str, name: &str, recurring: Option<&str>) {
        let dir = root.join(module_root);
        fs::create_dir_all(dir.join("etc")).expect("etc");
        fs::create_dir_all(dir.join("Setup")).expect("setup");
        fs::write(dir.join("registration.php"), "<?php\n").expect("registration");
        fs::write(
            dir.join("etc/module.xml"),
            format!(r#"<config><module name="{name}"/></config>"#),
        )
        .expect("module xml");
        if let Some(contents) = recurring {
            fs::write(dir.join("Setup/Recurring.php"), contents).expect("recurring");
        }
    }

    fn write_named_built_in_profile(root: &Path, file: &str, contents: &str) {
        let dir = root.join("rust/se-updater/profiles/builtin/recurring");
        fs::create_dir_all(&dir).expect("create built-in profile dir");
        fs::write(dir.join(file), contents).expect("write built-in profile");
    }

    fn manifest_with_registrations(paths: &[&str]) -> Manifest {
        Manifest {
            schema_version: crate::manifest::MANIFEST_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            generated_at_unix: 0,
            root: "/tmp".to_string(),
            manifest_hash: "m".to_string(),
            entries: paths
                .iter()
                .map(|path| crate::manifest::ManifestEntry {
                    path: path.to_string(),
                    kind: ManifestEntryKind::ModuleRegistration,
                    size: 1,
                    blake3: "x".to_string(),
                })
                .collect(),
            missing_required: Vec::new(),
            stats: crate::manifest::ManifestStats {
                entries: paths.len(),
                missing_required: 0,
                bytes_hashed: 0,
            },
        }
    }

    fn load_single_profile(contents: &str) -> String {
        let temp = tempfile::tempdir().expect("tempdir");
        write_built_in_profile(temp.path(), contents);
        load_profile_payload_handlers(temp.path(), test_profiles_dir(temp.path()).as_deref())
            .expect_err("profile should be rejected")
            .to_string()
    }

    fn config_fanout_profile() -> &'static str {
        r#"{
          "schema_version": 1,
          "name": "adyen-payment-10.10.1",
          "package": {"name": "adyen/module-payment", "version": "10.10.1"},
          "handlers": [{
            "module": "Adyen_Payment",
            "kind": "data",
            "class_name": "Adyen\\Payment\\Setup\\RecurringData",
            "mode": "config_fanout_equals",
            "fallback_mode": "bridge_execute",
            "config_fanout_equals": {
              "source_path": "payment/adyen_abstract/payment_methods_active",
              "target_template": "payment/{method}/active",
              "method_source": "magento_payment_methods",
              "method_prefix": "adyen_",
              "excluded_methods": ["adyen_pay_by_link", "adyen_pos_cloud", "adyen_moto"],
              "source_scope": "store",
              "source_scope_id": null,
              "target_scope": "default",
              "target_scope_id": 0
            }
          }]
        }"#
    }

    fn write_installed_json(root: &Path, name: &str, version: &str) {
        let dir = root.join("vendor/composer");
        fs::create_dir_all(&dir).expect("create composer dir");
        fs::write(
            dir.join("installed.json"),
            format!(r#"{{"packages":[{{"name":"{name}","version":"{version}"}}]}}"#),
        )
        .expect("write installed json");
    }

    fn write_profile(root: &Path, contents: &str) {
        let dir = root.join("rust/se-updater/profiles/recurring");
        fs::create_dir_all(&dir).expect("create profile dir");
        fs::write(dir.join("profile.json"), contents).expect("write profile");
    }

    fn write_built_in_profile(root: &Path, contents: &str) {
        let dir = root.join("rust/se-updater/profiles/builtin/recurring");
        fs::create_dir_all(&dir).expect("create built-in profile dir");
        fs::write(dir.join("profile.json"), contents).expect("write built-in profile");
    }
}
