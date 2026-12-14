use crate::composer_lock::ComposerLockSnapshot;
use crate::db::DbState;
use crate::error::{IoContext, Result};
use crate::manifest::Manifest;
use crate::native::NativeOutput;
use crate::recurring::RecurringPlan;
use crate::recurring_runtime::RecurringRuntimeState;
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const STATE_SCHEMA_VERSION: u32 = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub schema_version: u32,
    pub tool_version: String,
    pub updated_at_unix: u64,
    pub last_success_manifest: Manifest,
    #[serde(default)]
    pub last_success_db_state: Option<DbState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_native_output: Option<NativeOutput>,
    #[serde(default)]
    pub last_success_native_outputs: Vec<NativeOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_recurring_plan: Option<RecurringPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_recurring_runtime_state: Option<RecurringRuntimeState>,
    /// Package-level lock baseline for explaining composer.lock changes (phase 009).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_composer_lock: Option<ComposerLockSnapshot>,
    /// Per-file recurring config inputs at the last success, for attributing changes to packages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_config_inputs: Option<BTreeMap<String, String>>,
    /// Per-key digests of config.php and env.php (schema 5). Lets a later run explain which
    /// keys changed; absent means a config file change cannot be explained and runs native.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_config_files: Option<crate::config_files::ConfigFilesSnapshot>,
}

impl State {
    #[cfg(test)]
    pub fn new(manifest: Manifest, db_state: Option<DbState>) -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            updated_at_unix: unix_now(),
            last_success_manifest: manifest,
            last_success_db_state: db_state,
            last_success_native_output: None,
            last_success_native_outputs: Vec::new(),
            last_success_recurring_plan: None,
            last_success_recurring_runtime_state: None,
            last_success_composer_lock: None,
            last_success_config_inputs: None,
            last_success_config_files: None,
        }
    }

    pub fn new_with_native_output(
        manifest: Manifest,
        db_state: Option<DbState>,
        native_output: NativeOutput,
        previous_state: Option<&State>,
    ) -> Self {
        Self::new_after_native(manifest, db_state, Some(native_output), previous_state)
    }

    /// State after a successful native run. `native_output` is `None` when the run's output is
    /// not a replay source (a quiet run printed nothing): earlier recordings are carried forward
    /// while the manifest is unchanged, and a mode without one goes native again to record it.
    pub fn new_after_native(
        manifest: Manifest,
        db_state: Option<DbState>,
        native_output: Option<NativeOutput>,
        previous_state: Option<&State>,
    ) -> Self {
        // Cached output is only valid for the manifest it was captured against. After a
        // manifest change it would replay an outdated module list.
        let mut outputs = previous_state
            .filter(|previous| {
                previous.last_success_manifest.manifest_hash == manifest.manifest_hash
            })
            .map(Self::native_outputs_for_carry_forward)
            .unwrap_or_default();
        if let Some(native_output) = native_output {
            outputs.retain(|output| output.keep_generated != native_output.keep_generated);
            outputs.push(native_output);
        }
        outputs.sort_by_key(|output| output.keep_generated);

        Self {
            schema_version: STATE_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            updated_at_unix: unix_now(),
            last_success_manifest: manifest,
            last_success_db_state: db_state,
            last_success_native_output: None,
            last_success_native_outputs: outputs,
            last_success_recurring_plan: None,
            last_success_recurring_runtime_state: None,
            last_success_composer_lock: None,
            last_success_config_inputs: None,
            last_success_config_files: None,
        }
    }

    pub fn new_after_skip(
        manifest: Manifest,
        db_state: Option<DbState>,
        recurring_plan: RecurringPlan,
        recurring_runtime_state: RecurringRuntimeState,
        previous_state: Option<&State>,
    ) -> Self {
        let outputs = previous_state
            .map(Self::native_outputs_for_carry_forward)
            .unwrap_or_default();

        Self {
            schema_version: STATE_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            updated_at_unix: unix_now(),
            last_success_manifest: manifest,
            last_success_db_state: db_state,
            last_success_native_output: None,
            last_success_native_outputs: outputs,
            last_success_recurring_plan: Some(recurring_plan),
            last_success_recurring_runtime_state: Some(recurring_runtime_state),
            last_success_composer_lock: None,
            last_success_config_inputs: None,
            last_success_config_files: None,
        }
    }

    pub fn new_after_selective(
        manifest: Manifest,
        db_state: Option<DbState>,
        native_output: NativeOutput,
        recurring_plan: RecurringPlan,
        recurring_runtime_state: RecurringRuntimeState,
        previous_state: Option<&State>,
    ) -> Self {
        let mut state =
            Self::new_with_native_output(manifest, db_state, native_output, previous_state);
        state.last_success_recurring_plan = Some(recurring_plan);
        state.last_success_recurring_runtime_state = Some(recurring_runtime_state);
        state
    }

    /// Records the package and config-input baselines a later run needs to explain changes.
    pub fn with_baselines(mut self, baselines: Baselines) -> Self {
        self.last_success_composer_lock = baselines.composer_lock;
        self.last_success_config_inputs = baselines.config_inputs;
        self.last_success_config_files = baselines.config_files;
        self
    }

    pub fn native_output_for(&self, keep_generated: bool) -> Option<&NativeOutput> {
        self.last_success_native_outputs
            .iter()
            .find(|output| output.keep_generated == keep_generated)
            .or_else(|| {
                self.last_success_native_output
                    .as_ref()
                    .filter(|output| output.keep_generated == keep_generated)
            })
    }

    fn native_outputs_for_carry_forward(state: &State) -> Vec<NativeOutput> {
        let mut outputs = state.last_success_native_outputs.clone();
        if let Some(legacy_output) = state.last_success_native_output.clone() {
            if !outputs
                .iter()
                .any(|output| output.keep_generated == legacy_output.keep_generated)
            {
                outputs.push(legacy_output);
            }
        }
        outputs
    }
}

