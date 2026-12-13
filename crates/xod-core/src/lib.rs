pub mod archive;
pub mod codec;
pub mod crypto;
pub mod database;
pub mod dom;
#[cfg(feature = "write")]
pub mod engine;
pub mod entity;
pub mod error;
pub mod index;
pub mod lazy;
#[cfg(feature = "write")]
pub mod paged;
pub mod schema;
pub mod sql;
pub mod storage;
#[cfg(feature = "write")]
pub mod writer;

pub use archive::{pack_xodx, unpack_xodx, ZipStorage};
#[cfg(feature = "write")]
pub use codec::write_doc;
pub use codec::Encoding;
pub use crypto::{
    encrypt_file_xodenc2, encrypt_property_aes256k, hash_property, wrap_property_key, CryptoHash,
};
pub use database::{
    Database, DatabaseStats, FieldValue, MapValue, OpenOptions, PageMeta, Row, RowRef, Table,
    TableStats, VerificationReport,
};
pub use dom::Element;
#[cfg(feature = "write")]
pub use engine::{
    recover_storage, CascadeRule, ColumnSpec, CryptoSpec, DurabilityMode, EngineOptions,
    RecoveryReport, TableSpec, XodEngine,
};
pub use entity::{row_field_str, XodEntity, XodField};
pub use error::{Result, XodError};
pub use index::{
    encode_index_delta, norm_key, read_index, write_index_v2, IndexDeltaOp, IndexForm, TableIndex,
};
pub use lazy::LazyDatabase;
#[cfg(feature = "write")]
pub use paged::{PagedEngine, PagedOptions, PagedRow, RowLoc};
pub use schema::{
    parse_column_types_json, parse_schema_manifest, ColumnType, DatabaseColumnTypes,
    TableColumnTypes,
};
pub use storage::{MemoryStorage, StorageBackend, WritableStorage};
#[cfg(feature = "write")]
pub use writer::{write_database, DatabaseBuilder, WriteOptions, WriteStats};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::xml::parse_xml;
    use std::collections::BTreeMap;

    #[test]
    fn xml_preserves_control_chars_and_raw_cr_and_cdata() {
        let doc = "<Row><Text>a&#x1;b\rc\r\nd</Text><Doc><![CDATA[raw <tag> & data]]></Doc></Row>";
        let root = parse_xml(doc).unwrap();
        assert_eq!(root.name, "Row");
        assert_eq!(
            root.child("Text").unwrap().text.as_deref(),
            Some("a\u{1}b\rc\r\nd")
        );
        let cdata = root.child("Doc").unwrap();
        assert!(cdata.cdata);
        assert_eq!(cdata.text.as_deref(), Some("raw <tag> & data"));
    }

    #[test]
    fn xml_refuses_doctype() {
        let err = parse_xml("<!DOCTYPE foo><Database/>").unwrap_err();
        assert!(err.to_string().contains("DTD"));
    }

    #[test]
    fn refuses_journal_and_pwlog() {
        let mut mem = MemoryStorage::new();
        mem.insert("db.xod", b"<Database/>".to_vec());
        mem.insert("transaction.xwal", b"wal".to_vec());
        assert!(matches!(
            Database::open(&mem, OpenOptions::default()),
            Err(XodError::RecoveryRequired(_))
        ));

        let mut mem2 = MemoryStorage::new();
        mem2.insert("db.xod", b"<Database/>".to_vec());
        mem2.insert("change.xpwlog", b"pw".to_vec());
        assert!(matches!(
            Database::open(&mem2, OpenOptions::default()),
            Err(XodError::RecoveryRequired(_))
        ));
    }

    #[test]
    fn norm_key_v2_ordering() {
        let k_neg = norm_key(&ColumnType::Int, Some("-5"), 2).unwrap().unwrap();
        let k_zero = norm_key(&ColumnType::Int, Some("0"), 2).unwrap().unwrap();
        let k_pos = norm_key(&ColumnType::Int, Some("42"), 2).unwrap().unwrap();
        assert!(k_neg < k_zero && k_zero < k_pos);

        let d_neg = norm_key(&ColumnType::Decimal, Some("-12.50"), 2)
            .unwrap()
            .unwrap();
        let d_zero = norm_key(&ColumnType::Decimal, Some("0.00"), 2)
            .unwrap()
            .unwrap();
        let d_pos = norm_key(&ColumnType::Decimal, Some("12.50"), 2)
            .unwrap()
            .unwrap();
        assert_eq!(d_zero, "1");
        assert!(d_neg < d_zero && d_zero < d_pos);

        let f_neg = norm_key(&ColumnType::Double, Some("-1.5"), 2)
            .unwrap()
            .unwrap();
        let f_neg0 = norm_key(&ColumnType::Double, Some("-0.0"), 2)
            .unwrap()
            .unwrap();
        let f_pos0 = norm_key(&ColumnType::Double, Some("0.0"), 2)
            .unwrap()
            .unwrap();
        let f_pos = norm_key(&ColumnType::Double, Some("1.5"), 2)
            .unwrap()
            .unwrap();
        assert_eq!(f_neg0, f_pos0);
        assert!(f_neg < f_pos0 && f_pos0 < f_pos);
        assert!(norm_key(&ColumnType::Double, Some("NaN"), 2).unwrap().is_none());

        let mut emap = BTreeMap::new();
        emap.insert("Read".to_string(), 1);
        emap.insert("Write".to_string(), 2);
        let e1 = norm_key(&ColumnType::Enum(emap.clone()), Some("Read"), 2)
            .unwrap()
            .unwrap();
        let e3 = norm_key(&ColumnType::Enum(emap), Some("Read, Write"), 2)
            .unwrap()
            .unwrap();
        assert!(e1 < e3);
    }

    #[test]
    fn norm_key_v1_numbers() {
        let k = norm_key(&ColumnType::Decimal, Some("12.34"), 1)
            .unwrap()
            .unwrap();
        assert_eq!(k, "1000000000000000012.34000000");
        let kn = norm_key(&ColumnType::Int, Some("-1"), 1).unwrap().unwrap();
        assert_eq!(kn, "0999999999999999999.00000000");
    }

    #[test]
    fn decodes_map_comparer_attributes() {
        let mut mem = MemoryStorage::new();
        mem.insert("db.xod", b"<Database/>".to_vec());
        mem.insert(
            "Items.xtab",
            b"<Table><Pages><Page file=\"p1.xpag\"/></Pages></Table>".to_vec(),
        );
        mem.insert(
            "p1.xpag",
            br#"<TablePage><Rows><Row code="1"><Item Id="1"><Tags collType="dictionary" comparer="ordinal-ignore-case"><Entry key="a">1</Entry><Entry key="b" nil="true"/></Tags></Item></Row></Rows></TablePage>"#.to_vec(),
        );
        let db = Database::open(&mem, OpenOptions::default()).unwrap();
        let row = &db.tables["Items"].rows[0];
        let (_, FieldValue::Map(map)) = &row.fields[0] else {
            panic!("expected Map field");
        };
        assert_eq!(map.comparer.as_deref(), Some("ordinal-ignore-case"));
        assert_eq!(
            map.entries,
            vec![
                ("a".to_string(), Some("1".to_string())),
                ("b".to_string(), None),
            ]
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn sql_params_explain_ranges_trim_hash_clock_and_lazy_pages() {
        use crate::sql::datetime::SqlTimestampTz;
        use crate::sql::types::SqlValue;
        use crate::sql::{QueryOptions, SqlParams};

        let mut builder = DatabaseBuilder::new();
        let mut schema = BTreeMap::new();
        schema.insert("Id".to_string(), ColumnType::Int);
        schema.insert("Tag".to_string(), ColumnType::Text);
        schema.insert("Hash".to_string(), ColumnType::Text);
        builder.define_table(
            "App.Item",
            "Item",
            schema,
            vec!["Id".to_string(), "Tag".to_string()],
        );
        // MD5("hello") = 5d41402abc4b2a76b9719d911017c592
        // SHA1("hello") = aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d
        for i in 1..=50 {
            let hash = if i == 1 {
                "5d41402abc4b2a76b9719d911017c592"
            } else if i == 2 {
                "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"
            } else {
                "none"
            };
            builder.insert_row(
                "App.Item",
                vec![
                    ("Id".to_string(), Some(i.to_string())),
                    ("Tag".to_string(), Some(format!("t{:02}", i % 5))),
                    ("Hash".to_string(), Some(hash.to_string())),
                ],
            );
        }

        let mut mem = MemoryStorage::new();
        builder
            .write_to(
                &mut mem,
                &WriteOptions {
                    encoding: Encoding::Xml,
                    page_size: 10, // 5 pages
                    db_name: "p1".to_string(),
                    generation: 1,
                },
            )
            .unwrap();

        let db = Database::open(&mem, OpenOptions::default()).unwrap();

        // 1. Named & positional parameters + XQ012
        let r = db
            .query_with_options(
                "SELECT Id FROM Item WHERE Id = @id",
                QueryOptions {
                    params: SqlParams::new().with_named("id", SqlValue::Integer(25)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0].to_json(), serde_json::json!(25));

        let r2 = db
            .query_with_options(
                "SELECT Id FROM Item WHERE Id BETWEEN ? AND ? ORDER BY Id",
                QueryOptions {
                    params: SqlParams::new()
                        .with_positional(SqlValue::Integer(10))
                        .with_positional(SqlValue::Integer(12)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r2.rows.len(), 3);

        let err_missing = db.query("SELECT Id FROM Item WHERE Id = @missing", None).unwrap_err();
        assert_eq!(err_missing.code, "XQ012");

        let err_excess = db
            .query_with_options(
                "SELECT Id FROM Item WHERE Id = ?",
                QueryOptions {
                    params: SqlParams::new()
                        .with_positional(SqlValue::Integer(1))
                        .with_positional(SqlValue::Integer(2)),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert_eq!(err_excess.code, "XQ012");

        // 2. EXPLAIN SELECT shows index plans for =, range, between, IN
        let exp_eq = db.query("EXPLAIN SELECT Id FROM Item WHERE Id = 7", None).unwrap();
        assert!(exp_eq.rows[0][0].to_json().as_str().unwrap().contains("index Item.Id (=)"));

        let exp_in = db
            .query("EXPLAIN SELECT Id FROM Item WHERE Id IN (1, 20, 45)", None)
            .unwrap();
        assert!(exp_in.rows[0][0].to_json().as_str().unwrap().contains("index Item.Id (IN) -> 3 rows"));

        let exp_rng = db
            .query("EXPLAIN SELECT Id FROM Item WHERE Id BETWEEN 11 AND 15", None)
            .unwrap();
        assert!(exp_rng.rows[0][0].to_json().as_str().unwrap().contains("index Item.Id (between) -> 5 rows"));

        // 3. MD5 & SHA1 VERIFY_HASH
        let mh = db
            .query("SELECT Id FROM Item WHERE VERIFY_HASH(Hash, 'hello') ORDER BY Id", None)
            .unwrap();
        assert_eq!(mh.rows.len(), 2);

        // 4. TRIM LEADING / TRAILING / BOTH + CURRENT_DATE / CURRENT_TIMESTAMP
        let now = SqlTimestampTz::parse("2026-12-11T10:00:00+00:00").unwrap();
        let tr = db
            .query_with_options(
                "SELECT TRIM(LEADING 'x' FROM 'xxxhi') AS a, TRIM(TRAILING '!' FROM 'hi!!!') AS b, CURRENT_DATE AS d, CURRENT_TIMESTAMP AS ts FROM Item WHERE Id = 1",
                QueryOptions {
                    now_utc: Some(now),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(tr.rows[0][0].to_json(), serde_json::json!("hi"));
        assert_eq!(tr.rows[0][1].to_json(), serde_json::json!("hi"));
        assert_eq!(tr.rows[0][2].to_json(), serde_json::json!("2026-12-11"));

        // 5. LazyDatabase skips untouched pages!
        let lazy = LazyDatabase::open(mem, OpenOptions::default()).unwrap();
        assert_eq!(lazy.pages_loaded(), 0);
        let found = lazy.find_by_index("Item", "Id", "25").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get("Id"), Some("25"));
        assert_eq!(lazy.pages_loaded(), 1, "indexed lookup must load only 1 of 5 pages");

        let range_found = lazy.range_by_index("Item", "Id", Some("21"), Some("30")).unwrap();
        assert_eq!(range_found.len(), 10);
        assert_eq!(lazy.pages_loaded(), 1, "same page is cached; still only 1 page loaded");
    }

    #[cfg(feature = "write")]
    #[test]
    fn typed_xod_entity_macro_roundtrip() {
        define_xod_entity!(
            #[derive(Debug, PartialEq)]
            struct Product => "Shop.Product" {
                id: i64 => "Id" [key, autonumber],
                sku: String => "Sku" [required, unique],
                name: String => "Name" [required],
                weight: Option<f64> => "Weight",
                active: bool => "Active" [indexed],
            }
        );

        let mem = MemoryStorage::new();
        let mut eng = XodEngine::open_or_create(mem, EngineOptions::default()).unwrap();
        // Auto-registers Shop.Product on first insert — no manual register call needed!
        eng.insert_range(&[
            Product {
                id: 0,
                sku: "SKU-1".to_string(),
                name: "Kettle".to_string(),
                weight: Some(1.25),
                active: true,
            },
            Product {
                id: 0,
                sku: "SKU-2".to_string(),
                name: "Mug".to_string(),
                weight: None,
                active: false,
            },
        ])
        .unwrap();

        assert_eq!(eng.count::<Product>(), 2);
        let loaded: Vec<Product> = eng.select().unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, 1);
        assert_eq!(loaded[0].sku, "SKU-1");
        assert_eq!(loaded[0].weight, Some(1.25));
        assert!(loaded[0].active);
        assert_eq!(loaded[1].id, 2);
        assert_eq!(loaded[1].weight, None);
        assert!(!loaded[1].active);

        let active_only = eng.query::<Product, _>(|p| p.active).unwrap();
        assert_eq!(active_only.len(), 1);
        let mut kettle = eng.find::<Product, _>(|p| p.sku == "SKU-1").unwrap().unwrap();
        kettle.name = "Steel Kettle".to_string();
        assert!(eng.update(&kettle).unwrap());
        assert_eq!(
            eng.find::<Product, _>(|p| p.id == 1).unwrap().unwrap().name,
            "Steel Kettle"
        );
        let sql_res = eng
            .sql("SELECT Name FROM \"Shop.Product\" WHERE Id = 1")
            .unwrap()
            .unwrap();
        assert_eq!(sql_res.rows[0][0].to_json(), serde_json::json!("Steel Kettle"));

        assert_eq!(eng.delete(&loaded[1]).unwrap(), 1);
        assert_eq!(eng.count::<Product>(), 1);
    }
}
