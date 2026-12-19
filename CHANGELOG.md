# Changelog

All notable changes to se-updater are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [0.1.1] - 2026-12-19

### Changed

- Symfony console flags after `--` that do not change the setup work (`-n`, `--no-interaction`,
  `-v`, `-vv`, `-vvv`, `--verbose`, `--ansi`, `--no-ansi`, `-q`, `--quiet`, `--silent`) no longer
  force native; they used to disable skip and selective runs. `--ansi` / `--no-ansi` set the
  colour mode. Any other argument still runs native with `unsupported_native_args` (#9).
- Quiet runs (`-- -q`): skip and selective runs print nothing. Anyone already passing `-q` moves
  from native to the fast paths.

### Fixed

- Catalog foreign-key recurring handlers (`external_fk_constraints_exist`, nine Magento modules)
  can be proven clean on Adobe Commerce with Content Staging, where `entity_id` is not the primary
  key: the check now mirrors native `ExternalFKSetup`, which points external columns at the
  sequence table there. They used to report `unknown` and force native (#16).
- The same predicate added the table prefix twice to the entity table, so on installs with a
  table prefix those handlers always forced native.
- A native run with `-- -q` recorded its empty output, so later skips replayed nothing. A quiet
  native run now keeps the earlier recording.

### Security

- serde_json 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659).

## [0.1.0] - 2026-12-05

First release: a Magento-compliant accelerator for `bin/magento setup:upgrade` that skips the
upgrade when nothing setup-relevant changed and falls back to native Magento otherwise.

### Deciding

- Skip when the manifest of setup inputs (module registrations, `module.xml`, `db_schema*`,
  `Setup/**`, `composer.lock`, `config.php`, `env.php`) and the DB setup state (`setup_module`,
  `patch_list`) match the last trusted state.
- Recurring setup handlers must be proven clean by a certified profile, bound to the handler's
  source hash or package version; 25 handlers are certified on the reference app (Magento core,
  Adyen 11.1.0, Hyvä Theme). An unknown or uncertified handler forces native.
  `se-updater profiles` reports certification and exits 2 when something needs review.
- Selective path: new modules with only metadata are enabled without native Magento.
- `composer.lock` changes are explained package by package; metadata-only changes and updated
  modules without setup-relevant changes do not force native.
- `config.php` and `env.php` changes are explained key by key: modules enabled by hand
  (metadata-only), setup-neutral `env.php` keys, and config-import sections Magento has already
  imported do not force native.

### Running

- Output of a skip or selective run is the recorded native output, byte for byte, with Magento's
  colours (`--color auto|always|never`); a one-line notice on stderr says native did not run
  (`--skip-notice auto|always|never`).
- Native exit codes propagate; bookkeeping failures after successful work are warnings.
- `--dry-run` never waits for the lock; `--lock-timeout <seconds>` bounds the wait.
- Run reports record what happened (`outcome`), history rotates at 5 MB.
- `SE_UPDATER_PHP` selects the PHP binary; `SE_UPDATER_PROFILES_DIR` reads profiles from disk
  instead of the embedded ones; `SE_UPDATER_DEBUG=1` prints PHP stack traces.
- Commands: `upgrade`, `prime`, `status`, `explain`, `changed-plan`, `recurring-plan`,
  `profiles`, `history`, `rollout`, `doctor`, `manifest`, `db-state`.

### Security and robustness

- State and report files are created 0640 and fsynced; PHP payload files are 0600.
- Embedded PHP runs from files on stdin; payloads travel as files, not argv or environment.
- One DB connection prelude that honours `env.php` `driver_options` (TLS).
- Stack traces are never stored; stored error text is capped at 4 KB.
- The bridge executes only handlers on an allowlist built by se-updater.
- Varnish installs (`http_cache_hosts`) are purged through Magento's cache clean on a skip.

### Build and release

- Release binaries for `x86_64`/`aarch64` Linux (static, musl) and macOS.
- CI: formatting, clippy, `php -l`, `cargo deny` (advisories, licenses, sources), tests including
  MySQL-backed ones; GitHub Actions pinned by commit SHA.
