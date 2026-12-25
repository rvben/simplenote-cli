PYTHON ?= python3
# The minimum supported Rust version, as a rustup toolchain name.
MSRV = $(shell sed -n 's/^rust-version = "\([0-9]*\.[0-9]*\)"$$/\1.0/p' Cargo.toml)

.PHONY: build release test lint fmt check msrv conformance package-check clean install release-patch release-minor release-major update-deps

build:
	cargo build --locked

release:
	cargo build --locked --release

test:
	cargo test --locked
	$(PYTHON) scripts/smoke-tui-pty.py
	$(PYTHON) scripts/smoke-login-pty.py
	$(PYTHON) scripts/smoke-output-pty.py

lint:
	cargo fmt -- --check
	cargo clippy --locked --all-targets -- -D warnings

fmt:
	cargo fmt

check: lint test

# Check that the crate builds on the declared minimum supported Rust version.
msrv:
	cargo +$(MSRV) check --locked

# Score the binary against The CLI Spec (clispec.dev). Requires `clispec`.
conformance: release
	clispec score ./target/release/simplenote-cli auth status

clean:
	cargo clean

install: release
	mkdir -p ~/.local/bin
	cp target/release/simplenote target/release/simplenote-cli ~/.local/bin/

update-deps:
	upd --apply --max-bump minor --lang rust,actions

release-patch:
	vership bump patch --prepare

release-minor:
	vership bump minor --prepare

release-major:
	vership bump major --prepare

# Build the wheel from its sdist, validate metadata, and test an isolated install.
package-check:
	uv run --no-project python scripts/check-python-package.py
