export PDK_COMPATIBILITY_VERSION = 1.4.0
TARGET                	:= wasm32-wasip1
TARGET_DIR            	:= target/$(TARGET)/release
BUILD_POLICY_DIR        := target
CARGO_ANYPOINT        	:= cargo-anypoint
CRATE_NAME		        = $(shell cargo anypoint get-name)
DEFINITION_GAV          = $(shell cargo anypoint get-policy-definition-gav)
DEFINITION_NAMESPACE    := default
MIN_FLEX_VERSION        := 1.9.3
DEFINITION_DIR          := ../fin-agent-a2a-bridge-definition
# The PDK tooling resolves the policy definition from $HOME/.exchange. To avoid writing to the
# real home directory, the definition is staged under target/ and HOME is overridden for those calls.
LOCAL_HOME              := $(CURDIR)/target/anypoint-home
DEFINITION_STAGE        = $(LOCAL_HOME)/.exchange/exchange_modules/$(subst :,/,$(DEFINITION_GAV))

# Local equivalent of `pdk install-policy --path`: copies each asset's main file to
# <target>/<groupId>/<assetId>/<version>/. Done with jq/cp because the CLI command needs a
# logged-in session and would look the definition up in the real ~/.exchange.
# usage: $(call install_local,<target dir>)
define install_local
	@for d in $(BUILD_POLICY_DIR)/$(CRATE_NAME)/implementation $(DEFINITION_STAGE); do \
		dest="$(1)/$$(jq -r '[.groupId,.assetId,.version]|join("/")' $$d/exchange.json)"; \
		mkdir -p "$$dest" && cp "$$d/$$(jq -r .main $$d/exchange.json)" "$$dest/"; \
	done
endef


ifeq ($(OS), Windows_NT)
    SHELL = powershell.exe
    .SHELLFLAGS = -NoProfile -ExecutionPolicy Bypass -Command
	POLICY_REF_NAME = $(shell $$env:PDK_COMPATIBILITY_VERSION="$(PDK_COMPATIBILITY_VERSION)"; cargo anypoint get-policy-implementation-name)
else
	POLICY_REF_NAME = $(shell export PDK_COMPATIBILITY_VERSION=$(PDK_COMPATIBILITY_VERSION); cargo anypoint get-policy-implementation-name)
endif

.PHONY: setup
setup: install-cargo-anypoint ## Setup Cargo Anypoint to build

