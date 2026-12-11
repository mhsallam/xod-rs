# xod-rs

Rust and WebAssembly implementation of the [XOD](https://github.com/mhsallam/xod) embedded database format.

## Crates

| Crate | Purpose | Target |
|---|---|---|
| `xod-core` | Storage-abstracted XOD engine: XML / JSON / Binary (`XODB\x02`) codecs, `XIDX2` v1/v2 reader & delta-log writer, `LazyDatabase` page-skipping reader, `.xodx` zip archives, AES-256-GCM file/property crypto, `PLAN-045` SQL engine (with `@param`/`?`, `EXPLAIN`, index pushdown), and feature-gated (`write`) transactional `XodEngine` (CRUD, constraints, cascade deletes, `.xwal` crash recovery, `.xpwlog` password rotation, `compact`) | Native + `wasm32-unknown-unknown` |
| `xod-fs` | Local filesystem `StorageBackend` / `WritableStorage` (atomic `.tmp` + `sync_all` + rename), `FsLock` exclusive lock, `backup_dir` / `restore_dir`, and `.xodx` helpers | Native |
| `xod-wasm` | Lean `wasm-bindgen` bridge (`open_xodx`, `query_json`, `query_with_params_json`, `stats_json`) compiled without `write` by default | `wasm32-unknown-unknown` |
| `xod-cli` | Command-line tool (`stats`, `verify`, `dump`, `query`, `convert`, `recover`, `compact`, `change-password`, `backup`, `pack`, `unpack`, `bench`) | Native |

## Quick start

```bash
cargo test --workspace --release
cargo check --target wasm32-unknown-unknown -p xod-wasm
cargo run --release -p xod-cli -- stats ../xod2/conformance/data/xml --app-key conformance-property-key
cargo run --release -p xod-cli -- query ../xod2/conformance/data/xml "SELECT Name, Tier FROM Customer WHERE Id = @id" --param id=3
cargo run --release -p xod-cli -- pack ../xod2/conformance/data/xml shop.xodx
cargo run --release -p xod-cli -- convert ../xod2/conformance/data/xml out-binary --format binary
cargo run --release -p xod-cli -- compact out-binary
cargo run --release -p xod-cli -- bench --rows 10000
```

## Browser WASM Demo

See [examples/browser/README.md](examples/browser/README.md) for building `xod-wasm` with `wasm-pack` and running `<link rel="xod" name="shop" href="./shop.xodx">` in the browser.

## License

Apache-2.0
