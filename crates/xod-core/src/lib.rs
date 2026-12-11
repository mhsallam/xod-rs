pub mod archive;
pub mod codec;
pub mod crypto;
pub mod database;
pub mod dom;
pub mod error;
pub mod index;
pub mod schema;
pub mod sql;
pub mod storage;
pub mod writer;

pub use archive::{pack_xodx, unpack_xodx, ZipStorage};
pub use codec::{write_doc, Encoding};
pub use crypto::encrypt_file_xodenc2;
pub use database::{
    Database, DatabaseStats, FieldValue, MapValue, OpenOptions, Row, RowRef, Table, TableStats,
    VerificationReport,
};
pub use dom::Element;
pub use error::{Result, XodError};
pub use index::{norm_key, read_index, write_index_v2, IndexForm, TableIndex};
pub use schema::{
    parse_column_types_json, parse_schema_manifest, ColumnType, DatabaseColumnTypes,
    TableColumnTypes,
};
pub use storage::{MemoryStorage, StorageBackend, WritableStorage};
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
}