.PHONY: build-asset-files
build-asset-files:  ## Builds the definition locally and generates src/generated/config.rs
	@$(MAKE) -C $(DEFINITION_DIR) build
	@cargo anypoint config-gen -m $(DEFINITION_DIR)/target/definition-dev/gcl.yaml -o src/generated/config.rs
	@rustfmt --edition 2021 src/generated/config.rs 2>/dev/null || true
	@# src/lib.rs defines the Flex init (it registers the Intercom service); drop the generated one.
	@sh scripts/strip-generated-init.sh src/generated/config.rs
	@rm -rf $(DEFINITION_STAGE) && mkdir -p $(DEFINITION_STAGE)
	@cp $(DEFINITION_DIR)/target/definition/* $(DEFINITION_DIR)/target/asset/definition.zip $(DEFINITION_STAGE)/

.PHONY: build
build: build-asset-files ## Builds the policy implementation
	@cargo build --target $(TARGET) --release
	@HOME=$(LOCAL_HOME) cargo-anypoint build-policy --target=$(BUILD_POLICY_DIR) --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm --min-runtime-version=$(MIN_FLEX_VERSION)
	$(call install_local,$(TARGET_DIR))
	@echo $(POLICY_REF_NAME) > target/policy-ref-name.txt

# Publishing builds against the definition fetched from Exchange by GAV (the P4A pipeline
# publishes the definition as a -dev asset and patches definition_asset_id first), not against
# the local copy that `build` stages. `fetch-asset-files` and `publish` need an Anypoint login.
.PHONY: fetch-asset-files
fetch-asset-files: ## Fetches the published definition from Exchange and generates src/generated/config.rs
	@anypoint-cli-v4 pdk fetch-policy --gav=$(DEFINITION_GAV)
	@cargo anypoint config-gen --output ./src/generated/config.rs
	@rustfmt --edition 2021 src/generated/config.rs 2>/dev/null || true
	@sh scripts/strip-generated-init.sh src/generated/config.rs

.PHONY: build-published
build-published: fetch-asset-files
	@cargo build --target $(TARGET) --release
	@cargo-anypoint build-policy --target=$(BUILD_POLICY_DIR) --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm --min-runtime-version=$(MIN_FLEX_VERSION)
	@echo $(POLICY_REF_NAME) > target/policy-ref-name.txt

.PHONY: publish
publish: build-published ## Publish a development version of the policy
	@anypoint-cli-v4 pdk policy-wasm publish --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm --target=$(BUILD_POLICY_DIR)/$(CRATE_NAME) --dev

.PHONY: release
release: build-published ## Publish a release version
	@anypoint-cli-v4 pdk policy-wasm publish --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm --target=$(BUILD_POLICY_DIR)/$(CRATE_NAME)

# Playground secrets stay out of git: api.yaml is rendered from playground/templates/api.yaml
# using ../.env.local, and registration.yaml is created once with flexctl. Both are gitignored.
PLAYGROUND_ENV          ?= ../.env.local
PLAYGROUND_REGISTRATION := playground/config/registration.yaml

.PHONY: playground-config
playground-config: ## Render playground/config/api.yaml from the template and .env.local
	@sh scripts/render-playground-config.sh $(PLAYGROUND_ENV)

.PHONY: playground-registration
playground-registration: ## Create the disconnected Flex registration once (no-op if present)
	@if [ -f $(PLAYGROUND_REGISTRATION) ]; then echo "registration: present"; else \
		tmp=$$(mktemp -d) && \
		docker run --rm --entrypoint flexctl -v "$$tmp":/out mulesoft/flex-gateway:1.11.0 \
			registration create --mode=disconnected --output-directory=/out playground-local >/dev/null && \
		mv "$$tmp/registration.yaml" $(PLAYGROUND_REGISTRATION) && chmod 600 $(PLAYGROUND_REGISTRATION) && \
		rm -rf "$$tmp" && echo "registration: created $(PLAYGROUND_REGISTRATION)"; \
	fi

.PHONY: run
run: build playground-config playground-registration  ## Run the policy in local flex
	@anypoint-cli-v4 pdk patch-gcl -f playground/config/api.yaml -p "spec.policies[0].policyRef.name" -v "$(POLICY_REF_NAME)"
	@anypoint-cli-v4 pdk patch-gcl -f playground/config/api.yaml -p "spec.policies[0].policyRef.namespace" -v "$(DEFINITION_NAMESPACE)"
	$(call install_local,./playground/config/custom-policies)
	-docker compose -f ./playground/docker-compose.yaml down
	docker compose -f ./playground/docker-compose.yaml up

# Integration tests (tests/) run the built policy in Flex local mode on Docker. They need a
# disconnected registration in tests/config (gitignored, created once below, no credentials).
FLEX_TEST_IMAGE_VERSION ?= 1.13.0
TEST_REGISTRATION       := tests/config/registration.yaml
export PDK_TEST_FLEX_IMAGE_VERSION = $(FLEX_TEST_IMAGE_VERSION)

.PHONY: test-registration
test-registration: ## Create the disconnected Flex registration for integration tests (no-op if present)
	@if [ -f $(TEST_REGISTRATION) ]; then echo "test registration: present"; else \
		tmp=$$(mktemp -d) && \
		docker run --rm --entrypoint flexctl -v "$$tmp":/out mulesoft/flex-gateway:$(FLEX_TEST_IMAGE_VERSION) \
			registration create --mode=disconnected --output-directory=/out pdk-test-local >/dev/null && \
		mv "$$tmp/registration.yaml" $(TEST_REGISTRATION) && chmod 600 $(TEST_REGISTRATION) && \
		rm -rf "$$tmp" && echo "test registration: created $(TEST_REGISTRATION)"; \
	fi

.PHONY: test
test: build test-registration ## Run all tests (unit + integration; integration needs Docker)
	@cargo test -- --nocapture

.PHONY: test-unit
test-unit: ## Run unit tests only (no Docker required)
	@cargo test --lib -- --nocapture

.PHONY: test-one
test-one: build test-registration ## Run a single test by name (usage: make test-one TEST=test_name)
	@cargo test -- --nocapture $(TEST)

.PHONY: install-cargo-anypoint
install-cargo-anypoint:
	@cargo install cargo-anypoint@1.11.0 --locked

.PHONY: show-policy-ref-name
show-policy-ref-name:
	@echo $(POLICY_REF_NAME)

ifneq ($(OS), Windows_NT)
all: help

.PHONY: help
help: ## Shows this help
	@echo 'Usage: make <target>'
	@echo ''
	@echo 'Available targets are:'
	@echo ''
	@grep -Eh '^\w[^:]+:.*?## .*$$' $(MAKEFILE_LIST) \
		| awk 'BEGIN {FS = ":.*?## "}; {printf "\033[36m%-6s\033[0m %s\n", $$1, $$2}' \
		| sort
endif
