.PHONY: build check fmt vet test integration_test run desktop

build:
	cargo build --release -p eg --features wasm

check:
	cargo check --workspace --features eg/wasm

fmt:
	cargo fmt --all
	cargo fmt --manifest-path desktop/Cargo.toml

vet:
	cargo clippy --workspace --all-targets --features eg/wasm -- -D warnings

test:
	cargo test --workspace --features eg/wasm

integration_test:
	cargo build -p eg --features wasm
	python3 tests/e2e.py
	python3 tests/uploads.py
	python3 tests/canary.py
	python3 tests/save_as_tool.py

run:
	cargo run -p eg --features wasm -- up

desktop:
	CARGO_TARGET_DIR="$(CURDIR)/target" cargo build --manifest-path desktop/Cargo.toml
