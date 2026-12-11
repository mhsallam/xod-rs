# XOD WASM Browser Demo

Demonstrates loading a packed `.xodx` database via `<link rel="xod" name="shop" href="./shop.xodx">` and running XOD SQL directly in the browser via WebAssembly.

## Build & Run

```bash
# 1. Build the WebAssembly package into examples/browser/pkg/
wasm-pack build --target web --release --out-dir ../../examples/browser/pkg crates/xod-wasm

# 2. Pack a sample database into examples/browser/shop.xodx
cargo run --release -p xod-cli -- pack ../xod2/conformance/data/xml examples/browser/shop.xodx

# 3. Serve examples/browser/ over HTTP (any static server works)
python -m http.server 8080 --directory examples/browser
```

Then open `http://localhost:8080/` in your browser.
