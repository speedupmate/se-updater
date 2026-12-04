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

/// Shared prelude for every script (`se_updater_fail`, `se_updater_exception_message`).
pub const COMMON_PHP: &str = include_str!("../php/_common.php");

/// Shared DB connection prelude (`se_updater_connect()` and identifier helpers).
pub const CONNECT_PHP: &str = include_str!("../php/_connect.php");

/// The script as PHP receives it: `_common.php`, then `_connect.php` when asked for, then the
/// script body, with one opening tag.
pub fn assemble(script: &str, with_connect: bool) -> String {
    let body = |source: &str| source.strip_prefix("<?php").unwrap_or(source).to_string();
    let mut assembled = COMMON_PHP.to_string();
    if with_connect {
        assembled.push('\n');
        assembled.push_str(&body(CONNECT_PHP));
    }
    assembled.push('\n');
    assembled.push_str(&body(script));
    assembled
}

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

/// Environment variable naming the PHP binary (read by main only).
pub const PHP_ENV: &str = "SE_UPDATER_PHP";

/// The PHP binary for embedded scripts and native setup:upgrade. Used as argv[0] only: no
/// shell, no word splitting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpBinary {
    pub path: String,
    /// Chosen through SE_UPDATER_PHP (named in start errors).
    pub from_env: bool,
}

impl Default for PhpBinary {
    fn default() -> Self {
        Self {
            path: "php".to_string(),
            from_env: false,
        }
    }
}

impl PhpBinary {
    /// A start failure that says which binary and where it came from.
    pub fn start_error(&self, error: io::Error) -> io::Error {
        let source = if self.from_env {
            format!("PHP binary {:?} from {PHP_ENV}", self.path)
        } else {
            format!(
                "{:?} from PATH (set {PHP_ENV} to choose a binary)",
                self.path
            )
        };
        io::Error::new(error.kind(), format!("cannot start {source}: {error}"))
    }
}

static BINARY: std::sync::OnceLock<PhpBinary> = std::sync::OnceLock::new();

/// Set once by main from SE_UPDATER_PHP; until then (and in tests) `php` from PATH.
pub fn set_binary(binary: PhpBinary) {
    let _ = BINARY.set(binary);
}

pub fn binary() -> PhpBinary {
    BINARY.get().cloned().unwrap_or_default()
}

/// Runs a script with `root` as working directory and waits for it.
pub fn run(root: &Path, run: PhpRun<'_>) -> io::Result<Output> {
    run_with_binary(&binary(), root, run)
}

/// `run` with an explicit binary (tests pass a fake one without touching process state).
pub fn run_with_binary(binary: &PhpBinary, root: &Path, run: PhpRun<'_>) -> io::Result<Output> {
    let mut payload_files = Vec::with_capacity(run.payloads.len());
    for (name, contents) in run.payloads {
        payload_files.push(((*name).to_string(), PayloadFile::create(root, contents)?));
    }

    let mut command = Command::new(&binary.path);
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

    let source = assemble(run.script, run.with_connect);

    let output = spawn_with_script(command, source.as_bytes()).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound
            || error.kind() == io::ErrorKind::PermissionDenied
        {
            binary.start_error(error)
        } else {
            error
        }
    });
    drop(payload_files);
    output.map(|mut output| {
        output.stderr = strip_traces(&output.stderr, debug_enabled());
        output
    })
}

/// Separates a script's own trace (after this marker) from its error message.
const TRACE_MARKER: &str = "--- se-updater trace ---";

/// `SE_UPDATER_DEBUG=1` prints PHP stack traces to se-updater's stderr.
pub fn debug_enabled() -> bool {
    std::env::var_os("SE_UPDATER_DEBUG").is_some_and(|value| value == "1")
}

/// Removes stack traces from PHP's stderr, so they never reach error messages or reports:
/// everything after `TRACE_MARKER`, PHP's own `Stack trace:` blocks and their `#N` frames.
/// With `debug` the removed lines are printed to our stderr instead.
fn strip_traces(stderr: &[u8], debug: bool) -> Vec<u8> {
    let text = String::from_utf8_lossy(stderr);
    let (message, marked_trace) = match text.find(TRACE_MARKER) {
        Some(index) => (&text[..index], Some(&text[index..])),
        None => (&text[..], None),
    };
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for line in message.lines() {
        let frame = line
            .strip_prefix('#')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
        if line.trim_start_matches("PHP ") == "Stack trace:" || frame {
            removed.push(line);
        } else {
            kept.push(line);
        }
    }
    if debug {
        for line in removed {
            eprintln!("{line}");
        }
        if let Some(trace) = marked_trace {
            eprint!("{trace}");
        }
    }
    let mut stripped = kept.join("\n");
    if !stripped.is_empty() {
        stripped.push('\n');
    }
    stripped.into_bytes()
}

