# Console screenshots

The console images in the README (`docs/assets/console-*.png`) come from this kit:
a seeded demo store and a headless browser, so they can be retaken the same way after the
console changes.

| File | What it does |
|---|---|
| `seed.mjs` | Fills a fresh store through the public API only (`POST /v1/traces` as OTLP/HTTP JSON, `POST /v1/scores`, `PUT /v1/queries/{name}`): three support-agent sessions with tool calls (one with a failed tool and a repeated search), two RAG traces, six ticket-triage calls across Anthropic, OpenAI, Gemini and a local Ollama model, eval scores, human labels and an end-user thumbs-up, and two saved queries. The data is fixed; timestamps are set relative to now (the last hour), and ids are derived from names. |
| `shots.mjs` | Opens the console in headless Chromium at 1440x900, device scale 2, default theme and a fresh profile, moves between views with the sidebar's nav buttons, waits for each view's data, and writes `console-overview.png`, `console-traces.png`, `console-sessions.png`, `console-cost.png`, `console-sql.png` and `console-scores.png` to `docs/assets/`. Every image is the whole page, at least the viewport: a view taller than the window (Traces with a span open, Sessions with one opened, Scores) is taken whole, so the sidebar, with the evald mark at its top and the `evald <version>` footer at its foot, is in each. |

## Run it

Needs Node 18+ and Playwright with Chromium (`npm i -g playwright && npx playwright install
chromium`).

```bash
cargo build --release                          # the console is embedded from frontend/dist
DATA=$(mktemp -d)
./target/release/evald serve --data-dir "$DATA" &   # 127.0.0.1:4318 by default
node scripts/console-shots/seed.mjs            # once, into the empty store
NODE_PATH="$(npm root -g)" node scripts/console-shots/shots.mjs
kill %1; rm -rf "$DATA"
```

Both scripts take the server's URL as their first argument (or `EVALD_URL`); `seed.mjs` sends
`EVALD_TOKEN` as a bearer token when it is set. `shots.mjs` takes an output directory as its
second argument and the device scale as `SHOTS_DPR`. Seed a fresh, empty store each time: the
times are set when it runs.

The evald that serves the console is what the images show, version included: build the tree
you want pictured, with its `frontend/dist` rebuilt (`npm ci && npm run build` in `frontend/`).

On Windows, use 0.6.1 or later: evald 0.6.0 cannot create a fresh data-dir there (`failed to
open store ... Access is denied`). With 0.6.0, run the server on Linux or macOS, or in a Linux
container (`rust:1-bookworm`) with the port published to the host's loopback
(`-p 127.0.0.1:4318:4318`) and the server bound to every interface inside it
(`evald serve --data-dir /data --otlp-http 0.0.0.0:4318`). A debug build
reads the console from `frontend/dist` on disk rather than from the binary, so mount the source
tree at the path it was built from.

## The current images

Taken from evald 0.6.0 (the sidebar footer reads `evald 0.6.0`) on 2026-12-07, a Linux debug
build served from a container as above, at device scale 2: 2880 px wide, 1800 px tall or more.
