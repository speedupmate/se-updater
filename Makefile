.PHONY: build build-release test check clippy fmt fmt-check ci clean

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

ci: fmt-check clippy test build-release

clean:
	cargo clean
