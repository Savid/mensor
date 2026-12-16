.DEFAULT_GOAL := help

.PHONY: help
help: ## List the targets
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  %-17s %s\n", $$1, $$2}'

.PHONY: check
check: fmt-check lint test deny ## Everything a change must pass

.PHONY: fmt
fmt: ## Format every crate
	cargo fmt --all

.PHONY: fmt-check
fmt-check: ## Fail if anything is not formatted
	cargo fmt --all --check

# The crates that build for wasm: the pure ones, and the worker.
WASM_CRATES := -p mensor-protocol -p mensor-mind -p mensor-hand -p mensor-model -p mensor-api -p mensor-object -p mensor-cloudflare

.PHONY: lint
lint: ## Clippy on every target and feature, the pure crates for wasm too, and the docs, warnings refused
	cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
	cargo clippy $(WASM_CRATES) --target wasm32-unknown-unknown --all-features --locked -- -D warnings
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked --quiet

.PHONY: test
test: ## Every test, the end-to-end ones included
	cargo test --workspace --locked

.PHONY: deny
deny: ## Advisories, licences, duplicates and sources of every dependency (needs cargo-deny)
	cargo deny --locked check

.PHONY: tools
tools: ## Install the pinned cargo-deny and worker-build
	cargo install --locked cargo-deny@0.20.2 worker-build@0.9.0

.PHONY: build
build: ## The release binaries, at target/release: mensor, mensor-mind and mensor-hand
	cargo build --release --locked -p mensor

IMAGE ?= mensor

.PHONY: image
image: ## The image, with Postgres, built from this repo for this machine (needs Docker)
	docker build -t $(IMAGE) .

.PHONY: test-postgres
test-postgres: ## The Postgres store, and the end-to-end tests over it, against Postgres in Docker (needs Docker)
	crates/store-postgres/tests/postgres.sh

.PHONY: build-cloudflare
build-cloudflare: ## The Cloudflare worker, at crates/cloudflare/build (needs worker-build)
	cd crates/cloudflare && worker-build --release

.PHONY: test-cloudflare
test-cloudflare: build-cloudflare ## The worker on workerd, run by wrangler (needs Node)
	cargo test --locked -p mensor-cloudflare --test workerd -- --ignored

.PHONY: test-tty
test-tty: ## The hand against a real tty-harness (needs TTY_HARNESS_BIN)
	@[ -n "$$TTY_HARNESS_BIN" ] || { echo "set TTY_HARNESS_BIN to a tty-harness" >&2; exit 1; }
	cargo test --locked -p mensor-hand-host --lib -- --ignored --exact capabilities::harness::tests::a_real_tty_harness_runs_in_the_workspace_and_stops_serving
	cargo test --locked -p mensor --test e2e -- --ignored --exact a_hand_that_never_drives_an_existing_session_leaves_it_be a_hand_that_drove_a_session_ends_it
