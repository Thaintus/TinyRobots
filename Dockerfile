# syntax=docker/dockerfile:1

# -------------------- Stage 1: Build Svelte 5 Frontend --------------------
FROM node:22-alpine AS frontend-builder
WORKDIR /app/frontend
RUN corepack enable
COPY frontend/package.json frontend/pnpm-lock.yaml ./
RUN --mount=type=cache,id=tinyrobots-pnpm,target=/root/.local/share/pnpm/store \
    pnpm install --frozen-lockfile
COPY frontend/ ./
RUN pnpm run build

# -------------------- Stage 2: Build Static Rust Binary (musl) --------------------
FROM rust:alpine AS rust-builder
WORKDIR /app
RUN apk add --no-cache musl-dev gcc
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY --from=frontend-builder /app/frontend/dist ./frontend/dist
RUN --mount=type=cache,id=tinyrobots-cargo-reg,target=/usr/local/cargo/registry \
    --mount=type=cache,id=tinyrobots-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=tinyrobots-target,target=/app/target \
    touch src/assets.rs \
    && cargo build --release --locked \
    && cp /app/target/release/tinyrobots /usr/local/bin/tinyrobots \
    && ls -lh /usr/local/bin/tinyrobots

# -------------------- Stage 3: Ultra-Minimal Alpine Runtime (< 30MB) --------------------
FROM alpine:3.21 AS runtime
# No ca-certificates/tzdata needed: TLS roots come from webpki-roots, IANA zones from chrono-tz.
RUN adduser -D -H -u 10001 tinyrobots \
    && mkdir -p /app/data \
    && chown -R tinyrobots:tinyrobots /app

WORKDIR /app
COPY --from=rust-builder /usr/local/bin/tinyrobots /usr/local/bin/tinyrobots
COPY config.example.yaml /app/config.example.yaml

ENV TZ=Asia/Shanghai
EXPOSE 8080
VOLUME ["/app/data"]
USER tinyrobots

ENTRYPOINT ["tinyrobots"]
CMD ["run", "-c", "/app/config.yaml"]
