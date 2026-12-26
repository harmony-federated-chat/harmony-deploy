# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later

# Everything runs in the toolchain container of the Containerfile; the host needs only podman.
PODMAN ?= podman
TOOLCHAIN = localhost/harmony-deploy-toolchain
TARGET_VOL ?= harmony-deploy-target
MUSL = $(shell uname -m)-unknown-linux-musl
RUN = $(PODMAN) run --rm --cpus 3 --cpu-shares 16 --memory 4g --security-opt label=disable \
	-v "$(CURDIR)":/src -v $(TARGET_VOL):/target $(TOOLCHAIN)

.PHONY: check toolchain test lint fmt build config-check smoke smoke-docker image
check: test lint

toolchain:
	$(PODMAN) build -q --target toolchain -t $(TOOLCHAIN) .

test: toolchain
	$(RUN) cargo test --locked $(ARGS)

lint: toolchain
	$(RUN) cargo fmt --check
	$(RUN) cargo clippy --locked --all-targets -- -D warnings

fmt: toolchain
	$(RUN) cargo fmt

# The static binary: dist/harmony-deploy
build: toolchain
	$(RUN) sh -c 'cargo build --release --locked --target $(MUSL) && mkdir -p dist && cp /target/$(MUSL)/release/harmony-deploy dist/'

# Docker Compose accepts the generated files.
config-check: build
	scripts/config-check.sh

# Starts a real stack from the generated files; see scripts/smoke.sh.
smoke: build
	scripts/smoke.sh

# The same with docker compose, in a throwaway docker of its own; see scripts/smoke-docker.sh.
smoke-docker: build
	scripts/smoke-docker.sh

image:
	$(PODMAN) build -t localhost/harmony-deploy .
