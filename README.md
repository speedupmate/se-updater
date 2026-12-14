<p align="center">
  <img src="assets/se-updater.svg" alt="se-updater logo" width="240">
</p>

<p align="center">
  <a href="https://github.com/speedupmate/se-updater/actions/workflows/rust.yml?query=branch%3Amain">
    <img src="https://github.com/speedupmate/se-updater/actions/workflows/rust.yml/badge.svg?branch=main" alt="Main build and test status">
  </a>
</p>

<h1 align="center">se-updater</h1>

<p align="center">A Magento-compliant accelerator for <code>bin/magento setup:upgrade</code>: it skips the upgrade when nothing setup-relevant changed.</p>

<p align="center"><strong>0.3 seconds instead of 46 seconds on a deploy with no setup changes.</strong><br>(When the recurring plan must be recomputed, a skip takes about 8 seconds.)</p>

<details align="center">
<summary><strong>Time and money estimate</strong></summary>
<p align="left">

Most deploys change no module setup code, yet every one of them pays for a full native `setup:upgrade`. On the reference application a native run takes about **46 seconds**. A skip that reuses the cached recurring plan takes about **0.3 seconds** (median of 67 runs); a skip that has to rerun the recurring planner, for example right after a deploy flushed Magento's caches and something the plan depends on changed, takes about **7.9 seconds** (median of 29 runs). The table uses the cached case, about **45.7 seconds** saved per run. Deploys that do change setup inputs still run native (or the selective path) and save little or nothing.

The table assumes every deploy is a skip, an 8-vCPU AWS CodeBuild Linux `general1.large` runner at **$0.02 per minute** (one billed minute saved per run), and developer time at $75 per hour.

| Scenario | Runs per year | Time saved | Allocated CPU time | AWS build cost saved | Developer time value |
| --- | ---: | ---: | ---: | ---: | ---: |
| One daily production deployment | 260 | **3.3 hours** | 26.4 vCPU-hours | **$5.20** | **$248** |
| 10 developers, 20 test pipelines total per day | 5,200 | **66.0 hours** | 528 vCPU-hours | **$104** | **$4,950** |

For 100 deploys with one real setup change: about 83 minutes native every time, about 2 minutes with se-updater.

Estimates only; your numbers depend on the store, the runner and how often setup inputs change.
</p>
</details>

Changes per release: [CHANGELOG.md](CHANGELOG.md).

## What It Does

It does not reimplement Magento setup patches. It decides whether setup work is needed. If work is needed, it delegates to native Magento. If no setup-relevant input changed and DB setup state still matches, it skips native Magento and replays native-identical output, colours included.

## Current Result

Measured on this application:

```text
native setup:upgrade (default): about 50-56s real
no-op decision path (manifest + DB probe): about 0.12s real
skip reusing the cached recurring plan: median 0.3s (67 runs)
skip that reruns the recurring planner: median 7.9s (29 runs)
metadata-only new module, selective path: 2.43s real (native: about 50s)
recurring handlers (live, 2026-12-02): 25 certified = 24 predicate skips + 1 direct SQL
  (includes Adyen_Payment 11.1.0 and Hyva_Theme 1.5.2 schema/data)
```

Selective and skip runs replay native-compatible output. Synthesis is checked byte-for-byte against a recorded native `setup:upgrade` output in the test suite.

## Safety Model

`se-updater` skips native Magento only when all of these hold:

1. The filesystem setup-input manifest matches the last successful run.
2. DB setup state (`setup_module`, `patch_list`) matches the last successful run.
3. Every enabled recurring setup handler is certified by a profile and either proven clean by a read-only predicate or executable through the constrained bridge.

If any check fails or cannot be evaluated, it runs native Magento.

