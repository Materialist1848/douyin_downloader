# syntax=docker/dockerfile:1

# 阶段 1：构建统一 Vue 3 WebUI 前端静态资源
FROM node:22-bookworm-slim AS frontend-builder
WORKDIR /web
COPY package.json package-lock.json ./
RUN npm ci
COPY index.html tsconfig.json vite.config.ts ./
COPY src ./src
RUN npm run build

# 阶段 2：编译纯 Rust 后端（仅包含 core 与 server，不依赖桌面 GUI 库）
FROM rust:1-bookworm AS rust-builder
WORKDIR /build

COPY Cargo.toml ./
RUN sed -i 's/, "src-tauri"//' Cargo.toml
COPY core/Cargo.toml ./core/Cargo.toml
COPY server/Cargo.toml ./server/Cargo.toml

# 预编译依赖以充分利用 Docker 层缓存
RUN mkdir -p core/src server/src \
    && echo "pub fn _stub() {}" > core/src/lib.rs \
    && echo "fn main() {}" > server/src/main.rs \
    && cargo build --release -p douyin-server \
    && rm -rf core/src server/src

COPY core/src ./core/src
COPY server/src ./server/src
RUN touch core/src/lib.rs server/src/main.rs \
    && cargo build --release -p douyin-server

# 阶段 3：精简 Linux x86_64 运行镜像（内置 Chromium，挂载 /config 与 /download）
FROM debian:bookworm-slim

ENV PORT=8888 \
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

COPY --from=rust-builder /build/target/release/douyin-server /usr/local/bin/douyin-server
COPY --from=frontend-builder /web/dist /app/dist

VOLUME ["/config", "/download"]
EXPOSE 8888

ENTRYPOINT ["/usr/local/bin/douyin-server"]