/// Spawns `command`, writes `script` to its stdin and always waits for it. When PHP stops
/// reading early (it failed before executing anything) the write fails with a broken pipe;
/// the child's own exit code and stderr are then the useful result, so they are returned.
fn spawn_with_script(mut command: Command, script: &[u8]) -> io::Result<Output> {
    let mut child = command.spawn()?;
    // PHP reads the whole script before it executes anything, so nothing is written to the
    // stdout/stderr pipes while we are still writing stdin.
    let write_result = {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin.write_all(script)
    };
    let output = child.wait_with_output()?;
    match write_result {
        Ok(()) => Ok(output),
        // The child failed on its own; its exit status and stderr say why.
        Err(_) if !output.status.success() => Ok(output),
        Err(error) => Err(error),
    }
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
        // Only the se-updater user needs to read payloads.
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|error| context(error, &path))?
        };
        // Tracked before writing, so a failed write still removes the file on drop.
        let payload = Self { path };
        file.write_all(contents.as_bytes())
            .map_err(|error| context(error, &payload.path))?;
        Ok(payload)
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

    #[test]
    fn payload_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let payload = PayloadFile::create(temp.path(), "{}").expect("payload");
        let mode = fs::metadata(&payload.path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn child_error_survives_a_broken_pipe() {
        // A "PHP" that fails before reading its script, with a script larger than the pipe.
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("echo 'PHP Fatal: cannot start' >&2; exit 3")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let script = vec![b'x'; 4 * 1024 * 1024];

        let output = spawn_with_script(command, &script).expect("child result, not EPIPE");

        assert_eq!(output.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot start"));
    }

    #[test]
    fn traces_are_removed_from_stderr() {
        let script_error = "bridge failed: RuntimeException: boom (/x.php:3)\n--- se-updater trace ---\n#0 /x.php(3): f()\n#1 {main}\n";
        assert_eq!(
            String::from_utf8(strip_traces(script_error.as_bytes(), false)).expect("utf8"),
            "bridge failed: RuntimeException: boom (/x.php:3)\n"
        );

        let fatal = "PHP Fatal error:  Uncaught Exception: boom in /x.php:3\nStack trace:\n#0 {main}\n  thrown in /x.php on line 3\n";
        let stripped = String::from_utf8(strip_traces(fatal.as_bytes(), false)).expect("utf8");
        assert!(!stripped.contains("Stack trace"), "{stripped}");
        assert!(!stripped.contains("#0"), "{stripped}");
        assert!(stripped.contains("Uncaught Exception: boom"));
        assert!(stripped.contains("thrown in /x.php on line 3"));
    }

    #[test]
    fn uncaught_php_exception_reaches_us_without_trace() {
        if !php_available() {
            eprintln!("skipping: php is not available");
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let output = run(
            temp.path(),
            PhpRun {
                script: "<?php function f() { throw new RuntimeException('boom'); } f();",
                with_connect: false,
                display_errors_stderr: true,
                env: &[],
                payloads: &[],
            },
        )
        .expect("php runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("boom"), "{stderr}");
        assert!(
            !stderr.contains("Stack trace") && !stderr.contains("#0"),
            "{stderr}"
        );
    }

    #[test]
    fn the_given_binary_is_the_one_executed() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let fake = temp.path().join("fake php");
        fs::write(&fake, "#!/bin/sh\ncat >/dev/null\necho \"fake-php $*\"\n").expect("fake");
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("chmod");
        let binary = PhpBinary {
            path: fake.to_string_lossy().to_string(),
            from_env: true,
        };

        let output = run_with_binary(
            &binary,
            temp.path(),
            PhpRun {
                script: "<?php echo 1;",
                with_connect: false,
                display_errors_stderr: true,
                env: &[],
                payloads: &[],
            },
        )
        .expect("fake runs");

        // A path with a space works: argv[0], no shell.
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "fake-php -d display_errors=stderr\n"
        );
    }

    #[test]
    fn an_unstartable_binary_names_the_variable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let binary = PhpBinary {
            path: "/nonexistent/php8.9".to_string(),
            from_env: true,
        };
        let error = run_with_binary(
            &binary,
            temp.path(),
            PhpRun {
                script: "<?php",
                with_connect: false,
                display_errors_stderr: false,
                env: &[],
                payloads: &[],
            },
        )
        .expect_err("cannot start");
        assert!(error.to_string().contains(PHP_ENV), "{error}");
        assert!(error.to_string().contains("/nonexistent/php8.9"), "{error}");
    }

    /// Every script, assembled as the runner sends it (with and without the connection
    /// prelude), passes `php -l`: a helper defined twice fails here.
    #[test]
    fn every_assembled_script_lints() {
        if !php_available() {
            eprintln!("skipping: php is not available");
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("php");
        let temp = tempfile::tempdir().expect("tempdir");
        let mut checked = 0;
        for entry in fs::read_dir(&dir).expect("php dir") {
            let path = entry.expect("entry").path();
            let name = path
                .file_name()
                .expect("name")
                .to_string_lossy()
                .to_string();
            if !name.ends_with(".php") || name.starts_with('_') {
                continue;
            }
            let script = fs::read_to_string(&path).expect("script");
            for with_connect in [false, true] {
                let file = temp.path().join(format!("{with_connect}-{name}"));
                fs::write(&file, assemble(&script, with_connect)).expect("write");
                let output = Command::new("php")
                    .arg("-l")
                    .arg(&file)
                    .output()
                    .expect("php -l");
                assert!(
                    output.status.success(),
                    "{name} (with_connect={with_connect}): {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                checked += 1;
            }
        }
        assert!(checked >= 20, "only {checked} assembled scripts checked");
    }
}
