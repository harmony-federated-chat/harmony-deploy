# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later

# Everything runs in the toolchain container of the Containerfile; the host needs only podman.
PODMAN ?= podman
TOOLCHAIN = localhost/harmony-deploy-toolchain
# One cargo cache volume for every checkout; scripts/cargo-cache.sh (around each cargo step,
# $(CACHE)) lets one step at a time use it, removes it at CACHE_MAX_GB and rebuilds what another
# checkout built. No other name is taken: every new one would be a cache that nothing removes.
override TARGET_VOL := harmony-deploy-target
CACHE_MAX_GB ?= 30
CACHE = PODMAN="$(PODMAN)" IMAGE="$(TOOLCHAIN)" CACHE_MAX_GB="$(CACHE_MAX_GB)" \
	scripts/cargo-cache.sh $(TARGET_VOL) deploy="$(CURDIR)" --
MUSL = $(shell uname -m)-unknown-linux-musl
RUN = $(CACHE) $(PODMAN) run --rm --cpus 3 --cpu-shares 16 --memory 4g --security-opt label=disable \
	-v "$(CURDIR)":/src -v $(TARGET_VOL):/target $(TOOLCHAIN)
# The tests write the disk out again and again, which takes long next to other work.
RUN_TEST = $(subst run --rm,run --rm --tmpfs /ops -e OPS_TEST_DIR=/ops,$(RUN))

.PHONY: check toolchain test lint fmt build config-check smoke smoke-docker smoke-proxy smoke-backup smoke-doctor image
check: test lint

toolchain:
	$(PODMAN) build -q --target toolchain -t $(TOOLCHAIN) .

test: toolchain
	$(RUN_TEST) cargo test --locked $(ARGS)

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

# Every snippet in the program it is for, also in a throwaway docker; see scripts/smoke-proxy.sh.
# SMOKE_PROXY chooses: "container:nginx-proxy-manager host:nginx"
smoke-proxy: build
	SMOKE_SCRIPT=scripts/smoke-proxy.sh SMOKE_IMAGES="$$(sed -n 's/^[A-Z]*_IMAGE=\(docker.io.*\)$$/\1/p' scripts/smoke-proxy.sh | tr '\n' ' ')" scripts/smoke-docker.sh

# Backup, restore and upgrade (to HARMONY_NEW) with a real stack; see scripts/smoke-backup.sh. With
# docker: SMOKE_SCRIPT=scripts/smoke-backup.sh SMOKE_IMAGES=<HARMONY_NEW> make smoke-docker
smoke-backup: build
	scripts/smoke-backup.sh

# `doctor` on a real stack with deliberate faults; see scripts/smoke-doctor.sh.
smoke-doctor: build
	scripts/smoke-doctor.sh

image:
	$(PODMAN) build -t localhost/harmony-deploy .
