use crate::db::DbState;
use crate::error::{IoContext, Result};
use crate::manifest::Manifest;
use crate::native::NativeOutput;
use crate::recurring::RecurringPlan;
use crate::recurring_runtime::RecurringRuntimeState;
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const STATE_SCHEMA_VERSION: u32 = 4;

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
        }
    }

    pub fn new_with_native_output(
        manifest: Manifest,
        db_state: Option<DbState>,
        native_output: NativeOutput,
        previous_state: Option<&State>,
    ) -> Self {
        let mut outputs = previous_state
            .map(Self::native_outputs_for_carry_forward)
            .unwrap_or_default();
        outputs.retain(|output| output.keep_generated != native_output.keep_generated);
        outputs.push(native_output);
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

pub fn write_last_decision<T: Serialize>(root: &Path, decision: &T) -> Result<()> {
    write_json_atomic(&last_decision_path(root), decision)
}

pub fn append_history<T: Serialize>(root: &Path, report: &T) -> Result<()> {
    let path = history_path(root);
    let dir = path.parent().expect("history path has parent");
    fs::create_dir_all(dir).with_path(dir)?;

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_path(&path)?;
    serde_json::to_writer(&mut file, report)?;
    file.write_all(b"\n").with_path(&path)?;
    Ok(())
}

pub fn read_history(root: &Path, limit: usize) -> Result<Vec<serde_json::Value>> {
    let path = history_path(root);
    if !path.is_file() {
        return Ok(Vec::new());
    }

    let text = fs::read_to_string(&path).with_path(&path)?;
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

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let dir = path.parent().expect("json path has parent");
    fs::create_dir_all(dir).with_path(dir)?;

    let temp_path = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(value)?;
    fs::write(&temp_path, bytes).with_path(&temp_path)?;
    fs::rename(&temp_path, path).with_path(path)?;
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
}
