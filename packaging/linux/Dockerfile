# Build container for tgk's Linux runtime and packages (used by `cargo xtask linux`).
# Based on Ubuntu 24.04 — the oldest distro Ladybird targets — so binaries work on glibc 2.39+.

ARG BASE
FROM ${BASE}

ARG LADYBIRD_REVISION

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/opt/rustup \
    CARGO_HOME=/opt/cargo \
    PATH=/opt/cargo/bin:$PATH \
    CC=clang \
    CXX=clang++

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# Sparse-checkout only Ladybird's dependency installer at the pinned commit.
RUN apt-get update -o APT::Update::Error-Mode=any \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && git init -q /tmp/ladybird \
    && git -C /tmp/ladybird fetch -q --depth 1 --filter=blob:none \
        https://github.com/LadybirdBrowser/ladybird.git "${LADYBIRD_REVISION}" \
    && git -C /tmp/ladybird sparse-checkout set --no-cone /Meta/Docker/ci/ /rust-toolchain.toml \
    && git -C /tmp/ladybird -c advice.detachedHead=false checkout -q FETCH_HEAD \
    && /tmp/ladybird/Meta/Docker/ci/install-build-dependencies.sh \
    && rm -rf /tmp/ladybird /var/lib/apt/lists/*

# Ladybird expects GNU Make 4.4+ (as `gmake`) for shared jobserver support; Ubuntu 24.04 ships 4.3.
ARG MAKE_VERSION=4.4.1
ARG MAKE_SHA256=dd16fb1d67bfab79a72f5e8390735c49e3e8e70b4945a15ab1f81ddb78658fb3
RUN curl -fsSL --retry 5 -o /tmp/make.tar.gz \
        "https://ftp.gnu.org/gnu/make/make-${MAKE_VERSION}.tar.gz" \
    && echo "${MAKE_SHA256}  /tmp/make.tar.gz" | sha256sum --check --quiet \
    && mkdir /tmp/make \
    && tar -xzf /tmp/make.tar.gz -C /tmp/make --strip-components=1 \
    && cd /tmp/make \
    && ./configure --quiet --prefix=/usr/local --program-prefix=g --disable-nls \
    && make --silent -j"$(nproc)" \
    && make --silent install \
    && cd / \
    && rm -rf /tmp/make /tmp/make.tar.gz \
    && gmake --version | head -n 1

# Install our pinned Rust toolchain and cross-check targets.
COPY rust-toolchain.toml /tmp/tgk/rust-toolchain.toml
RUN cd /tmp/tgk && rustup toolchain install && rm -rf /tmp/tgk "${RUSTUP_HOME}/downloads" "${RUSTUP_HOME}/tmp"

# Tasks run as the host user (Ladybird's build script refuses root), so give any UID a writable home
# and shared Cargo cache.
RUN mkdir -p /home/tgk/.cache && chmod -R 1777 /home/tgk
ENV HOME=/home/tgk \
    CARGO_HOME=/home/tgk/.cache/cargo \
    USER=tgk \
    LOGNAME=tgk

# Use the container's CMake and Ninja instead of letting vcpkg download its own.
ENV VCPKG_FORCE_SYSTEM_BINARIES=1
