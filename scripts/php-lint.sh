#!/usr/bin/env bash
# Syntax-checks every embedded PHP script on its own and as the runner assembles it
# (_common.php, optionally _connect.php, then the script), so a helper defined twice is caught.
set -euo pipefail
cd "$(dirname "$0")/.."

work=$(mktemp -d "${TMPDIR:-/tmp}/se-updater-php-lint.XXXXXX")
plain="$work/plain.php"
connect="$work/connect.php"
cleanup() {
    rm -f "$plain" "$connect"
    rmdir "$work"
}
trap cleanup EXIT

for f in php/*.php; do
    php -l "$f" >/dev/null
done
for f in php/[!_]*.php; do
    { cat php/_common.php; tail -n +2 "$f"; } > "$plain"
    php -l "$plain" >/dev/null || { echo "assembled with _common.php: $f" >&2; exit 1; }
    { cat php/_common.php; tail -n +2 php/_connect.php; tail -n +2 "$f"; } > "$connect"
    php -l "$connect" >/dev/null || { echo "assembled with _common.php and _connect.php: $f" >&2; exit 1; }
done
echo "php -l: all scripts OK, also as assembled"
