# xod-rs

Rust and WebAssembly implementation of the [XOD](https://github.com/mhsallam/xod) embedded database format.

## Crates

| Crate | Purpose | Target |
|---|---|---|
| `xod-core` | Storage-abstracted database reader & writer (XML / JSON / Binary `XODB\x02`), `XIDX2` v2 index reader & writer, `.xodx` zip archives, AES-256-GCM file/property crypto, and `PLAN-045` SQL engine with `.xidx` index lookup | Native + `wasm32-unknown-unknown` |
| `xod-fs` | Local filesystem `StorageBackend` / `WritableStorage` (atomic `.tmp` + rename) and `.xodx` helpers | Native |
| `xod-wasm` | `wasm-bindgen` bridge (`open_xodx`, `query_json`, `stats_json`) for running XOD SQL in the browser | `wasm32-unknown-unknown` |
| `xod-cli` | Command-line tool (`stats`, `verify`, `dump`, `query`, `convert`, `pack`, `unpack`, `bench`) | Native |

## Quick start

```bash
cargo test --workspace --release
cargo check --target wasm32-unknown-unknown -p xod-core -p xod-wasm
cargo run --release -p xod-cli -- stats ../xod2/conformance/data/xml --app-key conformance-property-key
cargo run --release -p xod-cli -- query ../xod2/conformance/data/xml "SELECT Name, Tier FROM Customer ORDER BY Id LIMIT 5"
cargo run --release -p xod-cli -- pack ../xod2/conformance/data/xml shop.xodx
cargo run --release -p xod-cli -- convert ../xod2/conformance/data/xml out-binary --format binary
cargo run --release -p xod-cli -- bench --rows 10000
```

## Browser WASM Demo

See [examples/browser/README.md](examples/browser/README.md) for building `xod-wasm` with `wasm-pack` and running `<link rel="xod" name="shop" href="./shop.xodx">` in the browser.

## License

Apache-2.0
