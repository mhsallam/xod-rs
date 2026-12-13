![XOD](https://raw.githubusercontent.com/mhsallam/xod/main/assets/logo.svg)

# XOD for Rust, WebAssembly & CLI (`xod-rs`)

Native Rust engine, browser WebAssembly runtime, and standalone `xod` command-line tool for the [XOD](https://github.com/mhsallam/xod) embedded database format.

[![Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![Rust 1.80+](https://img.shields.io/badge/rust-1.80%2B-orange)
![WebAssembly](https://img.shields.io/badge/target-wasm32-654FF0)

**[Documentation](https://xod.sabaeon.com/docs/rust/)** · [WebAssembly guide](https://xod.sabaeon.com/docs/wasm/) · [CLI reference](https://xod.sabaeon.com/docs/cli/) · [Benchmarks](https://xod.sabaeon.com/benchmarks) · [.NET repo](https://github.com/mhsallam/xod)

---

`xod-rs` reads and writes the exact same database folders as [XOD for .NET](https://github.com/mhsallam/xod) — readable XML pages, JSON pages, Brotli-compressed binary pages (`XODB`), binary `XIDX2` indexes, AES-256-GCM encryption, `.xwal` crash recovery journals, and SQL `SELECT`. Every change is checked against the shared format and SQL conformance suite.

A database written by .NET opens directly in Rust, the `xod` CLI, or a browser tab — and vice versa.

## Workspace crates

| Crate | Purpose | Targets |
| :--- | :--- | :--- |
| **`xod-core`** | XML/JSON/Binary codecs, `XIDX2` index reader & delta writer, SQL engine (`@param`/`?`, `EXPLAIN`, index pushdown), AES-256-GCM crypto, `define_xod_entity!`, transactional `XodEngine` (`.xwal` recovery, cascades, constraints), lazy concurrent `PagedEngine`, `LazyDatabase`, and `.xodx` archive support | Native & `wasm32` |
| **`xod-fs`** | Local filesystem storage (`FsStorage`), exclusive cross-process file locking (`FsLock`), backup/restore, and `.xodx` pack/unpack helpers | Native |
| **`xod-wasm`** | Lean `wasm-bindgen` browser bridge (`WasmDatabase`) built without write/compressor bloat | `wasm32-unknown-unknown` |
| **`xod-cli`** | Standalone **`xod`** binary: `stats`, `verify`, `query`, `convert`, `secure`, `loose`, `change-password`, `compact`, `recover`, `backup`, `pack`, `unpack`, `bench` | Native |

## Rust quick start

```rust
use xod_core::{define_xod_entity, DurabilityMode, Encoding, EngineOptions, XodEngine};
use xod_fs::FsStorage;

define_xod_entity! {
    struct Customer in "Shop.Customer" ("Customer") {
        Id: i64 [key, autonumber],
        Email: String [unique, required],
        Name: String [required],
        Country: String [indexed],
    }
}

let mut eng = XodEngine::open_or_create(
    FsStorage::new("shop.xod"),
    EngineOptions {
        encoding: Encoding::Xml,
        durability: DurabilityMode::Immediate,
        ..Default::default()
    },
)?;

eng.register_entity::<Customer>()?;
eng.insert_entity(&Customer {
    Id: 0,
    Email: "nadia@example.com".into(),
    Name: "Nadia".into(),
    Country: "SA".into(),
})?;

let rows = eng.query("SELECT Name, Email FROM \"Shop.Customer\" WHERE Country = 'SA'")?;
```

For large multi-hundred-megabyte workloads with many concurrent readers, `PagedEngine` opens a database by reading only its root file, `.xtab` manifests, and `XIDX2` indexes, loading individual `.xpag` pages lazily behind per-page `RwLock`s.

## Standalone `xod` CLI

Install from [GitHub Releases](https://github.com/mhsallam/xod-rs/releases) or build from source (`cargo build --release -p xod-cli --bin xod`):

```bash
# inspect and verify indexes
xod stats app.xod
xod verify app.xod

# run SQL queries (table, json, or csv output)
xod query app.xod "SELECT Name, Status FROM \"Order\" WHERE Status = @s" --param s=open
xod query app.xod "SELECT Category, COUNT(*) FROM Product GROUP BY Category" --format csv

# convert formats, encrypt, compact, or pack into a single .xodx archive
xod convert app.xod app-bin.xod --format binary
xod secure app.xod --password-env XOD_PASSWORD
xod compact app.xod
xod pack app.xod app.xodx
```

Pass `--password`, `--password-env NAME`, or `--password-stdin` on password-protected databases.

## Browser & WebAssembly (`.xodx`)

A `.xodx` file is a standard ZIP archive wrapping a regular XOD database directory. Host it on any static server and query it directly in the browser via `xod-wasm` (see [examples/browser/README.md](examples/browser/README.md)):

```html
<link rel="xod" name="shop" href="./shop.xodx" />
<script type="module">
  import { openLinkedDatabases } from './xod-browser.js';

  const dbs = await openLinkedDatabases();
  const res = dbs.shop.query(
    'SELECT Name, Price FROM Product WHERE Price <= @max ORDER BY Price DESC LIMIT 10',
    { max: 100 }
  );
</script>
```

`inspectXodxRange` can also inspect remote `.xodx` entries via HTTP `Range` requests before downloading the archive.

## Benchmarks

Measured on one machine using the same 512 KB pages, deterministic dataset, isolated worker processes, and validation checks as .NET XOD, SQLite, and LiteDB. Full results (including 1 GB, relational 40k, and losing metrics) are on the [benchmarks page](https://xod.sabaeon.com/benchmarks).

| 250 MB (100,000 rows) | XOD (Rust XML) | XOD (.NET XML) | SQLite (WAL) | LiteDB |
| :--- | ---: | ---: | ---: | ---: |
| Bulk load (100k rows) | **660 ms** | 971 ms | 2,627 ms | 3,270 ms |
| 1,000 lookups by key | **1.35 ms** | 4.68 ms | 7.71 ms | 54.9 ms |
| 20 indexed queries | **8.17 ms** | 19.7 ms | 48.8 ms | 135.6 ms |
| Deep page (row 90,000) | **0.01 ms** | 0.18 ms | 25.3 ms | 164.0 ms |
| 8-thread reads/s | **1,624,545/s** | 105,208/s | 50,254/s | 82,057/s |
| 8-thread read p99 | **6.5 µs** | 618 µs | 1,188 µs | 1,229 µs |
| 8-thread writes/s | 169/s | **4,257/s** | 3,321/s | 3,628/s |

Fastest in each row is in bold. Under immediate concurrent writes, `xod-rs` atomically rewrites the full 512 KB page via temp-file rename on every update, trading write throughput for sub-10 µs p99 reads.

## Building & testing

```bash
cargo test --workspace --release
cargo clippy --workspace --all-targets -- -D warnings
cargo check --target wasm32-unknown-unknown -p xod-wasm --release
```

## Licence

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