/// Inputs recorded with every trusted state so a later run can explain a change instead of
/// treating it as global. A missing baseline only means that change runs native.
#[derive(Debug, Clone, Default)]
pub struct Baselines {
    pub composer_lock: Option<ComposerLockSnapshot>,
    pub config_inputs: Option<BTreeMap<String, String>>,
    pub config_files: Option<crate::config_files::ConfigFilesSnapshot>,
}

pub fn state_path(root: &Path) -> PathBuf {
    root.join("var/se-updater/state.json")
}

pub fn last_decision_path(root: &Path) -> PathBuf {
    root.join("var/se-updater/last-decision.json")
}

pub fn history_path(root: &Path) -> PathBuf {
    root.join("var/se-updater/history.jsonl")
}

pub fn load_state(root: &Path) -> Result<Option<State>> {
    let path = state_path(root);
    if !path.is_file() {
        return Ok(None);
    }

    let bytes = fs::read(&path).with_path(&path)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub fn write_state(root: &Path, state: &State) -> Result<()> {
    write_json_atomic(&state_path(root), state)
}

/// Mode of state.json, last-decision.json and the history files: the deploy group may read
/// reports, other users may not. Files are created with it, never widened during a write.
pub const STATE_FILE_MODE: u32 = 0o640;

/// Opens `path` with `STATE_FILE_MODE` from creation and tightens an existing wider file.
fn open_private(path: &Path, options: &mut OpenOptions) -> Result<fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = options.mode(STATE_FILE_MODE).open(path).with_path(path)?;
    let mode = file.metadata().with_path(path)?.permissions().mode() & 0o777;
    if mode & !STATE_FILE_MODE != 0 {
        file.set_permissions(fs::Permissions::from_mode(STATE_FILE_MODE))
            .with_path(path)?;
    }
    Ok(file)
}

pub fn write_last_decision<T: Serialize>(root: &Path, decision: &T) -> Result<()> {
    write_json_atomic(&last_decision_path(root), decision)
}

/// `history.jsonl` is rotated to `history.jsonl.1` when it reaches this size before an append.
const HISTORY_ROTATE_BYTES: u64 = 5 * 1024 * 1024;

pub fn rotated_history_path(root: &Path) -> PathBuf {
    root.join("var/se-updater/history.jsonl.1")
}

pub fn append_history<T: Serialize>(root: &Path, report: &T) -> Result<()> {
    append_history_with_limit(root, report, HISTORY_ROTATE_BYTES)
}

fn append_history_with_limit<T: Serialize>(root: &Path, report: &T, rotate_at: u64) -> Result<()> {
    let path = history_path(root);
    let dir = path.parent().expect("history path has parent");
    fs::create_dir_all(dir).with_path(dir)?;

    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= rotate_at) {
        let rotated = rotated_history_path(root);
        // Losing rotation only means a larger file; never fail the run over it.
        if let Err(error) = fs::rename(&path, &rotated) {
            eprintln!(
                "warning: could not rotate {} to {}: {error}",
                path.display(),
                rotated.display()
            );
        }
    }

    let mut file = open_private(&path, OpenOptions::new().create(true).append(true))?;
    let mut line = serde_json::to_vec(report)?;
    line.push(b'\n');
    file.write_all(&line).with_path(&path)?;
    file.sync_data().with_path(&path)?;
    Ok(())
}

