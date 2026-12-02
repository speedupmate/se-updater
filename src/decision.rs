use crate::db::DbState;
use crate::manifest::{Manifest, ManifestEntry};
use crate::state::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    pub action: DecisionAction,
    pub reason: DecisionReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_action: Option<DecisionAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_reason: Option<DecisionReason>,
    pub manifest_hash: String,
    pub state_manifest_hash: Option<String>,
    pub file_manifest_match: bool,
    pub db_hash: Option<String>,
    pub state_db_hash: Option<String>,
    pub db_state_match: Option<bool>,
    pub db_error: Option<String>,
    pub changes: ManifestDiff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionAction {
    Skip,
    NativeFallback,
    MonitorOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionReason {
    ManifestMatch,
    ManifestMissing,
    ManifestChanged,
    StateInvalid,
    RequiredInputMissing,
    DbStateMissing,
    DbStateChanged,
    DbVerificationFailed,
    ForceNative,
    MonitorMode,
    UnsupportedNativeArgs,
    RecurringSetupPresent,
    /// The manifest changed only through a composer.lock change explained package by package.
    ManifestChangeExplained,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManifestDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub missing_required_added: Vec<String>,
    pub missing_required_removed: Vec<String>,
}

impl ManifestDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && self.missing_required_added.is_empty()
            && self.missing_required_removed.is_empty()
    }
}

pub fn evaluate(
    manifest: &Manifest,
    state: Option<&State>,
    current_db: Option<&DbState>,
    db_error: Option<String>,
) -> Decision {
    let db_hash = current_db.map(|db_state| db_state.hash.clone());

    let Some(state) = state else {
        return Decision {
            action: DecisionAction::NativeFallback,
            reason: DecisionReason::ManifestMissing,
            would_action: None,
            would_reason: None,
            manifest_hash: manifest.manifest_hash.clone(),
            state_manifest_hash: None,
            file_manifest_match: false,
            db_hash,
            state_db_hash: None,
            db_state_match: None,
            db_error,
            changes: ManifestDiff::default(),
        };
    };

    let previous = &state.last_success_manifest;
    let changes = diff_manifests(previous, manifest);
    let file_manifest_match = previous.manifest_hash == manifest.manifest_hash;
    let state_manifest_hash = Some(previous.manifest_hash.clone());
    let state_db_hash = state
        .last_success_db_state
        .as_ref()
        .map(|db_state| db_state.hash.clone());

    if !manifest.missing_required.is_empty() {
        return Decision {
            action: DecisionAction::NativeFallback,
            reason: DecisionReason::RequiredInputMissing,
            would_action: None,
            would_reason: None,
            manifest_hash: manifest.manifest_hash.clone(),
            state_manifest_hash,
            file_manifest_match,
            db_hash,
            state_db_hash,
            db_state_match: None,
            db_error,
            changes,
        };
    }

    if !file_manifest_match {
        return Decision {
            action: DecisionAction::NativeFallback,
            reason: DecisionReason::ManifestChanged,
            would_action: None,
            would_reason: None,
            manifest_hash: manifest.manifest_hash.clone(),
            state_manifest_hash,
            file_manifest_match,
            db_hash,
            state_db_hash,
            db_state_match: None,
            db_error,
            changes,
        };
    }

    let Some(previous_db) = state.last_success_db_state.as_ref() else {
        return Decision {
            action: DecisionAction::NativeFallback,
            reason: DecisionReason::DbStateMissing,
            would_action: None,
            would_reason: None,
            manifest_hash: manifest.manifest_hash.clone(),
            state_manifest_hash,
            file_manifest_match,
            db_hash,
            state_db_hash,
            db_state_match: None,
            db_error,
            changes,
        };
    };

    let Some(current_db) = current_db else {
        return Decision {
            action: DecisionAction::NativeFallback,
            reason: DecisionReason::DbVerificationFailed,
            would_action: None,
            would_reason: None,
            manifest_hash: manifest.manifest_hash.clone(),
            state_manifest_hash,
            file_manifest_match,
            db_hash,
            state_db_hash,
            db_state_match: None,
            db_error,
            changes,
        };
    };

    let db_state_match = previous_db.hash == current_db.hash;
    if db_state_match {
        Decision {
            action: DecisionAction::Skip,
            reason: DecisionReason::ManifestMatch,
            would_action: None,
            would_reason: None,
            manifest_hash: manifest.manifest_hash.clone(),
            state_manifest_hash,
            file_manifest_match,
            db_hash,
            state_db_hash,
            db_state_match: Some(true),
            db_error,
            changes,
        }
    } else {
        Decision {
            action: DecisionAction::NativeFallback,
            reason: DecisionReason::DbStateChanged,
            would_action: None,
            would_reason: None,
            manifest_hash: manifest.manifest_hash.clone(),
            state_manifest_hash,
            file_manifest_match,
            db_hash,
            state_db_hash,
            db_state_match: Some(false),
            db_error,
            changes,
        }
    }
}

