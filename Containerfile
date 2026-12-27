# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later

# The toolchain (tests, lint; see the Makefile), the static binary, and an image with only that
# binary:  podman run --rm -it -v /opt/stacks/harmony:/out:z harmony-deploy init --project harmony ...
FROM docker.io/library/rust:1.100.1-bookworm AS toolchain
LABEL org.harmony.build="harmony-deploy"
# musl-gcc builds the C parts of `ring`.
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools && rm -rf /var/lib/apt/lists/*
RUN rustup target add "$(uname -m)-unknown-linux-musl" && rustup component add clippy rustfmt
ENV CARGO_TARGET_DIR=/target CARGO_HOME=/target/cargo-home
WORKDIR /src

FROM toolchain AS build
LABEL org.harmony.build="harmony-deploy"
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --release --locked --target "$(uname -m)-unknown-linux-musl" \
    && cp "/target/$(uname -m)-unknown-linux-musl/release/harmony-deploy" /harmony-deploy

FROM scratch
LABEL org.harmony.build="harmony-deploy"
LABEL org.opencontainers.image.title="harmony-deploy" \
      org.opencontainers.image.licenses="AGPL-3.0-or-later" \
      org.opencontainers.image.source="https://github.com/harmony-federated-chat/harmony-deploy"
COPY --from=build /harmony-deploy /harmony-deploy
ENV HARMONY_DEPLOY_DIR=/out HARMONY_DEPLOY_CONTAINER=1
ENTRYPOINT ["/harmony-deploy"]
