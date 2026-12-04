.PHONY: build build-release test test-db check clippy fmt fmt-check php-lint deny ci clean

# Same commands as .github/workflows/rust.yml; `make ci` reproduces the pipeline locally.

build:
	cargo build --workspace

build-release:
	cargo build --locked --workspace --release

test:
	cargo test --locked --workspace

check:
	cargo check --workspace

clippy:
	cargo clippy --locked --workspace --all-targets -- -D warnings

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

# Syntax-check every embedded PHP script, also as the runner assembles it.
php-lint:
	@scripts/php-lint.sh

# The MySQL-backed tests are ignored by `make test` (shown as "ignored"); this runs them
# against a throwaway MariaDB/MySQL, over the unix socket and over TCP.
test-db:
	scripts/test-db.sh

# Advisories (vulnerabilities fail), licenses, bans and sources per deny.toml. Needs
# cargo-deny (cargo install --locked cargo-deny).
deny:
	cargo deny --locked check

ci: fmt-check clippy php-lint deny test build-release

clean:
	cargo clean