pub fn state_invalid(
    manifest: &Manifest,
    current_db: Option<&DbState>,
    db_error: Option<String>,
) -> Decision {
    Decision {
        action: DecisionAction::NativeFallback,
        reason: DecisionReason::StateInvalid,
        would_action: None,
        would_reason: None,
        manifest_hash: manifest.manifest_hash.clone(),
        state_manifest_hash: None,
        file_manifest_match: false,
        db_hash: current_db.map(|db_state| db_state.hash.clone()),
        state_db_hash: None,
        db_state_match: None,
        db_error,
        changes: ManifestDiff::default(),
    }
}

pub fn forced_native(
    manifest: &Manifest,
    state: Option<&State>,
    current_db: Option<&DbState>,
    db_error: Option<String>,
) -> Decision {
    Decision {
        action: DecisionAction::NativeFallback,
        reason: DecisionReason::ForceNative,
        would_action: None,
        would_reason: None,
        manifest_hash: manifest.manifest_hash.clone(),
        state_manifest_hash: state.map(|state| state.last_success_manifest.manifest_hash.clone()),
        file_manifest_match: state
            .map(|state| state.last_success_manifest.manifest_hash == manifest.manifest_hash)
            .unwrap_or(false),
        db_hash: current_db.map(|db_state| db_state.hash.clone()),
        state_db_hash: state
            .and_then(|state| state.last_success_db_state.as_ref())
            .map(|db_state| db_state.hash.clone()),
        db_state_match: match (
            state.and_then(|state| state.last_success_db_state.as_ref()),
            current_db,
        ) {
            (Some(previous_db), Some(current_db)) => Some(previous_db.hash == current_db.hash),
            _ => None,
        },
        db_error,
        changes: state
            .map(|state| diff_manifests(&state.last_success_manifest, manifest))
            .unwrap_or_default(),
    }
}

pub fn unsupported_native_args(
    manifest: &Manifest,
    state: Option<&State>,
    current_db: Option<&DbState>,
    db_error: Option<String>,
) -> Decision {
    let mut decision = forced_native(manifest, state, current_db, db_error);
    decision.reason = DecisionReason::UnsupportedNativeArgs;
    decision
}

#[cfg(test)]
pub fn monitor_only(
    manifest: &Manifest,
    state: Option<&State>,
    current_db: Option<&DbState>,
    db_error: Option<String>,
) -> Decision {
    monitor_decision(evaluate(manifest, state, current_db, db_error))
}

pub fn monitor_decision(mut decision: Decision) -> Decision {
    let would_action = decision.action;
    let would_reason = decision.reason;
    decision.action = DecisionAction::MonitorOnly;
    decision.reason = DecisionReason::MonitorMode;
    decision.would_action = Some(would_action);
    decision.would_reason = Some(would_reason);
    decision
}

/// Turns a manifest change that the changed-run planner fully explained (no setup work) into a
/// skip. The caller must still pass the recurring gate and must not reuse a cached plan.
pub fn explained_change_skip(mut decision: Decision) -> Decision {
    decision.action = DecisionAction::Skip;
    decision.reason = DecisionReason::ManifestChangeExplained;
    decision
}

