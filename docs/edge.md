# Edge prototype

`reiki-edge` is a prototype Cloudflare Worker that runs request redaction with the `reiki-phi`, `reiki-finance`, `reiki-controlled` and `reiki-placeholders` crates. It evaluates one JSON chat request body and returns a verdict; it does not forward anything upstream.

## Requests and replies

`POST /` or `POST /v1/redact` with an OpenAI-style `messages` body, or an Anthropic-style body with `messages` and optional top-level `system`. Bodies over 256 KiB are rejected.

| Status | Meaning |
| --- | --- |
| 200 | `redacted` holds the body with any masking applied |
| 422 | blocked; `detectors` names the plugins that refused or failed, never the matched text |
| 400, 413 | invalid JSON, unsupported shape or oversize body |
| 500 | a plugin could not be built |
| 503 | `REIKI_CONFIG` is missing, invalid or enables nothing |

## Config

The config comes from the `REIKI_CONFIG` variable or secret of the Worker, never from the request. Set it as a secret when it lists terms: `wrangler secret put REIKI_CONFIG`. For `wrangler dev`, put it in `crates/reiki-edge/.dev.vars`. Omitted switches are `false`, unknown fields are refused, and `placeholder_terms` needs `placeholders`.

```json
{
  "phi": true,
  "finance": true,
  "controlled": false,
  "placeholders": true,
  "placeholder_terms": ["Project Falcon"]
}
```

## Not included

Upstream credentials, key rotation, cooldowns, failover, peer sharing, state files, audit logs, tunnels, admin routes, response handling (including tool-call policy) and placeholder restoration.

## What is verified

- Native tests cover the config refusals, the verdicts and the blocking on plugin errors.
- `cargo check --target wasm32-unknown-unknown -p reiki-edge` compiles the Worker entry.
- The Worker has not been run in a wasm32 runtime.

On wasm32 the placeholder salt comes from the runtime's random source, request ids are a bare counter, and the timestamps of `reiki-toolpolicy`, `reiki-cost` and `reiki-requestlog` are the Unix epoch; the Worker uses none of those three.

## Run locally

```sh
cd crates/reiki-edge
wrangler dev
```

## Before production

- Run it in a wasm32 runtime.
- Add authentication and rate limiting; the Worker has neither.
- Audit the Worker dependency graph.