The DB check compares the rows of `setup_module` (module, schema and data version) and the names in `patch_list`, plus the connection resource, database name and table prefix. It does not compare table structure with `db_schema.xml`. se-updater assumes the database is changed only by Magento: a database restored from a dump of another revision, or changed by hand (manual DDL), whose `setup_module` and `patch_list` still match is skipped, where native `setup:upgrade` would have reconciled it. After a restore or manual schema change, run `upgrade --force-native` (or `prime`) once; that run records the new baseline. This is a deliberate scope decision: a schema fingerprint was analysed and left out, because keeping table structure in line with its declaration is Magento's job, not the skip gate's.

On a skip it still performs native side effects for the chosen generated-file mode: it flushes config cache, cleans cache types (a Redis fast path is used only when both the default and page cache frontends are explicit Redis frontends), and without `--keep-generated` cleans `generated/` and static output. Native fallback output is streamed live and cached per mode for replay. Cached output is dropped for the other mode whenever the manifest changes.

### Recurring Handlers

Magento runs every enabled module's `Setup/Recurring.php` and `Setup/RecurringData.php` on each `setup:upgrade`. Each handler must be covered by a recurring profile (`profiles/builtin/recurring/` for Magento, `profiles/recurring/` for third-party, `.se-updater/recurring-profiles/` in the app root for local additions). The first two are embedded in the binary at build time. For development, `SE_UPDATER_PROFILES_DIR=/path/to/se-updater/profiles` reads them from disk instead (its `builtin/recurring` and `recurring` subdirectories), so profile edits apply without a rebuild; a path that is not a directory is an error. Switching between embedded and on-disk profiles changes the profile payload hash, so a cached recurring plan is not reused across the switch. A profile:

- binds the handler to code: `source_sha256` digests of the handler file and/or an exact Composer package version pin (development versions also need digests);
- names a predicate mode; module-specific modes may only be used for their Magento module;
- is enforced by the planner: if the handler file digest is not certified, the handler is `unknown` and the run falls back to native.

A recurring plan is cached and reused only while its key is unchanged: DB runtime fingerprint (including mview changelog backlog), profile payload, module config XML read by predicates (`indexer.xml`, `mview.xml`, queue and integration config, `di.xml`), and planner code.

Handlers that must run (for example `Magento_Indexer` when triggers are out of date) are executed by a PHP bridge restricted to an allowlist (`Magento_Theme`, `Magento_Indexer`, `Magento_ConfigurableSampleData`, `Magento_MessageQueue`) or profiles with `bridge_execute`. All handlers are validated and instantiated before any of them runs. `Magento_MessageQueue`'s poison pill is written by direct SQL only while Magento's own implementation is the active DI preference.

### Changed Runs

When the manifest changed, `changed-plan` classifies each changed module root. If every change is a new module with only `registration.php` and `etc/module.xml` (no `setup_version`, setup PHP or schema files), there are no global changes, and DB state matches, `upgrade` enables the modules through Magento's `Module\Status` / `DeploymentConfig\Writer` instead of running native Magento. Everything else, including any `composer.lock` change, module removals and modules moving between roots, runs native. Disable the selective path with `--allow-selective false`.

## What Is Tracked

Always tracked:

```text
app/etc/config.php
app/etc/env.php
composer.lock
```

Component discovery uses Magento/Composer registration sources:

```text
vendor/composer/autoload_files.php
app/etc/registration_globlist.php
```

For each registered module/component root, tracked setup inputs are:

```text
registration.php
etc/module.xml
etc/db_schema.xml
etc/db_schema_whitelist.json
Setup/**/*.php
```

Recurring plan cache inputs (not setup inputs; a change triggers a replan, not native) for each registered module root:

```text
etc/indexer.xml, etc/mview.xml
etc/queue.xml, etc/queue_topology.xml, etc/queue_consumer.xml, etc/queue_publisher.xml, etc/communication.xml
etc/integration.xml, etc/integration/api.xml, etc/integration/config.xml
etc/di.xml, etc/events.xml, etc/frontend/events.xml, etc/frontend/di.xml
plus app/etc/di.xml and app/etc/hyva-themes.json
```

DB setup-state tracking reads:

```text
setup_module
patch_list
```

Magento table prefixes from `app/etc/env.php` are respected.

## What Is Not Tracked