/// The last `limit` history entries, oldest first. Reads `history.jsonl.1` too when the
/// current file holds fewer than `limit` entries.
pub fn read_history(root: &Path, limit: usize) -> Result<Vec<serde_json::Value>> {
    let mut entries = read_history_file(&history_path(root), limit)?;
    if entries.len() < limit {
        let mut older = read_history_file(&rotated_history_path(root), limit - entries.len())?;
        older.append(&mut entries);
        entries = older;
    }
    Ok(entries)
}

fn read_history_file(path: &Path, limit: usize) -> Result<Vec<serde_json::Value>> {
    if limit == 0 || !path.is_file() {
        return Ok(Vec::new());
    }

    let text = fs::read_to_string(path).with_path(path)?;
    let mut entries = text
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(limit)
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    entries.reverse();
    Ok(entries)
}

/// Writes `value` to `path` atomically: a 0640 temp file, fsynced, renamed over the target.
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let dir = path.parent().expect("json path has parent");
    fs::create_dir_all(dir).with_path(dir)?;

    let temp_path = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(value)?;
    // A leftover temp file from a crash may have a wider mode; start fresh.
    let _ = fs::remove_file(&temp_path);
    let mut file = open_private(&temp_path, OpenOptions::new().write(true).create_new(true))?;
    file.write_all(&bytes).with_path(&temp_path)?;
    file.sync_all().with_path(&temp_path)?;
    drop(file);
    fs::rename(&temp_path, path).with_path(path)?;
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn last_decision_write_is_atomic_and_creates_parent_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        write_last_decision(root, &json!({ "ok": true })).expect("decision written");

        let path = last_decision_path(root);
        assert!(path.is_file());
        assert!(!path.with_extension("json.tmp").exists());

        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(path).expect("read decision")).expect("json");
        assert_eq!(saved, json!({ "ok": true }));
    }

    #[test]
    fn history_appends_and_reads_latest_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        append_history(root, &json!({ "run": 1 })).expect("first append");
        append_history(root, &json!({ "run": 2 })).expect("second append");
        append_history(root, &json!({ "run": 3 })).expect("third append");

        let entries = read_history(root, 2).expect("history read");
        assert_eq!(entries, vec![json!({ "run": 2 }), json!({ "run": 3 })]);
    }

    #[test]
    fn native_output_for_other_mode_is_kept_when_manifest_is_unchanged() {
        let previous = state_with_outputs("same", &[true, false]);

        let next = State::new_with_native_output(
            manifest("same"),
            None,
            output(true, "fresh keep"),
            Some(&previous),
        );

        assert_eq!(
            next.native_output_for(true).map(|o| o.stdout.as_str()),
            Some("fresh keep")
        );
        assert_eq!(
            next.native_output_for(false).map(|o| o.stdout.as_str()),
            Some("old false")
        );
    }

    #[test]
    fn native_output_for_other_mode_is_dropped_when_manifest_changes() {
        let previous = state_with_outputs("old", &[true, false]);

        let next = State::new_with_native_output(
            manifest("new"),
            None,
            output(true, "fresh keep"),
            Some(&previous),
        );

        assert!(next.native_output_for(true).is_some());
        assert!(
            next.native_output_for(false).is_none(),
            "stale output for the other mode must not survive a manifest change"
        );
    }

    #[test]
    fn selective_state_drops_other_mode_output_after_manifest_change() {
        let previous = state_with_outputs("old", &[true, false]);

        let next = State::new_after_selective(
            manifest("new"),
            None,
            output(false, "synthesized"),
            recurring_plan(),
            runtime_state(),
            Some(&previous),
        );

        assert!(next.native_output_for(true).is_none());
        assert_eq!(
            next.native_output_for(false).map(|o| o.stdout.as_str()),
            Some("synthesized")
        );
        assert!(next.last_success_recurring_plan.is_some());
    }

    #[test]
    fn quiet_native_run_keeps_the_previous_recording() {
        let previous = state_with_outputs("same", &[true, false]);

        let next = State::new_after_native(manifest("same"), None, None, Some(&previous));

        assert_eq!(
            next.native_output_for(true).map(|o| o.stdout.as_str()),
            Some("old true"),
            "a quiet run printed nothing; that must not become the replay source"
        );
        assert!(next.native_output_for(false).is_some());
    }

    #[test]
    fn quiet_native_run_without_a_usable_recording_stores_none() {
        let previous = state_with_outputs("old", &[true]);

        let next = State::new_after_native(manifest("new"), None, None, Some(&previous));
        assert!(next.native_output_for(true).is_none());

        let first = State::new_after_native(manifest("new"), None, None, None);
        assert!(first.last_success_native_outputs.is_empty());
    }

    #[test]
    fn skip_state_carries_all_outputs_forward() {
        let previous = state_with_outputs("same", &[true, false]);

        let next = State::new_after_skip(
            manifest("same"),
            None,
            recurring_plan(),
            runtime_state(),
            Some(&previous),
        );

        assert!(next.native_output_for(true).is_some());
        assert!(next.native_output_for(false).is_some());
    }

    fn state_with_outputs(manifest_hash: &str, modes: &[bool]) -> State {
        let mut state = State::new(manifest(manifest_hash), None);
        state.last_success_native_outputs = modes
            .iter()
            .map(|mode| output(*mode, &format!("old {mode}")))
            .collect();
        state
    }

    fn manifest(hash: &str) -> Manifest {
        Manifest {
            schema_version: crate::manifest::MANIFEST_SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            generated_at_unix: 0,
            root: "/tmp/magento".to_string(),
            manifest_hash: hash.to_string(),
            entries: Vec::new(),
            missing_required: Vec::new(),
            stats: crate::manifest::ManifestStats {
                entries: 0,
                missing_required: 0,
                bytes_hashed: 0,
            },
        }
    }

    fn output(keep_generated: bool, stdout: &str) -> NativeOutput {
        NativeOutput {
            keep_generated,
            stdout: stdout.to_string(),
            stderr: String::new(),
            ..Default::default()
        }
    }

    fn recurring_plan() -> RecurringPlan {
        RecurringPlan {
            schema_version: 1,
            captured_at_unix: 0,
            enabled_modules: 0,
            handlers: Vec::new(),
            summary: Default::default(),
        }
    }

    fn runtime_state() -> RecurringRuntimeState {
        RecurringRuntimeState {
            schema_version: 1,
            predicate_contract_version: 1,
            captured_at_unix: 0,
            hash: "runtime".to_string(),
            profile_payload_hash: "profiles".to_string(),
            config_inputs_hash: "config".to_string(),
            planner_contract_hash: "planner".to_string(),
            connection: crate::db::DbConnectionFingerprint {
                resource: "default".to_string(),
                database: "magento".to_string(),
                table_prefix: String::new(),
            },
            sections: Vec::new(),
        }
    }

    #[test]
    fn history_rotates_and_reads_across_both_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        for n in 0..3 {
            append_history_with_limit(root, &serde_json::json!({ "n": n }), 20).expect("append");
        }
        // Each line is 8 bytes: rotation happens before the 4th append (24 >= 20).
        append_history_with_limit(root, &serde_json::json!({ "n": 3 }), 20).expect("append");

        assert!(rotated_history_path(root).is_file());
        let current = fs::read_to_string(history_path(root)).expect("current");
        assert_eq!(current, "{\"n\":3}\n");

        let numbers = |limit| {
            read_history(root, limit)
                .expect("read")
                .iter()
                .map(|entry| entry["n"].as_i64().expect("n"))
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers(1), vec![3]);
        assert_eq!(numbers(3), vec![1, 2, 3]);
        assert_eq!(numbers(10), vec![0, 1, 2, 3]);

        // A second rotation replaces the old .1 file.
        for n in 4..7 {
            append_history_with_limit(root, &serde_json::json!({ "n": n }), 20).expect("append");
        }
        assert_eq!(numbers(10), vec![3, 4, 5, 6]);
    }

    #[test]
    fn state_json_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");

        write_state(temp.path(), &State::new(manifest("m"), None)).expect("write state");

        let mode = fs::metadata(state_path(temp.path()))
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, STATE_FILE_MODE);
    }

    #[test]
    fn reports_and_history_are_private_and_wider_files_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        // Files left by an older version with world-readable modes.
        fs::create_dir_all(root.join("var/se-updater")).expect("dir");
        for path in [last_decision_path(root), history_path(root)] {
            fs::write(&path, "").expect("old file");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).expect("chmod");
        }

        write_last_decision(root, &json!({ "n": 1 })).expect("last decision");
        append_history(root, &json!({ "n": 1 })).expect("history");
        append_history_with_limit(root, &json!({ "n": 2 }), 1).expect("rotate");

        for path in [
            last_decision_path(root),
            history_path(root),
            rotated_history_path(root),
        ] {
            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, STATE_FILE_MODE, "{}", path.display());
        }
    }
}
