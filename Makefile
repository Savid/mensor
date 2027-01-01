.DEFAULT_GOAL := help

.PHONY: help
help: ## List the targets
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  %-17s %s\n", $$1, $$2}'

# The harnesses that build on a Mac, with the libraries they share. The others use what only Linux has.
MAC_HARNESSES := -p harness-kit -p tty-harness -p desktop-harness -p agent-harness -p browser-harness -p amp-harness -p minds-client -p mind-harness
# Those whose tests a Mac leaves nothing of unused.
MAC_LINTED := $(subst -p agent-harness,,$(MAC_HARNESSES))
DARWIN := $(filter Darwin,$(shell uname))
# Every package under harnesses/ that builds here, which a plain cargo command leaves out.
HARNESSES = $(if $(DARWIN),$(MAC_HARNESSES),$(shell cargo metadata --format-version 1 --no-deps --locked | jq -r '.workspace_root as $$root | .packages[] | select(.manifest_path | startswith($$root + "/harnesses/")) | "-p \(.name)"'))
# Without it, a harness target would run its cargo command over mensor's crates instead.
NEED_HARNESSES = $(if $(strip $(HARNESSES)),,$(error no harnesses found: are cargo and jq on PATH?))

.PHONY: check
check: fmt-check lint test deny boundary ## Everything a change must pass: mensor and the harnesses

.PHONY: check-mensor
check-mensor: fmt-check lint-mensor test-mensor test-tty test-mind test-mensor-harness deny boundary ## What a change to mensor must pass

.PHONY: check-harnesses
check-harnesses: fmt-check lint-harnesses test-harnesses test-mind test-mensor-harness deny boundary ## What a change to a harness must pass (browser and Android page tests need CHROMIUM_BIN, Android also needs timeout, tty needs zsh, lint needs shellcheck)

.PHONY: fmt
fmt: ## Format every crate
	cargo fmt --all

.PHONY: fmt-check
fmt-check: ## Fail if anything is not formatted
	cargo fmt --all --check

# The crates that build for wasm: the pure ones, and the worker.
WASM_CRATES := -p mensor-protocol -p mensor-mind -p mensor-hand -p mensor-model -p mensor-api -p mensor-object -p mensor-cloudflare

# Checks what runs on a Mac without one: clippy needs only rustup's target, and nothing of the C some crates build, which
# needs a Mac. A crate with tests that are for Linux alone is checked without them.
LINT_MAC := $(if $(DARWIN),,CC_aarch64_apple_darwin=true AR_aarch64_apple_darwin=true) cargo clippy --target aarch64-apple-darwin --locked

.PHONY: lint
lint: lint-mensor lint-harnesses ## Clippy on every target and feature, the pure crates for wasm and what runs on a Mac for macOS too, the docs, and shellcheck on every script, warnings refused

.PHONY: lint-mensor
lint-mensor:
	cargo clippy --all-targets --all-features --locked -- -D warnings
	cargo clippy $(WASM_CRATES) --target wasm32-unknown-unknown --all-features --locked -- -D warnings
	$(LINT_MAC) -p coalition -p mensor-hand-host --all-targets -- -D warnings
	$(LINT_MAC) -p mensor --all-features -- -D warnings
	RUSTDOCFLAGS="-D warnings" cargo doc --all-features --no-deps --locked --quiet
	shellcheck $$(git ls-files '*.sh' ':!:harnesses/')

.PHONY: lint-harnesses
lint-harnesses:
	$(NEED_HARNESSES)
	cargo clippy $(HARNESSES) --all-targets --all-features --locked -- -D warnings
	$(LINT_MAC) $(MAC_LINTED) --all-targets -- -D warnings
	$(LINT_MAC) -p agent-harness -- -D warnings
	RUSTDOCFLAGS="-D warnings" cargo doc $(HARNESSES) --all-features --no-deps --locked --quiet
	shellcheck $$(git ls-files 'harnesses/*.sh')

.PHONY: test
test: test-mensor test-harnesses test-tty test-mind test-mensor-harness ## Every test, the end-to-end ones, the real tty-harness, and mind-harness and mensor-harness against a real mensor, included

.PHONY: test-mensor
test-mensor:
	cargo test --locked

.PHONY: test-harnesses
test-harnesses:
	$(NEED_HARNESSES)
	cargo test $(HARNESSES) --locked
	python3 -IB harnesses/desktop/tests/hyprland_test.py

# Neither side depends on the other, with any feature on (.cargo/boundary.jq), nor names a path
# into it from a tracked file, nor links into it. What both use is in shared/, which uses neither.
# A path built at compile time (concat!, build.rs) is not caught: do not build one.
.PHONY: boundary
boundary: ## Fail if mensor's crates and the harnesses depend on or reach into each other
	@metadata=$$(cargo metadata --format-version 1 --locked --all-features) && printf '%s' "$$metadata" | jq -r -f .cargo/boundary.jq
	@git rev-parse --is-inside-work-tree >/dev/null
	@! git grep -nE '\.\./+harnesses\b' -- crates shared && ! git grep -nE '\.\./+crates\b' -- harnesses shared \
	  || { echo "a file reaches across the boundary" >&2; exit 1; }
	@git ls-files -s | awk '$$1 == 120000 { print $$4 }' | while read -r l; do \
	  t=$$(realpath -m --relative-to=. "$$l"); \
	  case "$${l%%/*}:$${t%%/*}" in crates:harnesses|harnesses:crates|shared:crates|shared:harnesses) echo "$$l -> $$t crosses the boundary" >&2; exit 1;; esac; done

