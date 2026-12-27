# syntax=docker/dockerfile:1

# 阶段 1：在宿主机原生架构上快速构建统一 Vue 3 WebUI 静态资源
FROM --platform=$BUILDPLATFORM node:22-bookworm-slim AS frontend-builder
WORKDIR /web
COPY package.json package-lock.json ./
RUN npm ci
COPY index.html tsconfig.json vite.config.ts ./
COPY src ./src
RUN npm run build

# 阶段 2：在宿主机原生架构上编译（x86_64 原生编译 / ARM64 交叉编译，避免 QEMU 慢编译）
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS rust-builder
ARG TARGETARCH
WORKDIR /build

RUN set -eux; \
    if [ "$TARGETARCH" = "arm64" ]; then \
        apt-get update; \
        apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; \
        rm -rf /var/lib/apt/lists/*; \
        rustup target add aarch64-unknown-linux-gnu; \
    fi

COPY Cargo.toml ./
RUN sed -i 's/, "src-tauri"//' Cargo.toml
COPY core/Cargo.toml ./core/Cargo.toml
COPY server/Cargo.toml ./server/Cargo.toml

ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar

# 预编译依赖以充分利用 Docker 层缓存
RUN set -eux; \
    mkdir -p core/src server/src; \
    echo "pub fn _stub() {}" > core/src/lib.rs; \
    echo "fn main() {}" > server/src/main.rs; \
    if [ "$TARGETARCH" = "arm64" ]; then \
        cargo build --release -p douyin-server --target aarch64-unknown-linux-gnu; \
    else \
        cargo build --release -p douyin-server; \
    fi; \
    rm -rf core/src server/src

COPY core/src ./core/src
COPY server/src ./server/src
RUN set -eux; \
    touch core/src/lib.rs server/src/main.rs; \
    if [ "$TARGETARCH" = "arm64" ]; then \
        cargo build --release -p douyin-server --target aarch64-unknown-linux-gnu; \
        cp target/aarch64-unknown-linux-gnu/release/douyin-server /build/douyin-server; \
    else \
        cargo build --release -p douyin-server; \
        cp target/release/douyin-server /build/douyin-server; \
    fi

# 阶段 3：精简运行镜像（支持 linux/amd64 与 linux/arm64，仅挂载 /config 与 /download）
FROM debian:bookworm-slim

ENV PORT=18888 \
    CONFIG_DIR=/config \
    DOWNLOAD_DIR=/download \
    STATIC_DIR=/app/dist \
    CHROMIUM_BIN=/usr/bin/chromium \
    TZ=Asia/Shanghai

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
        ca-certificates \
        chromium \
        fonts-wqy-zenhei \
        tzdata; \
    rm -rf /var/lib/apt/lists/*; \
    mkdir -p /config /download /app

COPY --from=rust-builder /build/douyin-server /usr/local/bin/douyin-server
COPY --from=frontend-builder /web/dist /app/dist

VOLUME ["/config", "/download"]
EXPOSE 18888

ENTRYPOINT ["/usr/local/bin/douyin-server"]
