//! The one way se-updater runs its embedded PHP scripts.
//!
//! Scripts live in `php/*.php` and are embedded with `include_str!`. The script is written to
//! the child's stdin, so its size is not bound by the argv limit (128 KB per string on Linux).
//! Payloads (JSON) are written to files under `var/se-updater/tmp/` and only their paths travel
//! in the environment, as `<NAME>_FILE`; the files are removed when the run returns.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Shared DB connection prelude (`se_updater_connect()` and helpers).
pub const CONNECT_PHP: &str = include_str!("../php/_connect.php");

#[derive(Debug, Clone, Copy)]
pub struct PhpRun<'a> {
    /// PHP source, starting with `<?php`.
    pub script: &'a str,
    /// Prepend `php/_connect.php` (scripts that open Magento's DB connection themselves).
    pub with_connect: bool,
    /// Pass `-d display_errors=stderr`, so PHP notices never mix into JSON on stdout.
    pub display_errors_stderr: bool,
    /// Small scalar values (paths, versions, hashes).
    pub env: &'a [(&'a str, &'a str)],
    /// JSON payloads: `(NAME, contents)` becomes a file whose path is in `NAME_FILE`.
    pub payloads: &'a [(&'a str, &'a str)],
}

pub fn tmp_dir(root: &Path) -> PathBuf {
    root.join("var/se-updater/tmp")
}

/// Runs a script with `root` as working directory and waits for it.
pub fn run(root: &Path, run: PhpRun<'_>) -> io::Result<Output> {
    let mut payload_files = Vec::with_capacity(run.payloads.len());
    for (name, contents) in run.payloads {
        payload_files.push(((*name).to_string(), PayloadFile::create(root, contents)?));
    }

    let mut command = Command::new("php");
    if run.display_errors_stderr {
        command.arg("-d").arg("display_errors=stderr");
    }
    command
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in run.env {
        command.env(name, value);
    }
    for (name, file) in &payload_files {
        command.env(format!("{name}_FILE"), &file.path);
    }

    let source = if run.with_connect {
        let body = run.script.strip_prefix("<?php").unwrap_or(run.script);
        std::borrow::Cow::Owned(format!("{CONNECT_PHP}\n{body}"))
    } else {
        std::borrow::Cow::Borrowed(run.script)
    };

    let mut child = command.spawn()?;
    // PHP reads the whole script before it executes anything, so nothing is written to the
    // stdout/stderr pipes while we are still writing stdin.
    {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin.write_all(source.as_bytes())?;
    }
    let output = child.wait_with_output();
    drop(payload_files);
    output
}

/// A payload file, removed on drop.
struct PayloadFile {
    path: PathBuf,
}

impl PayloadFile {
    fn create(root: &Path, contents: &str) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = tmp_dir(root);
        let context = |error: io::Error, path: &Path| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot write PHP payload file {} (is var/se-updater/tmp writable?): {error}",
                    path.display()
                ),
            )
        };
        fs::create_dir_all(&dir).map_err(|error| context(error, &dir))?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = dir.join(format!(
            "payload-{}-{nanos}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| file.write_all(contents.as_bytes()))
            .map_err(|error| context(error, &path))?;
        Ok(Self { path })
    }
}

impl Drop for PayloadFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn php_available() -> bool {
        Command::new("php").arg("-v").output().is_ok()
    }

    #[test]
    fn large_script_and_payload_pass_through_stdin_and_file() {
        if !php_available() {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        // Both exceed the 128 KB per-string limit that applied to `php -r` and env payloads.
        let payload = format!("\"{}\"", "p".repeat(200 * 1024));
        let script = format!(
            "<?php\n// {}\n$data = json_decode((string)@file_get_contents((string)getenv('SE_UPDATER_TEST_FILE')), true);\necho strlen($data), ' ', getenv('SE_UPDATER_SCALAR');\n",
            "s".repeat(200 * 1024)
        );

        let output = run(
            temp.path(),
            PhpRun {
                script: &script,
                with_connect: false,
                display_errors_stderr: true,
                env: &[("SE_UPDATER_SCALAR", "scalar")],
                payloads: &[("SE_UPDATER_TEST", &payload)],
            },
        )
        .expect("php runs");

        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "204800 scalar");
        let leftovers = fs::read_dir(tmp_dir(temp.path())).expect("tmp dir").count();
        assert_eq!(leftovers, 0, "payload files are removed");
    }

    #[test]
    fn unwritable_tmp_dir_names_the_problem() {
        let temp = tempfile::tempdir().expect("tempdir");
        // A file where the directory should be.
        fs::create_dir_all(temp.path().join("var/se-updater")).expect("dir");
        fs::write(tmp_dir(temp.path()), "not a dir").expect("file");

        let error = run(
            temp.path(),
            PhpRun {
                script: "<?php echo 1;",
                with_connect: false,
                display_errors_stderr: false,
                env: &[],
                payloads: &[("SE_UPDATER_TEST", "{}")],
            },
        )
        .expect_err("payload cannot be written");

        assert!(error.to_string().contains("var/se-updater/tmp"), "{error}");
    }
}
