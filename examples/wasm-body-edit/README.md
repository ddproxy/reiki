# body-edit reference plugin

Phase 1 reference plugin that requests `request-body:edit` and returns host-
applied edit ops. The default mode replaces `/model` with the manifest literal
`redacted-model`; conformance modes also cover a tool-name edit, a body-limit
growth, invalid ids and an attempt to use request text as host messages. All
guest strings are manifest ids, never client-facing text.

## Build

No `cargo-component` is needed. Install the `wasm32-wasip1` Rust target and put
`wasm-tools` on `PATH`; `perl` is also needed to inject the manifest custom
section. From this directory:

```sh
./rebuild.sh
```

The script builds with `cargo build --release --target wasm32-wasip1`, strips
the core module, embeds `../../crates/reiki-wasm/wit`, wraps it with a tiny WASI
preview1 stub adapter using `wasm-tools component new`, injects
`reiki-manifest.toml` as a top-level custom section, and finishes with
`wasm-tools validate` and `wasm-tools component wit`. Current `wasm-tools` has
no `component add-metadata` command. Pass an output path to write elsewhere:
`./rebuild.sh /tmp/body-edit.wasm`. See [the plugin guide](../../docs/plugin-authoring.md#building-without-cargo-component)
for the full pipeline.
