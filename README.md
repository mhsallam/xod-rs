# xod-rs

Rust and WebAssembly implementation of the [XOD](https://github.com/mhsallam/xod) embedded database format.

## Crates

| Crate | Purpose | Target |
|---|---|---|
| `xod-core` | Storage-abstracted database reader, XML / JSON / Binary (`XODB`) codecs, `XIDX2` index reader & verifier, AES-256-GCM file and property decryption | Native + `wasm32-unknown-unknown` |
| `xod-fs` | Local filesystem `StorageBackend` | Native |
| `xod-wasm` | `wasm-bindgen` bridge for loading XOD databases in the browser | `wasm32-unknown-unknown` |
| `xod-cli` | Command-line tool (`stats`, `verify`, `dump`) | Native |

## Quick start

```bash
cargo test --workspace
cargo check --target wasm32-unknown-unknown -p xod-core -p xod-wasm
cargo run -p xod-cli -- stats ../xod2/conformance/data/xml
cargo run -p xod-cli -- verify ../xod2/conformance/data/password --password conformance-password
```

## License

Apache-2.0
