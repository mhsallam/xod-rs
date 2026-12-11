# xod-rs

Rust and WebAssembly implementation of the [XOD](https://github.com/mhsallam/xod) embedded database format.

## Crates

| Crate | Purpose | Target |
|---|---|---|
| `xod-core` | Storage-abstracted database reader, XML / JSON / Binary (`XODB`) codecs, `XIDX2` index reader & verifier, AES-256-GCM file and property decryption, and `PLAN-045` SQL engine | Native + `wasm32-unknown-unknown` |
| `xod-fs` | Local filesystem `StorageBackend` | Native |
| `xod-wasm` | `wasm-bindgen` bridge for loading and querying XOD databases in the browser | `wasm32-unknown-unknown` |
| `xod-cli` | Command-line tool (`stats`, `verify`, `dump`, `query`) | Native |

## Quick start

```bash
cargo test --workspace --release
cargo check --target wasm32-unknown-unknown -p xod-core -p xod-wasm
cargo run --release -p xod-cli -- stats ../xod2/conformance/data/xml --app-key conformance-property-key
cargo run --release -p xod-cli -- query ../xod2/conformance/data/xml "SELECT Name, Tier FROM Customer ORDER BY Id LIMIT 5"
```

## License

Apache-2.0
