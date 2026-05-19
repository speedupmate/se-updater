use crate::error::{Error, Result};
use crate::util::normalize_path;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

const CLEANUP_TARGETS: &[&str] = &[
    "generated/code",
    "generated/metadata",
    "pub/static",
    "var/view_preprocessed/pub/static",
];

#[derive(Debug, Clone, Default)]
pub struct CleanupOutput {
    pub messages: Vec<String>,
}

pub fn run_skip_side_effects(root: &Path, keep_generated: bool) -> Result<CleanupOutput> {
    flush_config_and_clean_caches(root)?;

    if keep_generated {
        return Ok(CleanupOutput::default());
    }

    Ok(clean_generated_files(root))
}

fn flush_config_and_clean_caches(root: &Path) -> Result<()> {
    let script = r#"
require 'app/bootstrap.php';
$bootstrap = \Magento\Framework\App\Bootstrap::create(BP, $_SERVER);
$objectManager = $bootstrap->getObjectManager();
$cacheManager = $objectManager->get(\Magento\Framework\App\Cache\Manager::class);
// Native setup:upgrade flushes config and then cleans all available types. In the
// skip path, module/config inputs are already proven unchanged, so resolving the
// type list before flushing config avoids an unnecessary config rebuild while
// cleaning the same type set.
$types = $cacheManager->getAvailableTypes();
$cacheManager->flush([\Magento\Framework\App\Cache\Type\Config::TYPE_IDENTIFIER]);
$cacheManager->clean($types);
"#;

    let output = Command::new("php")
        .arg("-r")
        .arg(script)
        .current_dir(root)
        .output()
        .map_err(Error::CacheMaintenanceStart)?;

    if output.status.success() {
        return Ok(());
    }

    Err(Error::CacheMaintenanceExit {
        code: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn clean_generated_files(root: &Path) -> CleanupOutput {
    let mut output = CleanupOutput::default();
    for relative in CLEANUP_TARGETS {
        empty_dir(root.join(relative), &mut output.messages);
    }
    output
}

fn empty_dir(path: PathBuf, messages: &mut Vec<String>) {
    let entries = match fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            messages.push(format!(
                "The directory '{}' doesn't exist - skipping cleanup",
                ensure_trailing_slash(&normalize_path(&path))
            ));
            return;
        }
        Err(error) => {
            messages.push(format!(
                "Unable to inspect cleanup directory '{}': {}",
                normalize_path(&path),
                error
            ));
            return;
        }
    };

    let mut children = entries
        .filter_map(std::result::Result::ok)
        .collect::<Vec<_>>();
    children.sort_by_key(|entry| entry.file_name());

    for child in children {
        let name = child.file_name();
        let name = name.to_string_lossy();
        if name == "." || name == ".." || name.starts_with('.') {
            continue;
        }

        let child_path = child.path();
        messages.push(normalize_path(&child_path));
        let result = match child.file_type() {
            Ok(file_type) if file_type.is_dir() => fs::remove_dir_all(&child_path),
            Ok(_) => fs::remove_file(&child_path),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            messages.push(format!(
                "Unable to remove '{}': {}",
                normalize_path(&child_path),
                error
            ));
        }
    }
}

fn ensure_trailing_slash(path: &str) -> String {
    if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_removes_non_hidden_direct_children_and_reports_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("generated/code/Vendor/Module")).expect("generated code");
        fs::write(root.join("generated/code/File.php"), b"php").expect("file");
        fs::write(root.join("generated/code/.htaccess"), b"deny").expect("hidden file");
        fs::create_dir_all(root.join("generated/metadata")).expect("metadata");
        fs::create_dir_all(root.join("pub/static/frontend")).expect("static");
        fs::create_dir_all(root.join("var/view_preprocessed/pub/static/adminhtml"))
            .expect("view preprocessed");

        let output = clean_generated_files(root);

        assert!(!root.join("generated/code/Vendor").exists());
        assert!(!root.join("generated/code/File.php").exists());
        assert!(root.join("generated/code/.htaccess").exists());
        assert!(!root.join("pub/static/frontend").exists());
        assert!(!root
            .join("var/view_preprocessed/pub/static/adminhtml")
            .exists());
        assert!(output
            .messages
            .iter()
            .any(|message| message.ends_with("/generated/code/File.php")));
        assert!(output
            .messages
            .iter()
            .any(|message| message.ends_with("/generated/code/Vendor")));
    }
}
