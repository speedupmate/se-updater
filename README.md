# se-updater

`se-updater` is a Magento-compliant accelerator for `bin/magento setup:upgrade`.

It does not reimplement Magento setup patches. It decides whether setup work is needed. If work is needed, it delegates to native Magento. If no setup-relevant input changed and DB setup state still matches, it skips native Magento.

## Current Result

Measured on this application:

```text
native setup:upgrade default: 56.32s real
bridge-backed se-updater default skip: 33.09s real
bridge-backed se-updater --keep-generated skip: 24.24s real
recurring setup handlers detected: 23; predicate-skipped: 18; bridge-executed: 5
manifest_ms: about 80-90ms
db_probe_ms: about 22-23ms
```

The output replay mechanism was verified before the recurring-safety gate: `--keep-generated` skip stdout can match seeded native stdout byte-for-byte, and default mode can match native output from `Updating modules:` onward with live cleanup messages. Those measurements are parity evidence, not a compliant skip path for this application while recurring setup handlers exist. Magento runs recurring setup handlers on every setup upgrade.

## Safety Model

`se-updater` skips only when both checks pass:

1. Filesystem setup-input manifest matches the last successful native run.
2. DB setup state matches the last successful native run.

If either check fails, it runs native Magento or reports that native Magento would run.

Recurring setup handlers are handled by a separate Magento-aware recurring plan. If every enabled recurring handler is certified clean by a read-only predicate, a no-op skip may proceed while replaying native-compatible output. If any handler is dirty, unknown, or cannot be classified, `se-updater` reports `RecurringSetupPresent` and falls back to native Magento.

On a proven skip, `se-updater upgrade` still preserves native command side effects for the selected generated-file mode:

- It flushes config cache and cleans available Magento cache types.
- Without `--keep-generated`, it cleans `generated/code`, `generated/metadata`, `pub/static`, and `var/view_preprocessed/pub/static`.
- It streams successful native fallback output live while capturing it, then caches replay snapshots separately for default and `--keep-generated` modes.
- It replaces the cleanup section with current cleanup messages for default mode.

Native Magento remains the only executor for real setup changes. When native fallback runs, `se-updater` streams stdout/stderr live to the terminal while also capturing the same bytes for trusted output snapshots after success. Default `upgrade` stdout must remain native-compatible; recurring predicate-skip details are written to reports/history and shown only by diagnostic commands such as `--explain` or `recurring-plan`.

Recurring side-effect handlers that still run on every no-op upgrade are executed by a constrained PHP bridge only when all handlers are known and allowlisted. Current allowlisted bridge handlers are `Magento_Theme`, `Magento_Indexer`, `Magento_MessageQueue`, `Magento_ConfigurableSampleData`, and `Adyen_Payment`. Unknown recurring handlers still force full native fallback.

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

Behavior:

- If setup inputs, DB state, and recurring setup constraints allow it, native Magento's heavy upgrade execution is skipped.
- If setup inputs or DB state changed, native `bin/magento setup:upgrade` runs.
- If cached native output for the requested generated-file mode is missing, native Magento runs once with live streamed output to refresh output-compatible state.
- If the tool cannot prove safety, native Magento runs.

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

## Failure Behavior

Safe failure behavior is intentional:

- Missing trusted state: native fallback.
- Manifest changed: native fallback.
- Required input missing: native fallback.
- DB probe failed: native fallback.
- DB setup state changed: native fallback.
- Recurring setup handlers dirty, unknown, or not certified clean: native fallback.
- Unsupported extra native args: native fallback.

The tool should only skip when it can prove both filesystem and DB setup state match.

## Current Verification

Current completed verification:

```text
cargo fmt -- --check: passed
cargo test: 31 passed
cargo build: passed
native fallback output: streamed live while captured for state cache
status: Skip / ManifestMatch with recurring_bridge_executable=true on this application
recurring setup handlers detected: 23; certified predicate-skips: 18; recurring bridge handlers: 5
--keep-generated output replay: byte-for-byte verified before recurring gate
default output replay: byte-for-byte verified from `Updating modules:` onward before recurring gate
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
