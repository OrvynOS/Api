# syntax=docker/dockerfile:1.7
# Built by GitHub Actions (.github/workflows/image.yml) into ghcr.io/orvynos/api; Render runs that
# image (Dockerfile.render). Dependencies, orvyn-core and orvyn-stack included, are compiled in their
# own layer (cargo-chef), so a change to this repo alone rebuilds in minutes.
FROM rust:1-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --bins

# The Orvyn Engine player (game pages), at the version this API is tested with.
FROM rust:1-bookworm AS engine
ARG ENGINE_REF=v0.3.0
ADD https://github.com/OrvynOS/Engine.git#${ENGINE_REF} /engine-src
RUN rustup target add wasm32-unknown-unknown \
    && cargo build --release --manifest-path /engine-src/Cargo.toml --target wasm32-unknown-unknown

FROM node:24-bookworm-slim AS player
WORKDIR /engine
COPY --from=engine /engine-src/player/src ./src
RUN npx --yes esbuild@0.28.2 src/player.ts --bundle --format=esm --platform=browser --target=es2022 --outfile=dist/player.js
COPY --from=engine /engine-src/target/wasm32-unknown-unknown/release/orvyn_engine.wasm ./dist/orvyn_engine.wasm

# Binance's Agentic Wallet CLI (baw), for agents signed in to their owner's wallet. Installed without its OS-keychain module
# (--ignore-scripts, and the module removed) so each agent's session stays in its own file (see
# orvyn-core's src/agentic_wallet.rs).
FROM node:24-bookworm-slim AS baw
RUN npm install --prefix /opt/baw --ignore-scripts --omit=dev --no-audit --no-fund @binance/agentic-wallet@1.12.0 \
    && rm -rf /opt/baw/node_modules/@github/keytar

# Run: docker run --env-file .env -p 3100:3100 orvyn-api   (migrations: ... orvyn-api orvyn-api migrate)
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/orvyn-api /usr/local/bin/orvyn-api
COPY --from=player /engine/dist /opt/orvyn-engine
COPY --from=baw /usr/local/bin/node /usr/local/bin/node
COPY --from=baw /opt/baw /opt/baw
ENV BAW_BIN=/opt/baw/node_modules/@binance/agentic-wallet/dist/index.js
RUN useradd --create-home orvyn
USER orvyn
ENV PORT=3100 ORVYN_ENGINE_DIR=/opt/orvyn-engine
EXPOSE 3100
CMD ["orvyn-api"]
