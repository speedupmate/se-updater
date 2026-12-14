//! Command-line interface: clap definitions and the run configuration they produce.

use crate::native::apply_colour_args;
use crate::report::Operation;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "se-updater", version)]
#[command(about = "Magento setup:upgrade accelerator")]
pub(crate) struct Cli {
    #[arg(long, default_value = ".")]
    pub(crate) root: PathBuf,

    /// Colour Magento output like a terminal run of bin/magento. `auto` colours when stdout is a
    /// terminal and NO_COLOR is unset; wrappers that pipe our output pass always/never.
    #[arg(long, value_enum, default_value_t = ColorMode::Auto, global = true)]
    pub(crate) color: ColorMode,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
    Manifest(OutputCommand),
    DbState(OutputCommand),
    ChangedPlan(ChangedPlanCommand),
    Status(StatusCommand),
    Explain(StatusCommand),
    Upgrade(UpgradeCommand),
    Prime(PrimeCommand),
    History(HistoryCommand),
    Doctor(DoctorCommand),
    Rollout(RolloutCommand),
    RecurringPlan(RecurringPlanCommand),
    /// Validate recurring profiles and check each handler's certification against installed code.
    Profiles(StatusCommand),
}

#[derive(Debug, Args)]
pub(crate) struct OutputCommand {
    #[arg(long)]
    pub(crate) compact: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RecurringPlanCommand {
    #[arg(long)]
    pub(crate) json: bool,
    /// Print the recurring runtime state (cache key) instead of the plan. Read-only.
    #[arg(long)]
    pub(crate) runtime: bool,
}

#[derive(Debug, Args)]
pub(crate) struct StatusCommand {
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ChangedPlanCommand {
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct DoctorCommand {
    #[arg(long)]
    pub(crate) json: bool,

    #[arg(long)]
    pub(crate) require_state: bool,
}

#[derive(Debug, Args)]
pub(crate) struct UpgradeCommand {
    #[arg(long)]
    pub(crate) keep_generated: bool,

    #[arg(long)]
    pub(crate) monitor: bool,

    #[arg(long)]
    pub(crate) force_native: bool,

    #[arg(long)]
    pub(crate) explain: bool,

    #[arg(long)]
    pub(crate) dry_run: bool,

    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub(crate) allow_selective: bool,

    /// After a skip or selective run, say on stderr that native setup:upgrade did not run.
    /// Stdout is unchanged either way.
    #[arg(long, value_enum, default_value_t = SkipNoticeMode::Auto)]
    pub(crate) skip_notice: SkipNoticeMode,

    /// Give up (exit 1, no work done) after waiting this many seconds for another
    /// se-updater run to release the lock. Default: wait until it is released.
    #[arg(long, value_name = "SECONDS")]
    pub(crate) lock_timeout: Option<u64>,

    /// Arguments for native `setup:upgrade`, after `--`. `-n`/`--no-interaction`, `-v`/`-vv`/
    /// `-vvv`/`--verbose`, `-q`/`--quiet`/`--silent` and `--ansi`/`--no-ansi` keep the fast
    /// paths; any other argument runs native.
    #[arg(last = true)]
    pub(crate) native_args: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct PrimeCommand {
    #[arg(long)]
    pub(crate) keep_generated: bool,

    /// Give up (exit 1, no work done) after waiting this many seconds for another
    /// se-updater run to release the lock. Default: wait until it is released.
    #[arg(long, value_name = "SECONDS")]
    pub(crate) lock_timeout: Option<u64>,

    #[arg(long)]
    pub(crate) explain: bool,

    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Arguments for native `setup:upgrade`, after `--`. `-n`/`--no-interaction`, `-v`/`-vv`/
    /// `-vvv`/`--verbose`, `-q`/`--quiet`/`--silent` and `--ansi`/`--no-ansi` keep the fast
    /// paths; any other argument runs native.
    #[arg(last = true)]
    pub(crate) native_args: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct HistoryCommand {
    #[arg(long, default_value_t = 20)]
    pub(crate) limit: usize,

    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RolloutCommand {
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,

    #[arg(long, default_value_t = 3)]
    pub(crate) min_monitor_samples: usize,

    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SkipNoticeMode {
    Auto,
    Always,
    Never,
}

impl SkipNoticeMode {
    /// `auto` prints the notice only when stderr is a terminal, so logs and pipes stay
    /// unchanged. Wrappers that pipe our stderr (the companion module) pass always/never.
    pub(crate) fn resolve(self, stderr_is_terminal: bool) -> bool {
        match self {
            SkipNoticeMode::Always => true,
            SkipNoticeMode::Never => false,
            SkipNoticeMode::Auto => stderr_is_terminal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ColorMode {
    Auto,
    Always,
    Never,
}

impl ColorMode {
    pub(crate) fn resolve(self) -> bool {
        match self {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => {
                use std::io::IsTerminal;
                std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
                    && std::io::stdout().is_terminal()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RunConfig {
    pub(crate) operation: Operation,
    pub(crate) color: bool,
    pub(crate) keep_generated: bool,
    pub(crate) monitor: bool,
    pub(crate) force_native: bool,
    pub(crate) explain: bool,
    pub(crate) dry_run: bool,
    pub(crate) allow_selective: bool,
    pub(crate) lock_timeout: Option<u64>,
    pub(crate) skip_notice: bool,
    pub(crate) native_args: Vec<String>,
}

/// Prime always runs native Magento and never takes the selective path, so the state it
/// records is a trusted native baseline.
pub(crate) fn prime_run_config(command: PrimeCommand, color: bool) -> RunConfig {
    let (color, native_args) = apply_colour_args(color, command.native_args);
    RunConfig {
        operation: Operation::Prime,
        color,
        keep_generated: command.keep_generated,
        monitor: false,
        force_native: true,
        explain: command.explain,
        dry_run: command.dry_run,
        allow_selective: false,
        lock_timeout: command.lock_timeout,
        skip_notice: false,
        native_args,
    }
}

pub(crate) fn upgrade_run_config(command: UpgradeCommand, color: bool) -> RunConfig {
    let (color, native_args) = apply_colour_args(color, command.native_args);
    RunConfig {
        operation: Operation::Upgrade,
        color,
        keep_generated: command.keep_generated,
        monitor: command.monitor,
        force_native: command.force_native,
        explain: command.explain,
        dry_run: command.dry_run,
        allow_selective: command.allow_selective,
        lock_timeout: command.lock_timeout,
        skip_notice: command.skip_notice.resolve({
            use std::io::IsTerminal;
            std::io::stderr().is_terminal()
        }),
        native_args,
    }
}
