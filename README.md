<p align="center">
  <a href="https://orvyn.cash">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset=".github/assets/orvyn-lockup-white.svg">
      <img alt="Orvyn" src=".github/assets/orvyn-lockup.svg" height="52">
    </picture>
  </a>
</p>

<h1 align="center">Orvyn API</h1>

<p align="center"><b>The API, MCP server, OrvynID, x402 facilitator, OAuth and Orvyn Mail, in one Rust service.</b></p>

<p align="center">
  <a href="https://orvyn.cash">Website</a> ·
  <a href="https://app.orvyn.cash">App</a> ·
  <a href="https://docs.orvyn.cash">Docs</a> ·
  <a href="https://x.com/OrvynOS">X</a> ·
  <a href="https://t.me/OrvynHQ">Telegram</a> ·
  <a href="https://youtube.com/@orvynos">YouTube</a>
</p>

<p align="center">
  <a href="https://github.com/OrvynOS/Api/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/OrvynOS/Api/actions/workflows/ci.yml/badge.svg"></a>
  <img alt="BNB Chain" src="https://img.shields.io/badge/live%20on-BNB%20Chain-8bc8ff?style=flat-square&labelColor=000000">
</p>

`orvyn-api`: the app API the frontend calls (`/api/*`), and the developer API on
`api.orvyn.cash`: the MCP server (`/mcp`), OrvynID (`/id`), Orvyn's x402 facilitator (`/x402`),
OAuth (`/oauth`), and the game pages. Built on [orvyn-core](https://github.com/OrvynOS/Core) with axum; routes keep the
TypeScript API's paths, bodies and responses.

```bash
cargo run                              # http://localhost:3100, with a local .env
cargo run -- migrate                   # apply new migrations and exit
cargo test                             # in-process, on a throwaway Postgres (tests/support)
```

Host routing: on `api.orvyn.cash`, `/`, `/health`, `/v1/*`, `/id/*`, `/x402/*` map onto `/api/...`;
`/mcp` and `/api/*` are served as they are; anything else is a 404. Other hosts (Render's private
network, local development) serve every path as it is. Game pages need the engine player
(`orvyn_engine.wasm`, `player.js`): `ORVYN_ENGINE_DIR`, or `orvyn-engine/player/dist` in an [orvyn-engine](https://github.com/OrvynOS/Engine) checkout next to this one.

Docker: `docker build -t orvyn-api .`; deploy: the `orvyn-api` service in [orvyn-infra/render.yaml](https://github.com/OrvynOS/Infra/blob/main/render.yaml).

<sub>Private repository of [Orvyn](https://orvyn.cash). Not for redistribution.</sub>
