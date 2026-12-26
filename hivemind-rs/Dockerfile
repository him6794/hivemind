FROM rust:1.98.1-bookworm AS builder

WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends protobuf-compiler pkg-config ca-certificates curl git \
    && rm -rf /var/lib/apt/lists/*

ARG HIVEMIND_FEATURES=master,nodepool,worker,website,cli

# Masters and Workers carry the overlay client, built from pinned libtailscale source. Other roles skip it.
COPY scripts ./scripts
RUN case ",${HIVEMIND_FEATURES}," in *,master,*|*,worker,*) ;; *) exit 0 ;; esac \
    && case "$(uname -m)" in \
         x86_64) arch=amd64 sum=9e9b755d63b36acf30c12a9a3fc379243714c1c6d3dd72861da637f336ebb35b ;; \
         aarch64) arch=arm64 sum=b00b694903d126c588c378e72d3545549935d3982635ba3f7a964c9fa23fe3b9 ;; \
         *) echo "no overlay client for $(uname -m)" >&2; exit 1 ;; \
       esac \
    && curl -fsSLo /tmp/go.tar.gz "https://go.dev/dl/go1.25.5.linux-${arch}.tar.gz" \
    && echo "${sum}  /tmp/go.tar.gz" | sha256sum -c - \
    && tar -C /usr/local -xzf /tmp/go.tar.gz && rm /tmp/go.tar.gz \
    && PATH="/usr/local/go/bin:${PATH}" bash scripts/fetch_libtailscale_unix.sh

COPY proto ./proto
COPY hivemind-rs ./hivemind-rs
COPY executor-rs/Cargo.toml executor-rs/Cargo.lock ./executor-rs/
COPY executor-rs/crates/managed-function-runtime ./executor-rs/crates/managed-function-runtime
COPY executor-rs/crates/general-compute-runtime ./executor-rs/crates/general-compute-runtime

WORKDIR /app/hivemind-rs
ARG HIVEMIND_BIN=hivemind-bin
ARG CARGO_BUILD_JOBS=2
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/hivemind-rs/target \
    CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS} cargo build --locked --release --bin ${HIVEMIND_BIN} --no-default-features --features ${HIVEMIND_FEATURES} \
    && cp /app/hivemind-rs/target/release/${HIVEMIND_BIN} /tmp/hivemind-bin

# UI assets are architecture-independent. Build them on the native builder
# platform so cross-compiling the ARM runtime does not execute Node under QEMU.
FROM --platform=$BUILDPLATFORM node:20-alpine AS master-ui
WORKDIR /ui
COPY frontend/master-ui/package*.json ./
RUN npm ci --include=dev
COPY frontend/master-ui/ ./
RUN npm run build

FROM --platform=$BUILDPLATFORM node:20-alpine AS worker-ui
WORKDIR /ui
COPY frontend/worker-ui/package*.json ./
RUN npm ci --include=dev
COPY frontend/worker-ui/ ./
RUN npm run build

FROM debian:trixie-slim AS runtime

WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl runc uidmap \
    && rm -rf /var/lib/apt/lists/*

ARG HIVEMIND_BIN=hivemind-bin
COPY --from=builder /tmp/hivemind-bin /app/hivemind-bin
COPY --from=master-ui /ui/dist /app/frontend/master-ui/dist
COPY --from=worker-ui /ui/dist /app/frontend/worker-ui/dist

# A named volume takes the owner of the directory it is first mounted on, so each must exist here.
RUN mkdir -p /app/api/torrents /app/bt_torrents /app/sandbox /app/general-compute /app/data /home/hivemind \
    /var/lib/hivemind/worker-state /var/lib/hivemind/general-compute
RUN groupadd --system --gid 10001 hivemind \
    && useradd --system --uid 10001 --gid 10001 --home-dir /home/hivemind --no-create-home --shell /usr/sbin/nologin hivemind \
    && printf '%s\n' 'hivemind:100000:65536' >> /etc/subuid \
    && printf '%s\n' 'hivemind:100000:65536' >> /etc/subgid \
    && chown -R 10001:10001 /app /home/hivemind /var/lib/hivemind

USER 10001:10001

EXPOSE 8082 8090 50051 50053 18080 6969 6881

CMD ["/app/hivemind-bin"]
