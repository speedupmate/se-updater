# se-updater

`se-updater` is a Magento-compliant accelerator for `bin/magento setup:upgrade`.

It does not reimplement Magento setup patches. It decides whether setup work is needed. If work is needed, it delegates to native Magento. If no setup-relevant input changed and DB setup state still matches, it skips native Magento.

## Current Result

Measured on this application:

```text
native setup:upgrade through prime: 46.19s real
no-op se-updater upgrade skip: 0.12s real
wrapper total_ms for no-op skip: 122ms
manifest_ms: 86ms
db_probe_ms: 23ms
```

## Safety Model

`se-updater` skips only when both checks pass:

1. Filesystem setup-input manifest matches the last successful native run.
2. DB setup state matches the last successful native run.

If either check fails, it runs native Magento or reports that native Magento would run.

Native Magento remains the only executor for real setup changes.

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

## Build

```bash
cd rust/se-updater
cargo build --release
```

For local development:

```bash
cargo build
cargo test
```

## Initial Prime

Run native Magento once through `se-updater` to create trusted state:

```bash
target/release/se-updater --root /var/www/application prime --keep-generated --explain
```

For development builds:

```bash
target/debug/se-updater --root /var/www/application prime --keep-generated --explain
```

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

After prime, replace normal no-op deployment setup calls with:

```bash
target/release/se-updater --root /var/www/application upgrade --keep-generated
```

Development build equivalent:

```bash
target/debug/se-updater --root /var/www/application upgrade --keep-generated
```

Behavior:

- If setup inputs and DB state match, native Magento is skipped.
- If setup inputs or DB state changed, native `bin/magento setup:upgrade` runs.
- If the tool cannot prove safety, native Magento runs.

## Monitor Mode

Use monitor mode when validating a rollout without enforcing skips:

```bash
target/release/se-updater --root /var/www/application upgrade --monitor --keep-generated --explain
```

Monitor mode records what would have happened but does not skip native Magento.

## Dry Run

Use dry-run to inspect decisions without running native Magento:

```bash
target/release/se-updater --root /var/www/application upgrade --dry-run --keep-generated --explain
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

Explain manifest changes:

```bash
target/release/se-updater --root /var/www/application explain
```

Show recent decisions:

```bash
target/release/se-updater --root /var/www/application history --limit 20
```

## Rollback

To bypass `se-updater`, run native Magento directly:

```bash
php bin/magento setup:upgrade --keep-generated
```

To force native Magento through `se-updater` and refresh state:

```bash
target/release/se-updater --root /var/www/application upgrade --force-native --keep-generated --explain
```

To rebuild trusted state explicitly:

```bash
target/release/se-updater --root /var/www/application prime --keep-generated --explain
```

## Locking

`se-updater` uses a lock file to avoid concurrent setup-upgrade decisions:

```text
var/se-updater/locks/setup-upgrade.lock
```

## Failure Behavior

Safe failure behavior is intentional:

- Missing trusted state: native fallback.
- Manifest changed: native fallback.
- Required input missing: native fallback.
- DB probe failed: native fallback.
- DB setup state changed: native fallback.
- Unsupported extra native args: native fallback.

The tool should only skip when it can prove both filesystem and DB setup state match.

## Current Verification

Current completed verification:

```text
cargo fmt -- --check: passed
cargo test: 25 passed
cargo build: passed
doctor --require-state: ok
status: Skip / ManifestMatch
```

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
