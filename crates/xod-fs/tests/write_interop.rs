use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;
use xod_core::{
    encrypt_file_xodenc2, parse_column_types_json, write_database, ColumnType, Database,
    DatabaseBuilder, DatabaseColumnTypes, Encoding, MemoryStorage, OpenOptions, WriteOptions,
};
use xod_fs::{open_dir, FsStorage};

fn xod2_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("xod2")
}

fn load_column_types(section: &str) -> DatabaseColumnTypes {
    let path = xod2_root().join("conformance/format/column-types.json");
    let raw = fs::read_to_string(&path).unwrap();
    let json: Value = serde_json::from_str(&raw).unwrap();
    parse_column_types_json(&json[section])
}

#[test]
fn write_roundtrip_all_three_encodings_and_verify_v2_indexes() {
    let col_types = load_column_types("dataset");
    let src_db = open_dir(
        xod2_root().join("conformance/data/xml"),
        OpenOptions {
            password: None,
            application_key: Some("conformance-property-key"),
            allow_locked_properties: false,
        },
    )
    .unwrap();

    for encoding in [Encoding::Xml, Encoding::Json, Encoding::Binary] {
        let mut mem = MemoryStorage::new();
        let stats = write_database(
            &src_db,
            &mut mem,
            &WriteOptions {
                encoding,
                page_size: 8, // force multi-page splits & reference remapping
                db_name: "roundtrip".to_string(),
                generation: 42,
            },
            Some(&col_types),
        )
        .unwrap();

        assert_eq!(stats.rows, 101);
        assert_eq!(stats.indexes, 8);

        let reopened = Database::open(&mem, OpenOptions::default()).unwrap();
        assert_eq!(reopened.encoding, encoding);
        assert_eq!(reopened.stats().total_rows, 101);

        // Verify v2 indexes using ONLY the embedded <Schema> manifests we just wrote!
        let report = reopened.verify_indexes(None);
        assert!(
            report.is_ok(),
            "{encoding:?} index verification failed: {:?}",
            report.problems
        );
        assert_eq!(report.index_versions, vec![2]);
        assert_eq!(report.index_markers, vec![-5]);

        // Spot-check SQL join over remapped multi-page references
        let res = reopened
            .query(
                "SELECT c.Name, COUNT(o.Id) AS orders FROM Customer c LEFT JOIN c.Orders o GROUP BY c.Name ORDER BY orders DESC, c.Name LIMIT 3",
                None,
            )
            .unwrap();
        assert_eq!(res.rows.len(), 3);
    }
}

#[test]
fn xodenc2_file_encryption_roundtrip() {
    let plain = b"<?xml version=\"1.0\"?><Database Format=\"Xml\" Version=\"2.2\" />";
    let salt = [0x11u8; 16];
    let nonce = [0x22u8; 12];
    let wrapped = encrypt_file_xodenc2(plain, "secret-pass", salt, nonce).unwrap();
    assert!(wrapped.starts_with(b"XODENC2\0"));

    let mut unwrapper = xod_core::crypto::FileUnwrapper::new(Some("secret-pass"));
    let opened = unwrapper.unwrap(&wrapped).unwrap();
    assert_eq!(opened.as_ref(), plain);

    let mut wrong = xod_core::crypto::FileUnwrapper::new(Some("wrong-pass"));
    assert!(wrong.unwrap(&wrapped).is_err());
}

#[test]
fn cross_engine_read_mjs_reads_xod_rs_written_databases() {
    let read_mjs = xod2_root().join("conformance/format/read.mjs");
    if !read_mjs.is_file() {
        return;
    }

    let tmp_root = std::env::temp_dir().join("xod_rs_interop_test");
    let _ = fs::remove_dir_all(&tmp_root);
    fs::create_dir_all(&tmp_root).unwrap();

    let mut builder = DatabaseBuilder::new();
    let mut schema = BTreeMap::new();
    schema.insert("Id".to_string(), ColumnType::Int);
    schema.insert("Sku".to_string(), ColumnType::Text);
    schema.insert("Price".to_string(), ColumnType::Decimal);
    schema.insert("Active".to_string(), ColumnType::Bool);
    builder.define_table(
        "Shop.Item",
        "Item",
        schema,
        vec!["Id".to_string(), "Sku".to_string(), "Price".to_string()],
    );
    for i in 1..=25 {
        builder.insert_row(
            "Shop.Item",
            vec![
                ("Id".to_string(), Some(i.to_string())),
                ("Sku".to_string(), Some(format!("SKU-{i:03}"))),
                ("Price".to_string(), Some(format!("{}.50", i * 3))),
                ("Active".to_string(), Some(if i % 2 == 0 { "true" } else { "false" }.to_string())),
            ],
        );
    }

    for (label, encoding) in [
        ("xml", Encoding::Xml),
        ("json", Encoding::Json),
        ("binary", Encoding::Binary),
    ] {
        let dir = tmp_root.join(label);
        let mut storage = FsStorage::new(&dir);
        builder
            .write_to(
                &mut storage,
                &WriteOptions {
                    encoding,
                    page_size: 10,
                    db_name: "interop".to_string(),
                    generation: 7,
                },
            )
            .unwrap();

        // Invoke independent JS reader (xod2/conformance/format/read.mjs) via node
        let script = format!(
            "import {{ readDatabase }} from 'file:///{}'; \
             const r = readDatabase('{}', null, {{ 'Shop.Item': {{ Id: 'int', Sku: 'text', Price: 'decimal', Active: 'bool' }} }}); \
             if (r.indexProblems.length) {{ console.error(r.indexProblems); process.exit(1); }} \
             if (r.content['Shop.Item'].length !== 25) {{ console.error('row count mismatch'); process.exit(1); }} \
             if (r.indexVersions.join() !== '2' || r.indexMarkers.join() !== '-5') {{ console.error('bad index version/marker', r.indexVersions, r.indexMarkers); process.exit(1); }} \
             console.log('ok', r.content['Shop.Item'].length, r.indexEntries);",
            read_mjs.display().to_string().replace('\\', "/"),
            dir.display().to_string().replace('\\', "/"),
        );
        let output = Command::new("node")
            .args(["--input-type=module", "-e", &script])
            .output()
            .expect("node should be available to run read.mjs");

        assert!(
            output.status.success(),
            "read.mjs failed on xod-rs {label} output:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let _ = fs::remove_dir_all(&tmp_root);
}
