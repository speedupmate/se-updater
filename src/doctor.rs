use crate::db;
use crate::lock::SetupLock;
use crate::manifest::build_manifest;
use crate::state::{load_state, state_path};
use crate::util::normalize_path;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub root: String,
    pub manifest: DoctorCheck,
    pub db_state: DoctorCheck,
    pub state: DoctorCheck,
    pub lock: DoctorCheck,
    pub runtime_writable: DoctorCheck,
    pub php_payloads: DoctorCheck,
    pub file_modes: DoctorCheck,
    pub php: DoctorCheck,
    pub manifest_hash: Option<String>,
    pub db_hash: Option<String>,
    pub state_manifest_hash: Option<String>,
    pub state_db_hash: Option<String>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub ok: bool,
    pub detail: String,
}

impl DoctorCheck {
    fn ok(detail: impl Into<String>) -> Self {
        Self {
            ok: true,
            detail: detail.into(),
        }
    }

    fn failed(detail: impl Into<String>) -> Self {
        Self {
            ok: false,
            detail: detail.into(),
        }
    }
}

pub fn run_doctor(root: &Path, require_state: bool) -> DoctorReport {
    let mut issues = Vec::new();

    let (manifest, manifest_hash) = match build_manifest(root) {
        Ok(manifest) => {
            let detail = format!(
                "{} entries, {} bytes hashed",
                manifest.stats.entries, manifest.stats.bytes_hashed
            );
            (DoctorCheck::ok(detail), Some(manifest.manifest_hash))
        }
        Err(error) => {
            let detail = error.to_string();
            issues.push(format!("manifest: {detail}"));
            (DoctorCheck::failed(detail), None)
        }
    };

    let (db_state, db_hash) = match db::read_db_state(root) {
        Ok(db_state) => {
            let detail = format!(
                "setup_module rows={}, patch_list rows={}",
                db_state.setup_module.rows, db_state.patch_list.rows
            );
            (DoctorCheck::ok(detail), Some(db_state.hash))
        }
        Err(error) => {
            let detail = error.to_string();
            issues.push(format!("db_state: {detail}"));
            (DoctorCheck::failed(detail), None)
        }
    };

    let (state, state_manifest_hash, state_db_hash) = match load_state(root) {
        Ok(Some(state)) => (
            DoctorCheck::ok("state loaded"),
            Some(state.last_success_manifest.manifest_hash),
            state.last_success_db_state.map(|db_state| db_state.hash),
        ),
        Ok(None) if require_state => {
            let detail = "state missing; run prime before enforce mode".to_string();
            issues.push(format!("state: {detail}"));
            (DoctorCheck::failed(detail), None, None)
        }
        Ok(None) => (
            DoctorCheck::ok("state missing; first run will use native fallback"),
            None,
            None,
        ),
        Err(error) => {
            let detail = error.to_string();
            issues.push(format!("state: {detail}"));
            (DoctorCheck::failed(detail), None, None)
        }
    };

    // Lock and writability checks create var/se-updater; only inside a Magento root.
    let magento_root = crate::manifest::validate_magento_root(root);
    let lock = match magento_root.as_ref().map(|()| SetupLock::try_acquire(root)) {
        Err(error) => {
            let detail = format!("not checked: {error}");
            issues.push(format!("lock: {detail}"));
            DoctorCheck::failed(detail)
        }
        Ok(result) => match result {
            Ok(Some(lock)) => DoctorCheck::ok(format!("acquired {}", normalize_path(lock.path()))),
            Ok(None) => {
                let detail = format!(
                    "busy: another se-updater run holds {}",
                    normalize_path(&crate::lock::lock_path(root))
                );
                issues.push(format!("lock: {detail}"));
                DoctorCheck::failed(detail)
            }
            Err(error) => {
                let detail = error.to_string();
                issues.push(format!("lock: {detail}"));
                DoctorCheck::failed(detail)
            }
        },
    };

    let runtime_writable = match &magento_root {
        Ok(()) => check_runtime_writable(root, &mut issues),
        Err(error) => {
            let detail = format!("not checked: {error}");
            issues.push(format!("runtime_writable: {detail}"));
            DoctorCheck::failed(detail)
        }
    };
    let php_payloads = check_php_payloads(root, &mut issues);
    let file_modes = check_file_modes(root, &mut issues);
    let php = check_php(&mut issues);
    let ok = issues.is_empty();

    DoctorReport {
        ok,
        root: normalize_path(root),
        manifest,
        db_state,
        state,
        lock,
        runtime_writable,
        php_payloads,
        file_modes,
        php,
        manifest_hash,
        db_hash,
        state_manifest_hash,
        state_db_hash,
        issues,
    }
}

