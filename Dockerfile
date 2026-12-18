# syntax=docker/dockerfile:1.7
#
# Ignis connector image. Builds natively for the target platform, so a multi-arch
# build (linux/amd64 + linux/arm64) is `docker buildx build --platform ...`; see
# docs/packaging.md.

ARG KUBECTL_VERSION=v1.36.3
ARG HELM_VERSION=v3.17.3
ARG KUSTOMIZE_VERSION=v5.8.1

# ---- Rust build -----------------------------------------------------------
FROM rust:1-bookworm AS build
WORKDIR /src
COPY controller/Cargo.toml controller/Cargo.lock ./controller/
COPY controller/src ./controller/src
COPY controller/tests ./controller/tests
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/controller/target \
    cargo build --release --locked --manifest-path controller/Cargo.toml \
 && install -D controller/target/release/raphael-sandbox-controller /out/ignis

# ---- Pinned client tools, checksum-verified against upstream ---------------
FROM debian:bookworm-slim AS tools
ARG TARGETARCH
ARG KUBECTL_VERSION
ARG HELM_VERSION
ARG KUSTOMIZE_VERSION
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /dl
RUN set -eu; \
    curl -fsSLO "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/${TARGETARCH}/kubectl"; \
    echo "$(curl -fsSL "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/${TARGETARCH}/kubectl.sha256")  kubectl" | sha256sum -c -; \
    install -m 0755 kubectl /usr/local/bin/kubectl
RUN set -eu; \
    f="helm-${HELM_VERSION}-linux-${TARGETARCH}.tar.gz"; \
    curl -fsSLO "https://get.helm.sh/${f}"; \
    curl -fsSL "https://get.helm.sh/${f}.sha256sum" | sha256sum -c -; \
    tar -xzf "$f" "linux-${TARGETARCH}/helm"; \
    install -m 0755 "linux-${TARGETARCH}/helm" /usr/local/bin/helm
RUN set -eu; \
    base="https://github.com/kubernetes-sigs/kustomize/releases/download/kustomize%2F${KUSTOMIZE_VERSION}"; \
    f="kustomize_${KUSTOMIZE_VERSION}_linux_${TARGETARCH}.tar.gz"; \
    curl -fsSLO "${base}/${f}"; \
    curl -fsSL "${base}/checksums.txt" | grep " ${f}\$" | sha256sum -c -; \
    tar -xzf "$f" kustomize; \
    install -m 0755 kustomize /usr/local/bin/kustomize

# ---- Runtime -------------------------------------------------------------
FROM debian:bookworm-slim AS runtime
# git: clones the failing revision. curl: HTTP health validation. ca-certificates: TLS.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git curl \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 10001 ignis \
 && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin ignis \
 && install -d -o ignis -g ignis /data
COPY --from=tools /usr/local/bin/kubectl /usr/local/bin/helm /usr/local/bin/kustomize /usr/local/bin/
COPY --from=build /out/ignis /usr/local/bin/ignis

ENV RAPHAEL_CLUSTER_BACKEND=kubectl \
    RAPHAEL_LISTEN=127.0.0.1:8090 \
    RAPHAEL_DATA_DIR=/data/state \
    RAPHAEL_ARTIFACT_DIR=/data/artifacts \
    HOME=/data
USER 10001:10001
WORKDIR /data
ENTRYPOINT ["/usr/local/bin/ignis"]
