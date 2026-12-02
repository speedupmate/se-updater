use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone)]
pub struct NativeUpgrade {
    pub keep_generated: bool,
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NativeOutput {
    pub keep_generated: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Copy)]
enum StreamTarget {
    Stdout,
    Stderr,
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

/// Environment variable set on the native child so a Magento CLI companion that routes
/// `setup:upgrade` to se-updater steps aside and Magento's own command runs.
pub const NATIVE_GUARD_ENV: &str = "SE_UPDATER_NATIVE";

fn native_command(root: &Path, upgrade: &NativeUpgrade) -> Command {
    let preview = upgrade.command_preview();
    let mut command = Command::new(&preview[0]);
    command
        .args(&preview[1..])
        .current_dir(root)
        .env(NATIVE_GUARD_ENV, "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

pub fn run_native_upgrade(root: &Path, upgrade: &NativeUpgrade) -> Result<NativeOutput> {
    let mut command = native_command(root, upgrade);

    let mut child = command.spawn().map_err(Error::NativeStart)?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let stdout_thread = stream_pipe(stdout, StreamTarget::Stdout);
    let stderr_thread = stream_pipe(stderr, StreamTarget::Stderr);

    let status = child.wait().map_err(Error::NativeStart)?;
    let stdout = join_stream(stdout_thread)?;
    let stderr = join_stream(stderr_thread)?;
    let native_output = NativeOutput {
        keep_generated: upgrade.keep_generated,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    };

    if status.success() {
        return Ok(native_output);
    }

    Err(Error::NativeExit(status.code().unwrap_or(1)))
}

fn stream_pipe<R>(mut reader: R, target: StreamTarget) -> JoinHandle<io::Result<Vec<u8>>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut captured = Vec::new();
        let mut buffer = [0u8; 8192];

        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            captured.extend_from_slice(chunk);
            match target {
                StreamTarget::Stdout => {
                    let mut stdout = io::stdout().lock();
                    let _ = stdout.write_all(chunk);
                    let _ = stdout.flush();
                }
                StreamTarget::Stderr => {
                    let mut stderr = io::stderr().lock();
                    let _ = stderr.write_all(chunk);
                    let _ = stderr.flush();
                }
            }
        }

        Ok(captured)
    })
}

fn join_stream(handle: JoinHandle<io::Result<Vec<u8>>>) -> Result<Vec<u8>> {
    match handle.join() {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(Error::NativeStream(error)),
        Err(_) => Err(Error::NativeStreamThread),
    }
}

pub fn replay_native_output(output: &NativeOutput) {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let _ = stdout.write_all(output.stdout.as_bytes());
    let _ = stdout.flush();
    let _ = stderr.write_all(output.stderr.as_bytes());
    let _ = stderr.flush();
}

pub fn replay_native_output_with_cleanup(output: &NativeOutput, cleanup_messages: &[String]) {
    if !output.keep_generated {
        if let Some((prefix, tail)) = split_cleanup_section(&output.stdout) {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(prefix.as_bytes());
            let _ = stdout.write_all(b"File system cleanup:\n");
            for message in cleanup_messages {
                let _ = stdout.write_all(message.as_bytes());
                let _ = stdout.write_all(b"\n");
            }
            let _ = stdout.write_all(tail.as_bytes());
            let _ = stdout.flush();

            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(output.stderr.as_bytes());
            let _ = stderr.flush();
            return;
        }
    }

    replay_native_output(output);
}

fn split_cleanup_section(stdout: &str) -> Option<(&str, &str)> {
    let cleanup_marker = "File system cleanup:\n";
    let modules_marker = "Updating modules:\n";
    let cleanup_start = stdout.find(cleanup_marker)?;
    let modules_start = stdout[cleanup_start..].find(modules_marker)? + cleanup_start;
    Some((&stdout[..cleanup_start], &stdout[modules_start..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_child_carries_loop_guard() {
        let command = native_command(
            Path::new("/tmp"),
            &NativeUpgrade {
                keep_generated: true,
                extra_args: Vec::new(),
            },
        );

        let guard = command
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new(NATIVE_GUARD_ENV))
            .and_then(|(_, value)| value);
        assert_eq!(guard, Some(std::ffi::OsStr::new("1")));
        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(args, ["bin/magento", "setup:upgrade", "--keep-generated"]);
    }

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

    #[test]
    fn split_cleanup_section_keeps_prefix_and_module_tail() {
        let stdout = "[SUCCESS]: Cache types config flushed successfully\n\
[SUCCESS]: Cache cleared successfully\n\
File system cleanup:\n\
/old/generated/code/Foo\n\
Updating modules:\n\
Schema creation/updates:\n";

        let (prefix, tail) = split_cleanup_section(stdout).expect("cleanup section");

        assert_eq!(
            prefix,
            "[SUCCESS]: Cache types config flushed successfully\n[SUCCESS]: Cache cleared successfully\n"
        );
        assert_eq!(tail, "Updating modules:\nSchema creation/updates:\n");
    }
}