/// The PHP binary se-updater runs (SE_UPDATER_PHP or `php`) and its version line.
fn check_php(issues: &mut Vec<String>) -> DoctorCheck {
    let binary = crate::php::binary();
    match std::process::Command::new(&binary.path).arg("-v").output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            DoctorCheck::ok(format!("{} ({version})", binary.path))
        }
        Ok(output) => {
            let message = format!("{} -v exited with {:?}", binary.path, output.status.code());
            issues.push(message.clone());
            DoctorCheck {
                ok: false,
                detail: message,
            }
        }
        Err(error) => {
            let message = binary.start_error(error).to_string();
            issues.push(message.clone());
            DoctorCheck {
                ok: false,
                detail: message,
            }
        }
    }
}

/// State and report files readable by other users (written by an older version; the next
/// write tightens them).
fn check_file_modes(root: &Path, issues: &mut Vec<String>) -> DoctorCheck {
    use std::os::unix::fs::PermissionsExt;
    let open = [
        crate::state::state_path(root),
        crate::state::last_decision_path(root),
        crate::state::history_path(root),
        crate::state::rotated_history_path(root),
    ]
    .into_iter()
    .filter(|path| {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o007 != 0)
    })
    .map(|path| path.display().to_string())
    .collect::<Vec<_>>();
    if open.is_empty() {
        return DoctorCheck::ok("state and report files are not readable by others");
    }
    let message = format!(
        "readable by other users (tightened on the next write, or chmod 0640): {}",
        open.join(", ")
    );
    issues.push(message.clone());
    DoctorCheck {
        ok: false,
        detail: message,
    }
}

/// Payload files older than this are left over from a crashed run, not from a running one.
const STALE_PAYLOAD_AGE: std::time::Duration = std::time::Duration::from_secs(600);

fn check_php_payloads(root: &Path, issues: &mut Vec<String>) -> DoctorCheck {
    let dir = crate::php::tmp_dir(root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return DoctorCheck::ok("no PHP payload files");
    };
    let stale = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("payload-"))
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE_PAYLOAD_AGE)
        })
        .count();
    if stale == 0 {
        DoctorCheck::ok("no stale PHP payload files")
    } else {
        let message = format!(
            "{stale} stale PHP payload file(s) in {} (left by an interrupted run; safe to delete)",
            dir.display()
        );
        issues.push(message.clone());
        DoctorCheck {
            ok: false,
            detail: message,
        }
    }
}

fn check_runtime_writable(root: &Path, issues: &mut Vec<String>) -> DoctorCheck {
    let path = state_path(root);
    let Some(dir) = path.parent() else {
        let detail = "state path has no parent".to_string();
        issues.push(format!("runtime_writable: {detail}"));
        return DoctorCheck::failed(detail);
    };

    if let Err(error) = fs::create_dir_all(dir) {
        let detail = format!("cannot create {}: {error}", normalize_path(dir));
        issues.push(format!("runtime_writable: {detail}"));
        return DoctorCheck::failed(detail);
    }

    let probe = dir.join(".write-test.tmp");
    if let Err(error) = fs::write(&probe, b"ok") {
        let detail = format!("cannot write {}: {error}", normalize_path(&probe));
        issues.push(format!("runtime_writable: {detail}"));
        return DoctorCheck::failed(detail);
    }

    if let Err(error) = fs::remove_file(&probe) {
        let detail = format!("cannot remove {}: {error}", normalize_path(&probe));
        issues.push(format!("runtime_writable: {detail}"));
        return DoctorCheck::failed(detail);
    }

    DoctorCheck::ok(format!("writable {}", normalize_path(dir)))
}
