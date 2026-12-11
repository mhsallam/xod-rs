use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use wasm_bindgen::prelude::*;
use xod_core::{Database, MemoryStorage, OpenOptions, ZipStorage};

/// Browser-callable wrapper around [`xod_core::Database`].
///
/// Databases can be loaded directly from a packed `.xodx` archive (`Uint8Array`)
/// or from a JSON map of `{ filename: base64 }`.
#[wasm_bindgen]
pub struct WasmDatabase {
    db: Database,
}

#[wasm_bindgen]
impl WasmDatabase {
    /// Opens a XOD database from raw `.xodx` archive bytes (`Uint8Array` in JS).
    pub fn open_xodx(
        bytes: &[u8],
        password: Option<String>,
        application_key: Option<String>,
    ) -> Result<WasmDatabase, JsValue> {
        let storage =
            ZipStorage::from_bytes(bytes).map_err(|e| JsValue::from_str(&e.to_string()))?;
        let db = Database::open(
            &storage,
            OpenOptions {
                password: password.as_deref(),
                application_key: application_key.as_deref(),
                allow_locked_properties: true,
            },
        )
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
        Ok(WasmDatabase { db })
    }

    /// Opens a XOD database from a JSON object mapping filenames to base64-encoded file bytes.
    #[wasm_bindgen(constructor)]
    pub fn open_from_base64_bundle(
        bundle_json: &str,
        password: Option<String>,
        application_key: Option<String>,
    ) -> Result<WasmDatabase, JsValue> {
        let files: BTreeMap<String, String> = serde_json::from_str(bundle_json)
            .map_err(|e| JsValue::from_str(&format!("invalid bundle JSON: {e}")))?;

        let mut storage = MemoryStorage::new();
        for (name, b64) in files {
            let bytes = BASE64
                .decode(&b64)
                .map_err(|e| JsValue::from_str(&format!("invalid base64 for {name}: {e}")))?;
            storage.insert(name, bytes);
        }

        let db = Database::open(
            &storage,
            OpenOptions {
                password: password.as_deref(),
                application_key: application_key.as_deref(),
                allow_locked_properties: true,
            },
        )
        .map_err(|e| JsValue::from_str(&e.to_string()))?;

        Ok(WasmDatabase { db })
    }

    /// Executes a XOD SQL SELECT (or EXPLAIN SELECT) query and returns `{ columns, rows, warnings }` as JSON.
    pub fn query_json(&self, sql: &str) -> Result<String, JsValue> {
        let res = self
            .db
            .query(sql, None)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        serde_json::to_string(&res.to_json()).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Executes a parameterized XOD SQL query with parameters given as a JSON object (`{"id": 5}`)
    /// or array (`[5, "kitchen"]`).
    pub fn query_with_params_json(&self, sql: &str, params_json: &str) -> Result<String, JsValue> {
        let val: serde_json::Value = serde_json::from_str(params_json)
            .map_err(|e| JsValue::from_str(&format!("invalid params JSON: {e}")))?;
        let params = xod_core::sql::SqlParams::from_json(&val)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        let res = self
            .db
            .query_with_options(
                sql,
                xod_core::sql::QueryOptions {
                    params,
                    ..Default::default()
                },
            )
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        serde_json::to_string(&res.to_json()).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Returns database statistics as pretty JSON.
    pub fn stats_json(&self) -> Result<String, JsValue> {
        serde_json::to_string_pretty(&self.db.stats())
            .map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Returns the list of table names as a JSON array.
    pub fn tables_json(&self) -> Result<String, JsValue> {
        let names: Vec<&str> = self.db.tables.keys().map(String::as_str).collect();
        serde_json::to_string(&names).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Returns the full database content as JSON.
    pub fn content_json(&self) -> Result<String, JsValue> {
        let content = self.db.to_conformance_json(None);
        serde_json::to_string(&content).map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Verifies all `.xidx` indexes against page rows using embedded `<Schema>` manifests.
    pub fn verify_indexes_json(&self) -> Result<String, JsValue> {
        let report = self.db.verify_indexes(None);
        serde_json::to_string_pretty(&report).map_err(|e| JsValue::from_str(&e.to_string()))
    }
}