Arbitrary PHP outside a module's top-level `Setup/` directory is not tracked.

Examples that should not trigger `setup:upgrade` by themselves:

```text
Model/Service.php
Model/Setup/Helper.php
Controller/Index/Index.php
```

These are runtime/code-generation concerns, not Magento setup-upgrade work.

## Get Started

You need a Magento project with PHP on the `PATH`. Rust is only needed to build from source.

### 1. Install

From a GitHub release (Linux x64 shown; also `linux-arm64`, `macos-x64`, `macos-arm64`):

```bash
VERSION=v0.1.0
ASSET=se-updater-${VERSION}-linux-x64.tar.gz
curl -fsSLO "https://github.com/speedupmate/se-updater/releases/download/${VERSION}/${ASSET}"
curl -fsSLO "https://github.com/speedupmate/se-updater/releases/download/${VERSION}/${ASSET}.sha256"
sha256sum -c "${ASSET}.sha256"
tar -xzf "${ASSET}" se-updater
```

Linux release binaries are static (musl) and run on any distribution. The recurring profiles are embedded, so the binary can live anywhere.

Or build from source:

```bash
git clone https://github.com/speedupmate/se-updater.git
cd se-updater
cargo build --release
```

The executable is created at `target/release/se-updater`.

#### Or build the binary with Docker

No Rust on the Magento host:

```bash
docker run --rm \
  --platform linux/amd64 \
  -v "$PWD:/src" \
  -w /src \
  rust:1-bookworm \
  cargo build --locked --release
```

The binary is written to `target/release/se-updater`. Use `--platform linux/arm64` for ARM64 Linux hosts (AWS Graviton, Apple Silicon). The result is a Linux binary.

### 2. Prime and deploy

