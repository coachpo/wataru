# 只在准备镜像时联网。各阶段的行为检查在独立的 --network none 容器里执行。
FROM rust:1.100.1-bookworm AS rust
WORKDIR /src
COPY transports/uu/ transports/uu/
RUN cargo fetch --locked --manifest-path transports/uu/Cargo.toml \
    --target "$(rustc -vV | sed -n 's/^host: //p')"

FROM rust AS checks
RUN rustup component add clippy rustfmt

FROM rust AS integration
COPY .legacy/ /legacy/
RUN cargo fetch --locked --manifest-path /legacy/Cargo.toml \
    --target "$(rustc -vV | sed -n 's/^host: //p')"

FROM checks AS linux
ENV TWINFERRY_RUNTIME_CACHE=/runtime
COPY packaging/linux/identity/ packaging/linux/identity/
COPY packaging/runtime/ packaging/runtime/
RUN cargo fetch --locked --manifest-path packaging/linux/identity/Cargo.toml \
    --target "$(rustc -vV | sed -n 's/^host: //p')" && \
    python3 -IB packaging/runtime/fetch.py linux "$(dpkg --print-architecture)" /tmp/preflight

FROM python:3.11-bookworm AS linux-verify
RUN apt-get update -qq && \
    DEBIAN_FRONTEND=noninteractive apt-get install -qy --no-install-recommends libcap2-bin

FROM node:26.15.1-bookworm AS core
COPY packaging/runtime/lock.json /runtime-lock.json
RUN node -e "require('node:assert/strict').equal(process.version, require('/runtime-lock.json').node.version)"

FROM core AS network
RUN apt-get update -qq && \
    DEBIAN_FRONTEND=noninteractive apt-get install -qy --no-install-recommends \
      iproute2 nftables libcap2-bin iputils-ping python3-venv
COPY tests/network/quic-requirements.txt /tmp/requirements.txt
RUN python3 -m venv /deps && \
    /deps/bin/pip install --only-binary=:all: -r /tmp/requirements.txt
ENV PATH="/deps/bin:${PATH}"

FROM network AS connector
COPY packaging/runtime/ /runtime/
RUN python3 -IB /runtime/fetch.py linux "$(dpkg --print-architecture)" /helpers