.PHONY: deny
deny: ## Advisories, licences, duplicates and sources of every dependency (needs cargo-deny)
	cargo deny --locked check

.PHONY: tools
tools: worker-build ## Install the pinned cargo-deny and worker-build
	cargo install --locked cargo-deny@0.20.2

.PHONY: worker-build
worker-build:
	cargo install --locked worker-build@0.9.0

.PHONY: build
build: ## The release binaries, at target/release: mensor, mensor-mind and mensor-hand
	cargo build --release --locked -p mensor

.PHONY: build-harnesses
build-harnesses: ## The harnesses' binaries, at target/harness; on a Mac of those that build there, with desktop-harness.app
	$(NEED_HARNESSES)
	cargo build --profile harness --locked $(HARNESSES)
	[ -z "$(DARWIN)" ] || harnesses/desktop/macos/build.sh target/harness

.PHONY: build-android
build-android: ## android-harness for the phone, static aarch64, at target/aarch64-unknown-linux-musl/harness (needs rustup's aarch64-unknown-linux-musl)
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
		cargo build --profile harness --locked --target aarch64-unknown-linux-musl -p android-harness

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

.PHONY: test-mind
test-mind: ## mind-harness against a real mensor serve, built from crates/mensor unless MENSOR_BIN names one
	[ -n "$$MENSOR_BIN" ] || cargo build --locked -p mensor
	export MENSOR_BIN="$${MENSOR_BIN:-$$(cargo metadata --format-version 1 --no-deps --locked | jq -r .target_directory)/debug/mensor}"; \
	cargo test --locked -p mind-harness --test serve -- --ignored

.PHONY: test-mensor-harness
test-mensor-harness: ## mensor-harness running a real mensor deployment with a tty-harness hand, built from crates/mensor and harnesses/tty unless MENSOR_BIN and TTY_HARNESS_BIN name them
	[ -n "$$MENSOR_BIN" ] || cargo build --locked -p mensor
	[ -n "$$TTY_HARNESS_BIN" ] || cargo build --locked -p tty-harness
	target=$$(cargo metadata --format-version 1 --no-deps --locked | jq -r .target_directory); \
	export MENSOR_BIN="$${MENSOR_BIN:-$$target/debug/mensor}" TTY_HARNESS_BIN="$${TTY_HARNESS_BIN:-$$target/debug/tty-harness}"; \
	cargo test --locked -p mensor-harness --test serve -- --ignored

.PHONY: test-macos
test-macos: test-macos-commands test-macos-harnesses ## What needs a Mac: the hand's commands, and harness-kit, tty-harness, desktop-harness and agent-harness on it, with no display, and the harnesses' build
	xcrun swiftc --version
	$(MAKE) build-harnesses

# Real launchd jobs of the user's own, all removed again.
.PHONY: test-macos-commands
test-macos-commands:
	cargo clippy -p coalition -p mensor-hand-host --all-targets --locked -- -D warnings
	cargo test -p coalition --locked
	cargo test -p mensor-hand-host --lib --locked commands
	cargo test -p mensor --test run --locked a_signal_stops

# Most of these tests wait, so more run at once than there are cores. Not the kit's: a harness that starts on a Mac ends
# what killed ones left, which some of those look at.
.PHONY: test-macos-harnesses
test-macos-harnesses:
	cargo clippy $(MAC_LINTED) --all-targets --locked -- -D warnings
	cargo test -p harness-kit --locked
	RUST_TEST_THREADS=12 cargo test -p tty-harness -p desktop-harness -p agent-harness --locked

.PHONY: test-macos-screen
test-macos-screen: ## desktop-harness on the screen of a disposable Mac, such as CI's, whose privacy settings it changes with sudo
	harnesses/desktop/macos/build.sh target/macos
	DESKTOP_HARNESS_APP="$(CURDIR)/target/macos/desktop-harness.app" \
	  cargo test -p desktop-harness --locked --test live -- --ignored --nocapture

.PHONY: test-desktop
test-desktop: ## Exercise desktop-harness on disposable Wayland and X11 desktops in Docker
	harnesses/desktop/docker/run.sh test

.PHONY: test-tty
test-tty: ## The hand against the real tty-harness, built from harnesses/tty unless TTY_HARNESS_BIN names one
	[ -n "$$TTY_HARNESS_BIN" ] || cargo build --locked -p tty-harness
	export TTY_HARNESS_BIN="$${TTY_HARNESS_BIN:-$$(cargo metadata --format-version 1 --no-deps --locked | jq -r .target_directory)/debug/tty-harness}"; \
	cargo test --locked -- --ignored --exact \
	  a_hand_that_never_drives_an_existing_session_leaves_it_be a_hand_that_drove_a_session_ends_it
