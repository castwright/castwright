# syntax=docker/dockerfile:1
# castwright-relay (#243), for linux/amd64 and linux/arm64. Build from the repo root:
#
#   docker buildx build -f crates/castwright-relay/Dockerfile --platform linux/amd64,linux/arm64 .
#
# The compile runs natively on the build machine and cross-compiles for the other arch, so
# no emulation is needed. The image holds the binary and nothing else: no token, no config. Tokens come from
# the environment or from files at run time (see docs/relay.md).

FROM --platform=$BUILDPLATFORM rust:1-bookworm AS build
ARG TARGETARCH
ARG BUILDARCH
# The target's triple, and a cross linker when it isn't the build machine's own arch.
RUN case "$TARGETARCH" in \
      amd64) t=x86_64-unknown-linux-gnu; cc=gcc-x86-64-linux-gnu; libc=libc6-dev-amd64-cross ;; \
      arm64) t=aarch64-unknown-linux-gnu; cc=gcc-aarch64-linux-gnu; libc=libc6-dev-arm64-cross ;; \
      *) echo "unsupported arch $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && echo "$t" > /target \
    && if [ "$TARGETARCH" != "$BUILDARCH" ]; then \
         apt-get update && apt-get install -y --no-install-recommends "$cc" "$libc" \
         && rm -rf /var/lib/apt/lists/*; \
       fi \
    && rustup target add "$t"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# Workspace members too, or cargo can't load the workspace.
COPY examples examples
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,id=relay-target-$TARGETARCH,sharing=locked \
    cargo build --release --locked -p castwright-relay --target "$(cat /target)" \
    && cp "target/$(cat /target)/release/castwright-relay" /castwright-relay \
    && mkdir -p /data

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /castwright-relay /usr/local/bin/castwright-relay
# The queue folder; mount a volume here to keep held tips across restarts.
COPY --from=build --chown=65532:65532 /data /data
ENV CASTWRIGHT_RELAY_LISTEN=0.0.0.0:8790 \
    CASTWRIGHT_RELAY_DATA=/data
EXPOSE 8790
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/castwright-relay"]
