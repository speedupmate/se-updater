use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone)]
pub struct NativeUpgrade {
    /// PHP binary for `bin/magento` (SE_UPDATER_PHP, else `php`).
    pub php: crate::php::PhpBinary,
    pub keep_generated: bool,
    /// Ask Magento for ANSI colours (`--ansi`); it cannot detect our terminal through the pipe.
    pub color: bool,
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NativeOutput {
    pub keep_generated: bool,
    /// Plain text: input for output parity checks and synthesis.
    pub stdout: String,
    pub stderr: String,
    /// The recorded output with Magento's ANSI colours, when the native run was coloured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_ansi: Option<String>,
}

impl NativeOutput {
    /// Builds a snapshot from raw captured bytes, keeping a coloured copy only if colour codes
    /// are present.
    pub fn from_captured(keep_generated: bool, stdout: &[u8], stderr: &[u8]) -> Self {
        let stdout = String::from_utf8_lossy(stdout).into_owned();
        let stderr = String::from_utf8_lossy(stderr).into_owned();
        let coloured = |raw: &String| raw.contains('\u{1b}').then(|| raw.clone());
        Self {
            keep_generated,
            stdout_ansi: coloured(&stdout),
            stderr_ansi: coloured(&stderr),
            stdout: strip_ansi(&stdout),
            stderr: strip_ansi(&stderr),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum StreamTarget {
    Stdout,
    Stderr,
}

/// How an argument passed after `--` affects the run. Exact token match only; keep the list in
/// step with the companion's `SUPPORTED_OPTION_TOKENS` (magento2-spmt-se-updater).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeArgClass {
    /// Does not change what setup:upgrade does or prints: `-n`, `--no-interaction`.
    Neutral,
    /// Verbosity; Magento's setup:upgrade output does not depend on it.
    Verbosity,
    /// `--ansi`: colour on. Mapped to the colour mode, not passed on.
    Ansi,
    /// `--no-ansi`: colour off. Mapped to the colour mode, not passed on.
    NoAnsi,
    /// Quiet: setup work is the same, stdout is empty.
    Quiet,
    /// Anything else: only Magento's own command can honour it, so the run goes native.
    Unsupported,
}

pub fn classify_native_arg(arg: &str) -> NativeArgClass {
    match arg {
        "-n" | "--no-interaction" => NativeArgClass::Neutral,
        "-v" | "-vv" | "-vvv" | "--verbose" => NativeArgClass::Verbosity,
        "--ansi" => NativeArgClass::Ansi,
        "--no-ansi" => NativeArgClass::NoAnsi,
        "-q" | "--quiet" | "--silent" => NativeArgClass::Quiet,
        _ => NativeArgClass::Unsupported,
    }
}

/// Removes `--ansi` / `--no-ansi` from the native args and applies them to the colour mode
/// (the last one wins). The native runner adds its own `--ansi` when colour is on.
pub fn apply_colour_args(color: bool, args: Vec<String>) -> (bool, Vec<String>) {
    let mut color = color;
    let mut kept = Vec::with_capacity(args.len());
    for arg in args {
        match classify_native_arg(&arg) {
            NativeArgClass::Ansi => color = true,
            NativeArgClass::NoAnsi => color = false,
            _ => kept.push(arg),
        }
    }
    (color, kept)
}

/// True when the native args ask for no output (`-q`, `--quiet`, `--silent`).
pub fn is_quiet(args: &[String]) -> bool {
    args.iter()
        .any(|arg| classify_native_arg(arg) == NativeArgClass::Quiet)
}

impl NativeUpgrade {
    /// True when an argument after `--` is one only Magento's own command can honour.
    pub fn has_unsupported_args(&self) -> bool {
        self.extra_args
            .iter()
            .any(|arg| classify_native_arg(arg) == NativeArgClass::Unsupported)
    }

    /// True when the run must not write Magento's output to stdout (`-q`, `--quiet`,
    /// `--silent`). Decided from the arguments, never from an empty capture.
    pub fn is_quiet(&self) -> bool {
        is_quiet(&self.extra_args)
    }

    pub fn command_preview(&self) -> Vec<String> {
        let mut command = vec![
            self.php.path.clone(),
            "bin/magento".to_string(),
            "setup:upgrade".to_string(),
        ];
        if self.keep_generated {
            command.push("--keep-generated".to_string());
        }
        if self.color {
            command.push("--ansi".to_string());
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

    let mut child = command
        .spawn()
        .map_err(|error| Error::NativeStart(upgrade.php.start_error(error)))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let stdout_thread = stream_pipe(stdout, StreamTarget::Stdout);
    let stderr_thread = stream_pipe(stderr, StreamTarget::Stderr);

    let status = child.wait().map_err(Error::NativeStart)?;
    let stdout = join_stream(stdout_thread)?;
    let stderr = join_stream(stderr_thread)?;
    let native_output = NativeOutput::from_captured(upgrade.keep_generated, &stdout, &stderr);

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

pub fn replay_native_output(output: &NativeOutput, color: bool) {
    let (stdout_text, stderr_text) = replay_text(output, color);
    write_replay(&stdout_text, &stderr_text);
}

pub fn replay_native_output_with_cleanup(
    output: &NativeOutput,
    cleanup_messages: &[String],
    color: bool,
) {
    let (stdout_text, stderr_text) = replay_text_with_cleanup(output, cleanup_messages, color);
    write_replay(&stdout_text, &stderr_text);
}

fn write_replay(stdout_text: &str, stderr_text: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(stdout_text.as_bytes());
    let _ = stdout.flush();
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(stderr_text.as_bytes());
    let _ = stderr.flush();
}

/// The recorded output as native printed it: coloured when colour is on and a coloured
/// recording exists, plain otherwise.
fn replay_text(output: &NativeOutput, color: bool) -> (String, String) {
    let pick = |plain: &String, ansi: &Option<String>| match (color, ansi) {
        (true, Some(ansi)) => ansi.clone(),
        _ => plain.clone(),
    };
    (
        pick(&output.stdout, &output.stdout_ansi),
        pick(&output.stderr, &output.stderr_ansi),
    )
}

/// Default mode replays the current cleanup messages in place of the recorded ones.
fn replay_text_with_cleanup(
    output: &NativeOutput,
    cleanup_messages: &[String],
    color: bool,
) -> (String, String) {
    if output.keep_generated {
        return replay_text(output, color);
    }
    let Some((prefix, tail)) = split_cleanup_section(&output.stdout) else {
        return replay_text(output, color);
    };

    let mut plain = String::with_capacity(output.stdout.len());
    plain.push_str(prefix);
    plain.push_str("File system cleanup:\n");
    for message in cleanup_messages {
        plain.push_str(message);
        plain.push('\n');
    }
    plain.push_str(tail);

    let stdout = match (color, &output.stdout_ansi) {
        (true, Some(template)) => restyle(&plain, template),
        _ => plain,
    };
    let (_, stderr) = replay_text(output, color);
    (stdout, stderr)
}

/// Removes ANSI escape sequences (CSI `ESC [ ... final` and two-byte `ESC x`).
pub fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            output.push(character);
            continue;
        }
        // ESC [ ... final byte; any other ESC x pair is dropped as a whole.
        if chars.next() == Some('[') {
            for next in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&next) {
                    break;
                }
            }
        }
    }
    output
}

/// Applies the colours of a recorded native output to new plain text, line by line.
///
/// A line that appears in the recording gets exactly its recorded bytes. Other module lines,
/// `[SUCCESS]` lines and cleanup path lines get the escape codes that wrap the first recorded
/// line of the same kind. Anything else stays plain. Colours are therefore copied from what
/// Magento actually printed rather than hard-coded.
pub fn restyle(plain: &str, template_ansi: &str) -> String {
    let mut exact = std::collections::HashMap::<String, &str>::new();
    let mut wrappers = std::collections::HashMap::<LineKind, (String, String)>::new();
    for ansi_line in template_ansi.split_inclusive('\n') {
        let plain_line = strip_ansi(ansi_line);
        let text = plain_line.trim_end_matches('\n');
        if let Some(kind) = LineKind::of(text) {
            if let std::collections::hash_map::Entry::Vacant(slot) = wrappers.entry(kind) {
                if let Some(position) = ansi_line.find(text).filter(|_| !text.is_empty()) {
                    let before = &ansi_line[..position];
                    let after = ansi_line[position + text.len()..].trim_end_matches('\n');
                    slot.insert((before.to_string(), after.to_string()));
                }
            }
        }
        exact.entry(plain_line).or_insert(ansi_line);
    }

    let mut output = String::with_capacity(plain.len() + plain.len() / 4);
    for line in plain.split_inclusive('\n') {
        if let Some(ansi_line) = exact.get(line) {
            output.push_str(ansi_line);
            continue;
        }
        let text = line.trim_end_matches('\n');
        match LineKind::of(text).and_then(|kind| wrappers.get(&kind)) {
            Some((before, after)) => {
                output.push_str(before);
                output.push_str(text);
                output.push_str(after);
                output.push_str(&line[text.len()..]);
            }
            None => output.push_str(line),
        }
    }
    output
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LineKind {
    Module,
    Success,
    CleanupPath,
}

impl LineKind {
    fn of(text: &str) -> Option<Self> {
        if text.starts_with("Module '") && text.ends_with("':") {
            Some(Self::Module)
        } else if text.starts_with("[SUCCESS]") {
            Some(Self::Success)
        } else if text.starts_with('/') {
            Some(Self::CleanupPath)
        } else {
            None
        }
    }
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

    /// Shaped like Symfony's output for Magento's ConsoleLogger styles.
    const COLOURED: &str = concat!(
        "\u{1b}[32m[SUCCESS]: Cache cleared successfully\u{1b}[39m\n",
        "\u{1b}[36mFile system cleanup:\u{1b}[39m\n",
        "\u{1b}[34m/var/www/generated/code/Old\u{1b}[39m\n",
        "\u{1b}[36mUpdating modules:\u{1b}[39m\n",
        "\u{1b}[36mSchema creation/updates:\u{1b}[39m\n",
        "\u{1b}[34mModule 'Acme_Foo':\u{1b}[39m\n",
        "\u{1b}[36mRunning schema recurring...\u{1b}[39m\n",
        "Nothing to import.\n"
    );

    #[test]
    fn strip_ansi_removes_csi_sequences_only() {
        assert_eq!(strip_ansi("\u{1b}[32mok\u{1b}[39m\n"), "ok\n");
        assert_eq!(strip_ansi("\u{1b}[1;34mbold\u{1b}[0m"), "bold");
        assert_eq!(strip_ansi("plain [brackets] stay"), "plain [brackets] stay");
    }

    #[test]
    fn captured_output_keeps_plain_text_and_coloured_original() {
        let output = NativeOutput::from_captured(true, COLOURED.as_bytes(), b"");
        assert_eq!(output.stdout, strip_ansi(COLOURED));
        assert_eq!(output.stdout_ansi.as_deref(), Some(COLOURED));
        assert!(output.stderr_ansi.is_none());

        let plain = NativeOutput::from_captured(true, b"plain\n", b"");
        assert!(
            plain.stdout_ansi.is_none(),
            "no colour codes, no coloured copy"
        );
    }

    #[test]
    fn native_command_requests_ansi_only_with_colour() {
        let mut upgrade = NativeUpgrade {
            php: crate::php::PhpBinary::default(),
            keep_generated: true,
            color: false,
            extra_args: Vec::new(),
        };
        assert!(!upgrade.command_preview().contains(&"--ansi".to_string()));
        upgrade.color = true;
        assert_eq!(
            upgrade.command_preview(),
            [
                "php",
                "bin/magento",
                "setup:upgrade",
                "--keep-generated",
                "--ansi"
            ]
        );
    }

    #[test]
    fn replay_uses_coloured_original_only_when_colour_is_on() {
        let output = NativeOutput::from_captured(true, COLOURED.as_bytes(), b"");
        assert_eq!(replay_text(&output, true).0, COLOURED);
        assert_eq!(replay_text(&output, false).0, strip_ansi(COLOURED));

        let legacy = NativeOutput {
            keep_generated: true,
            stdout: "plain\n".to_string(),
            ..Default::default()
        };
        assert_eq!(
            replay_text(&legacy, true).0,
            "plain\n",
            "old snapshots replay plain"
        );
    }

    #[test]
    fn restyle_reproduces_recording_and_styles_new_lines_by_kind() {
        assert_eq!(restyle(&strip_ansi(COLOURED), COLOURED), COLOURED);

        let plain = "Module 'Acme_New':\n[SUCCESS]: Something else\n/var/www/generated/code/New\nunknown line\n";
        assert_eq!(
            restyle(plain, COLOURED),
            concat!(
                "\u{1b}[34mModule 'Acme_New':\u{1b}[39m\n",
                "\u{1b}[32m[SUCCESS]: Something else\u{1b}[39m\n",
                "\u{1b}[34m/var/www/generated/code/New\u{1b}[39m\n",
                "unknown line\n"
            )
        );
    }

    #[test]
    fn default_mode_cleanup_replay_is_coloured_like_native() {
        let output = NativeOutput::from_captured(false, COLOURED.as_bytes(), b"");
        let messages = vec!["/var/www/generated/code/Current".to_string()];

        let (coloured, _) = replay_text_with_cleanup(&output, &messages, true);
        assert!(coloured.contains("\u{1b}[34m/var/www/generated/code/Current\u{1b}[39m\n"));
        assert!(coloured.contains("\u{1b}[36mFile system cleanup:\u{1b}[39m\n"));
        assert!(!coloured.contains("Old"));

        let (plain, _) = replay_text_with_cleanup(&output, &messages, false);
        assert!(!plain.contains('\u{1b}'));
        assert!(plain.contains("/var/www/generated/code/Current\n"));
    }

    #[test]
    fn native_child_carries_loop_guard() {
        let command = native_command(
            Path::new("/tmp"),
            &NativeUpgrade {
                php: crate::php::PhpBinary::default(),
                keep_generated: true,
                color: false,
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

    fn upgrade_with(args: &[&str]) -> NativeUpgrade {
        NativeUpgrade {
            php: crate::php::PhpBinary::default(),
            keep_generated: true,
            color: false,
            extra_args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    #[test]
    fn command_preview_keeps_extra_args_in_order_after_keep_generated() {
        let upgrade = upgrade_with(&["--no-interaction", "-vv", "-q"]);

        assert_eq!(
            upgrade.command_preview(),
            vec![
                "php",
                "bin/magento",
                "setup:upgrade",
                "--keep-generated",
                "--no-interaction",
                "-vv",
                "-q"
            ]
        );
        assert!(!upgrade.has_unsupported_args());
        assert!(upgrade.is_quiet());
    }

    #[test]
    fn no_extra_args_is_safe_for_skip_gate() {
        let upgrade = upgrade_with(&[]);
        assert!(!upgrade.has_unsupported_args());
        assert!(!upgrade.is_quiet());
    }

    #[test]
    fn native_args_are_classified_by_exact_token() {
        use NativeArgClass::*;
        let table = [
            ("-n", Neutral),
            ("--no-interaction", Neutral),
            ("-v", Verbosity),
            ("-vv", Verbosity),
            ("-vvv", Verbosity),
            ("--verbose", Verbosity),
            ("--ansi", Ansi),
            ("--no-ansi", NoAnsi),
            ("-q", Quiet),
            ("--quiet", Quiet),
            ("--silent", Quiet),
            ("--verbose=2", Unsupported),
            ("-nq", Unsupported),
            ("-vvvv", Unsupported),
            ("--safe-mode=1", Unsupported),
            ("--data-restore", Unsupported),
            ("--dry-run", Unsupported),
            ("--keep-generated", Unsupported),
            ("positional", Unsupported),
            ("", Unsupported),
        ];
        for (arg, class) in table {
            assert_eq!(classify_native_arg(arg), class, "{arg:?}");
        }
    }

    #[test]
    fn one_unsupported_arg_makes_the_run_unsupported() {
        assert!(upgrade_with(&["--no-interaction", "--safe-mode=1"]).has_unsupported_args());
        assert!(!upgrade_with(&["-n", "-v", "--verbose", "--silent"]).has_unsupported_args());
        assert!(upgrade_with(&["--quiet"]).is_quiet());
        assert!(
            !upgrade_with(&["-nq"]).is_quiet(),
            "combined short flags are unsupported"
        );
    }

    #[test]
    fn colour_args_set_the_colour_mode_and_are_removed() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();

        assert_eq!(
            apply_colour_args(false, args(&["--ansi", "--no-interaction"])),
            (true, args(&["--no-interaction"]))
        );
        assert_eq!(
            apply_colour_args(true, args(&["--no-ansi"])),
            (false, Vec::new()),
            "--no-ansi beats --color always"
        );
        assert_eq!(
            apply_colour_args(false, args(&["--no-ansi", "-n", "--ansi"])),
            (true, args(&["-n"])),
            "last one wins"
        );
        assert_eq!(
            apply_colour_args(true, args(&["--safe-mode=1"])),
            (true, args(&["--safe-mode=1"]))
        );
    }

    #[test]
    fn mapped_ansi_is_not_passed_twice() {
        let (color, extra_args) =
            apply_colour_args(false, vec!["--ansi".into(), "--no-interaction".into()]);
        let upgrade = NativeUpgrade {
            color,
            extra_args,
            ..upgrade_with(&[])
        };
        let preview = upgrade.command_preview();
        assert_eq!(preview.iter().filter(|arg| *arg == "--ansi").count(), 1);
        assert_eq!(preview.last().map(String::as_str), Some("--no-interaction"));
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
