# Flare's open-source tree: the checks a pull request must pass. They are
# the same commands the maintainers' source tree runs.

SERVER := server
CORE := core
CLI := cli

.DEFAULT_GOAL := help
.PHONY: help check check-scripts check-server check-core check-cli api

help: ## list the targets
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F':.*## ' '{printf "  %-13s %s\n", $$1, $$2}'

check: check-scripts check-server check-core check-cli ## every suite: the release scripts, the server, the client core and the CLI

check-scripts: ## the scripts CI and releases run: the DCO check, the registry steps, the notices
	bash scripts/dco.sh --self-test
	bash scripts/registry.sh --self-test
	python3 -B -m unittest discover -s scripts -p 'test_*.py' -q

# The reference goes into the server's Cargo target directory, resolved from
# server/ the way cargo resolves it: CARGO_TARGET_DIR when set (relative to
# server/), else server/target. One shell value, so a path with spaces stays
# whole, and the path printed is the one written.
api: ## generate the API reference (OpenAPI JSON and a Scalar page) into server/target/api
	@cd $(SERVER) && target=$${CARGO_TARGET_DIR:-target} && mkdir -p "$$target" && \
	  out="$$(cd "$$target" && pwd -P)/api" && \
	  cargo run --locked --quiet -- api-docs "$$out" && echo "$$out/index.html"

check-server: ## the server alone, in seconds: fmt, clippy, tests, and the API reference still generates
	cd $(SERVER) && cargo fmt --all --check
	cd $(SERVER) && cargo clippy --locked --workspace --all-targets -- -D warnings
	cd $(SERVER) && cargo test --locked --workspace --quiet
	@$(MAKE) --no-print-directory api

check-core: ## the client core and its FFI crate: rustfmt, clippy, the contract vectors, and two clients against a real server binary
	cd $(CORE) && cargo fmt --all --check
	cd $(CORE) && cargo clippy --locked --workspace --all-targets --features flare-core/test-clock -- -D warnings
	cd $(CORE) && cargo test --locked --workspace --features flare-core/test-clock --quiet

check-cli: ## the flare CLI: rustfmt, clippy, and two terminals talking through a real server binary
	cd $(CLI) && cargo fmt --all --check
	cd $(CLI) && cargo clippy --locked --all-targets -- -D warnings
	cd $(CLI) && cargo test --locked --quiet