pub fn recurring_setup_required(mut decision: Decision) -> Decision {
    decision.action = DecisionAction::NativeFallback;
    decision.reason = DecisionReason::RecurringSetupPresent;
    decision
}

pub fn diff_manifests(previous: &Manifest, current: &Manifest) -> ManifestDiff {
    let previous_entries = entry_map(&previous.entries);
    let current_entries = entry_map(&current.entries);

    let mut diff = ManifestDiff::default();

    for path in current_entries.keys() {
        match previous_entries.get(path) {
            None => diff.added.push(path.clone()),
            Some(previous_entry) => {
                let current_entry = current_entries.get(path).expect("key exists");
                if previous_entry.blake3 != current_entry.blake3
                    || previous_entry.kind != current_entry.kind
                    || previous_entry.size != current_entry.size
                {
                    diff.changed.push(path.clone());
                }
            }
        }
    }

    for path in previous_entries.keys() {
        if !current_entries.contains_key(path) {
            diff.removed.push(path.clone());
        }
    }

    for missing in &current.missing_required {
        if !previous.missing_required.contains(missing) {
            diff.missing_required_added.push(missing.clone());
        }
    }

    for missing in &previous.missing_required {
        if !current.missing_required.contains(missing) {
            diff.missing_required_removed.push(missing.clone());
        }
    }

    diff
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
    use crate::db::{DbConnectionFingerprint, DbTableSnapshot};
    use crate::manifest::ManifestStats;

    #[test]
    fn matching_manifest_and_db_state_can_skip() {
        let manifest = manifest("manifest-a");
        let db_state = db_state("db-a");
        let state = State::new(manifest.clone(), Some(db_state.clone()));

        let decision = evaluate(&manifest, Some(&state), Some(&db_state), None);

        assert_eq!(decision.action, DecisionAction::Skip);
        assert_eq!(decision.reason, DecisionReason::ManifestMatch);
        assert_eq!(decision.db_state_match, Some(true));
    }

    #[test]
    fn matching_manifest_with_changed_db_state_falls_back() {
        let manifest = manifest("manifest-a");
        let state = State::new(manifest.clone(), Some(db_state("db-a")));
        let current_db = db_state("db-b");

        let decision = evaluate(&manifest, Some(&state), Some(&current_db), None);

        assert_eq!(decision.action, DecisionAction::NativeFallback);
        assert_eq!(decision.reason, DecisionReason::DbStateChanged);
        assert_eq!(decision.db_state_match, Some(false));
    }

    #[test]
    fn matching_manifest_without_stored_db_state_falls_back() {
        let manifest = manifest("manifest-a");
        let state = State::new(manifest.clone(), None);
        let current_db = db_state("db-a");

        let decision = evaluate(&manifest, Some(&state), Some(&current_db), None);

        assert_eq!(decision.action, DecisionAction::NativeFallback);
        assert_eq!(decision.reason, DecisionReason::DbStateMissing);
    }

    #[test]
    fn invalid_state_falls_back_without_state_hash() {
        let manifest = manifest("manifest-a");
        let current_db = db_state("db-a");

        let decision = state_invalid(&manifest, Some(&current_db), None);

        assert_eq!(decision.action, DecisionAction::NativeFallback);
        assert_eq!(decision.reason, DecisionReason::StateInvalid);
        assert_eq!(decision.state_manifest_hash, None);
        assert!(!decision.file_manifest_match);
        assert_eq!(decision.db_hash.as_deref(), Some("db-a"));
    }

    #[test]
    fn matching_manifest_with_db_probe_failure_falls_back() {
        let manifest = manifest("manifest-a");
        let db_state = db_state("db-a");
        let state = State::new(manifest.clone(), Some(db_state));

        let decision = evaluate(
            &manifest,
            Some(&state),
            None,
            Some("db unavailable".to_string()),
        );

        assert_eq!(decision.action, DecisionAction::NativeFallback);
        assert_eq!(decision.reason, DecisionReason::DbVerificationFailed);
        assert_eq!(decision.db_error.as_deref(), Some("db unavailable"));
    }

    #[test]
    fn recurring_setup_gate_can_force_native_after_inputs_match() {
        let manifest = manifest("manifest-a");
        let db_state = db_state("db-a");
        let state = State::new(manifest.clone(), Some(db_state.clone()));

        let decision = evaluate(&manifest, Some(&state), Some(&db_state), None);
        assert_eq!(decision.action, DecisionAction::Skip);
        assert_eq!(decision.reason, DecisionReason::ManifestMatch);

        let gated = recurring_setup_required(decision);

        assert_eq!(gated.action, DecisionAction::NativeFallback);
        assert_eq!(gated.reason, DecisionReason::RecurringSetupPresent);
        assert!(gated.file_manifest_match);
        assert_eq!(gated.db_state_match, Some(true));
    }

    #[test]
    fn monitor_mode_never_skips_even_when_inputs_match() {
        let manifest = manifest("manifest-a");
        let db_state = db_state("db-a");
        let state = State::new(manifest.clone(), Some(db_state.clone()));

        let decision = monitor_only(&manifest, Some(&state), Some(&db_state), None);

        assert_eq!(decision.action, DecisionAction::MonitorOnly);
        assert_eq!(decision.reason, DecisionReason::MonitorMode);
        assert_eq!(decision.would_action, Some(DecisionAction::Skip));
        assert_eq!(decision.would_reason, Some(DecisionReason::ManifestMatch));
        assert_eq!(decision.db_state_match, Some(true));
    }

    #[test]
    fn forced_native_never_skips_and_does_not_need_current_db() {
        let manifest = manifest("manifest-a");
        let db_state = db_state("db-a");
        let state = State::new(manifest.clone(), Some(db_state));

        let decision = forced_native(
            &manifest,
            Some(&state),
            None,
            Some("not checked".to_string()),
        );

        assert_eq!(decision.action, DecisionAction::NativeFallback);
        assert_eq!(decision.reason, DecisionReason::ForceNative);
        assert_eq!(decision.db_state_match, None);
        assert_eq!(decision.db_error.as_deref(), Some("not checked"));
    }

    #[test]
    fn unsupported_native_args_never_skip() {
        let manifest = manifest("manifest-a");
        let db_state = db_state("db-a");
        let state = State::new(manifest.clone(), Some(db_state.clone()));

        let decision = unsupported_native_args(&manifest, Some(&state), Some(&db_state), None);

        assert_eq!(decision.action, DecisionAction::NativeFallback);
        assert_eq!(decision.reason, DecisionReason::UnsupportedNativeArgs);
        assert!(decision.file_manifest_match);
        assert_eq!(decision.db_state_match, Some(true));
    }

    fn manifest(hash: &str) -> Manifest {
        Manifest {
            schema_version: 1,
            tool_version: "test".to_string(),
            generated_at_unix: 1,
            root: "/tmp/magento".to_string(),
            manifest_hash: hash.to_string(),
            entries: Vec::new(),
            missing_required: Vec::new(),
            stats: ManifestStats {
                entries: 0,
                missing_required: 0,
                bytes_hashed: 0,
            },
        }
    }

    fn db_state(hash: &str) -> DbState {
        DbState {
            schema_version: 1,
            captured_at_unix: 1,
            hash: hash.to_string(),
            connection: DbConnectionFingerprint {
                resource: "default".to_string(),
                database: "magento".to_string(),
                table_prefix: "".to_string(),
            },
            setup_module: DbTableSnapshot {
                table: "setup_module".to_string(),
                rows: 1,
                hash: format!("{hash}-setup"),
            },
            patch_list: DbTableSnapshot {
                table: "patch_list".to_string(),
                rows: 1,
                hash: format!("{hash}-patches"),
            },
        }
    }
}
