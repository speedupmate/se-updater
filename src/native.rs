use crate::error::{Error, Result};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub struct NativeUpgrade {
    pub keep_generated: bool,
    pub extra_args: Vec<String>,
}

impl NativeUpgrade {
    pub fn has_extra_args(&self) -> bool {
        !self.extra_args.is_empty()
    }

    pub fn command_preview(&self) -> Vec<String> {
        let mut command = vec![
            "php".to_string(),
            "bin/magento".to_string(),
            "setup:upgrade".to_string(),
        ];
        if self.keep_generated {
            command.push("--keep-generated".to_string());
        }
        command.extend(self.extra_args.clone());
        command
    }
}

pub fn run_native_upgrade(root: &Path, upgrade: &NativeUpgrade) -> Result<()> {
    let preview = upgrade.command_preview();
    let mut command = Command::new(&preview[0]);
    command
        .args(&preview[1..])
        .current_dir(root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let status = command.status().map_err(Error::NativeStart)?;
    if status.success() {
        return Ok(());
    }

    Err(Error::NativeExit(status.code().unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_preview_includes_keep_generated_before_extra_args() {
        let upgrade = NativeUpgrade {
            keep_generated: true,
            extra_args: vec!["--no-interaction".to_string()],
        };

        assert_eq!(
            upgrade.command_preview(),
            vec![
                "php",
                "bin/magento",
                "setup:upgrade",
                "--keep-generated",
                "--no-interaction"
            ]
        );
        assert!(upgrade.has_extra_args());
    }

    #[test]
    fn no_extra_args_is_safe_for_skip_gate() {
        let upgrade = NativeUpgrade {
            keep_generated: false,
            extra_args: Vec::new(),
        };

        assert!(!upgrade.has_extra_args());
    }
}
