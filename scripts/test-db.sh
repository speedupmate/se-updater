#!/usr/bin/env bash
# Runs the MySQL-backed tests against a throwaway MariaDB/MySQL server, twice: through its unix
# socket and through 127.0.0.1:<free port> (the path the CI service uses). The server and its
# data directory live in a fresh temp directory and are removed afterwards, also on failure or
# Ctrl-C. Never touches the application database and reads nothing from app/etc/env.php.
set -euo pipefail

cd "$(dirname "$0")/.."

server=$(command -v mariadbd || command -v mysqld || true)
client=$(command -v mariadb || command -v mysql || true)
installer=$(command -v mariadb-install-db || command -v mysql_install_db || true)
if [[ -z "$server" || -z "$client" ]]; then
    echo "make test-db: no MariaDB/MySQL server and client found (mariadbd or mysqld, mariadb or mysql)" >&2
    exit 1
fi

dir=$(mktemp -d "${TMPDIR:-/tmp}/se-updater-test-db.XXXXXX")
cleanup() {
    if [[ -f "$dir/server.pid" ]]; then
        kill "$(cat "$dir/server.pid")" 2>/dev/null || true
        for _ in $(seq 1 80); do
            kill -0 "$(cat "$dir/server.pid" 2>/dev/null)" 2>/dev/null || break
            sleep 0.25
        done
    fi
    rm -rf "$dir"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
socket="$dir/server.sock"

if [[ "$(basename "$server")" == "mariadbd" || -n "$installer" ]]; then
    "$installer" --no-defaults --datadir="$dir/data" --auth-root-authentication-method=normal \
        --skip-test-db >"$dir/install.log" 2>&1
else
    "$server" --no-defaults --initialize-insecure --datadir="$dir/data" >"$dir/install.log" 2>&1
fi

"$server" --no-defaults --datadir="$dir/data" --socket="$socket" --pid-file="$dir/server.pid" \
    --bind-address=127.0.0.1 --port="$port" --log-error="$dir/error.log" &

for _ in $(seq 1 120); do
    [[ -S "$socket" ]] && "$client" --no-defaults -S "$socket" -uroot -e 'SELECT 1' >/dev/null 2>&1 && break
    sleep 0.25
done
if ! "$client" --no-defaults -S "$socket" -uroot -e 'SELECT 1' >/dev/null 2>&1; then
    echo "make test-db: the test server did not start; log:" >&2
    cat "$dir/error.log" >&2 || true
    exit 1
fi

"$client" --no-defaults -S "$socket" -uroot -e "
    CREATE DATABASE se_updater_test;
    CREATE USER 'se_updater'@'127.0.0.1' IDENTIFIED BY 'se-updater-test';
    GRANT ALL ON se_updater_test.* TO 'se_updater'@'127.0.0.1';"

echo "== MySQL-backed tests over the unix socket"
SE_UPDATER_TEST_DB_HOST="$socket" SE_UPDATER_TEST_DB_USER=root \
    cargo test --locked --workspace -- --include-ignored

echo "== MySQL-backed tests over TCP 127.0.0.1:$port"
SE_UPDATER_TEST_DB_HOST=127.0.0.1 SE_UPDATER_TEST_DB_PORT="$port" \
    SE_UPDATER_TEST_DB_USER=se_updater SE_UPDATER_TEST_DB_PASSWORD=se-updater-test \
    cargo test --locked --workspace -- --include-ignored