Run one native upgrade through se-updater to record trusted state (see [Initial Prime](#initial-prime)), then use it in place of `bin/magento setup:upgrade`:

```bash
./se-updater --root /path/to/magento prime --keep-generated
./se-updater --root /path/to/magento upgrade --keep-generated
```

To keep `bin/magento setup:upgrade` as the command, install the companion module [`spmt/magento2-spmt-se-updater`](https://github.com/speedupmate/magento2-spmt-se-updater) (see [Through `bin/magento`](#through-binmagento-companion-module)).

## Development

```bash
make ci          # fmt, clippy -D warnings, php -l, cargo deny, tests, release build (as GitHub CI)
make test-db     # the whole suite including the MySQL-backed tests, on a throwaway server
make deny        # advisories, licenses, sources (needs: cargo install --locked cargo-deny)
make test
make fmt
```

Some tests run PHP (for example a fake `bin/magento`), so PHP 8.4 with `pdo_mysql` should be on the `PATH`. `make ci` also runs `php -l` on every script in `php/`.

The scripts that need no Magento bootstrap (DB probe, recurring runtime probe, message-queue executor, config import check) have tests against a real MySQL. `make test` lists them as ignored; `make test-db` runs the whole suite including them against a throwaway MariaDB/MySQL (data directory and socket in a fresh temp directory, removed afterwards), once over the unix socket and once over TCP. It needs `mariadbd`/`mysqld` and the client; it never touches the application database. GitHub CI runs them against a MySQL 8.0 service (`SE_UPDATER_TEST_DB_*`).

The PHP that se-updater runs (DB probe, recurring planner and runtime probe, bridge and message-queue executors, selective module enable, cache maintenance) lives in `php/*.php` and is embedded in the binary. `src/php.rs` runs every script the same way: the script goes to PHP's stdin, JSON payloads go to short-lived files under `var/se-updater/tmp/` (path in `<NAME>_FILE`), and nothing large travels through argv or the environment. `se-updater doctor` reports payload files left behind by an interrupted run.

### CI and releases

`.github/workflows/rust.yml` runs on pushes and pull requests to `main` and `develop`: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test` (with PHP 8.4) and a release build.

`.github/workflows/release.yml` runs on a `v*` tag (or manually with an existing tag). The tag must equal `v` + the `Cargo.toml` version. It builds the same targets as fast-di-compile:

| Target | Asset |
|---|---|
| `x86_64-unknown-linux-musl` | `se-updater-vX.Y.Z-linux-x64.tar.gz` |
| `aarch64-unknown-linux-musl` | `se-updater-vX.Y.Z-linux-arm64.tar.gz` |
| `x86_64-apple-darwin` | `se-updater-vX.Y.Z-macos-x64.tar.gz` |
| `aarch64-apple-darwin` | `se-updater-vX.Y.Z-macos-arm64.tar.gz` |

Each archive holds `se-updater`, `LICENSE` and `README.md`, with a `.sha256` next to it and an aggregate `sha256sums.txt` on the release.

`cargo deny` (policy in `deny.toml`) fails on any vulnerability, unsound or unmaintained advisory, a yanked crate, a crate from outside crates.io, or a license not on the allow list. An advisory may only be ignored in `deny.toml` with a reason and a review date.

Every action in the workflows is pinned by commit SHA (with the version in a comment); Dependabot (`.github/dependabot.yml`) proposes updates. To bump one by hand, resolve the tag with `git ls-remote --tags https://github.com/<owner>/<action>.git` and use the peeled (`^{}`) commit.

## Initial Prime

Run native Magento once through `se-updater` to create trusted state and cache the native output shape for the mode you will deploy.

To replace native default `bin/magento setup:upgrade`, omit `--keep-generated`:

```bash
target/release/se-updater --root /var/www/application prime --explain
```

To replace `bin/magento setup:upgrade --keep-generated`, include `--keep-generated`:

```bash
target/release/se-updater --root /var/www/application prime --keep-generated --explain
```

For development builds, use `target/debug/se-updater` with the same arguments.

`prime` always forces native Magento. On success, it writes trusted state to:

```text
var/se-updater/state.json
```

It also writes:

```text
var/se-updater/last-decision.json
var/se-updater/history.jsonl
```

## Deployment Command

After prime, replace native default setup calls with:

```bash
target/release/se-updater --root /var/www/application upgrade
```

If your deployment currently uses native `--keep-generated`, keep that mode explicit:

```bash
target/release/se-updater --root /var/www/application upgrade --keep-generated
```

Development build equivalent uses `target/debug/se-updater` with the same arguments.

Arguments after `--` are for native `setup:upgrade`. Symfony console flags that do not change the setup work keep the fast paths, so a deploy tool's fixed argument list (for example ece-tools' `--keep-generated --ansi --no-interaction`) still skips:

```bash
target/release/se-updater --root /var/www/application upgrade --keep-generated -- --ansi --no-interaction
```

- `-n`, `--no-interaction`, `-v`, `-vv`, `-vvv`, `--verbose`: passed to native unchanged.
- `--ansi`, `--no-ansi`: set the colour mode like `--color always|never` (the last one wins).
- `-q`, `--quiet`, `--silent`: passed to native unchanged. A quiet skip or selective run writes nothing to stdout (side effects, report and exit code are the same). A quiet native run does not replace the recorded output that later skips replay; if there was none for that mode, the next run without `-q` runs native once to record it. `--explain` and `--dry-run` output is not suppressed.
- Anything else, including Magento's own options (`--safe-mode`, `--data-restore`, `--dry-run`, ...), combined short flags (`-nq`) and `--verbose=N`: native runs, reason `unsupported_native_args`.

Tokens match exactly. The list is the one the companion module accepts.

Behavior:

- If setup inputs, DB state, and recurring setup constraints allow it, native Magento's heavy upgrade execution is skipped.
- If setup inputs or DB state changed, native `bin/magento setup:upgrade` runs, except for metadata-only new modules (see Changed Runs).
- If cached native output for the requested generated-file mode is missing, native Magento runs once with live streamed output to refresh output-compatible state.
- If the tool cannot prove safety, native Magento runs.

### config.php and env.php Changes

Every trusted state records, per top-level key of `app/etc/config.php` and `app/etc/env.php`, a keyed digest (never a value). When either file changes, `changed-plan` explains the difference key by key; the files stop being a global change only when every changed key passes a rule:

- `config.php` `modules`: the only accepted difference is enabling modules that are metadata-only new modules in the same plan (for example enabled by hand before the upgrade). They then take the selective path. Disabling, removing or reordering modules runs native.
- Config-import sections (`system`, `scopes`, `themes`, and any section another module registers with `ImporterPool`): accepted only when Magento's own check says `app:config:import` has nothing to import, i.e. `sha1(json_encode(section))` of the merged config equals the stored `config_hash` flag. Set `MAGENTO_DC__OVERRIDE` and it runs native.
- `env.php` keys proven not to be read by `setup:upgrade` or the skip path: `http`, `x-frame-options`, `directories`, `config`, `downloadable_domains`, `cron`, `cron_consumers_runner`.
- Every other key (`db`, `crypt`, `queue`, `cache`, `cache_types`, `session`, `lock`, `MAGE_MODE`, `install`, `resource`, `remote_storage`, `backend`, unknown keys) runs native, as does a state without the per-key baseline (recorded before state schema 5).

Any explained change except neutral `env.php` keys forces a fresh recurring plan.

### composer.lock Changes

A `composer.lock` change no longer always forces native. `changed-plan` diffs the lock against the package baseline recorded with the last successful state and explains each changed package:

- lock metadata only (`content-hash`, `stability-flags`, `platform`, ...), metapackages, and new libraries without `autoload.files`: no setup effect;
- new `magento2-module` packages whose modules are all metadata-only: selective path;
- updated `magento2-module` packages with no setup input, recurring config input or recurring handler under `vendor/<name>/` and unchanged `autoload.files`: no setup effect.

Everything else (removals, updated libraries, themes, plugins, `magento2-library`, missing baseline, unknown lock fields) still runs native. A lock change with no setup effect is a skip (`manifest_change_explained`); the recurring plan is rebuilt when package code changed.

### Through `bin/magento` (companion module)

The companion module [`spmt/magento2-spmt-se-updater`](https://github.com/speedupmate/magento2-spmt-se-updater) (`Spmt_SeUpdater`, a separate repository) keeps the normal command: once installed, `bin/magento setup:upgrade [--keep-generated]` runs this binary, `--standard` runs Magento's own command, and options only Magento implements bypass se-updater. se-updater's native fallback sets `SE_UPDATER_NATIVE=1` on its `bin/magento setup:upgrade` child so the companion steps aside instead of looping.

It is not on Packagist yet and has no tagged release, so add its repository and require the `main` branch:

```bash
composer config repositories.spmt-se-updater vcs https://github.com/speedupmate/magento2-spmt-se-updater
composer require spmt/magento2-spmt-se-updater:dev-main
vendor/bin/install-se-updater.php    # downloads the matching se-updater release binary
bin/magento setup:upgrade
```

It needs PHP 8.1 or later and `symfony/console` / `symfony/process` 6.4 or 7.4. It has been tested on Magento Open Source 2.4.8-p2.

It accepts `--keep-generated`, `--standard`, `-n`/`--no-interaction`, `-q`/`--quiet`/`--silent`, `-v`/`-vv`/`-vvv`/`--verbose`, `--ansi`/`--no-ansi` and `-h`/`--help`, so deploy tooling that calls `bin/magento setup:upgrade --keep-generated --ansi --no-interaction` still gets skips. Any other option runs Magento's own command unchanged. The companion's [README](https://github.com/speedupmate/magento2-spmt-se-updater#readme) covers binary lookup, trust checks and the installer options.

### Skip notice

After a skip or a selective run, `upgrade` writes one line to stderr saying native `setup:upgrade` was not run and the output was replayed (or synthesized) from the recorded native output. Stdout stays byte-identical to Magento's. `--skip-notice auto|always|never` (default `auto`) prints it only when stderr is a terminal, so CI logs and pipes are unchanged. There is no notice when native ran or on `--dry-run`.

### Colours

Magento colours `setup:upgrade` output (section headers cyan, module lines blue, `[SUCCESS]` green) when it writes to a terminal. se-updater does the same: `--color auto` (default) colours when stdout is a terminal and `NO_COLOR` is unset; `--color always|never` overrides it (the companion passes it from Symfony's own decision). Native runs are recorded in colour, and skips replay the recording byte for byte. Snapshots recorded before colour support replay plain until the next native run.

## Monitor Mode

Use monitor mode when validating a rollout without enforcing skips:

```bash
target/release/se-updater --root /var/www/application upgrade --monitor --explain
```

Monitor mode records what would have happened but does not skip native Magento.

## Dry Run

Use dry-run to inspect decisions without running native Magento:

```bash
target/release/se-updater --root /var/www/application upgrade --dry-run --explain
```

## Health Checks

Check runtime and trusted state:

```bash
target/release/se-updater --root /var/www/application doctor --require-state
```

Check current decision:

```bash
target/release/se-updater --root /var/www/application status
```

Explain manifest and recurring-gate changes:

```bash
target/release/se-updater --root /var/www/application explain
```

Inspect enabled recurring handlers and predicate classifications:

```bash
target/release/se-updater --root /var/www/application recurring-plan
target/release/se-updater --root /var/www/application recurring-plan --json
target/release/se-updater --root /var/www/application recurring-plan --runtime
```

`--runtime` prints the recurring plan cache key (read-only).

Check recurring profile certification against installed code (exit code 2 if any applicable handler is not certified):

```bash
target/release/se-updater --root /var/www/application profiles
target/release/se-updater --root /var/www/application profiles --json
```

After a Magento or extension upgrade, uncertified handlers are listed with their file path and current SHA-256. Review the new handler code (and, for third-party profiles, the helpers it calls) before adding the digest or updating the package pin.

Explain a changed manifest by module, with the selective/native recommendation:

```bash
target/release/se-updater --root /var/www/application changed-plan
target/release/se-updater --root /var/www/application changed-plan --json
```

Summarise recent runs for rollout (skips, selective executions, native fallbacks, monitor samples):

```bash
target/release/se-updater --root /var/www/application rollout
```

Low-level inspection:

```bash
target/release/se-updater --root /var/www/application manifest --compact
target/release/se-updater --root /var/www/application db-state
```

Show recent decisions:

```bash
target/release/se-updater --root /var/www/application history --limit 20
```

## Rollback

To bypass `se-updater`, run native Magento directly:

```bash
php bin/magento setup:upgrade
```

To force native Magento through `se-updater` and refresh state:

```bash
target/release/se-updater --root /var/www/application upgrade --force-native --explain
```

To rebuild trusted state explicitly:

```bash
target/release/se-updater --root /var/www/application prime --explain
```

## Locking

`se-updater` uses a lock file to avoid concurrent setup-upgrade decisions:

```text
var/se-updater/locks/setup-upgrade.lock
```

- A real `upgrade` or `prime` waits for the lock. After one second it prints `se-updater: waiting for lock …` on stderr. With `--lock-timeout <seconds>` it gives up after that long and exits 1 without doing any work; without it, it waits until the lock is released.
- `--dry-run` never waits. If another run holds the lock, it still computes and prints the decision, says a run is in progress, and does not write `last-decision.json` or `history.jsonl`.

## Failure Behavior

Safe failure behavior is intentional:

- Missing or unreadable trusted state: native fallback.
- Manifest changed: native fallback, unless every change is a metadata-only new module (selective path, see Changed Runs) or an explained composer.lock change (see composer.lock Changes).
- Required input missing: native fallback.
- DB probe failed or DB setup state changed: native fallback.
- Recurring handler unknown, uncertified, dirty and not bridge-executable: native fallback.
- Recurring profile invalid: native fallback.
- Recurring bridge or selective executor failed: native fallback (state is not updated by the failed attempt).
- Cached native output missing for the requested mode: native fallback to refresh it.
- Unsupported extra native args (anything after `--` other than the flags listed under [Deployment Command](#deployment-command)): native fallback.
- Not detected: schema drift with matching `setup_module` and `patch_list` (restored dump, manual DDL). Run `upgrade --force-native` once (see [Safety Model](#safety-model)).
- Native Magento failed: se-updater exits with Magento's exit code and `state.json` is left unchanged.
- Bookkeeping failed after the work was done (native succeeded, or a skip or selective run completed its side effects): rebuilding the manifest, probing the DB, writing `state.json` or writing the run report prints `warning: …` on stderr, is recorded in `outcome.warnings` where possible, and the run still exits 0. An unwritten `state.json` keeps the previous trusted state, so the next run decides against it (it either still matches or goes native).

### PHP binary

se-updater runs PHP for its embedded scripts and for native `bin/magento setup:upgrade`. By default that is `php` from `PATH`. `SE_UPDATER_PHP=/path/to/php` selects another binary for all of them (used as the program name only, never through a shell); a value that cannot be started is an error naming the variable. Run reports record it as the first word of `native_command`, `doctor` prints the binary and its version, and the PHP version and binary are part of the recurring plan cache key, so a plan computed under one PHP is not reused under another. The companion module sets `SE_UPDATER_PHP` to the PHP running `bin/magento`.

### Error text and debugging

Errors from embedded PHP scripts are reported as `ExceptionClass: message (file:line)`. Stack traces, including PHP's own `Stack trace:` blocks, are never printed or stored by default; `SE_UPDATER_DEBUG=1` prints them to stderr (they are still not stored). Error text stored in a run report (error fields, fallbacks, warnings) is capped at 4 KB with a truncation marker.

## Command Reference

| Command | Purpose |
|---|---|
| `upgrade` | Decide and run: skip, selective, or native (`--keep-generated`, `--monitor`, `--dry-run`, `--explain`, `--force-native`, `--allow-selective true/false`) |
| `prime` | Force native Magento and record trusted state |
| `status` / `explain` | Current decision, with or without change details |
| `changed-plan` | Classify a changed manifest by module |
| `recurring-plan` | Recurring handler classification; `--runtime` prints the cache key |
| `profiles` | Validate recurring profiles and check certification |
| `doctor` | Runtime, state and lock health (reports a busy lock) |
| `history` / `rollout` | Recent run reports and rollout summary |
| `manifest` / `db-state` | Raw setup-input manifest and DB setup state |

Run reports (`var/se-updater/last-decision.json`, `history.jsonl`) use report schema 5. Each report records what actually happened in `outcome`:

```json
"outcome": {
  "kind": "skipped | selective | native | native_failed | planned_only",
  "planned": "skip | selective | native",
  "fallbacks": [{ "stage": "selective_executor | recurring_executor | skip_side_effects | cached_output_missing | recurring_gate", "error": "…" }],
  "warnings": ["…"]
}
```

`planned` is the path chosen before execution; `kind` differs from it only when a fallback handed over to native. `rollout` and `history` use `outcome.kind` and still read schema 4 entries by inference.

## Verification

`make ci` (and GitHub CI) runs formatting, clippy with `-D warnings` and the test suite. Among other things the tests check that:

- synthesized selective output is byte-identical to a recorded native `setup:upgrade` output, plain and coloured;
- a failing `bin/magento` leaves `state.json` unchanged;
- every shipped recurring profile loads and validates, and the embedded copies equal the repository files.

`se-updater profiles` checks recurring handler certification against a live install.

Change-detection matrix covers:

```text
app/etc/config.php
app/etc/env.php
composer.lock
app/code registration.php
etc/module.xml
etc/db_schema.xml
etc/db_schema_whitelist.json
Setup/**/*.php
Composer autoload registration additions
setup_module DB changes
patch_list DB changes
```

Recurring plan cache key covers the module config XML listed under What Is Tracked, mview changelog maxima and planner code.

## License And Copyright

Copyright © 2026 Anton Siniorg.

se-updater is released under the [MIT License](LICENSE). Use it, improve it, and share it.
